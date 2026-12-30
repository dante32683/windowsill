//! The frozen-screen selection overlay. It holds the frame while it's open, and reports through `app::push`. For
//! the color picker it leaves the screen undimmed and follows the pointer with a loupe instead of an outline.

use crate::app::{self, Event, Pick};
use crate::capture::{self, Dib, Frame, Rect, ScreenDc, Win};
use crate::gesture;
use crate::spring;
use sill::motion::{FrameClock, Spring};
use std::cell::RefCell;
use windows::{
    Win32::{
        Foundation::{COLORREF, HWND, LPARAM, LRESULT, RECT, WPARAM},
        Graphics::{
            Dwm::{DWMWA_CLOAK, DwmSetWindowAttribute},
            Gdi::*,
        },
        System::LibraryLoader::GetModuleHandleW,
        UI::{
            HiDpi::GetDpiForWindow,
            Input::KeyboardAndMouse::{
                ReleaseCapture, SetCapture, VK_DOWN, VK_ESCAPE, VK_LEFT, VK_RETURN, VK_RIGHT, VK_SPACE, VK_UP,
            },
            WindowsAndMessaging::*,
        },
    },
    core::{Result, w},
};

mod loupe;
use loupe::{loupe_on_sides, position_loupe};

const CLICK_TIMER: usize = 1;
/// Closes the color picker once "Copied" has shown.
const CLOSE_TIMER: usize = 2;
/// How long the color picker shows "Copied" before it closes.
const COPIED_MS: u32 = 600;
/// Steps the loupe's slide to its other side, about 60 frames a second.
const LOUPE_TIMER: usize = 3;
const LOUPE_FRAME_MS: u32 = 16;
/// The loupe's magnified pixels across and down; odd, so one sits in the middle under the pointer.
const LOUPE_CELLS: i32 = 11;
const LOUPE_CELL_DIP: f32 = 9.0;
const LOUPE_BORDER_DIP: f32 = 1.0;
/// Gap between the pointer and the loupe's nearest corner.
const LOUPE_OFFSET_DIP: f32 = 20.0;
/// Extra room a loupe that moved to the other side of the pointer needs before it moves back, so a pointer
/// resting at the screen edge doesn't make it flicker between sides.
const LOUPE_SWAP_BACK_DIP: f32 = 32.0;
/// The hex code's strip under the magnified pixels.
const LABEL_HEIGHT_DIP: f32 = 26.0;
const LABEL_FONT_DIP: f32 = 14.0;
/// The loupe's frame and label strip (0xAARRGGBB), and the label's text (COLORREF is 0x00BBGGRR).
const LOUPE_BACKGROUND: u32 = 0xFF20_2020;
const LABEL_TEXT: COLORREF = COLORREF(0x00FF_FFFF);
/// The middle cell's outline is white on dark pixels and black on light ones; this splits them by luma (0-255).
const LIGHT_LUMA: u32 = 128;
const WHITE: u32 = 0xFFFF_FFFF;
/// Brightness kept outside the selection, out of 256.
const DIM: u32 = 150;
const OUTLINE: i32 = 2;
/// A drag must leave more than this many pixels each way to count as a selection; smaller is a slip and cancels.
const MIN_SELECTION: i32 = 1;
/// Per-channel masks of a 0xAARRGGBB pixel: red and blue together (they can't overflow into each other when
/// multiplied by `DIM` < 256), then green, so one multiply dims two channels.
const RED_BLUE: u32 = 0x00FF_00FF;
const GREEN: u32 = 0x0000_FF00;
const OPAQUE: u32 = 0xFF00_0000;

struct Overlay {
    hwnd: HWND,
    /// Held while the picker is up (`sill::priority`).
    _raised: sill::priority::Raised,
    frame: Frame,
    windows: Vec<Win>,
    back: Dib,
    outline: HBRUSH,
    press: Option<(i32, i32)>,
    dragging: bool,
    pick: Pick,
    /// Where the color picker's loupe was last drawn, so the next move can restore those pixels.
    loupe: Option<Loupe>,
    loupe_size: LoupeSize,
    loupe_sides: LoupeSides,
    /// The monitor the loupe was last placed on; a pointer that crosses to another one resets its sides.
    loupe_monitor: Option<Rect>,
    /// How far the drawn loupe still trails its resting place after a swap, in pixels across and down.
    loupe_slide: [Spring; 2],
    loupe_clock: FrameClock,
    loupe_sliding: bool,
    /// The loupe label's font; only the color picker makes one.
    font: Option<HFONT>,
    /// The color was copied, and the picker is about to close.
    copied: bool,
    copying: bool,
    drag_monitor: Option<Rect>,
    cursor: (i32, i32),
    shown: Option<Rect>,
    pending_click: Option<(i32, i32)>,
    /// Space is held during a drag, so the whole selection follows the pointer.
    sliding: bool,
    /// The overlay has been the active window at least once, so losing activation now means the user left it.
    activated: bool,
}

impl Drop for Overlay {
    fn drop(&mut self) {
        // Teardown: a failure leaves at most one handle until the process exits, and nothing can retry it.
        unsafe {
            let _ = DeleteObject(self.outline.into());
            if let Some(font) = self.font {
                let _ = DeleteObject(font.into());
            }
            let _ = DestroyWindow(self.hwnd);
        }
    }
}

thread_local! {
    static OVERLAY: RefCell<Option<Overlay>> = const { RefCell::new(None) };
}

fn target_at(o: &Overlay, x: i32, y: i32) -> Rect {
    let target = o
        .windows
        .iter()
        .find(|w| w.bounds.contains(x, y))
        .and_then(|w| w.bounds.clamped(o.frame.width, o.frame.height))
        .unwrap_or_else(|| capture::monitor_at(&o.frame, x, y));
    if o.pick == Pick::Record {
        let monitor = capture::monitor_at(&o.frame, x, y);
        target.within(monitor).unwrap_or(monitor)
    } else {
        target
    }
}

/// The marquee for a drag from `start` to `cursor`: it stops at the edge of the monitor the drag began on, so what
/// is drawn is exactly what is captured, for screenshots and recordings alike. None when nothing of it is on that
/// monitor (Space-sliding can carry the whole selection off it).
fn drag_selection(start: (i32, i32), cursor: (i32, i32), monitor: Rect) -> Option<Rect> {
    Rect::between(start, cursor).within(monitor)
}

/// The loupe's measurements in physical pixels.
#[derive(Clone, Copy, Debug, PartialEq)]
struct LoupeSize {
    cell: i32,
    border: i32,
    offset: i32,
    label: i32,
    swap_back: i32,
}

impl LoupeSize {
    fn at(scale: f32) -> Self {
        let px = |dip: f32| ((dip * scale).round() as i32).max(1);
        LoupeSize {
            cell: px(LOUPE_CELL_DIP),
            border: px(LOUPE_BORDER_DIP),
            offset: px(LOUPE_OFFSET_DIP),
            label: px(LABEL_HEIGHT_DIP),
            swap_back: px(LOUPE_SWAP_BACK_DIP),
        }
    }
}

/// Which side of the pointer the loupe is on along each axis: after it (right, below) or before it (left, above).
#[derive(Clone, Copy, Debug, PartialEq)]
struct LoupeSides {
    right: bool,
    below: bool,
}

impl Default for LoupeSides {
    fn default() -> Self {
        LoupeSides { right: true, below: true }
    }
}

/// Where the loupe sits, in frame pixels: its whole box, the magnified pixels, and the label strip under them.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Loupe {
    bounds: Rect,
    grid: Rect,
    label: Rect,
}

impl Loupe {
    fn shifted(self, dx: i32, dy: i32) -> Loupe {
        let by = |r: Rect| Rect { x: r.x + dx, y: r.y + dy, ..r };
        Loupe { bounds: by(self.bounds), grid: by(self.grid), label: by(self.label) }
    }
}

/// Whether the loupe sits after the pointer along one axis (`at` in `start..start + extent`). It sits after
/// whenever that fits; once it has moved before, it needs `size.swap_back` more pixels of room to return, unless
/// the side before has no room either.
fn sits_after(was_after: bool, at: i32, start: i32, extent: i32, length: i32, size: LoupeSize) -> bool {
    let room_after = start + extent - (at + size.offset + length);
    let room_before = at - size.offset - length - start;
    if was_after { room_after >= 0 } else { room_after >= size.swap_back || room_before < 0 }
}

/// The loupe for a pointer at `cursor`: below and right of it, on the other side wherever it would leave
/// `monitor`, so it never covers the pixel being picked. `sides` is where it was, which a side only leaves
/// with the margin in `sits_after`; the result carries the sides it now has.
fn loupe_at(cursor: (i32, i32), monitor: Rect, size: LoupeSize, sides: LoupeSides) -> (Loupe, LoupeSides) {
    let side = LOUPE_CELLS * size.cell;
    let (w, h) = (side + 2 * size.border, side + size.label + 2 * size.border);
    let sides = LoupeSides {
        right: sits_after(sides.right, cursor.0, monitor.x, monitor.w, w, size),
        below: sits_after(sides.below, cursor.1, monitor.y, monitor.h, h, size),
    };
    (loupe_on_sides(cursor, monitor, size, sides), sides)
}

/// The loupe's resting place for the pointer, and the slide still owed after a swap. A swap puts the drawn loupe
/// at its old place and lets the slide spring carry it over, so the pointer can keep moving meanwhile.
fn place_loupe(o: &mut Overlay) -> Loupe {
    let monitor = capture::monitor_at(&o.frame, o.cursor.0, o.cursor.1);
    let same_monitor = o.loupe_monitor.replace(monitor) == Some(monitor);
    if !same_monitor {
        o.loupe_sides = LoupeSides::default();
        for slide in &mut o.loupe_slide {
            slide.snap(0.0);
        }
    }
    position_loupe(
        o.cursor,
        monitor,
        o.loupe_size,
        &mut o.loupe_sides,
        &mut o.loupe_slide,
        same_monitor && sill::motion::animations_enabled(),
    )
}

/// One frame of the loupe's slide; stops its timer once it has arrived.
fn step_loupe_slide(o: &mut Overlay) {
    let dt = o.loupe_clock.seconds();
    let moving = [o.loupe_slide[0].step(dt), o.loupe_slide[1].step(dt)];
    if !moving.contains(&true) {
        o.loupe_sliding = false;
        o.loupe_clock.rest();
        // This is the timer firing, so it exists to kill.
        let _ = unsafe { KillTimer(Some(o.hwnd), LOUPE_TIMER) };
    }
    redraw_loupe(o);
}

fn pixel_at(frame: &Frame, (x, y): (i32, i32)) -> Option<u32> {
    let inside = x >= 0 && y >= 0 && x < frame.width && y < frame.height;
    inside.then(|| frame.pixels[y as usize * frame.width as usize + x as usize])
}

/// `#RRGGBB` for a 0xAARRGGBB pixel.
pub fn hex(pixel: u32) -> String {
    format!("#{:06X}", pixel & !OPAQUE)
}

/// White or black, whichever stands out on `pixel` (Rec. 601 luma weights, in thousandths).
fn contrast(pixel: u32) -> u32 {
    let (r, g, b) = ((pixel >> 16) & 0xFF, (pixel >> 8) & 0xFF, pixel & 0xFF);
    let luma = (r * 299 + g * 587 + b * 114) / 1000;
    if luma >= LIGHT_LUMA { OPAQUE } else { WHITE }
}

fn fill(target: &mut [u32], frame: &Frame, r: Rect, color: u32) {
    if let Some(r) = r.clamped(frame.width, frame.height) {
        for y in r.y..r.y + r.h {
            let start = y as usize * frame.width as usize + r.x as usize;
            target[start..start + r.w as usize].fill(color);
        }
    }
}

/// Puts the frozen frame's own pixels back under `r`.
fn restore(target: &mut [u32], frame: &Frame, r: Rect) {
    if let Some(r) = r.clamped(frame.width, frame.height) {
        for y in r.y..r.y + r.h {
            let start = y as usize * frame.width as usize + r.x as usize;
            let end = start + r.w as usize;
            target[start..end].copy_from_slice(&frame.pixels[start..end]);
        }
    }
}

/// Draws the loupe's pixels: the frame, each magnified pixel around `cursor` (black past the screen's edge), and an
/// outline on the middle one. The label's text is drawn separately, with GDI.
fn draw_loupe(target: &mut [u32], frame: &Frame, cursor: (i32, i32), loupe: &Loupe, size: LoupeSize) {
    fill(target, frame, loupe.bounds, LOUPE_BACKGROUND);
    let half = LOUPE_CELLS / 2;
    for row in 0..LOUPE_CELLS {
        for column in 0..LOUPE_CELLS {
            let source = pixel_at(frame, (cursor.0 + column - half, cursor.1 + row - half)).unwrap_or(0);
            let cell =
                Rect { x: loupe.grid.x + column * size.cell, y: loupe.grid.y + row * size.cell, w: size.cell, h: size.cell };
            fill(target, frame, cell, OPAQUE | source);
        }
    }
    let middle = Rect { x: loupe.grid.x + half * size.cell, y: loupe.grid.y + half * size.cell, w: size.cell, h: size.cell };
    let ring = contrast(pixel_at(frame, cursor).unwrap_or(0));
    let b = size.border;
    for bar in [
        Rect { h: b, ..middle },
        Rect { y: middle.y + middle.h - b, h: b, ..middle },
        Rect { w: b, ..middle },
        Rect { x: middle.x + middle.w - b, w: b, ..middle },
    ] {
        fill(target, frame, bar, ring);
    }
}

/// Moves the color picker's loupe to the pointer and writes the hex code (or "Copied") under it.
fn color_label(pixel: Option<u32>, copying: bool, copied: bool) -> String {
    if copied {
        "Copied".into()
    } else if copying {
        "Copying".into()
    } else {
        pixel.map(hex).unwrap_or_default()
    }
}

fn redraw_loupe(o: &mut Overlay) {
    let loupe = place_loupe(o);
    let previous = o.loupe.replace(loupe);
    if !o.loupe_sliding && o.loupe_slide.iter().any(|slide| !slide.is_settled()) {
        o.loupe_sliding = true;
        // If the timer can't be set, the loupe jumps to its new side at the next pointer move instead.
        let _ = unsafe { SetTimer(Some(o.hwnd), LOUPE_TIMER, LOUPE_FRAME_MS, None) };
    }
    let text = color_label(pixel_at(&o.frame, o.cursor), o.copying, o.copied);
    let rect = |r: Rect| RECT { left: r.x, top: r.y, right: r.x + r.w, bottom: r.y + r.h };
    unsafe {
        // See `redraw`: earlier GDI text drawing may be batched against this DIB.
        let _ = GdiFlush();
        let target = o.back.pixels_mut();
        if let Some(previous) = previous {
            restore(target, &o.frame, previous.bounds);
        }
        draw_loupe(target, &o.frame, o.cursor, &loupe, o.loupe_size);
        if let Some(font) = o.font {
            // These report the previous font, mode, and color, or a failure that only leaves the label blank.
            let old = SelectObject(o.back.dc, font.into());
            let _ = SetBkMode(o.back.dc, TRANSPARENT);
            let _ = SetTextColor(o.back.dc, LABEL_TEXT);
            let mut wide: Vec<u16> = text.encode_utf16().collect();
            let mut label = rect(loupe.label);
            let _ = DrawTextW(o.back.dc, &mut wide, &mut label, DT_CENTER | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX);
            let _ = SelectObject(o.back.dc, old);
        }
        // These fail only for a destroyed window, which no longer needs painting.
        for dirty in previous.iter().chain([&loupe]) {
            let r = rect(dirty.bounds);
            let _ = InvalidateRect(Some(o.hwnd), Some(&raw const r), false);
        }
    }
}

fn point(lparam: LPARAM) -> (i32, i32) {
    (i32::from(lparam.0 as i16), i32::from((lparam.0 >> 16) as i16))
}

fn dimmed(p: u32) -> u32 {
    let rb = (((p & RED_BLUE) * DIM) >> 8) & RED_BLUE;
    let g = (((p & GREEN) * DIM) >> 8) & GREEN;
    OPAQUE | rb | g
}

/// Restore the last selection and its outline, then copy the new selection from the frozen source.
/// Everything else is already dim, so pointer motion needs no full-screen copy or extra bitmap.
fn update_pixels(target: &mut [u32], frame: &Frame, previous: Option<Rect>, selection: Option<Rect>) {
    if let Some(r) = previous {
        // A tiny selection's two-pixel outline can extend beyond the selection itself.
        let dirty = Rect { x: r.x - OUTLINE, y: r.y - OUTLINE, w: r.w + 2 * OUTLINE, h: r.h + 2 * OUTLINE };
        if let Some(r) = dirty.clamped(frame.width, frame.height) {
            for y in r.y..r.y + r.h {
                let start = y as usize * frame.width as usize + r.x as usize;
                let end = start + r.w as usize;
                for (out, source) in target[start..end].iter_mut().zip(&frame.pixels[start..end]) {
                    *out = dimmed(*source);
                }
            }
        }
    }
    if let Some(r) = selection.and_then(|r| r.clamped(frame.width, frame.height)) {
        for y in r.y..r.y + r.h {
            let start = y as usize * frame.width as usize + r.x as usize;
            let end = start + r.w as usize;
            target[start..end].copy_from_slice(&frame.pixels[start..end]);
        }
    }
}

/// Includes the outline of tiny selections, which can extend beyond the selected pixels.
fn selection_dirty(r: Rect, width: i32, height: i32) -> Option<Rect> {
    Rect { x: r.x - OUTLINE, y: r.y - OUTLINE, w: r.w + 2 * OUTLINE, h: r.h + 2 * OUTLINE }.clamped(width, height)
}

fn redraw(o: &mut Overlay) {
    if o.pick == Pick::Color {
        redraw_loupe(o);
        return;
    }
    let sel = if o.dragging {
        o.press.and_then(|p| match o.drag_monitor {
            Some(monitor) => drag_selection(p, o.cursor, monitor),
            None => Some(Rect::between(p, o.cursor)),
        })
    } else {
        Some(target_at(o, o.cursor.0, o.cursor.1))
    };
    if sel == o.shown {
        return;
    }
    unsafe {
        // FillRect and WM_PAINT may have batched GDI accesses to this DIB. GdiFlush's "failure" only means
        // the batch was empty.
        let _ = GdiFlush();
        let previous = o.shown;
        update_pixels(o.back.pixels_mut(), &o.frame, previous, sel);
        o.shown = sel;
        if let Some(r) = sel.and_then(|r| r.clamped(o.frame.width, o.frame.height)) {
            let bars = [
                RECT { left: r.x, top: r.y, right: r.x + r.w, bottom: r.y + OUTLINE },
                RECT { left: r.x, top: r.y + r.h - OUTLINE, right: r.x + r.w, bottom: r.y + r.h },
                RECT { left: r.x, top: r.y, right: r.x + OUTLINE, bottom: r.y + r.h },
                RECT { left: r.x + r.w - OUTLINE, top: r.y, right: r.x + r.w, bottom: r.y + r.h },
            ];
            for bar in &bars {
                FillRect(o.back.dc, bar, o.outline);
            }
        }
        // Fails only for a destroyed window, which no longer needs painting.
        for r in [previous, sel].into_iter().flatten() {
            if let Some(r) = selection_dirty(r, o.frame.width, o.frame.height) {
                let dirty = RECT { left: r.x, top: r.y, right: r.x + r.w, bottom: r.y + r.h };
                let _ = InvalidateRect(Some(o.hwnd), Some(&raw const dirty), false);
            }
        }
    }
}

fn with<R>(f: impl FnOnce(&mut Overlay) -> R) -> Option<R> {
    OVERLAY.with(|cell| cell.try_borrow_mut().ok().and_then(|mut slot| slot.as_mut().map(f)))
}

unsafe extern "system" fn proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    match msg {
        #[cfg(test)]
        // The disposable measurement host queries drawn geometry without adding production diagnostics.
        value if value == WM_APP + 80 => LRESULT(
            with(|o| {
                o.loupe.map_or(-1, |loupe| (loupe.bounds.x & 0xFFFF) as isize | (((loupe.bounds.y & 0xFFFF) as isize) << 16))
            })
            .unwrap_or(-1),
        ),
        WM_ERASEBKGND => LRESULT(1),
        // Alt+Tab, a virtual-desktop switch, or a click elsewhere: the picker is abandoned, and cancelling it also
        // gives Esc and Enter back to the PC. The default handling still runs, since it gives the window the keyboard.
        WM_ACTIVATE => {
            let state = (wparam.0 & ACTIVATION_STATE_MASK) as u32;
            with(|o| {
                let (activated, cancel) = after_activation(o.activated, state);
                o.activated = activated;
                if cancel {
                    app::push(Event::Cancel);
                }
            });
            unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
        }
        WM_PAINT => unsafe {
            let mut ps = PAINTSTRUCT::default();
            let hdc = BeginPaint(hwnd, &mut ps);
            // A failed blit leaves this frame stale until the next WM_PAINT; there's nothing better to show.
            with(|o| {
                let r = ps.rcPaint;
                let _ = BitBlt(hdc, r.left, r.top, r.right - r.left, r.bottom - r.top, Some(o.back.dc), r.left, r.top, SRCCOPY);
            });
            let _ = EndPaint(hwnd, &ps);
            LRESULT(0)
        },
        WM_MOUSEMOVE => {
            let (x, y) = point(lparam);
            with(|o| {
                if o.sliding
                    && let Some(p) = &mut o.press
                {
                    p.0 += x - o.cursor.0;
                    p.1 += y - o.cursor.1;
                }
                if o.copying || o.copied {
                    return;
                }
                o.cursor = (x, y);
                if let Some(p) = o.press
                    && gesture::beyond(p, (x, y), gesture::drag_threshold(hwnd))
                {
                    o.dragging = true;
                }
                if o.pending_click.is_none() && !o.copied {
                    redraw(o);
                }
            });
            LRESULT(0)
        }
        WM_LBUTTONDOWN => {
            let at = point(lparam);
            with(|o| unsafe {
                if o.pick == Pick::Color {
                    if !o.copied
                        && !o.copying
                        && let Some(pixel) = pixel_at(&o.frame, at)
                    {
                        app::push(Event::ColorPicked(pixel));
                    }
                    return;
                }
                if let Some(first) = o.pending_click.take() {
                    // The timer may already have fired; `pending_click` is what decides, not the timer.
                    let _ = KillTimer(Some(hwnd), CLICK_TIMER);
                    // A second press far from the first finishes the first click's selection; the second press itself is consumed.
                    let rect = if gesture::beyond(first, at, gesture::double_click_box(hwnd)) {
                        target_at(o, first.0, first.1)
                    } else {
                        capture::monitor_at(&o.frame, at.0, at.1)
                    };
                    app::push(Event::Selected(rect));
                    return;
                }
                o.drag_monitor = Some(capture::monitor_at(&o.frame, at.0, at.1));
                o.press = Some(at);
                o.dragging = false;
                o.sliding = false;
                SetCapture(hwnd);
            });
            LRESULT(0)
        }
        WM_LBUTTONUP => {
            let at = point(lparam);
            with(|o| unsafe {
                let Some(start) = o.press.take() else { return };
                o.sliding = false;
                if o.dragging {
                    o.dragging = false;
                    // Sliding can carry part of the selection off the screen.
                    let rect = match o.drag_monitor {
                        Some(monitor) => drag_selection(start, at, monitor),
                        None => Some(Rect::between(start, at)),
                    };
                    match rect.and_then(|r| r.clamped(o.frame.width, o.frame.height)) {
                        Some(rect) if rect.w > MIN_SELECTION && rect.h > MIN_SELECTION => app::push(Event::Selected(rect)),
                        _ => app::push(Event::Cancel),
                    }
                } else {
                    // Wait for Windows' double-click time: a second click means the full screen.
                    o.pending_click = Some(at);
                    SetTimer(Some(hwnd), CLICK_TIMER, gesture::double_click_ms(), None);
                }
                // Fails only if capture was already lost, which WM_CAPTURECHANGED handles.
                let _ = ReleaseCapture();
            });
            LRESULT(0)
        }
        WM_CAPTURECHANGED | WM_CANCELMODE => {
            with(|o| {
                if o.press.is_some() {
                    o.press = None;
                    o.dragging = false;
                    o.sliding = false;
                    o.drag_monitor = None;
                    redraw(o);
                }
            });
            if msg == WM_CANCELMODE {
                unsafe {
                    // Fails only if nothing held capture.
                    let _ = ReleaseCapture();
                }
            }
            LRESULT(0)
        }
        WM_TIMER if wparam.0 == CLOSE_TIMER => {
            unsafe {
                // This is the timer firing, so it exists to kill.
                let _ = KillTimer(Some(hwnd), CLOSE_TIMER);
            }
            app::push(Event::Cancel);
            LRESULT(0)
        }
        WM_TIMER if wparam.0 == LOUPE_TIMER => {
            with(step_loupe_slide);
            LRESULT(0)
        }
        WM_TIMER => {
            with(|o| unsafe {
                // This is CLICK_TIMER firing, so it exists to kill.
                let _ = KillTimer(Some(hwnd), CLICK_TIMER);
                if let Some((x, y)) = o.pending_click.take() {
                    app::push(Event::Selected(target_at(o, x, y)));
                }
            });
            LRESULT(0)
        }
        WM_KEYDOWN if wparam.0 == usize::from(VK_SPACE.0) => {
            with(|o| o.sliding = o.dragging);
            LRESULT(0)
        }
        WM_KEYUP if wparam.0 == usize::from(VK_SPACE.0) => {
            with(|o| o.sliding = false);
            LRESULT(0)
        }
        // In the color picker the arrows nudge the pointer one pixel, for picking exactly.
        WM_KEYDOWN if with(|o| o.pick == Pick::Color) == Some(true) && arrow(wparam).is_some() => unsafe {
            let (dx, dy) = arrow(wparam).unwrap_or_default();
            let mut at = windows::Win32::Foundation::POINT::default();
            // Both fail only on a secure desktop, where there's nothing to nudge.
            if GetCursorPos(&mut at).is_ok() {
                let _ = SetCursorPos(at.x + dx, at.y + dy);
            }
            LRESULT(0)
        },
        WM_KEYDOWN if wparam.0 == usize::from(VK_ESCAPE.0) => {
            app::push(Event::Cancel);
            LRESULT(0)
        }
        WM_KEYDOWN if wparam.0 == usize::from(VK_RETURN.0) => {
            app::push(Event::Enter);
            LRESULT(0)
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

/// The activation state is the low word of `WM_ACTIVATE`'s wParam; the high word says whether the window is minimized.
const ACTIVATION_STATE_MASK: usize = 0xFFFF;

/// Whether the overlay has been active, and whether it must cancel, after a `WM_ACTIVATE` with `state`. It only
/// cancels after being active once: `SetForegroundWindow` can be refused when the picker opens, and the overlay
/// then never was the window the user left.
fn after_activation(was_active: bool, state: u32) -> (bool, bool) {
    if state == WA_INACTIVE { (false, was_active) } else { (true, false) }
}

/// The pointer step an arrow key makes, if `wparam` is one.
fn arrow(wparam: WPARAM) -> Option<(i32, i32)> {
    match wparam.0 {
        k if k == usize::from(VK_LEFT.0) => Some((-1, 0)),
        k if k == usize::from(VK_RIGHT.0) => Some((1, 0)),
        k if k == usize::from(VK_UP.0) => Some((0, -1)),
        k if k == usize::from(VK_DOWN.0) => Some((0, 1)),
        _ => None,
    }
}

pub fn is_open() -> bool {
    OVERLAY.with(|cell| cell.borrow().is_some())
}

pub fn open(frame: Frame, windows: Vec<Win>, accent: COLORREF, pick: Pick) -> Result<()> {
    // Each step's time goes in the log, so a slow picker shows where its open went (`docs/performance.md`).
    let started = std::time::Instant::now();
    unsafe {
        let module = GetModuleHandleW(None)?;
        let class = w!("GlimpseOverlay");
        let wc = WNDCLASSW {
            lpfnWndProc: Some(proc),
            hInstance: module.into(),
            lpszClassName: class,
            hCursor: LoadCursorW(None, IDC_CROSS)?,
            ..Default::default()
        };
        RegisterClassW(&wc);
        let (width, height) = (frame.width, frame.height);
        let screen = ScreenDc::new()?;
        // Keep only the frozen source and one presentation bitmap, rather than three DIB copies.
        let mut back = Dib::new(screen.0, width, height)?;
        if pick == Pick::Color {
            back.pixels_mut().copy_from_slice(&frame.pixels);
        } else {
            for (out, p) in back.pixels_mut().iter_mut().zip(&frame.pixels) {
                *out = dimmed(*p);
            }
        }
        let dimmed_at = started.elapsed();
        let hwnd = CreateWindowExW(
            WS_EX_TOPMOST | WS_EX_TOOLWINDOW,
            class,
            w!("Glimpse selection"),
            WS_POPUP,
            frame.origin.0,
            frame.origin.1,
            frame.width,
            frame.height,
            None,
            None,
            Some(module.into()),
            None,
        )?;
        // A recording warms up behind the picker, so the dimmed picture must not reach its frames.
        if let Err(error) = SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE) {
            // The affinity error is the one to report; a window that won't destroy dies with the process.
            let _ = DestroyWindow(hwnd);
            return Err(error);
        }
        let mut cursor = windows::Win32::Foundation::POINT::default();
        // Fails only on a secure desktop; the first mouse move then puts the highlight in the right place.
        let _ = GetCursorPos(&mut cursor);
        let cursor = (cursor.x - frame.origin.0, cursor.y - frame.origin.1);
        // One window spans every monitor, so the loupe uses the DPI Windows gave the window as a whole.
        let scale = GetDpiForWindow(hwnd) as f32 / USER_DEFAULT_SCREEN_DPI as f32;
        let font = (pick == Pick::Color).then(|| {
            CreateFontW(
                -((LABEL_FONT_DIP * scale).round() as i32),
                0,
                0,
                0,
                FW_SEMIBOLD.0 as i32,
                0,
                0,
                0,
                DEFAULT_CHARSET,
                OUT_DEFAULT_PRECIS,
                CLIP_DEFAULT_PRECIS,
                CLEARTYPE_QUALITY,
                0,
                w!("Segoe UI"),
            )
        });
        let mut overlay = Overlay {
            hwnd,
            _raised: sill::priority::Raised::new(),
            frame,
            windows,
            back,
            outline: CreateSolidBrush(accent),
            press: None,
            dragging: false,
            pick,
            loupe: None,
            loupe_size: LoupeSize::at(scale),
            loupe_sides: LoupeSides::default(),
            loupe_monitor: None,
            loupe_slide: [Spring::new(spring::FRAME, 0.0), Spring::new(spring::FRAME, 0.0)],
            loupe_clock: FrameClock::default(),
            loupe_sliding: false,
            font: font.filter(|f| !f.is_invalid()),
            copied: false,
            copying: false,
            drag_monitor: None,
            cursor,
            // A rect no selection can equal, so the first `redraw` always paints.
            shown: Some(Rect { x: -1, y: -1, w: 0, h: 0 }),
            pending_click: None,
            sliding: false,
            activated: false,
        };
        let created_at = started.elapsed();
        redraw(&mut overlay);
        OVERLAY.with(|cell| *cell.borrow_mut() = Some(overlay));

        // Cloaked until painted, so the overlay never flashes blank. If DWM refuses the cloak, the overlay
        // still opens, at worst with one blank frame; if SetForegroundWindow is refused, the overlay is
        // topmost and the Esc and Enter hotkeys still reach it.
        let (cloak, uncloak) = (1i32, 0i32); // DWMWA_CLOAK takes a BOOL
        let bool_size = size_of::<i32>() as u32;
        let _ = DwmSetWindowAttribute(hwnd, DWMWA_CLOAK, &raw const cloak as *const _, bool_size);
        let _ = ShowWindow(hwnd, SW_SHOW);
        let _ = UpdateWindow(hwnd);
        let _ = DwmSetWindowAttribute(hwnd, DWMWA_CLOAK, &raw const uncloak as *const _, bool_size);
        // Painted and uncloaked: the picker is on screen at the next composition.
        sill::latency::finish(crate::hook::PICKER);
        let _ = SetForegroundWindow(hwnd);
        app::log(&format!(
            "overlay: picture dimmed in {} ms, window made in {} ms, painted and shown in {} ms",
            dimmed_at.as_millis(),
            (created_at - dimmed_at).as_millis(),
            (started.elapsed() - created_at).as_millis()
        ));
    }
    Ok(())
}

/// Closes the overlay and hands back its frame and window list.
pub fn close() -> Option<(Frame, Vec<Win>)> {
    let overlay = OVERLAY.with(|cell| cell.borrow_mut().take())?;
    unsafe {
        // ShowWindow returns the previous visibility, not an error.
        let _ = ShowWindow(overlay.hwnd, SW_HIDE);
    }
    // The fields can't move out of a type with Drop, so swap them out.
    let mut overlay = overlay;
    let frame = std::mem::replace(&mut overlay.frame, Frame { origin: (0, 0), width: 0, height: 0, pixels: Vec::new() });
    Some((frame, std::mem::take(&mut overlay.windows)))
}

/// The full monitor under the cursor, for Enter.
pub fn monitor_under_cursor() -> Option<Rect> {
    with(|o| capture::monitor_at(&o.frame, o.cursor.0, o.cursor.1))
}

/// The color picker's pixel under the cursor, for Enter; None once a color is already copied.
pub fn color_under_cursor() -> Option<u32> {
    with(|o| if o.copied || o.copying { None } else { pixel_at(&o.frame, o.cursor) }).flatten()
}

/// The selected sample stays fixed while the accepted clipboard write is queued.
pub fn show_copying() {
    with(|o| {
        o.copying = true;
        redraw_loupe(o);
    });
}

/// Shows "Copied" in the color picker's loupe, then closes the picker.
pub fn show_copied() {
    with(|o| unsafe {
        o.copying = false;
        o.copied = true;
        redraw_loupe(o);
        // If the timer can't be set, the picker stays until Esc; it has already copied the color.
        let _ = SetTimer(Some(o.hwnd), CLOSE_TIMER, COPIED_MS, None);
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn color_copy_feedback_waits_for_clipboard_success() {
        assert_eq!(color_label(Some(0xff1234ab), false, false), "#1234AB");
        assert_eq!(color_label(Some(0xff1234ab), true, false), "Copying");
        assert_eq!(color_label(Some(0xff1234ab), false, true), "Copied");
    }

    #[test]
    fn selection_damage_includes_outline_and_clips_to_screen() {
        assert_eq!(selection_dirty(Rect { x: 0, y: 0, w: 1, h: 1 }, 100, 100), Some(Rect { x: 0, y: 0, w: 3, h: 3 }));
        assert_eq!(selection_dirty(Rect { x: 98, y: 98, w: 2, h: 2 }, 100, 100), Some(Rect { x: 96, y: 96, w: 4, h: 4 }));
    }

    // Two side by side monitors in frame pixels, with a third taller one below them.
    const LEFT: Rect = Rect { x: 0, y: 0, w: 100, h: 80 };
    const RIGHT: Rect = Rect { x: 100, y: 0, w: 120, h: 80 };
    const BELOW: Rect = Rect { x: 0, y: 80, w: 220, h: 100 };

    #[test]
    fn a_drag_stops_at_the_edge_of_the_monitor_it_started_on() {
        // Dragging right past the seam stops at the left monitor's right edge.
        assert_eq!(drag_selection((60, 10), (150, 40), LEFT), Some(Rect { x: 60, y: 10, w: 40, h: 31 }));
        // The same drag started on the right monitor, going left.
        assert_eq!(drag_selection((150, 10), (60, 40), RIGHT), Some(Rect { x: 100, y: 10, w: 51, h: 31 }));
        // Dragging down off the bottom edge and out past the left edge.
        assert_eq!(drag_selection((10, 70), (-30, 120), LEFT), Some(Rect { x: 0, y: 70, w: 11, h: 10 }));
        // Dragging from the lower monitor up across both upper ones keeps only the lower part.
        assert_eq!(drag_selection((50, 100), (150, 20), BELOW), Some(Rect { x: 50, y: 80, w: 101, h: 21 }));
    }

    #[test]
    fn leaving_the_overlay_cancels_only_after_it_was_active() {
        use windows::Win32::UI::WindowsAndMessaging::{WA_ACTIVE, WA_CLICKACTIVE};
        assert_eq!(after_activation(false, WA_INACTIVE), (false, false));
        assert_eq!(after_activation(false, WA_ACTIVE), (true, false));
        assert_eq!(after_activation(false, WA_CLICKACTIVE), (true, false));
        assert_eq!(after_activation(true, WA_INACTIVE), (false, true));
        // A second deactivation doesn't cancel twice.
        assert_eq!(after_activation(false, WA_INACTIVE), (false, false));
    }

    const SIZE: LoupeSize = LoupeSize { cell: 2, border: 1, offset: 5, label: 4, swap_back: 10 };
    const AFTER: LoupeSides = LoupeSides { right: true, below: true };
    const BEFORE: LoupeSides = LoupeSides { right: false, below: false };
    /// The loupe's bounds for a pointer, starting from the default sides.
    fn bounds_at(cursor: (i32, i32), monitor: Rect) -> Rect {
        loupe_at(cursor, monitor, SIZE, AFTER).0.bounds
    }
    // The loupe is 11 * 2 + 2 = 24 wide and 11 * 2 + 4 + 2 = 28 tall at `SIZE`.

    #[test]
    fn the_loupe_sits_below_right_and_flips_at_the_monitor_edges() {
        let monitor = Rect { x: 0, y: 0, w: 200, h: 150 };
        let loupe = loupe_at((50, 40), monitor, SIZE, AFTER).0;
        assert_eq!(loupe.bounds, Rect { x: 55, y: 45, w: 24, h: 28 });
        assert_eq!(loupe.grid, Rect { x: 56, y: 46, w: 22, h: 22 });
        assert_eq!(loupe.label, Rect { x: 56, y: 68, w: 22, h: 4 });
        // Near the bottom-right corner it flips to above and left of the pointer.
        assert_eq!(bounds_at((190, 140), monitor), Rect { x: 161, y: 107, w: 24, h: 28 });
        // On a second monitor it stays on that monitor, not the one before it.
        let right = Rect { x: 200, y: 0, w: 100, h: 150 };
        assert_eq!(bounds_at((295, 10), right).x, 266);
    }

    #[test]
    fn the_loupe_needs_extra_room_before_it_swaps_back() {
        let monitor = Rect { x: 0, y: 0, w: 200, h: 150 };
        // Room after the pointer is 200 - (pointer + 5 + 24); the loupe is before it from pointer 172 on.
        assert!(loupe_at((171, 40), monitor, SIZE, AFTER).1.right);
        assert!(!loupe_at((172, 40), monitor, SIZE, AFTER).1.right);
        // Coming back it stays before until there are `swap_back` (10) more pixels of room.
        assert!(!loupe_at((162, 40), monitor, SIZE, BEFORE).1.right);
        assert!(loupe_at((161, 40), monitor, SIZE, BEFORE).1.right);
        // The same on the vertical axis of a 120-high monitor (the loupe is 28 tall).
        let tall = Rect { x: 0, y: 0, w: 200, h: 120 };
        assert!(loupe_at((50, 87), tall, SIZE, AFTER).1.below);
        assert!(!loupe_at((50, 88), tall, SIZE, AFTER).1.below);
        assert!(!loupe_at((50, 78), tall, SIZE, BEFORE).1.below);
        assert!(loupe_at((50, 77), tall, SIZE, BEFORE).1.below);
    }

    #[test]
    fn a_loupe_with_no_room_before_either_returns_after() {
        // A 30-wide monitor fits the 24-wide loupe on neither side of a pointer at 15: it stays after.
        let narrow = Rect { x: 0, y: 0, w: 30, h: 150 };
        assert!(loupe_at((15, 40), narrow, SIZE, BEFORE).1.right);
    }

    #[test]
    fn the_loupe_label_is_the_pixels_hex_code() {
        assert_eq!(hex(0xFF12_34AB), "#1234AB");
        assert_eq!(hex(0x0000_0000), "#000000");
        assert_eq!(contrast(0xFFFF_FFFF), OPAQUE);
        assert_eq!(contrast(0xFF00_0000), WHITE);
    }

    #[test]
    fn the_loupe_magnifies_the_pixels_around_the_pointer_and_restores_cleanly() {
        let frame = Frame { origin: (0, 0), width: 60, height: 40, pixels: (0..2400).map(|p| OPAQUE | p).collect() };
        let mut target = frame.pixels.clone();
        let cursor = (10, 10);
        let loupe = loupe_at(cursor, Rect { x: 0, y: 0, w: 60, h: 40 }, SIZE, AFTER).0;
        draw_loupe(&mut target, &frame, cursor, &loupe, SIZE);
        // The top-left cell shows the pixel 5 left and 5 up of the pointer.
        let at = |x: i32, y: i32| target[(y * frame.width + x) as usize];
        assert_eq!(at(loupe.grid.x, loupe.grid.y), pixel_at(&frame, (5, 5)).unwrap());
        // The loupe's own frame is the background color.
        assert_eq!(at(loupe.bounds.x, loupe.bounds.y), LOUPE_BACKGROUND);
        restore(&mut target, &frame, loupe.bounds);
        assert_eq!(target, frame.pixels);
    }

    #[test]
    fn a_drag_inside_its_monitor_is_unchanged() {
        let start = (20, 30);
        let end = (70, 60);
        assert_eq!(drag_selection(start, end, LEFT), Some(Rect::between(start, end)));
    }

    #[test]
    fn a_selection_slid_off_its_monitor_is_empty() {
        assert_eq!(drag_selection((120, 10), (150, 40), LEFT), None);
    }

    #[test]
    fn moving_the_selection_matches_a_fresh_composite() {
        let frame =
            Frame { origin: (0, 0), width: 10, height: 6, pixels: (0..60).map(|p| 0xFF00_0000 | (p * 0x030201)).collect() };
        let mut target: Vec<_> = frame.pixels.iter().copied().map(dimmed).collect();
        let mut previous = None;
        for selection in [
            Some(Rect { x: 1, y: 1, w: 1, h: 1 }),
            Some(Rect { x: -2, y: 2, w: 6, h: 3 }),
            Some(Rect { x: 8, y: 0, w: 4, h: 8 }),
            None,
        ] {
            update_pixels(&mut target, &frame, previous, selection);
            for y in 0..frame.height {
                for x in 0..frame.width {
                    let i = (y * frame.width + x) as usize;
                    let source = frame.pixels[i];
                    let expected = if selection.is_some_and(|r| r.contains(x, y)) { source } else { dimmed(source) };
                    assert_eq!(target[i], expected, "pixel {x},{y}");
                }
            }
            // Simulate the outline, including its spill beyond a one-pixel selection.
            if let Some(r) = selection {
                let dirty = Rect { x: r.x - OUTLINE, y: r.y - OUTLINE, w: r.w + 2 * OUTLINE, h: r.h + 2 * OUTLINE };
                for y in 0..frame.height {
                    for x in 0..frame.width {
                        if dirty.contains(x, y) {
                            target[(y * frame.width + x) as usize] = 0;
                        }
                    }
                }
            }
            previous = selection;
        }
    }
}
