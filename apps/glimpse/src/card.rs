//! The preview card: a borderless window with the banner glass, the thumbnail, the banner motion, and its actions.

use crate::app::{self, Event};
use crate::capture::{Rect, Shot};
use crate::spring;
use crate::surface::{PendingPopup, graphics_device, painted_brush, solid, sprite};
use crate::theme;
use crate::tip::{Side, Tip};
use sill::close_chip::{self, CloseChip};
use sill::motion::{FrameClock, Spring, Tier};
use sill::palette::Rgba;
use sill::shape::{CONTROL_RADIUS, WINDOW_RADIUS, nested_radius};
use sill::smoke::SmokeTokens;
use sill::tip::hover_delay;
use std::{
    cell::Cell,
    time::{Duration, Instant},
};
use windows::{
    UI::Composition::{
        CompositionBrush, CompositionGraphicsDevice, Compositor, ContainerVisual, Desktop::DesktopWindowTarget, SpriteVisual,
    },
    Win32::{
        Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM},
        Graphics::{
            Direct2D::{
                Common::{D2D_RECT_F, D2D_SIZE_U, D2D1_ALPHA_MODE_PREMULTIPLIED, D2D1_COLOR_F, D2D1_PIXEL_FORMAT},
                D2D1_BITMAP_OPTIONS_NONE, D2D1_BITMAP_PROPERTIES1, D2D1_DRAW_TEXT_OPTIONS_NONE,
                D2D1_INTERPOLATION_MODE_HIGH_QUALITY_CUBIC, D2D1_ROUNDED_RECT,
            },
            DirectWrite::{
                DWRITE_FACTORY_TYPE_SHARED, DWRITE_FONT_STRETCH_NORMAL, DWRITE_FONT_STYLE_NORMAL, DWRITE_FONT_WEIGHT_NORMAL,
                DWRITE_MEASURING_MODE_NATURAL, DWRITE_PARAGRAPH_ALIGNMENT_CENTER, DWRITE_TEXT_ALIGNMENT_CENTER,
                DWRITE_TEXT_METRICS, DWRITE_TRIMMING, DWRITE_TRIMMING_GRANULARITY_CHARACTER, DWRITE_WORD_WRAPPING_NO_WRAP,
                DWriteCreateFactory, IDWriteFactory, IDWriteTextFormat,
            },
            Dwm::DWMWCP_ROUND,
            Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM,
            Gdi::{GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromPoint},
        },
        System::WinRT::Composition::ICompositorDesktopInterop,
        UI::{
            HiDpi::GetDpiForWindow,
            Input::KeyboardAndMouse::{ReleaseCapture, SetCapture, TME_LEAVE, TRACKMOUSEEVENT, TrackMouseEvent},
            WindowsAndMessaging::*,
        },
    },
    core::{HSTRING, Interface, Result, w},
};
use windows_numerics::{Vector2, Vector3};

const THUMB_MAX_W: f64 = 300.0;
const THUMB_MAX_H: f64 = 190.0;
const THUMB_MIN_W: f64 = 120.0;
/// Small captures are enlarged toward this box so they're readable in the corner.
const SMALL_TARGET_W: f64 = 220.0;
const SMALL_TARGET_H: f64 = 140.0;
/// Past this, enlarged pixels look worse than a small preview.
const MAX_ENLARGE: f64 = 3.0;
const THUMB_MIN_H: f64 = 64.0;
const PADDING: f64 = 4.0;
const HOVER_LIFT: f64 = 0.6;
const BUTTON: f64 = 30.0;
const BUTTON_GAP: f64 = 4.0;
const BUTTON_INSET: f64 = 6.0;
const BUTTON_IDLE: f64 = 0.82;
/// Immediate pressed ink emphasis, like the recording pill's fixed press treatment.
const BUTTON_PRESSED: f32 = 0.6;
/// How long a Copy text result stays readable before the card may leave.
const RESULT_HOLD: Duration = Duration::from_millis(1500);

const ICON_FONT: &str = "Segoe Fluent Icons";
const GLYPH_FOLDER: &str = "\u{E838}";
const GLYPH_BUSY: &str = "\u{E712}";
const GLYPH_DONE: &str = "\u{E73E}";
const GLYPH_FAILED: &str = "\u{E711}";
const GLYPH_PLAY: &str = "\u{E768}";
/// Width of a recording's duration badge, in DIPs.
const BADGE_W: f64 = 68.0;
/// The badge's play glyph, the space after it, and its digits, in DIPs.
const BADGE_GLYPH: f32 = 11.0;
const BADGE_GAP: f32 = 5.0;
const BADGE_TEXT: f32 = 12.0;
/// Height of the failure strip along the bottom of the thumbnail, in DIPs.
const FAILURE_STRIP: f64 = 38.0;
/// Glyph size on the overlay buttons and text size on the failure strip, in DIPs.
const BUTTON_GLYPH: f32 = 15.0;
const FAILURE_TEXT: f64 = 12.0;
/// Space between the failure text and the strip's ends, in DIPs.
const FAILURE_MARGIN: f64 = 6.0;
/// Black behind the overlay buttons and the failure strip, dark enough for white text over any screenshot.
const BUTTON_SHADE: D2D1_COLOR_F = D2D1_COLOR_F { r: 0.0, g: 0.0, b: 0.0, a: 0.62 };
const STRIP_SHADE: D2D1_COLOR_F = D2D1_COLOR_F { r: 0.0, g: 0.0, b: 0.0, a: 0.78 };
const WHITE: D2D1_COLOR_F = D2D1_COLOR_F { r: 1.0, g: 1.0, b: 1.0, a: 1.0 };
const SECONDS_PER_HOUR: u64 = 3600;
/// winuser.h's WM_MOUSELEAVE (windows-rs otherwise needs Win32_UI_Controls for this constant).
const WM_MOUSELEAVE: u32 = 0x02A3;

thread_local! {
    static PRESS: Cell<Option<(i32, i32)>> = const { Cell::new(None) };
}

fn client_point(lparam: LPARAM) -> (i32, i32) {
    (i32::from(lparam.0 as i16), i32::from((lparam.0 >> 16) as i16))
}

unsafe extern "system" fn proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    match msg {
        WM_CAPTURECHANGED | WM_CANCELMODE => {
            PRESS.set(None);
            if msg == WM_CANCELMODE {
                unsafe {
                    // Fails only if nothing held capture.
                    let _ = ReleaseCapture();
                }
            }
            LRESULT(0)
        }
        // The caption style is what earns DWM's corners and shadow; drop its frame from the client area.
        WM_NCCALCSIZE if wparam.0 != 0 => LRESULT(0),
        WM_NCHITTEST => LRESULT(HTCLIENT as isize),
        WM_MOUSEACTIVATE => LRESULT(MA_NOACTIVATE as isize),
        WM_LBUTTONDOWN => {
            PRESS.set(Some(client_point(lparam)));
            unsafe { SetCapture(hwnd) };
            LRESULT(0)
        }
        WM_MOUSEMOVE => {
            // The loop sleeps when the card settles. Pointer entry/movement and this leave message wake it.
            let mut track = TRACKMOUSEEVENT {
                cbSize: size_of::<TRACKMOUSEEVENT>() as u32,
                dwFlags: TME_LEAVE,
                hwndTrack: hwnd,
                ..Default::default()
            };
            let _ = unsafe { TrackMouseEvent(&mut track) };
            if let Some(start) = PRESS.get() {
                let at = client_point(lparam);
                if crate::gesture::beyond(start, at, crate::gesture::drag_threshold(hwnd)) {
                    PRESS.set(None);
                    unsafe {
                        // Fails only if capture was already lost; the drag starts either way.
                        let _ = ReleaseCapture();
                    }
                    app::push(Event::CardDrag);
                }
            }
            LRESULT(0)
        }
        WM_MOUSELEAVE => LRESULT(0),
        WM_LBUTTONUP => {
            if let Some(start) = PRESS.take() {
                unsafe {
                    // Fails only if capture was already lost; the press is already consumed.
                    let _ = ReleaseCapture();
                }
                let at = client_point(lparam);
                app::push(Event::CardClick(start.0, start.1, at.0, at.1));
            }
            LRESULT(0)
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

fn create_window() -> Result<PendingPopup> {
    let pending = PendingPopup(crate::surface::create_popup(w!("GlimpseCard"), Some(proc), DWMWCP_ROUND)?);
    // Keeps a card that's still up out of the next frozen frame and out of recordings.
    if std::env::var_os("GLIMPSE_TEST_VISIBLE").is_none() {
        unsafe { SetWindowDisplayAffinity(pending.0, WDA_EXCLUDEFROMCAPTURE)? };
    }
    Ok(pending)
}

/// How far the card starts from its resting place: it settles in place when animations are off.
fn entry_offset(slide: f64, animate: bool) -> f64 {
    if animate { slide } else { 0.0 }
}

fn work_area_at_cursor() -> Result<RECT> {
    unsafe {
        let mut pt = POINT::default();
        GetCursorPos(&mut pt)?;
        let monitor = MonitorFromPoint(pt, MONITOR_DEFAULTTONEAREST);
        let mut info = MONITORINFO { cbSize: size_of::<MONITORINFO>() as u32, ..Default::default() };
        GetMonitorInfoW(monitor, &mut info).ok()?;
        Ok(info.rcWork)
    }
}

struct Layout {
    area_w: f64,
    area_h: f64,
    image_w: f64,
    image_h: f64,
}

/// The thumbnail keeps its shape. Big images shrink to the maximum, small ones grow toward the target
/// box, and anything still smaller than the minimum card sits centered on the glass.
fn fit(image_w: f64, image_h: f64, scale: f64) -> Layout {
    let shrink = (THUMB_MAX_W * scale / image_w).min(THUMB_MAX_H * scale / image_h);
    let enlarge = (SMALL_TARGET_W * scale / image_w).min(SMALL_TARGET_H * scale / image_h).clamp(1.0, MAX_ENLARGE);
    let limit = shrink.min(enlarge);
    let (w, h) = ((image_w * limit).round().max(1.0), (image_h * limit).round().max(1.0));
    Layout { area_w: w.max(THUMB_MIN_W * scale), area_h: h.max(THUMB_MIN_H * scale), image_w: w, image_h: h }
}

#[derive(Clone, Copy)]
struct Area {
    x: i32,
    y: i32,
    w: i32,
    h: i32,
}

impl Area {
    fn contains(&self, x: i32, y: i32) -> bool {
        x >= self.x && y >= self.y && x < self.x + self.w && y < self.y + self.h
    }
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Hit {
    Body,
    CopyText,
    Folder,
}

struct ButtonPainter<'a> {
    compositor: &'a Compositor,
    device: &'a CompositionGraphicsDevice,
    size: f64,
    scale: f64,
}

impl ButtonPainter<'_> {
    fn paint(&self, font: &str, glyph: &str) -> Result<CompositionBrush> {
        let size = self.size as f32;
        let scale = self.scale as f32;
        painted_brush(self.compositor, self.device, self.size, self.size, |dc| unsafe {
            let black = dc.CreateSolidColorBrush(&BUTTON_SHADE, None)?;
            let white = dc.CreateSolidColorBrush(&WHITE, None)?;
            let whole = D2D_RECT_F { left: 0.0, top: 0.0, right: size, bottom: size };
            let radius = CONTROL_RADIUS * scale;
            dc.FillRoundedRectangle(&D2D1_ROUNDED_RECT { rect: whole, radiusX: radius, radiusY: radius }, &black);
            let factory: IDWriteFactory = DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED)?;
            let format = factory.CreateTextFormat(
                &HSTRING::from(font),
                None,
                DWRITE_FONT_WEIGHT_NORMAL,
                DWRITE_FONT_STYLE_NORMAL,
                DWRITE_FONT_STRETCH_NORMAL,
                BUTTON_GLYPH * scale,
                w!("en-us"),
            )?;
            format.SetTextAlignment(DWRITE_TEXT_ALIGNMENT_CENTER)?;
            format.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_CENTER)?;
            let text: Vec<u16> = glyph.encode_utf16().collect();
            dc.DrawText(&text, &format, &whole, &white, D2D1_DRAW_TEXT_OPTIONS_NONE, DWRITE_MEASURING_MODE_NATURAL);
            Ok(())
        })
    }
}

/// "0:07", "12:30", or "1:02:03" for a recording's length.
pub fn clock(length: Duration) -> String {
    let s = length.as_secs();
    if s >= SECONDS_PER_HOUR {
        format!("{}:{:02}:{:02}", s / SECONDS_PER_HOUR, s / 60 % 60, s % 60)
    } else {
        format!("{}:{:02}", s / 60, s % 60)
    }
}

/// What `show_failure` needs to paint its strip after the card is up.
struct FailureLayer {
    compositor: Compositor,
    device: CompositionGraphicsDevice,
    area_w: f64,
    area_h: f64,
    pad: f64,
    inner: f64,
    scale: f64,
    /// The strip on screen; a newer failure replaces it rather than stacking over its text.
    shown: Option<SpriteVisual>,
}

/// The failure line's font at `scale`.
fn failure_format(factory: &IDWriteFactory, scale: f64) -> Result<IDWriteTextFormat> {
    // SAFETY: a plain DirectWrite call with static strings.
    unsafe {
        factory.CreateTextFormat(
            w!("Segoe UI"),
            None,
            DWRITE_FONT_WEIGHT_NORMAL,
            DWRITE_FONT_STYLE_NORMAL,
            DWRITE_FONT_STRETCH_NORMAL,
            (FAILURE_TEXT * scale) as f32,
            w!("en-us"),
        )
    }
}

impl FailureLayer {
    fn paint(&mut self, root: &ContainerVisual, line: &str) -> Result<()> {
        let (compositor, area_w, area_h, scale) = (&self.compositor, self.area_w, self.area_h, self.scale);
        let strip = (FAILURE_STRIP * scale).round().min(area_h);
        let layer_brush = painted_brush(compositor, &self.device, area_w, area_h, |dc| unsafe {
            let shade = dc.CreateSolidColorBrush(&STRIP_SHADE, None)?;
            let white = dc.CreateSolidColorBrush(&WHITE, None)?;
            let band = D2D_RECT_F { left: 0.0, top: (area_h - strip) as f32, right: area_w as f32, bottom: area_h as f32 };
            dc.FillRectangle(&band, &shade);
            let factory: IDWriteFactory = DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED)?;
            let format = failure_format(&factory, scale)?;
            format.SetTextAlignment(DWRITE_TEXT_ALIGNMENT_CENTER)?;
            format.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_CENTER)?;
            // The strip holds one line; anything longer ends in an ellipsis instead of spilling out of the band.
            format.SetWordWrapping(DWRITE_WORD_WRAPPING_NO_WRAP)?;
            let ellipsis = factory.CreateEllipsisTrimmingSign(&format)?;
            let trimming = DWRITE_TRIMMING { granularity: DWRITE_TRIMMING_GRANULARITY_CHARACTER, ..Default::default() };
            format.SetTrimming(&trimming, &ellipsis)?;
            let margin = (FAILURE_MARGIN * scale) as f32;
            let text_box = D2D_RECT_F { left: margin, top: band.top, right: area_w as f32 - margin, bottom: band.bottom };
            let text: Vec<u16> = line.encode_utf16().collect();
            dc.DrawText(&text, &format, &text_box, &white, D2D1_DRAW_TEXT_OPTIONS_NONE, DWRITE_MEASURING_MODE_NATURAL);
            Ok(())
        })?;
        let layer = sprite(compositor, root, &layer_brush, area_w, area_h)?;
        layer.SetOffset(Vector3 { X: self.pad as f32, Y: self.pad as f32, Z: 0.0 })?;
        let shape = compositor.CreateRoundedRectangleGeometry()?;
        shape.SetSize(Vector2 { X: area_w as f32, Y: area_h as f32 })?;
        shape.SetCornerRadius(Vector2 { X: self.inner as f32, Y: self.inner as f32 })?;
        layer.SetClip(&compositor.CreateGeometricClipWithGeometry(&shape)?)?;
        if let Some(old) = self.shown.replace(layer) {
            root.Children()?.Remove(&old)?;
        }
        Ok(())
    }
}

pub struct Card {
    hwnd: HWND,
    _target: DesktopWindowTarget,
    root: ContainerVisual,
    overlay: SpriteVisual,
    rim: SpriteVisual,
    text_button: Option<SpriteVisual>,
    failure_layer: FailureLayer,
    folder_button: SpriteVisual,
    folder_available: bool,
    opening: bool,
    exit_start: (f64, f64),
    busy_brush: CompositionBrush,
    done_brush: CompositionBrush,
    failed_brush: CompositionBrush,
    text_area: Area,
    folder_area: Area,
    rest_x: i32,
    y: i32,
    w: i32,
    h: i32,
    slide: f64,
    rim_rest: f64,
    rim_hover: f64,
    x: Spring,
    hover: Spring,
    remaining: Duration,
    exit_ms: Option<f64>,
    /// How long the exit under way lasts: the user tier's close for a click, the system tier's for a timeout.
    exit_total_ms: f64,
    clock: FrameClock,
    last: Instant,
    /// Pointer state from the last frame, used to schedule expiry without polling.
    over: bool,
    shown: bool,
    placed: Option<(i32, i32, i32, i32)>,
    moving: bool,
    busy: bool,
    /// A failure card stays up until dismissed, since a timeout would hide the failure.
    sticky: bool,
    animate: bool,
    /// The work area the card sits in, so its tooltip stays on screen.
    work: Rect,
    /// The close chip over the card's top-right corner; none if its window couldn't be made.
    chip: Option<CloseChip>,
    /// Pixels per DIP on the card's monitor, for the chip's size.
    scale: f64,
    /// Created with the card and dropped with it.
    tip: Option<Tip>,
    /// Which button the pointer rests on, since when, whether its tooltip is up, and which one a press spent.
    tip_rest: sill::tip::Rest<Hit>,
}

/// What a click on this card button does, for its tooltip.
fn button_label(hit: Hit) -> Option<&'static str> {
    match hit {
        Hit::CopyText => Some("Copy text"),
        // It selects the saved file (`sill::launch::show_in_folder`), so it takes that action's name; the tray's
        // "Open folder" opens the folder itself.
        Hit::Folder => Some(sill::launch::SHOW_IN_FOLDER),
        Hit::Body => None,
    }
}

impl Drop for Card {
    fn drop(&mut self) {
        PRESS.set(None);
        unsafe {
            // Teardown: nothing can retry a window that won't destroy.
            let _ = DestroyWindow(self.hwnd);
        }
    }
}

impl Card {
    /// Screenshot cards offer Copy text; recording cards only show play/duration when a file exists.
    /// It starts without a failure line; `show_failure` adds one once saving or copying has finished.
    pub fn new(shot: &Shot, lifetime: Duration, video: bool, length: Option<Duration>) -> Result<Card> {
        let pending = create_window()?;
        let hwnd = pending.0;
        let scale = f64::from(unsafe { GetDpiForWindow(hwnd) }) / f64::from(USER_DEFAULT_SCREEN_DPI);
        let layout = fit(f64::from(shot.width), f64::from(shot.height), scale);
        let (area_w, area_h) = (layout.area_w, layout.area_h);
        let pad = (PADDING * scale).round();
        let (w, h) = (area_w + 2.0 * pad, area_h + 2.0 * pad);

        let smoke = SmokeTokens::NEUTRAL;
        let gap = theme::edge_gap_px();
        let work = work_area_at_cursor()?;
        let rest_x = work.right - gap - w as i32;
        let y = work.bottom - gap - h as i32;

        let compositor = Compositor::new()?;
        let interop = compositor.cast::<ICompositorDesktopInterop>()?;
        // The hidden window stays owned by `pending` until the card takes it below.
        let target: DesktopWindowTarget = unsafe { interop.CreateDesktopWindowTarget(hwnd, false) }?;
        let root = compositor.CreateContainerVisual()?;
        root.SetSize(Vector2 { X: w as f32, Y: h as f32 })?;
        target.SetRoot(&root)?;
        let device = graphics_device(&compositor)?;

        let surface = sill::glass::glass_brush(&compositor, &solid(&compositor, smoke.tint)?)?;
        sprite(&compositor, &root, &surface, w, h)?;

        let radius = f64::from(WINDOW_RADIUS) * scale;
        let inner = f64::from(nested_radius(WINDOW_RADIUS, PADDING as f32)) * scale;
        let thumb_brush = painted_brush(&compositor, &device, area_w, area_h, |dc| unsafe {
            let properties = D2D1_BITMAP_PROPERTIES1 {
                pixelFormat: D2D1_PIXEL_FORMAT { format: DXGI_FORMAT_B8G8R8A8_UNORM, alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED },
                // One bitmap unit per pixel; the card scales the thumbnail itself.
                dpiX: USER_DEFAULT_SCREEN_DPI as f32,
                dpiY: USER_DEFAULT_SCREEN_DPI as f32,
                bitmapOptions: D2D1_BITMAP_OPTIONS_NONE,
                ..Default::default()
            };
            let size = D2D_SIZE_U { width: shot.width as u32, height: shot.height as u32 };
            let stride = shot.width as u32 * size_of::<u32>() as u32; // one BGRA u32 per pixel
            let bitmap = dc.CreateBitmap(size, Some(shot.pixels.as_ptr() as *const _), stride, &properties)?;
            let left = ((area_w - layout.image_w) / 2.0).round() as f32;
            let top = ((area_h - layout.image_h) / 2.0).round() as f32;
            let dest = D2D_RECT_F { left, top, right: left + layout.image_w as f32, bottom: top + layout.image_h as f32 };
            dc.DrawBitmap(&bitmap, Some(&dest), 1.0, D2D1_INTERPOLATION_MODE_HIGH_QUALITY_CUBIC, None, None);
            Ok(())
        })?;
        let thumb = sprite(&compositor, &root, &thumb_brush, area_w, area_h)?;
        thumb.SetOffset(Vector3 { X: pad as f32, Y: pad as f32, Z: 0.0 })?;
        let shape = compositor.CreateRoundedRectangleGeometry()?;
        shape.SetSize(Vector2 { X: area_w as f32, Y: area_h as f32 })?;
        shape.SetCornerRadius(Vector2 { X: inner as f32, Y: inner as f32 })?;
        thumb.SetClip(&compositor.CreateGeometricClipWithGeometry(&shape)?)?;

        let white = Rgba { r: 255, g: 255, b: 255, a: 1.0 };
        let overlay = sprite(&compositor, &root, &solid(&compositor, white)?, w, h)?;
        overlay.SetOpacity(0.0)?;

        let rim_color = smoke.rim;
        let rim_rest = rim_color.a;
        let rim_hover = 1.0 - (1.0 - rim_rest) * (1.0 - HOVER_LIFT);
        let rim_brush = painted_brush(&compositor, &device, w, h, |dc| unsafe {
            let brush = dc.CreateSolidColorBrush(
                &D2D1_COLOR_F {
                    r: f32::from(rim_color.r) / 255.0,
                    g: f32::from(rim_color.g) / 255.0,
                    b: f32::from(rim_color.b) / 255.0,
                    a: 1.0,
                },
                None,
            )?;
            let half = 0.5 * scale as f32;
            let rect = D2D1_ROUNDED_RECT {
                rect: D2D_RECT_F { left: half, top: half, right: w as f32 - half, bottom: h as f32 - half },
                radiusX: radius as f32 - half,
                radiusY: radius as f32 - half,
            };
            dc.DrawRoundedRectangle(&rect, &brush, scale as f32, None);
            Ok(())
        })?;
        let rim = sprite(&compositor, &root, &rim_brush, w, h)?;
        rim.SetOpacity(rim_rest as f32)?;

        if let Some(length) = length {
            let (bw, bh) = ((BADGE_W * scale).round(), (BUTTON * scale).round());
            let badge_brush = painted_brush(&compositor, &device, bw, bh, |dc| unsafe {
                let shade = dc.CreateSolidColorBrush(&D2D1_COLOR_F { r: 0.0, g: 0.0, b: 0.0, a: 0.62 }, None)?;
                let white = dc.CreateSolidColorBrush(&D2D1_COLOR_F { r: 1.0, g: 1.0, b: 1.0, a: 1.0 }, None)?;
                let whole = D2D_RECT_F { left: 0.0, top: 0.0, right: bw as f32, bottom: bh as f32 };
                let radius = CONTROL_RADIUS * scale as f32;
                dc.FillRoundedRectangle(&D2D1_ROUNDED_RECT { rect: whole, radiusX: radius, radiusY: radius }, &shade);
                let factory: IDWriteFactory = DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED)?;
                let format = |font: &str, size: f32| -> Result<IDWriteTextFormat> {
                    let format = factory.CreateTextFormat(
                        &HSTRING::from(font),
                        None,
                        DWRITE_FONT_WEIGHT_NORMAL,
                        DWRITE_FONT_STYLE_NORMAL,
                        DWRITE_FONT_STRETCH_NORMAL,
                        size * scale as f32,
                        w!("en-us"),
                    )?;
                    format.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_CENTER)?;
                    format.SetWordWrapping(DWRITE_WORD_WRAPPING_NO_WRAP)?;
                    Ok(format)
                };
                let text = |text: &str, format: &IDWriteTextFormat| {
                    let text: Vec<u16> = text.encode_utf16().collect();
                    factory.CreateTextLayout(&text, format, bw as f32, bh as f32)
                };
                // Two layouts, since the text font has no play glyph: in one string it drew as an empty box.
                let play = text(GLYPH_PLAY, &format(ICON_FONT, BADGE_GLYPH)?)?;
                let digits = text(&clock(length), &format("Segoe UI Variable Text", BADGE_TEXT)?)?;
                let mut measured = DWRITE_TEXT_METRICS::default();
                digits.GetMetrics(&mut measured)?;
                let digits_x = (BADGE_GLYPH + BADGE_GAP) * scale as f32;
                let left = ((bw as f32 - digits_x - measured.width) / 2.0).round();
                for (layout, x) in [(&play, left), (&digits, left + digits_x)] {
                    dc.DrawTextLayout(Vector2 { X: x, Y: 0.0 }, layout, &white, D2D1_DRAW_TEXT_OPTIONS_NONE);
                }
                Ok(())
            })?;
            let badge = sprite(&compositor, &root, &badge_brush, bw, bh)?;
            let inset = pad + (BUTTON_INSET * scale).round();
            badge.SetOffset(Vector3 { X: inset as f32, Y: inset as f32, Z: 0.0 })?;
        }

        let size = (BUTTON * scale).round();
        let gap_px = (BUTTON_GAP * scale).round();
        let inset = pad + (BUTTON_INSET * scale).round();
        let folder_x = w - inset - size;
        let text_x = folder_x - gap_px - size;
        let painter = ButtonPainter { compositor: &compositor, device: &device, size, scale };
        let place = |brush: &CompositionBrush, x: f64| -> Result<SpriteVisual> {
            let button = sprite(&compositor, &root, brush, size, size)?;
            button.SetOffset(Vector3 { X: x as f32, Y: inset as f32, Z: 0.0 })?;
            button.SetOpacity(0.0)?;
            Ok(button)
        };
        // A recording has no text to read, so its card has Open folder only.
        let text_button = if !video { Some(place(&painter.paint("Segoe UI Semibold", "T")?, text_x)?) } else { None };
        let folder_button = place(&painter.paint(ICON_FONT, GLYPH_FOLDER)?, folder_x)?;
        let area = |x: f64| Area { x: x as i32, y: inset as i32, w: size as i32, h: size as i32 };

        let chip = CloseChip::new(smoke.tint, smoke.rim.a, spring::HOVER, &compositor, &device)
            .map_err(|e| crate::app::log(&format!("card close chip: {e}")))
            .ok();
        if let Some(chip) = &chip
            && std::env::var_os("GLIMPSE_TEST_VISIBLE").is_none()
        {
            // Like the card, the chip and its tooltip stay out of the next frozen frame and out of recordings.
            chip.hide_tip_from_capture();
            if let Err(e) = unsafe { SetWindowDisplayAffinity(chip.hwnd(), WDA_EXCLUDEFROMCAPTURE) } {
                crate::app::log(&format!("card close chip capture exclusion: {e}"));
            }
        }
        let slide = (spring::ENTRY_SLIDE_DIP * scale).round();
        let animate = sill::motion::animations_enabled();
        let mut x = Spring::new(spring::FRAME, entry_offset(slide, animate));
        x.target = 0.0;
        Ok(Card {
            hwnd: pending.release(),
            _target: target,
            failure_layer: FailureLayer {
                compositor: compositor.clone(),
                device: device.clone(),
                area_w,
                area_h,
                pad,
                inner,
                scale,
                shown: None,
            },
            root,
            overlay,
            rim,
            text_button,
            folder_button,
            folder_available: !video || length.is_some(),
            opening: false,
            exit_start: (0.0, 0.0),
            busy_brush: painter.paint(ICON_FONT, GLYPH_BUSY)?,
            done_brush: painter.paint(ICON_FONT, GLYPH_DONE)?,
            failed_brush: painter.paint(ICON_FONT, GLYPH_FAILED)?,
            text_area: area(text_x),
            folder_area: area(folder_x),
            rest_x,
            y,
            w: w as i32,
            h: h as i32,
            slide,
            rim_rest,
            rim_hover,
            x,
            hover: Spring::fraction(spring::HOVER, 0.0),
            remaining: lifetime,
            exit_ms: None,
            exit_total_ms: sill::motion::USER_CLOSE_MS,
            last: Instant::now(),
            clock: FrameClock::default(),
            over: false,
            shown: false,
            placed: None,
            moving: true,
            busy: false,
            sticky: false,
            animate,
            work: Rect { x: work.left, y: work.top, w: work.right - work.left, h: work.bottom - work.top },
            chip,
            scale,
            tip: Tip::new(scale, &compositor, &device).map_err(|e| crate::app::log(&format!("card tooltip: {e}"))).ok(),
            tip_rest: sill::tip::Rest::default(),
        })
    }

    /// Whether the card has started leaving.
    pub fn leaving(&self) -> bool {
        self.exit_ms.is_some()
    }

    /// Adds the failure line over the thumbnail's bottom edge. The card then stays until dismissed,
    /// since a timeout would hide the failure.
    pub fn show_failure(&mut self, line: &str) {
        if let Err(e) = self.failure_layer.paint(&self.root, line) {
            crate::app::log(&format!("failure line: {e}"));
        }
        self.sticky = true;
    }

    pub fn hit(&self, x: i32, y: i32) -> Hit {
        if self.text_button.is_some() && self.text_area.contains(x, y) {
            Hit::CopyText
        } else if self.folder_available && self.folder_area.contains(x, y) {
            Hit::Folder
        } else {
            Hit::Body
        }
    }

    /// Shows a button's tooltip once the pointer has rested on it for the system hover delay, and hides it
    /// when the pointer moves off or the card moves. `over` is the pointer's hit, or None off the card. A press on
    /// a button takes its tooltip away until the pointer leaves that button (`sill::tip::Rest`).
    fn update_tip(&mut self, over: Option<Hit>) {
        let target = over.filter(|hit| button_label(*hit).is_some() && !self.moving);
        let pressed = PRESS.get().map(|start| self.hit(start.0, start.1));
        let Some(tip) = &self.tip else { return };
        let hit = match self.tip_rest.update(target, pressed, Instant::now(), hover_delay()) {
            sill::tip::Change::Keep => return,
            sill::tip::Change::Hide => {
                tip.hide();
                return;
            }
            sill::tip::Change::Show(hit) => hit,
        };
        let Some(words) = button_label(hit) else { return };
        let area = if hit == Hit::CopyText { self.text_area } else { self.folder_area };
        let anchor = Rect { x: self.rest_x + area.x, y: self.y + area.y, w: area.w, h: area.h };
        // Below the button, over the card; above only when the screen edge leaves no room below.
        tip.show(words, anchor, self.work, Side::Below);
    }

    /// Removes Copy text, which reads the private copy, once there is no copy and no saved file to read instead.
    pub fn hide_file_actions(&mut self) {
        if let Some(button) = self.text_button.take()
            && let Err(e) = button.SetIsVisible(false)
        {
            // The button can't be hit any more (`hit` checks it exists); only its glyph may stay drawn.
            app::log(&format!("card text button: {e}"));
        }
    }

    pub fn set_opening(&mut self, opening: bool) {
        self.opening = opening;
        self.last = Instant::now();
    }

    /// A release must remain inside the card and on the originally pressed action.
    pub fn activates(&self, start: (i32, i32), end: (i32, i32)) -> bool {
        let bounds = Area { x: 0, y: 0, w: self.w, h: self.h };
        bounds.contains(end.0, end.1) && self.hit(start.0, start.1) == self.hit(end.0, end.1)
    }

    /// Starts the exit the user asked for (a click, a drag, a button).
    pub fn dismiss(&mut self) {
        self.leave(Tier::User);
    }

    /// Starts the exit in the tier of what ended the card; a second call keeps the exit already running.
    fn leave(&mut self, tier: Tier) {
        if self.exit_ms.is_none() {
            self.exit_start = (self.x.value, self.x.velocity);
            self.exit_total_ms = tier.out_ms();
            self.exit_ms = Some(0.0);
        }
    }

    /// The card's window, for a launch that opens on its monitor (`sill::launch::show_in_folder`).
    pub fn hwnd(&self) -> HWND {
        self.hwnd
    }

    pub fn is_shown(&self) -> bool {
        self.shown
    }

    pub fn is_moving(&self) -> bool {
        self.moving
    }

    /// Next deadline while settled. Sticky, hovered, or busy cards need only Windows input/completion messages.
    pub fn next_wake(&mut self) -> Option<Duration> {
        self.clock.rest();
        let expiry = (!self.over && !self.busy && !self.opening && !self.sticky).then_some(self.remaining);
        let tooltip = self.tip.as_ref().and_then(|_| self.tip_rest.wait(Instant::now(), hover_delay()));
        settled_deadline(expiry, tooltip)
    }

    /// Marks Copy text as running. Returns false if it already was.
    pub fn show_busy(&mut self) -> bool {
        if self.busy {
            return false;
        }
        let Some(button) = &self.text_button else { return false };
        self.busy = true;
        if let Err(e) = button.SetBrush(&self.busy_brush) {
            // The OCR still runs and its result still shows; only the busy glyph is missing.
            app::log(&format!("card busy glyph: {e}"));
        }
        true
    }

    pub fn show_result(&mut self, failure: Option<&str>) {
        self.busy = false;
        self.last = Instant::now();
        if let Some(button) = &self.text_button
            && let Err(e) = button.SetBrush(if failure.is_none() { &self.done_brush } else { &self.failed_brush })
        {
            // A failure still shows on the card's strip below; only the glyph is stale.
            app::log(&format!("card result glyph: {e}"));
        }
        if let Some(line) = failure {
            self.show_failure(line);
        }
        self.remaining = self.remaining.max(RESULT_HOLD);
    }

    /// Fades and places the close chip at the card's `placement` (x, y, w, h); returns true while it moves.
    /// It shows while `over`, and is gone at once once the card is leaving.
    fn place_chip(&mut self, placement: (i32, i32, i32, i32), pointer: Option<POINT>, over: bool, dt: f64) -> bool {
        let Some(chip) = &mut self.chip else { return false };
        if self.exit_ms.is_some() {
            chip.hide();
            return false;
        }
        let frame = close_chip::Frame {
            card: RECT {
                left: placement.0,
                top: placement.1,
                right: placement.0 + placement.2,
                bottom: placement.1 + placement.3,
            },
            work: RECT {
                left: self.work.x,
                top: self.work.y,
                right: self.work.x + self.work.w,
                bottom: self.work.y + self.work.h,
            },
            scale: self.scale,
            pointer,
            wanted: over,
            dt,
            animate: self.animate,
        };
        chip.frame(&frame).unwrap_or_else(|e| {
            crate::app::log(&format!("card close chip: {e}"));
            false
        })
    }

    /// Advances the animation one frame. Returns false once the card has left the screen.
    pub fn tick(&mut self) -> Result<bool> {
        let now = Instant::now();
        let elapsed = now - self.last;
        let dt = self.clock.seconds();
        self.last = now;

        let mut pt = POINT::default();
        // A missing pointer position is off-card, never a reason to discard a sticky result.
        let pointer = unsafe { GetCursorPos(&mut pt) }.is_ok();
        let (cx, cy) = if pointer { (pt.x - self.rest_x, pt.y - self.y) } else { (-1, -1) };
        if self.chip.as_ref().is_some_and(CloseChip::take_click) {
            // The chip dismisses exactly as `dismiss` does for any button or drag; the body click still opens.
            self.dismiss();
        }
        let in_card = cx >= 0 && cx < self.w && cy >= 0 && cy < self.h;
        // The chip hangs outside the card, so the pointer on it still counts as on the card.
        let on_chip = pointer && self.chip.as_ref().is_some_and(|chip| chip.contains(pt));
        let over = self.exit_ms.is_none() && (in_card || on_chip);
        // Charge only time when the previous pointer state allowed the lifetime to run. A sleep may cover the
        // whole remaining lifetime; animation time still comes from FrameClock and starts at its rest pose.
        if !self.moving && !self.over && !self.busy && !self.opening && !self.sticky {
            self.remaining = self.remaining.saturating_sub(elapsed);
        }
        self.over = over;
        self.hover.target = if over { 1.0 } else { 0.0 };
        if !self.animate {
            self.hover.value = self.hover.target;
            self.hover.velocity = 0.0;
        }
        let hover_moving = self.hover.step(dt);
        let value = self.hover.value;
        let pressed = PRESS.get().map(|start| self.hit(start.0, start.1));
        // A press on the card itself (not one of its buttons, which brighten their own ink) shows at once while the
        // pointer stays on the card, as on Banners' card.
        let body_pressed = pressed == Some(Hit::Body) && in_card;
        let overlay = if body_pressed { spring::PRESS_OVERLAY } else { value * spring::HOVER_OVERLAY };
        self.overlay.SetOpacity(overlay as f32)?;
        self.rim.SetOpacity((self.rim_rest + (self.rim_hover - self.rim_rest) * value) as f32)?;
        let emphasis = |area: Area, hit: Hit| {
            if pressed == Some(hit) && area.contains(cx, cy) {
                BUTTON_PRESSED
            } else {
                (value * if area.contains(cx, cy) { 1.0 } else { BUTTON_IDLE }) as f32
            }
        };
        if let Some(button) = &self.text_button {
            button.SetOpacity(emphasis(self.text_area, Hit::CopyText))?;
        }
        self.folder_button.SetOpacity(if self.folder_available { emphasis(self.folder_area, Hit::Folder) } else { 0.0 })?;

        let (offset, opacity, moving) = if let Some(ms) = self.exit_ms.as_mut() {
            *ms += (dt * 1000.0).min(50.0);
            let total = self.exit_total_ms;
            if !self.animate || *ms >= total {
                return Ok(false);
            }
            let (position, velocity) = self.exit_start;
            (spring::exit_offset(*ms, total, position, velocity, self.slide), spring::exit_opacity(*ms, total), true)
        } else {
            let moving = self.x.step(dt);
            if !moving && !over && !self.busy && !self.opening && !self.sticky && self.remaining.is_zero() {
                // Nobody asked it to go: a timeout leaves in the system tier, slow enough to notice.
                self.leave(Tier::System);
            }
            // Solid from the first frame; only the slide animates (spring.rs, ENTRY_SLIDE_DIP).
            (self.x.value, 1.0, moving)
        };

        self.root.SetOpacity(opacity as f32)?;
        let placement = (self.rest_x + offset.round() as i32, self.y, self.w, self.h);
        if !self.shown || self.placed != Some(placement) {
            unsafe {
                SetWindowPos(
                    self.hwnd,
                    Some(HWND_TOPMOST),
                    placement.0,
                    placement.1,
                    placement.2,
                    placement.3,
                    SWP_NOACTIVATE | if self.shown { SWP_NOZORDER } else { SWP_SHOWWINDOW },
                )?;
            }
            self.placed = Some(placement);
        }
        let chip_moving = self.place_chip(placement, pointer.then_some(pt), over, dt);
        self.shown = true;
        self.moving = moving || hover_moving || self.exit_ms.is_some() || chip_moving;
        self.update_tip(over.then(|| self.hit(cx, cy)));
        Ok(true)
    }
}

/// No deadline means an unchanged card sleeps until input or a worker result.
fn settled_deadline(expiry: Option<Duration>, tooltip: Option<Duration>) -> Option<Duration> {
    match (expiry, tooltip) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (a, b) => a.or(b),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sticky_cards_have_no_frame_deadline_and_tooltips_wake_once() {
        assert_eq!(settled_deadline(None, None), None);
        let lifetime = Duration::from_secs(3);
        let tooltip = Duration::from_millis(400);
        assert_eq!(settled_deadline(Some(lifetime), None), Some(lifetime));
        assert_eq!(settled_deadline(Some(lifetime), Some(tooltip)), Some(tooltip));
        assert_eq!(settled_deadline(None, Some(tooltip)), Some(tooltip));
    }

    #[test]
    fn big_images_shrink_and_keep_their_shape() {
        let l = fit(1920.0, 1200.0, 1.0);
        assert_eq!((l.image_w, l.image_h), (300.0, 188.0));
        assert_eq!((l.area_w, l.area_h), (300.0, 188.0));
    }

    #[test]
    fn tiny_images_enlarge_up_to_the_cap_inside_a_minimum_card() {
        let l = fit(20.0, 10.0, 1.0);
        assert_eq!((l.image_w, l.image_h), (60.0, 30.0));
        assert_eq!((l.area_w, l.area_h), (THUMB_MIN_W, THUMB_MIN_H));
    }

    #[test]
    fn small_images_grow_toward_the_target_and_keep_their_shape() {
        let l = fit(110.0, 50.0, 1.0);
        assert_eq!((l.image_w, l.image_h), (220.0, 100.0));
    }

    #[test]
    fn entry_starts_in_place_without_animations() {
        assert_eq!(entry_offset(24.0, true), 24.0);
        assert_eq!(entry_offset(24.0, false), 0.0);
        let x = Spring::new(spring::FRAME, entry_offset(24.0, false));
        assert!(x.is_settled());
    }

    #[test]
    fn the_new_failure_lines_fit_a_full_width_card_whole() {
        let room = (THUMB_MAX_W - 2.0 * FAILURE_MARGIN) as f32;
        for line in [
            "Couldn't record the microphone for a moment",
            "Couldn't record system audio for a moment",
            crate::record::MISSING_AUDIO,
            "Couldn't open this recording: File missing",
        ] {
            let text: Vec<u16> = line.encode_utf16().collect();
            let mut metrics = DWRITE_TEXT_METRICS::default();
            // SAFETY: DirectWrite calls on objects this block owns; `metrics` outlives the call that fills it.
            unsafe {
                let factory: IDWriteFactory = DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED).unwrap();
                let layout =
                    factory.CreateTextLayout(&text, &failure_format(&factory, 1.0).unwrap(), f32::MAX, f32::MAX).unwrap();
                layout.GetMetrics(&mut metrics).unwrap();
            }
            assert!(metrics.width > 0.0 && metrics.width <= room, "{line}: {} of {room} DIPs", metrics.width);
        }
    }

    #[test]
    fn mid_size_images_are_not_enlarged() {
        let l = fit(260.0, 160.0, 1.0);
        assert_eq!((l.image_w, l.image_h), (260.0, 160.0));
    }
}
