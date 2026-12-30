//! The close chip: a small squircle with an X that overhangs a card's top-right corner while the pointer is over
//! the card or the chip, the way Windows 11 and macOS show a close control on a notification. The card's click
//! still means "open"; the chip means "dismiss".
//!
//! It is a separate layered popup, because the card's own window can't draw outside its edge. Every value is
//! Banners' chip (`apps/banners/src/platform/chip.rs`, `placement.rs`, `motion.rs`, `cards/frame.rs`), copied here
//! so Flip and Glimpse look the same; each constant cites its line there. The pure parts (`place`, `Fade`,
//! `Art`) are tested; `CloseChip` is the window around them. Cards never take keyboard focus, and neither does the
//! chip: it is `WS_EX_NOACTIVATE`, answers `MA_NOACTIVATE`, and shows the arrow cursor (cohesion rule 13). Its
//! "Dismiss" tooltip is the suite's glass one (`tip::Hover`), drawn on the owner card's compositor, rather than
//! Banners' `tooltips_class32`, so it looks and waits like every other glyph button's.

use crate::{
    motion::{Spring, SpringSpec},
    palette::Rgba,
    tip,
};
use std::{
    cell::{Cell, RefCell},
    sync::Once,
};
use windows::{
    UI::Composition::{CompositionGraphicsDevice, Compositor},
    Win32::{
        Foundation::{COLORREF, HWND, LPARAM, LRESULT, POINT, RECT, SIZE, WPARAM},
        Graphics::{Dwm::*, Gdi::*},
        UI::{
            Controls::{WM_MOUSEHOVER, WM_MOUSELEAVE},
            Input::KeyboardAndMouse::*,
            WindowsAndMessaging::*,
        },
    },
    core::{Result, w},
};

/// Chip size, in DIPs. `placement.rs:197`.
pub const SIZE_DIP: f64 = 24.;
/// How far in from the card's top-right corner the chip's center sits, in DIPs: it overhangs by `SIZE_DIP / 2 -
/// OFFSET_DIP`. `placement.rs:198`.
pub const OFFSET_DIP: f64 = 6.;
/// Fill alpha over the card's tint, no blur. `chip.rs:25`.
const FILL_ALPHA: f64 = 0.92;
/// X glyph alpha, white. `chip.rs:25`.
const GLYPH_ALPHA: f64 = 0.90;
/// X span as a share of the chip's size. `chip.rs:25`.
const GLYPH_SIZE_SHARE: f64 = 0.30;
/// X stroke width in pixels, round caps. `chip.rs:25`.
const GLYPH_STROKE_PX: f64 = 1.5;
/// Supersampling per axis for the squircle and the X. `chip.rs:26`.
const SAMPLES_PER_AXIS: usize = 8;
/// Linear fade in and out, in seconds. `motion.rs:56`.
const FADE_SECONDS: f64 = 0.12;
/// How long the chip stays after the pointer leaves, so moving from card to chip never hides it. `motion.rs:57`.
const HIDE_DELAY_SECONDS: f64 = 0.15;
/// White blended into the fill on hover and on press (`button::CHIP`). `motion.rs:58-59`.
const HOVER_OVERLAY: f64 = crate::button::CHIP.hover;
const PRESS_OVERLAY: f64 = crate::button::CHIP.pressed;
/// The tooltip. `chip.rs:61`.
pub const TOOLTIP: &str = "Dismiss";
/// Which side of the chip the tooltip takes: above, off the card the chip hangs over, or below when the card is
/// at the top of the screen.
const TOOLTIP_SIDE: tip::Side = tip::Side::Above;
const CLASS: windows::core::PCWSTR = w!("SillCloseChip");
const TIP_CLASS: windows::core::PCWSTR = w!("SillCloseChipTip");

/// Where the chip goes for a card at `card` (physical pixels) on a monitor whose work area is `work`: Banners'
/// overhang, then pushed back inside the work area where overhanging would leave it (a card at a screen corner).
pub fn place(card: RECT, work: RECT, scale: f64) -> RECT {
    let size = (SIZE_DIP * scale).round_ties_even() as i32;
    let offset = (OFFSET_DIP * scale).round_ties_even() as i32;
    let x = (card.right - offset - size / 2)
        .min(work.right - size)
        .max(work.left);
    let y = (card.top + offset - size / 2)
        .min(work.bottom - size)
        .max(work.top);
    RECT {
        left: x,
        top: y,
        right: x + size,
        bottom: y + size,
    }
}

/// Whether `point` is inside `rect` (right and bottom exclusive).
pub fn contains(rect: RECT, point: POINT) -> bool {
    point.x >= rect.left && point.x < rect.right && point.y >= rect.top && point.y < rect.bottom
}

/// The chip's opacity: fades in while wanted; once unwanted it waits `HIDE_DELAY_SECONDS`, then fades out.
/// `cards/frame.rs:357-372` (the idle clock restarts whenever the wish changes, `cards/input.rs:324-326`).
#[derive(Default, Debug)]
pub struct Fade {
    pub opacity: f64,
    wanted: bool,
    idle: f64,
}

impl Fade {
    /// Advances `dt` seconds toward `wanted`; returns true while still moving. With `animate` off it jumps (the
    /// grace period still applies to leaving, so a pointer crossing the gap doesn't flicker it).
    pub fn step(&mut self, wanted: bool, dt: f64, animate: bool) -> bool {
        if wanted != self.wanted {
            self.wanted = wanted;
            self.idle = 0.;
        }
        let mut moving = false;
        if wanted {
            self.opacity = (self.opacity + dt / FADE_SECONDS).min(1.);
            moving = self.opacity < 1.;
        } else if self.opacity > 0. {
            self.idle += dt;
            if self.idle >= HIDE_DELAY_SECONDS {
                self.opacity = (self.opacity - dt / FADE_SECONDS).max(0.);
            }
            moving = true;
        }
        if !animate {
            let gone = !wanted && self.idle >= HIDE_DELAY_SECONDS;
            self.opacity = if wanted {
                1.
            } else if gone {
                0.
            } else {
                self.opacity
            };
        }
        moving
    }

    /// Hides at once, for a click or an exit.
    pub fn reset(&mut self) {
        *self = Fade::default();
    }
}

/// Coverage of a superellipse |x|^4 + |y|^4 <= 1 of half-size `half_size` centered in a `px` square. `themes.rs:687`.
fn coverage(px: usize, half_size: f64) -> Vec<f32> {
    let mut map = vec![0.; px * px];
    let center = px as f64 / 2.;
    let samples = SAMPLES_PER_AXIS as f64;
    for y in 0..px {
        for x in 0..px {
            let mut hit = 0;
            for sy in 0..SAMPLES_PER_AXIS {
                for sx in 0..SAMPLES_PER_AXIS {
                    let dx = (x as f64 + (sx as f64 + 0.5) / samples - center) / half_size;
                    let dy = (y as f64 + (sy as f64 + 0.5) / samples - center) / half_size;
                    if dx.powi(4) + dy.powi(4) <= 1. {
                        hit += 1;
                    }
                }
            }
            map[y * px + x] = hit as f32 / (SAMPLES_PER_AXIS * SAMPLES_PER_AXIS) as f32;
        }
    }
    map
}

/// Coverage of the X: two round-capped strokes spanning `GLYPH_SIZE_SHARE` of the size. `chip.rs:131-166`.
fn glyph_coverage(px: usize) -> Vec<f32> {
    let mut glyph = vec![0.; px * px];
    let center = px as f64 / 2.;
    let half_stroke = GLYPH_STROKE_PX / 2.;
    let half = (px as f64 * GLYPH_SIZE_SHARE).round_ties_even() / 2. - half_stroke;
    let stroke_radius_squared = half_stroke * half_stroke;
    let samples = SAMPLES_PER_AXIS as f64;
    let sample_count = (SAMPLES_PER_AXIS * SAMPLES_PER_AXIS) as f32;
    // Squared distance from (x, y) to the segment along the diagonal from (-half, -half) to (half, half).
    let dist = |x: f64, y: f64| {
        let t = ((x + y) / 2.).clamp(-half, half);
        (x - t).powi(2) + (y - t).powi(2)
    };
    for y in 0..px {
        for x in 0..px {
            let mut hit = 0;
            for sy in 0..SAMPLES_PER_AXIS {
                for sx in 0..SAMPLES_PER_AXIS {
                    let dx = x as f64 + (sx as f64 + 0.5) / samples - center;
                    let dy = y as f64 + (sy as f64 + 0.5) / samples - center;
                    if dist(dx, dy) <= stroke_radius_squared
                        || dist(dx, -dy) <= stroke_radius_squared
                    {
                        hit += 1;
                    }
                }
            }
            glyph[y * px + x] = hit as f32 / sample_count;
        }
    }
    glyph
}

/// Lays white of alpha `la` over a straight-alpha color. `themes.rs:707`.
fn over_white(color: &mut [f64; 4], la: f64) {
    if la <= 0. {
        return;
    }
    let under = color[3];
    let out = la + under * (1. - la);
    for channel in &mut color[..3] {
        *channel = (255. * la + *channel * under * (1. - la)) / out;
    }
    color[3] = out;
}

/// The chip's shapes at one pixel size, built once per size.
pub struct Art {
    px: i32,
    shape: Vec<f32>,
    inner: Vec<f32>,
    glyph: Vec<f32>,
}

impl Art {
    pub fn new(px: i32) -> Art {
        let size = px as usize;
        Art {
            px,
            shape: coverage(size, px as f64 / 2.),
            inner: coverage(size, px as f64 / 2. - 1.),
            glyph: glyph_coverage(size),
        }
    }

    /// One pixel as premultiplied BGRA: the card's `tint` (its alpha unused) at `FILL_ALPHA`, brightened by
    /// `white`; a 1 px inner rim of white at `rim`; and the X. `chip.rs:195-229`.
    pub fn pixel(&self, i: usize, tint: Rgba, rim: f64, white: f64) -> u32 {
        let shape = f64::from(self.shape[i]);
        if shape <= 0. {
            return 0;
        }
        let lift = |c: u8| f64::from(c) + (255. - f64::from(c)) * white;
        let mut color = [lift(tint.r), lift(tint.g), lift(tint.b), FILL_ALPHA * shape];
        over_white(
            &mut color,
            rim * f64::from((self.shape[i] - self.inner[i]).max(0.)),
        );
        over_white(&mut color, GLYPH_ALPHA * f64::from(self.glyph[i]));
        let [r, g, b, a] = color;
        ((a * 255.).round_ties_even() as u32) << 24
            | ((r * a).round_ties_even() as u32) << 16
            | ((g * a).round_ties_even() as u32) << 8
            | (b * a).round_ties_even() as u32
    }
}

/// What the window procedure shares with the chip: the press in progress, an accepted click, and the tooltip with
/// what it draws on. The pointer's position is read from the cursor, not from messages, as Banners does
/// (`cards/input.rs:284-285`).
struct Shared {
    pressed: Cell<bool>,
    clicked: Cell<bool>,
    tip: RefCell<tip::Hover>,
    /// The card's DPI scale from the last frame, for the tooltip.
    scale: Cell<f64>,
    compositor: Compositor,
    device: CompositionGraphicsDevice,
}

impl Shared {
    /// Shows the tooltip over the chip's window once the pointer has rested there.
    fn rest(&self, hwnd: HWND) {
        let mut rect = RECT::default();
        // SAFETY: the window is the chip's own; a failed query shows no tooltip this rest.
        if unsafe { GetWindowRect(hwnd, &mut rect) }.is_err() {
            return;
        }
        let Ok(mut hover) = self.tip.try_borrow_mut() else {
            return;
        };
        let place = tip::Place {
            anchor: tip::Area {
                x: rect.left,
                y: rect.top,
                w: rect.right - rect.left,
                h: rect.bottom - rect.top,
            },
            side: TOOLTIP_SIDE,
            scale: self.scale.get(),
            compositor: &self.compositor,
            device: &self.device,
        };
        if let Err(e) = hover.rest(TOOLTIP, place) {
            crate::log::note(&format!("close chip tooltip: {e}"));
        }
    }

    fn with_tip(&self, change: impl FnOnce(&mut tip::Hover)) {
        if let Ok(mut hover) = self.tip.try_borrow_mut() {
            change(&mut hover);
        }
    }
}

fn register_class() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| unsafe {
        let class = WNDCLASSW {
            lpfnWndProc: Some(proc),
            lpszClassName: CLASS,
            hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
            ..Default::default()
        };
        // Fails only if the class exists already; the window creation below reports anything else.
        RegisterClassW(&class);
    });
}

unsafe extern "system" fn proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    let shared = unsafe { (GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const Shared).as_ref() };
    match (msg, shared) {
        (WM_NCHITTEST, _) => LRESULT(HTCLIENT as isize),
        (WM_MOUSEACTIVATE, _) => LRESULT(MA_NOACTIVATE as isize),
        (WM_SETCURSOR, _) => {
            unsafe { SetCursor(LoadCursorW(None, IDC_ARROW).ok()) };
            LRESULT(1)
        }
        (WM_MOUSEMOVE, _) => {
            // The card sleeps when settled; a leave message wakes it when the pointer goes from chip to nowhere.
            let mut track = TRACKMOUSEEVENT {
                cbSize: size_of::<TRACKMOUSEEVENT>() as u32,
                dwFlags: TME_LEAVE,
                hwndTrack: hwnd,
                ..Default::default()
            };
            // Best effort: without it the card wakes on its next timer.
            let _ = unsafe { TrackMouseEvent(&mut track) };
            tip::arm_hover(hwnd);
            LRESULT(0)
        }
        (WM_MOUSEHOVER, Some(shared)) => {
            if !shared.pressed.get() {
                shared.rest(hwnd);
            }
            LRESULT(0)
        }
        (WM_MOUSELEAVE, Some(shared)) => {
            shared.with_tip(tip::Hover::leave);
            LRESULT(0)
        }
        (WM_LBUTTONDOWN, Some(shared)) => {
            shared.with_tip(tip::Hover::press);
            shared.pressed.set(true);
            unsafe { SetCapture(hwnd) };
            LRESULT(0)
        }
        (WM_LBUTTONUP, Some(shared)) => {
            let pressed = shared.pressed.replace(false);
            unsafe {
                // Capture may already be gone; the press is consumed either way.
                let _ = ReleaseCapture();
            }
            let mut client = RECT::default();
            // A failed query leaves an empty rect, which rejects the click.
            let _ = unsafe { GetClientRect(hwnd, &mut client) };
            let at = POINT {
                x: i32::from(lparam.0 as i16),
                y: i32::from((lparam.0 >> 16) as i16),
            };
            if pressed && contains(client, at) {
                shared.clicked.set(true);
            }
            LRESULT(0)
        }
        (WM_CAPTURECHANGED | WM_CANCELMODE, Some(shared)) => {
            shared.pressed.set(false);
            LRESULT(0)
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

/// One frame's inputs for `CloseChip::frame`.
pub struct Frame {
    /// The card's window rectangle in physical pixels, where it is drawn this frame.
    pub card: RECT,
    /// The monitor's work area, which the chip stays inside.
    pub work: RECT,
    pub scale: f64,
    pub pointer: Option<POINT>,
    /// The pointer is over the card or the chip, and nothing (an exit) keeps the chip away.
    pub wanted: bool,
    pub dt: f64,
    /// Windows' animation setting.
    pub animate: bool,
}

pub struct CloseChip {
    hwnd: HWND,
    dc: HDC,
    bitmap: HBITMAP,
    old: HGDIOBJ,
    bits: *mut u32,
    art: Option<Art>,
    shared: Box<Shared>,
    fade: Fade,
    fill: Spring,
    tint: Rgba,
    rim: f64,
    rect: Option<RECT>,
    shown: bool,
}

impl CloseChip {
    /// `tint` is the card's glass tint (its alpha is unused), `rim` the card style's rim alpha, and `hover` the
    /// app's hover spring (`MotionTokens.Hover`, which both apps take from Banners). The tooltip draws on the
    /// card's `compositor` and `device`.
    pub fn new(
        tint: Rgba,
        rim: f64,
        hover: SpringSpec,
        compositor: &Compositor,
        device: &CompositionGraphicsDevice,
    ) -> Result<CloseChip> {
        register_class();
        unsafe {
            let hwnd = CreateWindowExW(
                WS_EX_LAYERED | WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW | WS_EX_TOPMOST,
                CLASS,
                None,
                WS_POPUP,
                0,
                0,
                0,
                0,
                None,
                None,
                None,
                None,
            )?;
            let square = DWMWCP_DONOTROUND;
            // Cosmetic and unsupported before Windows 11; the chip still works without it. `chip.rs:30-36`.
            let _ = DwmSetWindowAttribute(
                hwnd,
                DWMWA_WINDOW_CORNER_PREFERENCE,
                (&square as *const DWM_WINDOW_CORNER_PREFERENCE).cast(),
                size_of_val(&square) as u32,
            );
            let dc = CreateCompatibleDC(None);
            if dc.is_invalid() {
                let error = windows::core::Error::from_thread();
                // Cleanup on an error path; the DC error is the one worth reporting.
                let _ = DestroyWindow(hwnd);
                return Err(error);
            }
            let shared = Box::new(Shared {
                pressed: Cell::new(false),
                clicked: Cell::new(false),
                tip: RefCell::new(tip::Hover::new(TIP_CLASS)),
                scale: Cell::new(1.),
                compositor: compositor.clone(),
                device: device.clone(),
            });
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, &*shared as *const Shared as isize);
            Ok(CloseChip {
                hwnd,
                dc,
                bitmap: HBITMAP::default(),
                old: HGDIOBJ::default(),
                bits: std::ptr::null_mut(),
                art: None,
                shared,
                fade: Fade::default(),
                fill: Spring::fraction(hover, 0.),
                tint,
                rim,
                rect: None,
                shown: false,
            })
        }
    }

    pub fn hwnd(&self) -> HWND {
        self.hwnd
    }

    /// Keeps the chip's tooltip out of screen captures, for an owner that keeps the chip out of them too.
    pub fn hide_tip_from_capture(&self) {
        self.shared.with_tip(tip::Hover::hide_from_capture);
    }

    /// Whether `point` is on the chip's square while it is showing: the pointer counts as still on the card.
    pub fn contains(&self, point: POINT) -> bool {
        self.rect.is_some_and(|rect| contains(rect, point))
    }

    /// Takes an accepted click (pressed and released on the chip).
    pub fn take_click(&self) -> bool {
        self.shared.clicked.replace(false)
    }

    /// Whether a press that began on the chip is still held.
    pub fn pressed(&self) -> bool {
        self.shared.pressed.get()
    }

    /// Hides at once, with no fade: a click or an exit.
    pub fn hide(&mut self) {
        self.fade.reset();
        self.fill.snap(0.);
        self.rect = None;
        self.shared.pressed.set(false);
        self.shared.with_tip(tip::Hover::hide);
        if self.shown {
            self.shown = false;
            unsafe {
                // Returns the previous visibility, not an error.
                let _ = ShowWindow(self.hwnd, SW_HIDE);
            }
        }
    }

    /// Advances the fade and hover, then paints and places the chip. Returns true while it is still moving.
    pub fn frame(&mut self, frame: &Frame) -> Result<bool> {
        self.shared.scale.set(frame.scale);
        let mut moving = self.fade.step(frame.wanted, frame.dt, frame.animate);
        let over = self
            .rect
            .zip(frame.pointer)
            .is_some_and(|(rect, point)| contains(rect, point));
        self.fill.target = if over && self.pressed() {
            PRESS_OVERLAY
        } else if over {
            HOVER_OVERLAY
        } else {
            0.
        };
        if !frame.animate {
            self.fill.snap(self.fill.target);
        }
        moving |= self.fill.step(frame.dt);
        if self.fade.opacity <= 0. {
            self.hide();
            return Ok(moving);
        }
        let rect = place(frame.card, frame.work, frame.scale);
        self.paint(rect)?;
        self.rect = Some(rect);
        let flags = SWP_NOACTIVATE
            | SWP_SHOWWINDOW
            | if self.shown {
                SWP_NOZORDER
            } else {
                SET_WINDOW_POS_FLAGS(0)
            };
        unsafe {
            // A newly shown chip goes to the top of the topmost band, so it lands above its card.
            SetWindowPos(
                self.hwnd,
                Some(HWND_TOPMOST),
                rect.left,
                rect.top,
                rect.right - rect.left,
                rect.bottom - rect.top,
                flags,
            )?;
        }
        self.shown = true;
        Ok(moving)
    }

    fn paint(&mut self, rect: RECT) -> Result<()> {
        let px = rect.right - rect.left;
        self.prepare(px)?;
        let Some(art) = &self.art else { return Ok(()) };
        unsafe {
            let pixels = std::slice::from_raw_parts_mut(self.bits, (px * px) as usize);
            for (i, pixel) in pixels.iter_mut().enumerate() {
                *pixel = art.pixel(i, self.tint, self.rim, self.fill.value);
            }
            let origin = POINT {
                x: rect.left,
                y: rect.top,
            };
            let size = SIZE { cx: px, cy: px };
            let source = POINT::default();
            let blend = BLENDFUNCTION {
                BlendOp: AC_SRC_OVER as u8,
                BlendFlags: 0,
                SourceConstantAlpha: (self.fade.opacity.clamp(0., 1.) * 255.).round_ties_even()
                    as u8,
                AlphaFormat: AC_SRC_ALPHA as u8,
            };
            UpdateLayeredWindow(
                self.hwnd,
                None,
                Some(&origin),
                Some(&size),
                Some(self.dc),
                Some(&source),
                COLORREF(0),
                Some(&blend),
                ULW_ALPHA,
            )?;
        }
        Ok(())
    }

    /// Makes the bitmap and shapes for a `px` square, once per size. `chip.rs:117-122`, `chip.rs:168-218`.
    fn prepare(&mut self, px: i32) -> Result<()> {
        if self.art.as_ref().is_some_and(|art| art.px == px) {
            return Ok(());
        }
        unsafe {
            let info = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: px,
                    biHeight: -px,
                    biPlanes: 1,
                    biBitCount: 32,
                    ..Default::default()
                },
                ..Default::default()
            };
            let mut bits = std::ptr::null_mut();
            let bitmap =
                CreateDIBSection(Some(self.dc), &info, DIB_RGB_COLORS, &mut bits, None, 0)?;
            if !self.bitmap.is_invalid() {
                SelectObject(self.dc, self.old);
                // Deselected above, so a failed delete can only leak the old bitmap.
                let _ = DeleteObject(self.bitmap.into());
            }
            self.old = SelectObject(self.dc, bitmap.into());
            self.bitmap = bitmap;
            self.bits = bits.cast();
            self.art = Some(Art::new(px));
        }
        Ok(())
    }
}

impl Drop for CloseChip {
    fn drop(&mut self) {
        unsafe {
            // The window procedure must not see a freed `Shared`.
            SetWindowLongPtrW(self.hwnd, GWLP_USERDATA, 0);
            // Drop has no caller to report to; failures here can only leak at shutdown.
            let _ = DestroyWindow(self.hwnd);
            if !self.bitmap.is_invalid() {
                SelectObject(self.dc, self.old);
                let _ = DeleteObject(self.bitmap.into());
            }
            let _ = DeleteDC(self.dc);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rect(left: i32, top: i32, right: i32, bottom: i32) -> RECT {
        RECT {
            left,
            top,
            right,
            bottom,
        }
    }

    #[test]
    fn chip_overhangs_the_corner_by_six_dips() {
        let work = rect(0, 0, 1920, 1080);
        let chip = place(rect(1000, 500, 1300, 700), work, 1.0);
        assert_eq!((chip.right - chip.left, chip.bottom - chip.top), (24, 24));
        // Center 6 DIP in from the corner: right edge 6 past the card, top edge 6 above it.
        assert_eq!((chip.right, chip.top), (1306, 494));
        let big = place(rect(1000, 500, 1300, 700), work, 1.25);
        // 6 DIP is 7.5 px, which rounds to 8: the chip overhangs by 15 - 8 = 7 px, as Banners' doc says.
        assert_eq!((big.right - big.left, big.right, big.top), (30, 1307, 493));
    }

    #[test]
    fn chip_stays_inside_the_work_area() {
        let work = rect(0, 40, 1920, 1040);
        // A card flush with the right and top edges would overhang both.
        let corner = place(rect(1620, 40, 1920, 200), work, 1.0);
        assert_eq!((corner.right, corner.top), (1920, 40));
        // A card past the left and bottom edges still yields a chip on screen.
        let low = place(rect(-100, 900, 50, 1100), work, 1.0);
        assert!(low.left >= work.left && low.bottom <= work.bottom && low.top >= work.top);
        let overhanging = place(rect(1700, 500, 1915, 700), work, 1.0);
        assert!(overhanging.right <= work.right);
    }

    #[test]
    fn contains_excludes_the_far_edges() {
        let r = rect(10, 10, 34, 34);
        assert!(contains(r, POINT { x: 10, y: 10 }));
        assert!(contains(r, POINT { x: 33, y: 33 }));
        assert!(!contains(r, POINT { x: 34, y: 20 }));
        assert!(!contains(r, POINT { x: 20, y: 9 }));
    }

    #[test]
    fn fade_in_is_linear_and_out_waits_for_the_grace_period() {
        let mut fade = Fade::default();
        assert!(fade.step(true, FADE_SECONDS / 2., true));
        assert!((fade.opacity - 0.5).abs() < 1e-9);
        assert!(!fade.step(true, FADE_SECONDS, true));
        assert_eq!(fade.opacity, 1.);
        // Within the grace period nothing fades, but frames keep coming.
        assert!(fade.step(false, HIDE_DELAY_SECONDS / 2., true));
        assert_eq!(fade.opacity, 1.);
        fade.step(false, HIDE_DELAY_SECONDS / 2. - 0.001, true);
        assert_eq!(fade.opacity, 1.);
        // The step that crosses the grace period starts the fade.
        fade.step(false, 0.001 + FADE_SECONDS / 2., true);
        assert!(
            fade.opacity < 0.51 && fade.opacity > 0.49,
            "{}",
            fade.opacity
        );
        let faded = fade.opacity;
        // Back over the card: the idle clock restarts.
        fade.step(true, 0.0, true);
        fade.step(false, HIDE_DELAY_SECONDS - 0.01, true);
        assert_eq!(fade.opacity, faded);
    }

    #[test]
    fn without_animation_it_shows_at_once_and_hides_after_the_grace_period() {
        let mut fade = Fade::default();
        fade.step(true, 0.001, false);
        assert_eq!(fade.opacity, 1.);
        fade.step(false, HIDE_DELAY_SECONDS / 2., false);
        assert_eq!(fade.opacity, 1.);
        fade.step(false, HIDE_DELAY_SECONDS, false);
        assert_eq!(fade.opacity, 0.);
    }

    #[test]
    fn art_is_transparent_outside_the_squircle_and_inks_the_x() {
        let px = 30;
        let art = Art::new(px);
        let tint = Rgba {
            r: 20,
            g: 30,
            b: 40,
            a: 0.75,
        };
        let at = |x: i32, y: i32, white: f64| art.pixel((y * px + x) as usize, tint, 0.14, white);
        // The squircle's corner is outside it; the middle of an edge is inside.
        assert_eq!(at(0, 0, 0.), 0);
        assert_ne!(at(15, 1, 0.), 0);
        // Opaque pixels carry 92% fill alpha; the X's crossing is brighter than the plain fill beside it.
        let alpha = |p: u32| (p >> 24) as f64 / 255.;
        let plain = at(15, 6, 0.);
        assert!((alpha(plain) - FILL_ALPHA).abs() < 0.02, "{}", alpha(plain));
        let green = |p: u32| (p >> 8) & 0xff;
        assert!(green(at(15, 15, 0.)) > green(plain));
        // Hover lifts the fill toward white.
        assert!(green(at(15, 6, HOVER_OVERLAY)) > green(plain));
    }

    #[test]
    fn x_spans_a_third_of_the_chip() {
        let px = 30usize;
        let glyph = glyph_coverage(px);
        let inked = |x: usize, y: usize| glyph[y * px + x] > 0.;
        // 30% of 30 px is 9 px: the strokes reach 4.5 px each way from the center.
        assert!(inked(15, 15) && inked(11, 11) && inked(18, 18) && inked(18, 11));
        assert!(!inked(8, 8) && !inked(22, 22));
    }
}
