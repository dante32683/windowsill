//! Animated PNG (APNG) and animated WebP, which WIC shows only as one still frame. Each is decoded one frame at a
//! time as it comes due, composed onto a canvas of premultiplied BGRA, and drawn through one Direct2D bitmap, as the
//! GIF code in `animation.rs` does. A short animation keeps its composed frames after the first loop
//! (`FRAME_CACHE_BYTES`) and stops decoding; a longer one decodes again each loop, so memory stays flat however long
//! it runs.
//!
//! APNG composition follows the APNG specification (<https://wiki.mozilla.org/APNG_Specification>, `fcTL`): each
//! frame's `blend_op` is SOURCE (replace the region) or OVER (alpha-composite onto it), and its `dispose_op` is
//! applied before the next frame: NONE, BACKGROUND (the region to transparent black), or PREVIOUS (the canvas as it
//! was before the frame). WebP's `ANMF` blend and dispose bits are applied by `image-webp` itself
//! (`WebPDecoder::read_frame`); this module only restarts its decoder each loop, since the WebP container
//! specification clears the canvas at the start of every loop and `reset_animation` doesn't.

use super::{BGRA_BYTES_PER_PIXEL, gif_buffer_bytes, gif_rect, properties};
use std::{
    fs::File,
    io::BufReader,
    os::windows::fs::OpenOptionsExt,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};
use windows::{
    Win32::{
        Foundation::E_FAIL,
        Graphics::Direct2D::{Common::D2D_RECT_F, Common::D2D_SIZE_U, D2D1_INTERPOLATION_MODE, ID2D1Bitmap1, ID2D1DeviceContext},
        Storage::FileSystem::{FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE},
    },
    core::{Error, Result},
};

/// Composed frames kept for replay once the first loop ends, at most this many bytes. 16 MiB holds 64 frames of a
/// 256 x 256 sticker or 32 of a 480 x 270 clip; past it the frames are decoded again each loop instead. A chosen
/// bound: Peep idles at 8 to 15 MiB, so a cache much larger than the canvas would dominate an open card.
const FRAME_CACHE_BYTES: usize = 16 * 1024 * 1024;
/// Browsers show a frame asking for less than 20 ms (GIF's 2 hundredths, the same rule `animation.rs` keeps for GIF) for
/// 100 ms, so an animation made with zero delays doesn't spin; Chromium applies the same rule to APNG and WebP.
const MIN_FRAME_DELAY: Duration = Duration::from_millis(20);
const DEFAULT_FRAME_DELAY: Duration = Duration::from_millis(100);
/// APNG: a delay denominator of 0 means hundredths of a second (`fcTL`, delay_den).
const APNG_DEFAULT_DELAY_DEN: u16 = 100;
const MS_PER_SECOND: u64 = 1000;
const OPAQUE: u8 = 255;

/// How long a frame shows, with tiny delays raised as browsers do (`MIN_FRAME_DELAY`).
pub(super) fn frame_delay(asked: Duration) -> Duration {
    if asked < MIN_FRAME_DELAY { DEFAULT_FRAME_DELAY } else { asked }
}

fn failed(what: impl std::fmt::Display) -> Error {
    Error::new(E_FAIL, what.to_string())
}

/// Opens the file so the preview never blocks renaming, replacing, or deleting it, as `shared_file::open_stream` does.
fn open_shared(path: &Path) -> Result<BufReader<File>> {
    let file = File::options()
        .read(true)
        .share_mode((FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE).0)
        .open(crate::shared_file::extended(path))?;
    Ok(BufReader::new(file))
}

/// Writes one straight-alpha RGBA pixel as premultiplied BGRA.
fn put_premultiplied(out: &mut [u8], r: u8, g: u8, b: u8, a: u8) {
    let times = |c: u8| ((u16::from(c) * u16::from(a) + 127) / 255) as u8;
    out.copy_from_slice(&[times(b), times(g), times(r), a]);
}

/// Premultiplied OVER: the source plus what shows through it.
fn over(dst: &mut [u8], src: &[u8]) {
    let through = u16::from(OPAQUE - src[3]);
    for i in 0..BGRA_BYTES_PER_PIXEL {
        dst[i] = src[i].saturating_add(((u16::from(dst[i]) * through + 127) / 255) as u8);
    }
}

/// An animation's frames, composed one at a time onto a canvas.
pub(super) trait FrameSource {
    /// The canvas size in pixels.
    fn size(&self) -> (u32, u32);
    /// How many frames the file says it has.
    fn count(&self) -> u32;
    /// Composes the next frame onto `canvas` (premultiplied BGRA of `size`) and says how long it shows, or None once
    /// the last frame of the loop has been shown.
    fn next(&mut self, canvas: &mut [u8]) -> Result<Option<Duration>>;
    /// Starts the loop over: the next `next` composes the first frame onto a cleared canvas.
    fn rewind(&mut self) -> Result<()>;
}

struct Frame {
    pixels: Vec<u8>,
    delay: Duration,
}

enum Cache {
    /// The first loop, keeping each composed frame while they fit `FRAME_CACHE_BYTES`.
    Filling(Vec<Frame>, usize),
    /// Every frame of the loop, replayed without decoding; the source is gone.
    Full(Vec<Frame>),
    /// The loop didn't fit: decode every loop.
    Off,
}

/// Plays a `FrameSource`: the frame on screen, when the next is due, and the bitmap it's drawn through.
pub(super) struct Player {
    source: Option<Box<dyn FrameSource>>,
    width: u32,
    height: u32,
    count: u32,
    canvas: Vec<u8>,
    cache: Cache,
    /// The frame shown while replaying from a full cache.
    shown: usize,
    /// Frames composed since the source last started its loop.
    since_rewind: usize,
    /// When the next frame is due; None once the animation has stopped on an error.
    pub(super) next_at: Option<Instant>,
    bitmap: Option<ID2D1Bitmap1>,
    dirty: bool,
    /// Why the animation stopped, for the host's log, handed over once.
    pub(super) note: Option<String>,
}

impl Player {
    /// Composes the first frame. Fails when the canvas is too large (`gif_buffer_bytes`) or the first frame doesn't
    /// decode, and the image then shows as a still.
    pub(super) fn new(source: Box<dyn FrameSource>) -> Result<Player> {
        let (width, height) = source.size();
        let bytes = gif_buffer_bytes(width, height)?;
        let mut player = Player {
            count: source.count(),
            source: Some(source),
            width,
            height,
            canvas: vec![0; bytes],
            cache: Cache::Filling(Vec::new(), 0),
            shown: 0,
            since_rewind: 0,
            next_at: None,
            bitmap: None,
            dirty: true,
            note: None,
        };
        let delay = player.compose()?.ok_or_else(|| failed("no frames"))?;
        player.next_at = Some(Instant::now() + delay);
        Ok(player)
    }

    pub(super) fn size(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    pub(super) fn count(&self) -> u32 {
        self.count
    }

    /// The frame on screen, premultiplied BGRA.
    pub(super) fn pixels(&self) -> &[u8] {
        match &self.cache {
            Cache::Full(frames) => &frames[self.shown].pixels,
            _ => &self.canvas,
        }
    }

    /// Composes the source's next frame onto the canvas, keeping a copy while the cache fills. A decoder panic on a
    /// hostile file counts as an error (`sill::supervise::catch_panic`).
    fn compose(&mut self) -> Result<Option<Duration>> {
        let Some(source) = self.source.as_mut() else { return Err(failed("no source")) };
        let canvas = &mut self.canvas;
        let delay = match sill::supervise::catch_panic(|| source.next(canvas)) {
            Ok(result) => result?,
            Err(_) => return Err(failed("the decoder panicked")),
        };
        let Some(delay) = delay else { return Ok(None) };
        self.since_rewind += 1;
        if let Cache::Filling(frames, bytes) = &mut self.cache {
            if *bytes + self.canvas.len() <= FRAME_CACHE_BYTES {
                *bytes += self.canvas.len();
                frames.push(Frame { pixels: self.canvas.clone(), delay });
            } else {
                self.cache = Cache::Off;
            }
        }
        Ok(Some(delay))
    }

    /// Steps to the next frame. A frame that fails to decode after at least one good one ends the loop there, as a
    /// truncated or miscounted file plays in browsers.
    fn advance(&mut self) -> Result<()> {
        let delay = if let Cache::Full(frames) = &self.cache {
            self.shown = (self.shown + 1) % frames.len();
            frames[self.shown].delay
        } else {
            let step = self.compose();
            match step {
                Ok(Some(delay)) => delay,
                Ok(None) | Err(_) if self.since_rewind > 0 => {
                    if let Err(error) = &step {
                        self.note = Some(format!("animation loops after frame {}: {error}", self.since_rewind));
                    }
                    self.loop_over()?
                }
                Ok(None) => return Err(failed("no frames")),
                Err(error) => return Err(error),
            }
        };
        self.next_at = Some(Instant::now() + delay);
        self.dirty = true;
        Ok(())
    }

    /// The loop ended: replay from the cache if every frame fit, else restart the source. Returns the first frame's delay.
    fn loop_over(&mut self) -> Result<Duration> {
        if let Cache::Filling(frames, _) = &mut self.cache {
            let frames = std::mem::take(frames);
            if !frames.is_empty() {
                let delay = frames[0].delay;
                self.cache = Cache::Full(frames);
                self.shown = 0;
                // Nothing decodes from here on: free the decoder and the canvas.
                self.source = None;
                self.canvas = Vec::new();
                return Ok(delay);
            }
        }
        self.since_rewind = 0;
        let source = self.source.as_mut().ok_or_else(|| failed("no source"))?;
        match sill::supervise::catch_panic(|| source.rewind()) {
            Ok(result) => result?,
            Err(_) => return Err(failed("the decoder panicked")),
        }
        self.compose()?.ok_or_else(|| failed("no frames after rewinding"))
    }

    /// Draws the current frame into `dest`, first stepping to the next if it's due. An error stops the animation on
    /// the frame it reached (with a `note` for the log) rather than losing the preview.
    pub(super) fn draw(&mut self, dc: &ID2D1DeviceContext, dest: D2D_RECT_F, sampling: D2D1_INTERPOLATION_MODE) -> Result<()> {
        if self.next_at.is_some_and(|at| Instant::now() >= at)
            && let Err(error) = self.advance()
        {
            self.next_at = None;
            self.note = Some(format!("animation stopped: {error}"));
        }
        // SAFETY: drawing calls on the context of the open drawing session; the pixels outlive the copy, and their
        // length is the bitmap's width times height times 4 (`gif_buffer_bytes`).
        unsafe {
            if self.bitmap.is_none() {
                let size = D2D_SIZE_U { width: self.width, height: self.height };
                self.bitmap = Some(dc.CreateBitmap(size, None, 0, &properties())?);
            }
            let bitmap = self.bitmap.as_ref().unwrap();
            if self.dirty {
                let pitch = self.width * BGRA_BYTES_PER_PIXEL as u32;
                bitmap.CopyFromMemory(None, self.pixels().as_ptr().cast(), pitch)?;
                self.dirty = false;
            }
            dc.DrawBitmap(bitmap, Some(&dest), 1.0, sampling, None, None);
        }
        Ok(())
    }
}

type PngReader = png::Reader<BufReader<File>>;

/// An animated PNG, read with the `png` crate.
pub(super) struct Apng {
    path: PathBuf,
    reader: PngReader,
    width: u32,
    height: u32,
    count: u32,
    /// Frames composed since the loop started.
    index: u32,
    /// The decoded frame, in the reader's output layout (8-bit gray, gray and alpha, RGB, or RGBA).
    frame: Vec<u8>,
    /// The canvas before a frame whose disposal restores it (empty while unused).
    saved: Vec<u8>,
    /// How the frame on the canvas leaves it: its disposal and region (left, top, width, height).
    leaving: Option<(png::DisposeOp, (u32, u32, u32, u32))>,
}

/// Opens `path` positioned at the first animation frame, or None when it has no `acTL` (a plain PNG). When the
/// file's default image comes before any `fcTL` it isn't part of the animation (it is for viewers without APNG
/// support) and is skipped.
fn open_png(path: &Path) -> Result<Option<PngReader>> {
    let mut decoder = png::Decoder::new(open_shared(path)?);
    decoder.set_transformations(png::Transformations::normalize_to_color8());
    decoder.set_limits(png::Limits { bytes: super::GIF_BUFFER_BYTES });
    // Every PNG preview asks whether it's animated, so skip inflating what isn't drawn here (WIC reads the profile).
    decoder.set_ignore_text_chunk(true);
    decoder.set_ignore_iccp_chunk(true);
    // Reads every chunk before the first image data, `acTL` and the first `fcTL` among them.
    let mut reader = decoder.read_info().map_err(failed)?;
    if reader.info().animation_control.is_none() {
        return Ok(None);
    }
    if reader.info().frame_control.is_none() {
        reader.next_frame_info().map_err(failed)?;
    }
    Ok(Some(reader))
}

impl Apng {
    /// The animation in `path`, or None when it's a plain PNG (no `acTL`, or fewer than two frames).
    pub(super) fn open(path: &Path) -> Result<Option<Apng>> {
        let Some(reader) = open_png(path)? else { return Ok(None) };
        let info = reader.info();
        let (width, height) = (info.width, info.height);
        let count = match info.animation_control {
            Some(control) if control.num_frames > 1 => control.num_frames,
            _ => return Ok(None),
        };
        gif_buffer_bytes(width, height)?;
        let frame_bytes = reader.output_buffer_size().ok_or_else(|| failed("frame too large"))?;
        if frame_bytes > super::GIF_BUFFER_BYTES {
            return Err(failed("frame too large"));
        }
        Ok(Some(Apng {
            path: path.to_path_buf(),
            reader,
            width,
            height,
            count,
            index: 0,
            frame: vec![0; frame_bytes],
            saved: Vec::new(),
            leaving: None,
        }))
    }

    /// Lays the decoded frame onto the canvas at its region, by its blend op.
    fn blend(&self, canvas: &mut [u8], out: &png::OutputInfo, control: &png::FrameControl) {
        let samples = out.color_type.samples();
        let (left, top) = (control.x_offset, control.y_offset);
        let (xs, ys) = gif_rect(self.width, self.height, (left, top, out.width, out.height));
        let mut pixel = [0u8; BGRA_BYTES_PER_PIXEL];
        for y in ys {
            let row = &self.frame[(y - top) as usize * out.line_size..];
            for x in xs.clone() {
                let s = &row[(x - left) as usize * samples..][..samples];
                let (r, g, b, a) = match out.color_type {
                    png::ColorType::Grayscale => (s[0], s[0], s[0], OPAQUE),
                    png::ColorType::GrayscaleAlpha => (s[0], s[0], s[0], s[1]),
                    png::ColorType::Rgb => (s[0], s[1], s[2], OPAQUE),
                    // `normalize_to_color8` expands palettes, so Indexed never reaches here.
                    png::ColorType::Rgba | png::ColorType::Indexed => (s[0], s[1], s[2], s[3]),
                };
                put_premultiplied(&mut pixel, r, g, b, a);
                let d = (y as usize * self.width as usize + x as usize) * BGRA_BYTES_PER_PIXEL;
                let dst = &mut canvas[d..d + BGRA_BYTES_PER_PIXEL];
                match control.blend_op {
                    png::BlendOp::Source => dst.copy_from_slice(&pixel),
                    png::BlendOp::Over => over(dst, &pixel),
                }
            }
        }
    }
}

fn clear_region(canvas: &mut [u8], width: u32, height: u32, region: (u32, u32, u32, u32)) {
    super::clear_gif_rect(canvas, width, height, region);
}

impl FrameSource for Apng {
    fn size(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    fn count(&self) -> u32 {
        self.count
    }

    fn next(&mut self, canvas: &mut [u8]) -> Result<Option<Duration>> {
        if self.index >= self.count {
            return Ok(None);
        }
        match self.leaving.take() {
            _ if self.index == 0 => canvas.fill(0),
            Some((png::DisposeOp::Background, region)) => clear_region(canvas, self.width, self.height, region),
            Some((png::DisposeOp::Previous, _)) => canvas.copy_from_slice(&self.saved),
            Some((png::DisposeOp::None, _)) | None => {}
        }
        let out = self.reader.next_frame(&mut self.frame).map_err(failed)?;
        let control = *self.reader.info().frame_control.as_ref().ok_or_else(|| failed("frame without fcTL"))?;
        // The specification treats PREVIOUS on the first frame as BACKGROUND.
        let dispose = match control.dispose_op {
            png::DisposeOp::Previous if self.index == 0 => png::DisposeOp::Background,
            op => op,
        };
        if dispose == png::DisposeOp::Previous {
            self.saved.clear();
            self.saved.extend_from_slice(canvas);
        }
        self.blend(canvas, &out, &control);
        self.leaving = Some((dispose, (control.x_offset, control.y_offset, out.width, out.height)));
        self.index += 1;
        let den = if control.delay_den == 0 { APNG_DEFAULT_DELAY_DEN } else { control.delay_den };
        let ms = u64::from(control.delay_num) * MS_PER_SECOND / u64::from(den);
        Ok(Some(frame_delay(Duration::from_millis(ms))))
    }

    fn rewind(&mut self) -> Result<()> {
        self.reader = open_png(&self.path)?.ok_or_else(|| failed("no longer animated"))?;
        self.index = 0;
        self.leaving = None;
        Ok(())
    }
}

type WebpDecoder = image_webp::WebPDecoder<BufReader<File>>;

/// An animated WebP, read with `image-webp`, which composes each frame onto its own canvas.
pub(super) struct Webp {
    path: PathBuf,
    decoder: WebpDecoder,
    width: u32,
    height: u32,
    count: u32,
    /// The composed canvas as the decoder writes it: RGBA, or RGB for a file without alpha.
    composed: Vec<u8>,
}

/// A decoder for `path` whose disposal clears to transparent: `image-webp` skips disposal entirely when no
/// background color is set, and the container specification lets a viewer use its own background (transparent here,
/// as browsers do) instead of the file's `ANIM` color.
fn open_webp(path: &Path) -> Result<WebpDecoder> {
    let mut decoder = image_webp::WebPDecoder::new(open_shared(path)?).map_err(failed)?;
    decoder.set_memory_limit(super::GIF_BUFFER_BYTES);
    if decoder.is_animated() {
        decoder.set_background_color([0; BGRA_BYTES_PER_PIXEL]).map_err(failed)?;
    }
    Ok(decoder)
}

impl Webp {
    /// The animation in `path`, or None when it's a still WebP.
    pub(super) fn open(path: &Path) -> Result<Option<Webp>> {
        let decoder = open_webp(path)?;
        if !decoder.is_animated() || decoder.num_frames() < 2 {
            return Ok(None);
        }
        let (width, height) = decoder.dimensions();
        gif_buffer_bytes(width, height)?;
        let bytes = decoder.output_buffer_size().ok_or_else(|| failed("canvas too large"))?;
        Ok(Some(Webp { path: path.to_path_buf(), count: decoder.num_frames(), decoder, width, height, composed: vec![0; bytes] }))
    }
}

impl FrameSource for Webp {
    fn size(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    fn count(&self) -> u32 {
        self.count
    }

    fn next(&mut self, canvas: &mut [u8]) -> Result<Option<Duration>> {
        let ms = match self.decoder.read_frame(&mut self.composed) {
            Ok(ms) => ms,
            Err(image_webp::DecodingError::NoMoreFrames) => return Ok(None),
            Err(error) => return Err(failed(error)),
        };
        let samples = if self.decoder.has_alpha() { 4 } else { 3 };
        for (out, s) in canvas.as_chunks_mut::<BGRA_BYTES_PER_PIXEL>().0.iter_mut().zip(self.composed.chunks_exact(samples)) {
            put_premultiplied(out, s[0], s[1], s[2], if samples == 4 { s[3] } else { OPAQUE });
        }
        Ok(Some(frame_delay(Duration::from_millis(u64::from(ms)))))
    }

    fn rewind(&mut self) -> Result<()> {
        self.decoder = open_webp(&self.path)?;
        Ok(())
    }
}

#[cfg(test)]
#[path = "frames_tests.rs"]
mod tests;
