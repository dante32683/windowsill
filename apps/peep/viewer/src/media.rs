//! Video and audio through Media Foundation's media engine in frame-server mode: the engine decodes and
//! plays the sound on its own threads, and each draw copies the newest video frame into a texture that
//! Direct2D draws, with a play bar of Peep's own on top. Playback starts at once and doesn't loop. Mute is shared
//! by every preview in the process: muting one keeps the next video or audio file muted until it's unmuted.

use crate::{
    Click, Content, Gfx, Kind, NavKey, Renderer, Size, Transport, draw_text, failure, fallback::Fallback, gfx::brush,
    pointer::Press, rect, shared_file, style,
};
use std::{
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering::Relaxed},
    },
    time::{Duration, Instant},
};
use windows::{
    Win32::{
        Foundation::{RECT, S_OK},
        Graphics::{
            Direct2D::{
                Common::{D2D1_ALPHA_MODE_IGNORE, D2D1_PIXEL_FORMAT},
                D2D1_BITMAP_OPTIONS_NONE, D2D1_BITMAP_PROPERTIES1, D2D1_INTERPOLATION_MODE_LINEAR, ID2D1Bitmap1,
                ID2D1DeviceContext,
            },
            Direct3D11::{
                D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT, ID3D11Texture2D,
            },
            DirectWrite::{
                DWRITE_FONT_WEIGHT_NORMAL, DWRITE_PARAGRAPH_ALIGNMENT_CENTER, DWRITE_TEXT_ALIGNMENT_CENTER, IDWriteTextFormat,
            },
            Dxgi::{
                Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC},
                IDXGISurface,
            },
        },
        Media::MediaFoundation::*,
        Storage::EnhancedStorage::{PKEY_Media_Duration, PKEY_Video_FrameHeight, PKEY_Video_FrameWidth},
        System::Com::{
            CLSCTX_INPROC_SERVER, CoCreateInstance, IBindCtx,
            StructuredStorage::{PropVariantToUInt32, PropVariantToUInt64},
        },
        UI::Shell::PropertiesSystem::{GPS_DEFAULT, IPropertyStore, SHGetPropertyStoreFromParsingName},
    },
    core::{BSTR, HSTRING, Interface, Result, implement},
};

mod bar;

use bar::{Target, bar_layout, seek_fraction, target_at};

// Conventional time units used by the player label and hour-wide control layout.
const SECONDS_PER_MINUTE: u64 = 60;
const SECONDS_PER_HOUR: u64 = SECONDS_PER_MINUTE * 60;
// Existing widescreen placeholders used only until file metadata supplies the real video dimensions.
const DEFAULT_VIDEO_SIZE: (u32, u32) = (1280, 720);
const AUDIO_VIDEO_ASPECT: (u32, u32) = (16, 9);

/// Whether media previews play muted, for every preview in this process (Peep's, Scout's, or Stash's).
static MUTED: AtomicBool = AtomicBool::new(false);

/// Events from the engine arrive on Media Foundation's threads.
#[derive(Default)]
struct Shared {
    metadata: AtomicBool,
    failed: AtomicBool,
    /// The engine has a frame to show (`MF_MEDIA_ENGINE_EVENT_FIRSTFRAMEREADY`), so the next draw has a picture.
    first_frame: AtomicBool,
}

impl Shared {
    /// A command can fail synchronously without delivering an asynchronous error notification.
    /// Use the same fallback path as an engine failure, and never clear an earlier failure.
    fn control_succeeded(&self, result: Result<()>) -> bool {
        if result.is_err() {
            self.failed.store(true, Relaxed);
            false
        } else {
            true
        }
    }
}

#[implement(IMFMediaEngineNotify)]
struct Notify(Arc<Shared>);

impl IMFMediaEngineNotify_Impl for Notify_Impl {
    fn EventNotify(&self, event: u32, _param1: usize, _param2: u32) -> Result<()> {
        match MF_MEDIA_ENGINE_EVENT(event as i32) {
            MF_MEDIA_ENGINE_EVENT_LOADEDMETADATA => self.0.metadata.store(true, Relaxed),
            MF_MEDIA_ENGINE_EVENT_FIRSTFRAMEREADY => self.0.first_frame.store(true, Relaxed),
            MF_MEDIA_ENGINE_EVENT_ERROR => self.0.failed.store(true, Relaxed),
            _ => {}
        }
        Ok(())
    }
}

/// The longest a card holds a step (or stays cloaked) for a video's first frame. The engine usually has one within
/// 100 to 300 ms of `Load` on a laptop; past this the card shows the player as it is, black or not, rather than
/// seem stuck. Shorter than a picture's hold (`image.rs`, 2 s) because a video's player bar shows right away.
const FIRST_FRAME_AT_MOST: Duration = Duration::from_millis(600);

/// Whether a player that opened `waited` ago draws as it should first appear (`Content::ready`): audio and a failed
/// engine at once (the play bar or the icon card has nothing to wait for), a video once the engine has its first
/// frame, and any of them once `FIRST_FRAME_AT_MOST` has passed, so an engine that never yields a frame can't hold
/// a card hidden or a step forever.
fn shows_now(audio: bool, failed: bool, first_frame: bool, waited: Duration) -> bool {
    audio || failed || first_frame || waited >= FIRST_FRAME_AT_MOST
}

/// Ends the `MFStartup` this preview began, after the engine is gone (it is the last field).
struct Startup;

impl Drop for Startup {
    fn drop(&mut self) {
        // Shutdown is paired cleanup after the engine has gone; no preview can use Media Foundation afterward.
        let _ = unsafe { MFShutdown() };
    }
}

/// The video frame as a texture Direct2D can draw, `w` x `h` pixels.
struct Frame {
    texture: ID3D11Texture2D,
    bitmap: ID2D1Bitmap1,
    w: u32,
    h: u32,
    /// True once the texture holds a frame from the current engine.
    filled: bool,
}

pub struct Media {
    /// None once released for a save (`Transport::release`): dropping it is what makes Media Foundation close the
    /// file; after `Shutdown` alone the process still held it (Restart Manager, a desktop PC, 2026-11-16).
    engine: Option<IMFMediaEngine>,
    shared: Arc<Shared>,
    audio: bool,
    /// Video size in pixels, from the file's properties at first and the engine once it knows.
    native: (u32, u32),
    /// The length the shell's property store gave at open (`shell_facts`), for the facts until the engine knows.
    shell_seconds: f64,
    resized: bool,
    metadata_read: bool,
    failure_read: bool,
    frame: Option<Frame>,
    /// Set once the engine has produced a frame worth copying.
    seen_frame: bool,
    hover: bool,
    /// The preview card's trim mode draws its own strip, so the play bar stays hidden (`Transport`).
    bar_hidden: bool,
    /// The engine let go of the file for a save (`Transport::release`): the last frame stays, and the length and
    /// place are the ones it had.
    released: Option<(f64, f64)>,
    over: Option<Target>,
    press: Press<Target>,
    path: PathBuf,
    fallback: Option<Fallback>,
    /// The host's name for the file, for the icon card if playback fails.
    name: Option<String>,
    /// When this preview opened: a moment always in the past, for `due`.
    started: Instant,
    /// Keeps redrawing a moment after a seek so a paused video shows its new frame.
    busy_until: Instant,
    /// `Transport::stay_paused` asked for the clip to wait at its start: it is muted until autoplay shows its first
    /// frame, then paused there (`hold_start`).
    holding: bool,
    /// Whether the last draw showed it playing: when playback ends by itself the next turn draws once more, so the
    /// play button never keeps showing Pause on a clip that has stopped.
    drawn_playing: bool,
    icons: IDWriteTextFormat,
    small: IDWriteTextFormat,
    _manager: Option<IMFDXGIDeviceManager>,
    _startup: Startup,
    /// Keeps the long path's short alias alive while the engine reads through it. Dropped after the engine.
    _alias: Option<shared_file::ShortAlias>,
}

/// `System.Media.Duration` counts 100 ns units.
const SHELL_DURATION_UNITS_PER_SECOND: f64 = 10_000_000.0;

/// What the shell's property store says about the file, read without opening it for playback: the frame size, and
/// the length (0 when it doesn't say), so the title row has its whole text before the engine has read the file.
fn shell_facts(path: &Path) -> (Option<(u32, u32)>, f64) {
    // SAFETY: plain property-store reads on a store this function owns.
    unsafe {
        let store: Result<IPropertyStore> =
            SHGetPropertyStoreFromParsingName(&HSTRING::from(path.as_os_str()), None::<&IBindCtx>, GPS_DEFAULT);
        let Ok(store) = store else { return (None, 0.0) };
        let get = |key| PropVariantToUInt32(&store.GetValue(key).ok()?).ok();
        let size = get(&PKEY_Video_FrameWidth).zip(get(&PKEY_Video_FrameHeight)).filter(|&(w, h)| w > 0 && h > 0);
        let units = store.GetValue(&PKEY_Media_Duration).ok().and_then(|v| PropVariantToUInt64(&v).ok());
        (size, units.map_or(0.0, |units| units as f64 / SHELL_DURATION_UNITS_PER_SECOND))
    }
}

/// Opens a video or audio file. Video decodes on the GPU and draws its frames as textures of the same device, so
/// on a software `gfx` it gets a stand-in that asks the host for a hardware one (`Content::needs_hardware`).
/// Audio draws only its play bar and plays on any device.
pub fn open(gfx: &Gfx, path: &Path) -> Result<Box<dyn Content>> {
    if gfx.renderer == Renderer::Software && !crate::is_audio(path) {
        return Ok(Box::new(NeedsHardware { path: path.to_path_buf(), name: None }));
    }
    Ok(Box::new(Media::open(gfx, path)?))
}

/// A video waiting for the host to move its card onto the GPU. The host replaces it before it is ever drawn.
struct NeedsHardware {
    path: PathBuf,
    name: Option<String>,
}

impl Content for NeedsHardware {
    fn needs_hardware(&self) -> bool {
        true
    }
    fn opens_on_hardware(&self) -> bool {
        true
    }
    fn take_loaded(&mut self, gfx: &Gfx) -> Option<Box<dyn Content>> {
        let mut content = match gfx.renderer {
            Renderer::Hardware => crate::open_ready(gfx, &self.path),
            // The host couldn't make a GPU device.
            Renderer::Software => crate::failed(gfx, &self.path, failure::MEDIA),
        };
        if let Some(name) = &self.name {
            content.set_name(name);
        }
        Some(content)
    }
    fn fit(&self, room: Size, _scale: f32) -> Size {
        Size { w: style::FALLBACK_W.min(room.w), h: style::FALLBACK_H.min(room.h) }
    }
    fn draw(&mut self, _gfx: &Gfx, _dc: &ID2D1DeviceContext, _size: Size) -> Result<()> {
        Ok(())
    }
    fn kind(&self) -> Kind {
        Kind::Media
    }
    fn set_name(&mut self, name: &str) {
        self.name = Some(name.to_owned());
    }
}

impl Media {
    fn open(gfx: &Gfx, path: &Path) -> Result<Media> {
        let audio = crate::is_audio(path);
        // The engine and the shell's property reader take no path past MAX_PATH, so a long path is reached
        // through a short alias for as long as the preview is open.
        shared_file::sweep_stale_aliases();
        let alias = shared_file::short_alias(path);
        let source = alias.as_ref().map_or(path, |alias| alias.path());
        let (shell_size, shell_seconds) = shell_facts(source);
        let native = if audio { AUDIO_VIDEO_ASPECT } else { shell_size.unwrap_or(DEFAULT_VIDEO_SIZE) };
        let icons = gfx.format(style::ICON_FONT, style::MEDIA_GLYPH_SIZE, DWRITE_FONT_WEIGHT_NORMAL)?;
        let small = gfx.format(style::UI_FONT, style::SMALL_SIZE, DWRITE_FONT_WEIGHT_NORMAL)?;
        for format in [&icons, &small] {
            unsafe {
                format.SetTextAlignment(DWRITE_TEXT_ALIGNMENT_CENTER)?;
                format.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_CENTER)?;
            }
        }
        unsafe {
            MFStartup(MF_VERSION, MFSTARTUP_FULL)?;
            let startup = Startup;
            let shared = Arc::new(Shared::default());
            let mut attributes = None;
            MFCreateAttributes(&mut attributes, 3)?;
            let attributes = attributes.unwrap();
            let manager = if audio {
                None
            } else {
                let (mut token, mut manager) = (0, None);
                MFCreateDXGIDeviceManager(&mut token, &mut manager)?;
                let manager = manager.unwrap();
                manager.ResetDevice(&gfx.d3d, token)?;
                attributes.SetUnknown(&MF_MEDIA_ENGINE_DXGI_MANAGER, &manager)?;
                attributes.SetUINT32(&MF_MEDIA_ENGINE_VIDEO_OUTPUT_FORMAT, DXGI_FORMAT_B8G8R8A8_UNORM.0 as u32)?;
                Some(manager)
            };
            let notify: IMFMediaEngineNotify = Notify(shared.clone()).into();
            attributes.SetUnknown(&MF_MEDIA_ENGINE_CALLBACK, &notify)?;
            let factory: IMFMediaEngineClassFactory =
                CoCreateInstance(&CLSID_MFMediaEngineClassFactory, None, CLSCTX_INPROC_SERVER)?;
            let flags = if audio { MF_MEDIA_ENGINE_AUDIOONLY.0 as u32 } else { 0 };
            let engine = factory.CreateInstance(flags, &attributes)?;
            engine.SetAutoPlay(true)?;
            engine.SetMuted(MUTED.load(Relaxed))?;
            engine.SetSource(&BSTR::from(source.to_string_lossy().as_ref()))?;
            engine.Load()?;
            Ok(Media {
                engine: Some(engine),
                shared,
                audio,
                native,
                shell_seconds,
                resized: false,
                metadata_read: false,
                failure_read: false,
                frame: None,
                seen_frame: false,
                hover: false,
                bar_hidden: false,
                released: None,
                over: None,
                press: Press::default(),
                path: path.to_path_buf(),
                fallback: None,
                name: None,
                started: Instant::now(),
                busy_until: Instant::now(),
                drawn_playing: false,
                holding: false,
                icons,
                small,
                _manager: manager,
                _startup: startup,
                _alias: alias,
            })
        }
    }

    fn duration(&self) -> f64 {
        if let Some((duration, _)) = self.released {
            return duration;
        }
        let d = self.engine.as_ref().map_or(0.0, |engine| unsafe { engine.GetDuration() });
        if d.is_finite() && d > 0.0 { d } else { 0.0 }
    }

    fn elapsed(&self) -> f64 {
        if let Some((_, at)) = self.released {
            return at;
        }
        let t = self.engine.as_ref().map_or(0.0, |engine| unsafe { engine.GetCurrentTime() });
        if t.is_finite() { t.max(0.0) } else { 0.0 }
    }

    /// While `holding`: once autoplay has drawn the first frame (for audio, once it has started), pause, go back to
    /// the start, and unmute (to the user's setting). Called right after a frame is copied, so the frame that stays
    /// is the clip's first, not one autoplay reached a draw later (a desktop PC, 2026-11-16: frame 46 for a cut at 45).
    fn hold_start(&mut self) {
        let started = if self.audio { self.playing() } else { self.frame.as_ref().is_some_and(|f| f.filled) };
        if !self.holding || !started {
            return;
        }
        self.holding = false;
        if let Some(engine) = &self.engine {
            // SAFETY: plain calls on the engine this preview owns.
            unsafe {
                let _ = engine.Pause();
                let _ = engine.SetMuted(MUTED.load(Relaxed));
            }
        }
        self.seek(0.0);
    }

    fn ended(&self) -> bool {
        self.engine.as_ref().is_some_and(|engine| unsafe { engine.IsEnded().as_bool() })
    }

    fn playing(&self) -> bool {
        self.engine.as_ref().is_some_and(|engine| unsafe { !engine.IsPaused().as_bool() && !engine.IsEnded().as_bool() })
    }

    fn failed(&self) -> bool {
        self.released.is_none() && self.shared.failed.load(Relaxed)
    }

    fn waiting_for_metadata(&self) -> bool {
        !self.metadata_read && !self.failed()
    }

    fn bar_visible(&self) -> bool {
        !self.bar_hidden && (self.audio || self.hover || !self.playing())
    }

    /// Reads what the engine knows once its metadata event has arrived.
    fn read_metadata(&mut self) {
        if self.released.is_some() {
            return;
        }
        if self.failed() && !self.failure_read {
            self.failure_read = true;
            self.resized = true;
        }
        if self.metadata_read || !self.shared.metadata.load(Relaxed) {
            return;
        }
        let Some(engine) = self.engine.clone() else { return };
        self.metadata_read = true;
        unsafe {
            if !self.audio && !engine.HasVideo().as_bool() {
                // A video extension with only sound in it: show the audio card.
                self.audio = true;
                self.resized = true;
            } else if !self.audio {
                let (mut w, mut h) = (0, 0);
                if engine.GetNativeVideoSize(Some(&mut w), Some(&mut h)).is_ok() && w > 0 && h > 0 && (w, h) != self.native {
                    // Only a change of shape needs a new layout, but the pixel size feeds `fit` too.
                    self.native = (w, h);
                    self.resized = true;
                }
            }
        }
    }

    /// Copies the newest frame into the texture, making the texture (and its bitmap) when the size changes.
    fn update_frame(&mut self, gfx: &Gfx, dc: &ID2D1DeviceContext, want: (u32, u32)) -> Result<()> {
        let Some(engine) = self.engine.clone() else {
            // Released: the last frame stays, at the size it was copied.
            return Ok(());
        };
        unsafe {
            let new = has_new_frame(&engine)?;
            self.seen_frame |= new;
            if !self.seen_frame {
                return Ok(());
            }
            if self.frame.as_ref().is_none_or(|f| (f.w, f.h) != want) {
                self.frame = Some(make_frame(gfx, dc, want)?);
            }
            let frame = self.frame.as_mut().unwrap();
            if new || !frame.filled {
                let dest = RECT { left: 0, top: 0, right: want.0 as i32, bottom: want.1 as i32 };
                if engine.TransferVideoFrame(&frame.texture, None, &dest, None).is_ok() {
                    frame.filled = true;
                }
            }
            self.hold_start();
            Ok(())
        }
    }
}

/// The generated method converts both successful HRESULTs into Ok(()). Frame-server mode needs
/// S_OK (new frame) versus S_FALSE (no new frame), so preserve that distinction in this small FFI wrapper.
fn has_new_frame(engine: &IMFMediaEngine) -> Result<bool> {
    let mut presentation_time = 0i64;
    let result = unsafe { (Interface::vtable(engine).OnVideoStreamTick)(Interface::as_raw(engine), &mut presentation_time) };
    result.ok()?;
    Ok(result == S_OK)
}

fn make_frame(gfx: &Gfx, dc: &ID2D1DeviceContext, (w, h): (u32, u32)) -> Result<Frame> {
    unsafe {
        let desc = D3D11_TEXTURE2D_DESC {
            Width: w,
            Height: h,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        let mut texture = None;
        gfx.d3d.CreateTexture2D(&desc, None, Some(&mut texture))?;
        let texture = texture.unwrap();
        let surface: IDXGISurface = texture.cast()?;
        let props = D2D1_BITMAP_PROPERTIES1 {
            pixelFormat: D2D1_PIXEL_FORMAT { format: DXGI_FORMAT_B8G8R8A8_UNORM, alphaMode: D2D1_ALPHA_MODE_IGNORE },
            dpiX: style::DIPS_PER_INCH,
            dpiY: style::DIPS_PER_INCH,
            bitmapOptions: D2D1_BITMAP_OPTIONS_NONE,
            ..Default::default()
        };
        let bitmap = dc.CreateBitmapFromDxgiSurface(&surface, Some(&props))?;
        Ok(Frame { texture, bitmap, w, h, filled: false })
    }
}

impl Drop for Media {
    fn drop(&mut self) {
        unsafe {
            // The engine is being released with this preview, so shutdown failure cannot be recovered here.
            if let Some(engine) = &self.engine {
                let _ = engine.Shutdown();
            }
        }
    }
}

/// `mm:ss`, or `h:mm:ss` from an hour up. Negative and unknown times read 0:00.
pub(crate) fn format_time(seconds: f64) -> String {
    let s = if seconds.is_finite() && seconds > 0.0 { seconds as u64 } else { 0 };
    let (h, m, s) = (s / SECONDS_PER_HOUR, s / SECONDS_PER_MINUTE % SECONDS_PER_MINUTE, s % SECONDS_PER_MINUTE);
    if h > 0 { format!("{h}:{m:02}:{s:02}") } else { format!("{m}:{s:02}") }
}

/// The size a video of `w` x `h` pixels wants: shrunk to fit `room`, never past its own pixels, except
/// that a narrow one is scaled up toward `MEDIA_MIN_W` DIPs wide.
pub(crate) fn fit_video(room: Size, scale: f32, w: u32, h: u32) -> Size {
    let (nw, nh) = (w.max(1) as f32 / scale, h.max(1) as f32 / scale);
    let limit = (style::MEDIA_MIN_W / nw).max(1.0);
    let k = (room.w / nw).min(room.h / nh).min(limit);
    Size { w: nw * k, h: nh * k }
}

/// Where the video sits in `size` DIPs: aspect-fit and centered.
pub(crate) fn place_video(size: Size, w: u32, h: u32) -> (f32, f32, f32, f32) {
    let (vw, vh) = (w.max(1) as f32, h.max(1) as f32);
    let k = (size.w / vw).min(size.h / vh);
    let (dw, dh) = (vw * k, vh * k);
    ((size.w - dw) / 2.0, (size.h - dh) / 2.0, dw, dh)
}

fn seek_time(seconds: f64, duration: f64) -> Option<f64> {
    (seconds.is_finite() && duration.is_finite() && duration > 0.0).then(|| seconds.clamp(0.0, duration))
}

impl Content for Media {
    fn set_name(&mut self, name: &str) {
        self.name = Some(name.to_owned());
    }
    /// Ready once the engine has a frame (a step to a video no longer morphs a black card while the engine starts,
    /// chosen 2026-11-16), for audio and a failure at once, and after `FIRST_FRAME_AT_MOST` whatever happens.
    fn ready(&self) -> bool {
        shows_now(self.audio, self.failed(), self.shared.first_frame.load(Relaxed), self.started.elapsed())
    }
    /// A held step's player reads what the engine knows (its own frame size, sound only, a failure) before it is
    /// first laid out, so it swaps in at its real size, not the shell's (or `DEFAULT_VIDEO_SIZE`) and a refit a
    /// frame later. Nothing has laid it out yet, so a size read here is no resize.
    fn prepare(&mut self, _room: Size, _scale: f32) {
        self.read_metadata();
        self.resized = false;
    }
    fn fit(&self, room: Size, scale: f32) -> Size {
        if self.failed() {
            Size { w: style::FALLBACK_W.min(room.w), h: style::FALLBACK_H.min(room.h) }
        } else if self.audio {
            Size { w: style::AUDIO_W.min(room.w), h: style::AUDIO_H.min(room.h) }
        } else {
            fit_video(room, scale, self.native.0, self.native.1)
        }
    }

    fn draw(&mut self, gfx: &Gfx, dc: &ID2D1DeviceContext, size: Size) -> Result<()> {
        let (mut dpi, mut _y) = (style::DIPS_PER_INCH, style::DIPS_PER_INCH);
        unsafe { dc.GetDpi(&mut dpi, &mut _y) };
        let scale = dpi / style::DIPS_PER_INCH;
        self.read_metadata();
        self.hold_start();
        self.drawn_playing = self.playing();
        if self.failed() {
            self.frame = None;
            let fallback = self.fallback.get_or_insert_with(|| {
                let mut card = Fallback::with_reason(gfx, &self.path, Some(crate::failure::MEDIA));
                if let Some(name) = &self.name {
                    card.set_name(name);
                }
                card
            });
            return fallback.draw(gfx, dc, size);
        }
        unsafe {
            if !self.audio {
                dc.FillRectangle(&rect(0.0, 0.0, size.w, size.h), &brush(dc, style::VIDEO_BACKGROUND)?);
                let (x, y, w, h) = place_video(size, self.native.0, self.native.1);
                let want = (
                    ((w * scale).round() as u32).clamp(1, self.native.0.max(1)),
                    ((h * scale).round() as u32).clamp(1, self.native.1.max(1)),
                );
                self.update_frame(gfx, dc, want)?;
                if let Some(frame) = self.frame.as_ref().filter(|f| f.filled) {
                    dc.DrawBitmap(
                        &frame.bitmap,
                        Some(&rect(x, y, x + w, y + h)),
                        1.0,
                        D2D1_INTERPOLATION_MODE_LINEAR,
                        None,
                        None,
                    );
                }
            } else {
                let note = gfx.format(style::ICON_FONT, style::MEDIA_NOTE_SIZE, DWRITE_FONT_WEIGHT_NORMAL)?;
                note.SetTextAlignment(DWRITE_TEXT_ALIGNMENT_CENTER)?;
                note.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_CENTER)?;
                // The note shows only where it fits: Trim's waveform takes an audio card's body and leaves it none.
                let area = rect(0.0, 0.0, size.w, bar_layout(size, false).top);
                if area.bottom - area.top >= style::MEDIA_NOTE_SIZE {
                    draw_text(dc, "\u{E8D6}", &note, area, style::TEXT_DIM)?;
                }
            }
        }
        if self.press.active(self.over) && self.over == Some(Target::Body) {
            unsafe { dc.FillRectangle(&rect(0.0, 0.0, size.w, size.h), &brush(dc, style::MEDIA_BODY_PRESSED)?) };
        }
        if self.bar_visible() {
            let duration = self.duration();
            let shown = bar::Shown {
                duration,
                elapsed: if self.ended() { duration } else { self.elapsed() },
                playing: self.playing(),
                muted: MUTED.load(Relaxed),
                over: self.over,
                pressed: self.press.active(self.over),
            };
            bar::draw(dc, size, scale, (&self.icons, &self.small), &shown)?;
        }
        Ok(())
    }

    fn click(&mut self, x: f32, y: f32, size: Size) -> Click {
        if let Some(fallback) = &mut self.fallback {
            return fallback.click(x, y, size);
        }
        self.activate(self.target(x, y, size), x, size)
    }

    fn key(&mut self, key: NavKey, _size: Size) -> bool {
        if self.failed() {
            return false;
        }
        match key {
            NavKey::PlayPause => self.toggle(),
            NavKey::SeekBackward => self.seek(self.elapsed() - style::MEDIA_SEEK_SECONDS),
            NavKey::SeekForward => self.seek(self.elapsed() + style::MEDIA_SEEK_SECONDS),
            NavKey::ToggleMute => self.toggle_mute(),
            _ => return false,
        }
        true
    }

    fn pointer_down(&mut self, x: f32, y: f32, size: Size) -> bool {
        if let Some(fallback) = &mut self.fallback {
            return fallback.pointer_down(x, y, size);
        }
        self.hover(Some((x, y)), size);
        self.press.down(self.target(x, y, size))
    }

    fn pointer_up(&mut self, x: f32, y: f32, size: Size) -> Click {
        if let Some(fallback) = &mut self.fallback {
            return fallback.pointer_up(x, y, size);
        }
        let target = self.target(x, y, size);
        let matched = self.press.up(target);
        if matched.is_some() { self.activate(matched, x, size) } else { Click::Redraw }
    }

    fn cancel_pointer(&mut self) -> bool {
        if let Some(fallback) = &mut self.fallback {
            return fallback.cancel_pointer();
        }
        self.press.cancel()
    }

    fn defer_click(&self, x: f32, y: f32, size: Size) -> bool {
        !self.audio && self.target(x, y, size) == Some(Target::Body)
    }

    fn double_click(&self, x: f32, y: f32, size: Size) -> bool {
        if let Some(fallback) = &self.fallback {
            return fallback.double_click(x, y, size);
        }
        self.defer_click(x, y, size)
    }

    fn hover(&mut self, at: Option<(f32, f32)>, size: Size) -> bool {
        if let Some(fallback) = &mut self.fallback {
            return fallback.hover(at, size);
        }
        let over = at.is_some();
        let changed = std::mem::replace(&mut self.hover, over) != over;
        let target = at.and_then(|(x, y)| self.target(x, y, size));
        changed | (std::mem::replace(&mut self.over, target) != target)
    }

    fn due(&self) -> Option<Instant> {
        let busy = self.failed() && self.fallback.is_none()
            || self.waiting_for_metadata()
            // A held step or a cloaked first open looks again each turn until `ready`, which no event wakes.
            || !self.ready()
            || self.playing() && !self.failed()
            || self.busy_until > Instant::now()
            || self.drawn_playing != self.playing();
        // A moment already past: draw again on the host's next turn.
        busy.then_some(self.started)
    }

    fn take_resize(&mut self) -> bool {
        self.read_metadata();
        std::mem::take(&mut self.resized)
    }

    fn kind(&self) -> Kind {
        Kind::Media
    }

    /// Play's and Mute's tooltips while the pointer is on them and the bar shows (`bar::tip_words`).
    fn tip(&self, size: Size, keys: bool) -> Option<([f32; 4], &'static str)> {
        if self.fallback.is_some() || !self.bar_visible() || self.press.active(self.over) {
            return None;
        }
        let target = self.over?;
        let words = bar::tip_words(target, self.playing(), MUTED.load(Relaxed), keys)?;
        let hours = self.duration() >= SECONDS_PER_HOUR as f64;
        Some((bar::button_rect(target, size, hours)?, words))
    }

    fn transport(&mut self) -> Option<&mut dyn Transport> {
        if self.failed() { None } else { Some(self) }
    }

    fn facts(&self) -> Option<String> {
        if self.failed() {
            return None;
        }
        // The shell's length stands in until the engine knows its own, so the row's text doesn't grow a moment later.
        let duration = if self.duration() > 0.0 { self.duration() } else { self.shell_seconds };
        let (w, h) = self.native;
        crate::facts::join([
            (duration > 0.0).then(|| format_time(duration)),
            (!self.audio && w > 0 && h > 0).then(|| crate::facts::dimensions(w, h)),
        ])
    }
}

impl Transport for Media {
    fn duration(&self) -> f64 {
        Media::duration(self)
    }
    fn position(&self) -> f64 {
        if self.ended() { Media::duration(self) } else { self.elapsed() }
    }
    fn playing(&self) -> bool {
        Media::playing(self)
    }
    fn seek(&mut self, seconds: f64) {
        Media::seek(self, seconds);
    }
    fn set_playing(&mut self, play: bool) {
        if play != Media::playing(self) {
            self.toggle();
        }
    }
    fn set_bar_hidden(&mut self, hidden: bool) {
        self.bar_hidden = hidden;
    }
    fn stay_paused(&mut self) {
        // Turning autoplay off (with or without a preload setting and a fresh load) left a saved clip black with no
        // length on a desktop PC (2026-11-16), so the engine loads as any preview does, muted, and once it shows its
        // first frame it is paused back at the start (`hold_start`).
        self.holding = true;
        if let Some(engine) = &self.engine {
            // SAFETY: a plain call on the engine this preview owns.
            let _ = unsafe { engine.SetMuted(true) };
        }
        self.hold_start();
    }
    fn showing(&self) -> bool {
        let framed = self.frame.as_ref().is_some_and(|f| f.filled);
        self.audio || self.failed() || self.released.is_some() || (!self.holding && framed)
    }
    fn release(&mut self) {
        if self.released.is_some() {
            return;
        }
        self.released = Some((Media::duration(self), self.elapsed()));
        if let Some(engine) = self.engine.take() {
            // SAFETY: a plain call on the engine this preview owns; it is dropped (released) right after.
            let _ = unsafe { engine.Shutdown() };
        }
    }
}

impl Media {
    fn target(&self, x: f32, y: f32, size: Size) -> Option<Target> {
        if self.failed() {
            return None;
        }
        target_at(x, y, size, self.audio, self.bar_visible(), self.duration() >= SECONDS_PER_HOUR as f64)
    }

    fn activate(&mut self, target: Option<Target>, x: f32, size: Size) -> Click {
        match target {
            Some(Target::Play | Target::Body) => self.toggle(),
            Some(Target::Mute) => self.toggle_mute(),
            Some(Target::Seek) if self.duration() > 0.0 => {
                let bar = bar_layout(size, self.duration() >= SECONDS_PER_HOUR as f64);
                self.seek(seek_fraction(x, bar.track) * self.duration());
            }
            _ => return Click::None,
        }
        Click::Redraw
    }

    fn control_succeeded(&self, result: Result<()>) -> bool {
        let succeeded = self.shared.control_succeeded(result);
        if !succeeded {
            // The fallback has no playback controls. Stop sound before handing it the preview;
            // shutdown is best effort here, and Drop retries when the engine is released.
            if let Some(engine) = &self.engine {
                let _ = unsafe { engine.Shutdown() };
            }
        }
        succeeded
    }

    fn toggle(&mut self) {
        let Some(engine) = self.engine.clone() else { return };
        let result = unsafe {
            if self.playing() {
                engine.Pause()
            } else {
                if self.ended() && !self.control_succeeded(engine.SetCurrentTime(0.0)) {
                    return;
                }
                engine.Play()
            }
        };
        if self.control_succeeded(result) {
            self.busy_until = Instant::now() + Duration::from_millis(style::MEDIA_BUSY_MS);
        }
    }

    /// Mutes or unmutes this preview and every later one in the process.
    fn toggle_mute(&mut self) {
        let muted = !MUTED.load(Relaxed);
        let Some(engine) = self.engine.clone() else { return };
        if self.control_succeeded(unsafe { engine.SetMuted(muted) }) {
            MUTED.store(muted, Relaxed);
        }
    }

    fn seek(&mut self, seconds: f64) {
        let Some(target) = seek_time(seconds, self.duration()) else {
            return;
        };
        let Some(engine) = self.engine.clone() else { return };
        let result = unsafe { engine.SetCurrentTime(target) };
        if self.control_succeeded(result) {
            self.busy_until = Instant::now() + Duration::from_millis(style::MEDIA_BUSY_MS);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn synchronous_control_failure_uses_the_engine_fallback_and_stays_failed() {
        let shared = Shared::default();
        assert!(shared.control_succeeded(Ok(())));
        assert!(!shared.failed.load(Relaxed));
        assert!(!shared.control_succeeded(Err(windows::core::Error::empty())));
        assert!(shared.failed.load(Relaxed));
        assert!(shared.control_succeeded(Ok(())));
        assert!(shared.failed.load(Relaxed));
    }

    #[test]
    fn a_video_waits_for_its_first_frame_but_never_past_the_bound() {
        let early = Duration::from_millis(50);
        // A video with no frame yet waits.
        assert!(!shows_now(false, false, false, early));
        assert!(!shows_now(false, false, false, FIRST_FRAME_AT_MOST - Duration::from_millis(1)));
        // Its first frame, a failure (the icon card), or sound only show at once.
        assert!(shows_now(false, false, true, early));
        assert!(shows_now(false, true, false, early));
        assert!(shows_now(true, false, false, Duration::ZERO));
        // An engine that never yields a frame still shows at the bound, and after it.
        assert!(shows_now(false, false, false, FIRST_FRAME_AT_MOST));
        assert!(shows_now(false, false, false, Duration::from_secs(60)));
    }

    #[test]
    fn seeks_clamp_to_known_media_duration() {
        assert_eq!(seek_time(-10.0, 30.0), Some(0.0));
        assert_eq!(seek_time(35.0, 30.0), Some(30.0));
        assert_eq!(seek_time(15.0, 30.0), Some(15.0));
        assert_eq!(seek_time(10.0, 0.0), None);
        assert_eq!(seek_time(10.0, f64::NAN), None);
    }

    #[test]
    fn times_read_like_a_player() {
        assert_eq!(format_time(7.4), "0:07");
        assert_eq!(format_time(62.0), "1:02");
        assert_eq!(format_time(3723.0), "1:02:03");
        assert_eq!(format_time(-1.0), "0:00");
        assert_eq!(format_time(f64::NAN), "0:00");
    }

    #[test]
    fn videos_fit_the_room_and_small_ones_grow_to_a_minimum_width() {
        let room = Size { w: 1600.0, h: 900.0 };
        // 4K at 150%: native 2560 x 1440 DIPs, shrunk to the room.
        assert_eq!(fit_video(room, 1.5, 3840, 2160), Size { w: 1600.0, h: 900.0 });
        // 1080p at 100% fits at its own size.
        assert_eq!(fit_video(room, 1.0, 1280, 720), Size { w: 1280.0, h: 720.0 });
        // A 320 wide clip grows to 480.
        let s = fit_video(room, 1.0, 320, 240);
        assert_eq!((s.w, s.h), (480.0, 360.0));
        // A tall clip is limited by the room's height.
        let s = fit_video(room, 1.0, 1080, 1920);
        assert!((s.h - 900.0).abs() < 0.01 && (s.w - 506.25).abs() < 0.01);
    }

    #[test]
    fn the_video_is_centered_in_its_area() {
        let (x, y, w, h) = place_video(Size { w: 400.0, h: 400.0 }, 1600, 900);
        assert_eq!((x, y, w, h), (0.0, 87.5, 400.0, 225.0));
    }
}
