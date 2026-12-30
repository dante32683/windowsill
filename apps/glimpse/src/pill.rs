//! The recording pill: a small glass bar just outside the recorded area with the timer, Pause, Stop, and the
//! sound toggles. It never takes focus, so the app being recorded keeps the keyboard, and it never appears in
//! a capture, so it stays out of the video even when it has to sit inside the area.

use crate::app::{self, Event};
use crate::capture::Rect;
use crate::record::{AudioFailure, Control};
use crate::surface::{PendingPopup, graphics_device, painted_brush, solid, sprite};
use crate::tip::{Side, Tip};
use sill::palette::{Rgba, read_accent_ladder};
use sill::shape::{CONTROL_RADIUS, WINDOW_RADIUS};
use sill::smoke::SmokeTokens;
use std::{
    cell::RefCell,
    sync::{Arc, atomic::Ordering},
    time::{Duration, Instant},
};
use windows::{
    UI::Composition::{CompositionGraphicsDevice, Compositor, Desktop::DesktopWindowTarget, SpriteVisual},
    Win32::{
        Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM},
        Graphics::{
            Direct2D::{
                Common::{D2D_RECT_F, D2D1_COLOR_F},
                D2D1_DRAW_TEXT_OPTIONS_NONE, D2D1_ELLIPSE, D2D1_ROUNDED_RECT, ID2D1DeviceContext,
            },
            DirectWrite::{
                DWRITE_FACTORY_TYPE_SHARED, DWRITE_FONT_STRETCH_NORMAL, DWRITE_FONT_STYLE_NORMAL, DWRITE_FONT_WEIGHT,
                DWRITE_FONT_WEIGHT_NORMAL, DWRITE_FONT_WEIGHT_SEMI_BOLD, DWRITE_MEASURING_MODE_NATURAL,
                DWRITE_PARAGRAPH_ALIGNMENT_CENTER, DWRITE_TEXT_ALIGNMENT, DWRITE_TEXT_ALIGNMENT_CENTER,
                DWRITE_TEXT_ALIGNMENT_LEADING, DWriteCreateFactory, IDWriteFactory,
            },
            Dwm::DWMWCP_ROUND,
            Gdi::{GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromPoint},
        },
        System::WinRT::Composition::ICompositorDesktopInterop,
        UI::{
            HiDpi::GetDpiForWindow,
            Input::KeyboardAndMouse::{ReleaseCapture, SetCapture, TME_HOVER, TME_LEAVE, TRACKMOUSEEVENT, TrackMouseEvent},
            WindowsAndMessaging::*,
        },
    },
    core::{HSTRING, Interface, Result, w},
};
use windows_numerics::Vector2;

const WM_MOUSEHOVER: u32 = 0x02A1;
const WM_MOUSELEAVE: u32 = 0x02A3;
/// `TrackMouseEvent`'s "use the system hover delay".
const HOVER_DEFAULT: u32 = 0xFFFF_FFFF;

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Button {
    Pause,
    Stop,
    System,
    Mic,
}

const BUTTONS: [Button; 4] = [Button::Pause, Button::Stop, Button::System, Button::Mic];
/// Index in `BUTTONS` where the sound toggles start, after the divider.
const FIRST_SOUND_BUTTON: usize = 2;

fn released_button(pressed: &mut Option<Button>, hit: Option<Button>) -> Option<Button> {
    pressed.take().filter(|button| Some(*button) == hit)
}

// Layout, in DIPs.
const HEIGHT: f64 = 44.0;
const PAD: f64 = 6.0;
const DOT: f64 = 10.0;
const DOT_LEFT: f64 = 15.0;
const TIMER_LEFT: f64 = 32.0;
const TIMER_W: f64 = 58.0;
const BUTTON: f64 = 32.0;
const GAP: f64 = 4.0;
/// Extra room between Stop and the sound toggles, for the divider.
const GROUP_GAP: f64 = 13.0;
/// The pill's distance from the recorded area and the screen edge.
const MARGIN: f64 = 10.0;
/// Saving usually takes a moment; past this the pill says so.
const SAVING_NOTICE: Duration = Duration::from_millis(300);
const TIMER: usize = 1;
const REFRESH_MS: u32 = 200;
/// Windows' 100% scale (`USER_DEFAULT_SCREEN_DPI`): one DIP per pixel at this DPI.
const DIPS_PER_INCH: f64 = USER_DEFAULT_SCREEN_DPI as f64;
/// Stage the hidden window on its target monitor before reading that monitor's DPI.
const HIDDEN_OFFSET: i32 = 32_000;

const ICON_FONT: &str = "Segoe Fluent Icons";
/// Timer text and button glyph sizes, in DIPs.
const TIMER_TEXT: f32 = 14.0;
const GLYPH_SIZE: f32 = 16.0;
/// Space after the timer's `TIMER_W`: its text box reaches into it so "Saving" never clips, and the
/// first button starts after it.
const TIMER_SLACK: f64 = 6.0;
/// How far the divider between Stop and the sound toggles stops short of the pill's top and bottom, in DIPs.
const DIVIDER_INSET: f64 = 12.0;
const WHITE: D2D1_COLOR_F = D2D1_COLOR_F { r: 1.0, g: 1.0, b: 1.0, a: 1.0 };
/// White overlays on the glass: the divider line, and a button's press and hover lift.
const DIVIDER_ALPHA: f32 = 0.25;
const PRESSED_LIFT: f32 = 0.2;
const HOVER_LIFT: f32 = 0.12;
/// Glyph opacity while saving, or for a sound toggle whose device failed: the suite's disabled-text opacity (WinUI's
/// `TextFillColorDisabled`; `docs/design.md`, Button states).
const DISABLED_ALPHA: f32 = sill::button::TEXT_FILL_DISABLED_OPACITY as f32;
const RED: D2D1_COLOR_F = D2D1_COLOR_F { r: 1.0, g: 0.29, b: 0.29, a: 1.0 };
const GRAY: D2D1_COLOR_F = D2D1_COLOR_F { r: 0.6, g: 0.6, b: 0.6, a: 1.0 };
const ON_ACCENT: D2D1_COLOR_F = D2D1_COLOR_F { r: 0.063, g: 0.063, b: 0.063, a: 1.0 };

fn button_x(index: usize) -> f64 {
    let x = TIMER_LEFT + TIMER_W + TIMER_SLACK + index as f64 * (BUTTON + GAP);
    if index >= FIRST_SOUND_BUTTON { x + GROUP_GAP - GAP } else { x }
}

fn width() -> f64 {
    button_x(BUTTONS.len() - 1) + BUTTON + PAD
}

/// Where the pill goes: centered under the area, else above it, else inside its bottom edge (it never shows in
/// the video), always inside the work area.
pub fn place(area: Rect, work: Rect, w: i32, h: i32, margin: i32) -> (i32, i32) {
    let below = area.y + area.h + margin;
    let above = area.y - margin - h;
    let y = if below + h <= work.y + work.h {
        below
    } else if above >= work.y {
        above
    } else {
        (area.y + area.h - margin - h).clamp(work.y + margin, (work.y + work.h - margin - h).max(work.y + margin))
    };
    let x = (area.x + area.w / 2 - w / 2).clamp(work.x + margin, (work.x + work.w - margin - w).max(work.x + margin));
    (x, y)
}

/// What a click on `button` does right now, for its tooltip.
/// `record_key` is the spelling of the key that stops a recording, when the record key is on.
fn label(button: Button, s: &State, record_key: Option<&str>) -> String {
    let failure = match button {
        Button::System => s.system_failure,
        Button::Mic => s.mic_failure,
        _ => None,
    };
    if let Some(failure) = failure {
        return format!("{}. Try again", failure.message());
    }
    let action = match button {
        Button::Pause if s.paused => "Resume recording",
        Button::Pause => "Pause recording",
        Button::Stop => {
            return match record_key {
                Some(key) => format!("Stop recording ({key})"),
                None => "Stop recording".to_owned(),
            };
        }
        Button::System if s.system => "Turn off system audio",
        Button::System => "Turn on system audio",
        Button::Mic if s.mic => "Turn off microphone",
        Button::Mic => "Turn on microphone",
    };
    action.to_owned()
}

#[derive(Clone, Copy, PartialEq)]
struct State {
    seconds: u64,
    paused: bool,
    system: bool,
    mic: bool,
    system_failure: Option<AudioFailure>,
    mic_failure: Option<AudioFailure>,
    hover: Option<Button>,
    pressed: Option<Button>,
    saving: bool,
}

struct Pill {
    hwnd: HWND,
    _target: DesktopWindowTarget,
    compositor: Compositor,
    device: CompositionGraphicsDevice,
    content: SpriteVisual,
    scale: f64,
    w: f64,
    h: f64,
    accent: Rgba,
    rim: Rgba,
    control: Arc<Control>,
    hover: Option<Button>,
    pressed: Option<Button>,
    /// The button a press landed on: its tooltip stays away until the pointer leaves it, as `sill::tip::Hover::press`
    /// does; the next rest there shows the new wording (Pause becomes Resume).
    spent: Option<Button>,
    saving_since: Option<Instant>,
    drawn: Option<State>,
    /// Created with the pill and dropped with it.
    tip: Option<Tip>,
}

impl Drop for Pill {
    fn drop(&mut self) {
        // Teardown: destroying the window also ends its timer; nothing can retry either call.
        unsafe {
            let _ = KillTimer(Some(self.hwnd), TIMER);
            let _ = DestroyWindow(self.hwnd);
        }
    }
}

thread_local! {
    static PILL: RefCell<Option<Pill>> = const { RefCell::new(None) };
}

fn with<R>(f: impl FnOnce(&mut Pill) -> R) -> Option<R> {
    PILL.with(|cell| cell.try_borrow_mut().ok().and_then(|mut slot| slot.as_mut().map(f)))
}

fn color(c: Rgba, alpha: f32) -> D2D1_COLOR_F {
    D2D1_COLOR_F { r: f32::from(c.r) / 255.0, g: f32::from(c.g) / 255.0, b: f32::from(c.b) / 255.0, a: alpha }
}

fn text(
    dc: &ID2D1DeviceContext,
    factory: &IDWriteFactory,
    (font, size, weight, align): (&str, f32, DWRITE_FONT_WEIGHT, DWRITE_TEXT_ALIGNMENT),
    words: &str,
    area: D2D_RECT_F,
    paint: D2D1_COLOR_F,
) -> Result<()> {
    unsafe {
        let format = factory.CreateTextFormat(
            &HSTRING::from(font),
            None,
            weight,
            DWRITE_FONT_STYLE_NORMAL,
            DWRITE_FONT_STRETCH_NORMAL,
            size,
            w!("en-us"),
        )?;
        format.SetTextAlignment(align)?;
        format.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_CENTER)?;
        let brush = dc.CreateSolidColorBrush(&paint, None)?;
        let units: Vec<u16> = words.encode_utf16().collect();
        dc.DrawText(&units, &format, &area, &brush, D2D1_DRAW_TEXT_OPTIONS_NONE, DWRITE_MEASURING_MODE_NATURAL);
        Ok(())
    }
}

impl Pill {
    fn state(&self) -> State {
        let c = &self.control;
        let (system_failure, mic_failure) = c.audio_failures();
        State {
            seconds: c.recorded().as_secs(),
            paused: c.paused.load(Ordering::Relaxed),
            system: c.system.load(Ordering::Relaxed),
            mic: c.mic.load(Ordering::Relaxed),
            system_failure,
            mic_failure,
            hover: self.hover,
            pressed: self.pressed,
            saving: self.saving_since.is_some_and(|t| t.elapsed() >= SAVING_NOTICE),
        }
    }

    fn hit(&self, x: i32, y: i32) -> Option<Button> {
        let (x, y) = (f64::from(x) / self.scale, f64::from(y) / self.scale);
        let top = (HEIGHT - BUTTON) / 2.0;
        if self.saving_since.is_some() || y < top || y >= top + BUTTON {
            return None;
        }
        BUTTONS.iter().enumerate().find(|(i, _)| x >= button_x(*i) && x < button_x(*i) + BUTTON).map(|(_, b)| *b)
    }

    /// Asks Windows for a hover message after the system delay, if the pointer rests on a button.
    fn arm_hover(&self) {
        if self.hover.is_some() {
            let mut track = TRACKMOUSEEVENT {
                cbSize: size_of::<TRACKMOUSEEVENT>() as u32,
                dwFlags: TME_HOVER,
                hwndTrack: self.hwnd,
                dwHoverTime: HOVER_DEFAULT,
            };
            // Without it the tooltip just doesn't appear this hover.
            let _ = unsafe { TrackMouseEvent(&mut track) };
        }
    }

    fn hide_tip(&self) {
        if let Some(tip) = &self.tip {
            tip.hide();
        }
    }

    /// Shows the label of the button under the pointer, above it or below when the screen edge is in the way.
    fn show_tip(&self) {
        let (Some(tip), Some(button)) = (&self.tip, self.hover) else { return };
        let mut window = RECT::default();
        if unsafe { GetWindowRect(self.hwnd, &mut window) }.is_err() {
            return;
        }
        let index = BUTTONS.iter().position(|b| *b == button).unwrap_or(0);
        let anchor = Rect {
            x: window.left + (button_x(index) * self.scale).round() as i32,
            y: window.top + ((HEIGHT - BUTTON) / 2.0 * self.scale).round() as i32,
            w: (BUTTON * self.scale).round() as i32,
            h: (BUTTON * self.scale).round() as i32,
        };
        let whole = Rect { x: window.left, y: window.top, w: window.right - window.left, h: window.bottom - window.top };
        let words = label(button, &self.state(), crate::hook::record_key_label().as_deref());
        tip.show(&words, anchor, work_area(whole), Side::Above);
    }

    fn refresh(&mut self) {
        let state = self.state();
        if self.drawn == Some(state) {
            return;
        }
        if let Some(button) = self.hover
            && self.drawn.is_some_and(|before| label(button, &before, None) != label(button, &state, None))
        {
            self.hide_tip();
            self.arm_hover();
        }
        match self.paint(state) {
            Ok(()) => self.drawn = Some(state),
            Err(e) => app::log(&format!("pill paint: {e}")),
        }
    }

    fn paint(&self, s: State) -> Result<()> {
        let scale = self.scale as f32;
        let (accent, rim) = (self.accent, self.rim);
        let brush = painted_brush(&self.compositor, &self.device, self.w, self.h, |dc| unsafe {
            let factory: IDWriteFactory = DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED)?;
            let px = |v: f64| v as f32 * scale;
            let mid = px(HEIGHT / 2.0);
            let dot = dc.CreateSolidColorBrush(if s.paused || s.saving { &GRAY } else { &RED }, None)?;
            let r = px(DOT / 2.0);
            dc.FillEllipse(
                &D2D1_ELLIPSE { point: windows_numerics::Vector2 { X: px(DOT_LEFT), Y: mid }, radiusX: r, radiusY: r },
                &dot,
            );
            let timer =
                D2D_RECT_F { left: px(TIMER_LEFT), top: 0.0, right: px(TIMER_LEFT + TIMER_W + TIMER_SLACK), bottom: px(HEIGHT) };
            let words = if s.saving { "Saving".to_owned() } else { crate::card::clock(Duration::from_secs(s.seconds)) };
            text(
                dc,
                &factory,
                ("Segoe UI Variable Text", TIMER_TEXT * scale, DWRITE_FONT_WEIGHT_SEMI_BOLD, DWRITE_TEXT_ALIGNMENT_LEADING),
                &words,
                timer,
                WHITE,
            )?;

            let divider_x = px(button_x(FIRST_SOUND_BUTTON) - GROUP_GAP / 2.0 - GAP / 2.0);
            let line = dc.CreateSolidColorBrush(&D2D1_COLOR_F { a: DIVIDER_ALPHA, ..WHITE }, None)?;
            dc.DrawLine(
                windows_numerics::Vector2 { X: divider_x, Y: px(DIVIDER_INSET) },
                windows_numerics::Vector2 { X: divider_x, Y: px(HEIGHT - DIVIDER_INSET) },
                &line,
                scale,
                None,
            );

            let top = px((HEIGHT - BUTTON) / 2.0);
            for (i, button) in BUTTONS.iter().enumerate() {
                let rect = D2D_RECT_F { left: px(button_x(i)), top, right: px(button_x(i) + BUTTON), bottom: top + px(BUTTON) };
                let round =
                    D2D1_ROUNDED_RECT { rect, radiusX: px(f64::from(CONTROL_RADIUS)), radiusY: px(f64::from(CONTROL_RADIUS)) };
                let (on, failed) = match button {
                    Button::System => (s.system, s.system_failure.is_some()),
                    Button::Mic => (s.mic, s.mic_failure.is_some()),
                    _ => (false, false),
                };
                if on {
                    dc.FillRoundedRectangle(&round, &dc.CreateSolidColorBrush(&color(accent, 1.0), None)?);
                }
                let lift = match (s.pressed == Some(*button), s.hover == Some(*button)) {
                    (true, _) => PRESSED_LIFT,
                    (false, true) => HOVER_LIFT,
                    _ => 0.0,
                };
                if lift > 0.0 && !s.saving {
                    dc.FillRoundedRectangle(&round, &dc.CreateSolidColorBrush(&D2D1_COLOR_F { a: lift, ..WHITE }, None)?);
                }
                let glyph = match button {
                    Button::Pause if s.paused => "\u{E768}",
                    Button::Pause => "\u{E769}",
                    Button::Stop => "\u{E71A}",
                    Button::System if on => "\u{E767}",
                    Button::System => "\u{E74F}",
                    Button::Mic if on => "\u{E720}",
                    Button::Mic => "\u{EC54}",
                };
                let alpha = if s.saving || failed { DISABLED_ALPHA } else { 1.0 };
                let ink = if on { D2D1_COLOR_F { a: alpha, ..ON_ACCENT } } else { D2D1_COLOR_F { a: alpha, ..WHITE } };
                text(
                    dc,
                    &factory,
                    (ICON_FONT, GLYPH_SIZE * scale, DWRITE_FONT_WEIGHT_NORMAL, DWRITE_TEXT_ALIGNMENT_CENTER),
                    glyph,
                    rect,
                    ink,
                )?;
            }
            let half = 0.5 * scale;
            let edge = D2D1_ROUNDED_RECT {
                rect: D2D_RECT_F { left: half, top: half, right: self.w as f32 - half, bottom: self.h as f32 - half },
                radiusX: px(f64::from(WINDOW_RADIUS)) - half,
                radiusY: px(f64::from(WINDOW_RADIUS)) - half,
            };
            dc.DrawRoundedRectangle(&edge, &dc.CreateSolidColorBrush(&color(rim, rim.a as f32), None)?, scale, None);
            Ok(())
        })?;
        self.content.SetBrush(&brush)
    }
}

unsafe extern "system" fn proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    let point = || (i32::from(lparam.0 as i16), i32::from((lparam.0 >> 16) as i16));
    match msg {
        WM_NCCALCSIZE if wparam.0 != 0 => LRESULT(0),
        WM_NCHITTEST => LRESULT(HTCLIENT as isize),
        WM_MOUSEACTIVATE => LRESULT(MA_NOACTIVATE as isize),
        WM_MOUSEMOVE => {
            let at = point();
            with(|p| {
                let before = p.hover;
                if before.is_none() {
                    let mut track = TRACKMOUSEEVENT {
                        cbSize: size_of::<TRACKMOUSEEVENT>() as u32,
                        dwFlags: TME_LEAVE,
                        hwndTrack: hwnd,
                        dwHoverTime: 0,
                    };
                    // Without it the hover only lingers until the pointer next crosses the pill.
                    let _ = unsafe { TrackMouseEvent(&mut track) };
                }
                p.hover = p.hit(at.0, at.1);
                if p.spent.is_some() && p.spent != p.hover {
                    p.spent = None;
                }
                if p.hover != before {
                    p.hide_tip();
                    p.arm_hover();
                }
                p.refresh();
            });
            LRESULT(0)
        }
        WM_MOUSEHOVER => {
            with(|p| {
                if p.pressed.is_none() && p.spent.is_none() {
                    p.show_tip();
                }
            });
            LRESULT(0)
        }
        WM_MOUSELEAVE => {
            with(|p| {
                p.hover = None;
                p.spent = None;
                p.hide_tip();
                p.refresh();
            });
            LRESULT(0)
        }
        WM_LBUTTONDOWN => {
            let at = point();
            with(|p| {
                p.hide_tip();
                p.pressed = p.hit(at.0, at.1);
                p.spent = p.pressed;
                if p.pressed.is_some() {
                    unsafe { SetCapture(hwnd) };
                }
                p.refresh();
            });
            LRESULT(0)
        }
        WM_LBUTTONUP => {
            let at = point();
            with(|p| {
                let hit = p.hit(at.0, at.1);
                let clicked = released_button(&mut p.pressed, hit);
                // Fails only if capture was already lost, which WM_CAPTURECHANGED handles.
                let _ = unsafe { ReleaseCapture() };
                if let Some(button) = clicked {
                    app::push(Event::Pill(button));
                }
                // No new hover is armed: the press spent this button's tooltip until the pointer leaves it.
                p.refresh();
            });
            LRESULT(0)
        }
        WM_CAPTURECHANGED | WM_CANCELMODE => {
            with(|p| {
                p.pressed = None;
                p.hide_tip();
                p.refresh();
            });
            if msg == WM_CANCELMODE {
                // Fails only if nothing held capture.
                let _ = unsafe { ReleaseCapture() };
            }
            LRESULT(0)
        }
        WM_TIMER => {
            with(Pill::refresh);
            LRESULT(0)
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

fn work_area(at: Rect) -> Rect {
    let (x, y) = at.center();
    let monitor = unsafe { MonitorFromPoint(POINT { x, y }, MONITOR_DEFAULTTONEAREST) };
    let mut info = MONITORINFO { cbSize: size_of::<MONITORINFO>() as u32, ..Default::default() };
    if unsafe { GetMonitorInfoW(monitor, &mut info) }.as_bool() {
        let r = info.rcWork;
        return Rect { x: r.left, y: r.top, w: r.right - r.left, h: r.bottom - r.top };
    }
    at
}

/// Shows the pill beside `area` (screen pixels) once its first frame is ready.
pub fn open(area: Rect, control: Arc<Control>) -> Result<()> {
    close();
    let pending = PendingPopup(crate::surface::create_popup(w!("GlimpsePill"), Some(proc), DWMWCP_ROUND)?);
    let hwnd = pending.0;
    // GLIMPSE_TEST_VISIBLE lets screen captures see the pill and its tooltip, as it does the card.
    if std::env::var_os("GLIMPSE_TEST_VISIBLE").is_none() {
        unsafe { SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE) }?;
    }
    let work = work_area(area);
    // The pill shows on the area's monitor, so it takes that monitor's scale. If staging fails, the DPI read
    // below is the primary monitor's, and the pill is only sized for the wrong scale.
    let _ = unsafe { SetWindowPos(hwnd, None, work.x - HIDDEN_OFFSET, work.y, 1, 1, SWP_NOACTIVATE | SWP_NOZORDER) };
    let scale = f64::from(unsafe { GetDpiForWindow(hwnd) }) / DIPS_PER_INCH;
    let (w, h) = ((width() * scale).round(), (HEIGHT * scale).round());
    let (x, y) = place(area, work, w as i32, h as i32, (MARGIN * scale).round() as i32);

    // The accent still marks the pill's emphasis; the glass itself is neutral.
    let accents = read_accent_ladder()?;
    let smoke = SmokeTokens::NEUTRAL;
    let compositor = Compositor::new()?;
    let interop = compositor.cast::<ICompositorDesktopInterop>()?;
    // The hidden popup remains owned by pending until Pill takes it below.
    let target: DesktopWindowTarget = unsafe { interop.CreateDesktopWindowTarget(hwnd, false) }?;
    let root = compositor.CreateContainerVisual()?;
    root.SetSize(Vector2 { X: w as f32, Y: h as f32 })?;
    target.SetRoot(&root)?;
    let device = graphics_device(&compositor)?;
    let surface = sill::glass::glass_brush(&compositor, &solid(&compositor, smoke.tint)?)?;
    sprite(&compositor, &root, &surface, w, h)?;
    let content = sprite(&compositor, &root, &solid(&compositor, Rgba { r: 0, g: 0, b: 0, a: 0.0 })?, w, h)?;
    let tip = Tip::new(scale, &compositor, &device).map_err(|e| app::log(&format!("pill tooltip: {e}"))).ok();
    let mut pill = Pill {
        hwnd: pending.release(),
        _target: target,
        compositor: compositor.clone(),
        device,
        content,
        scale,
        w,
        h,
        accent: accents.light2,
        rim: smoke.rim,
        control,
        hover: None,
        pressed: None,
        spent: None,
        saving_since: None,
        drawn: None,
        tip,
    };
    pill.refresh();
    unsafe { SetTimer(Some(hwnd), TIMER, REFRESH_MS, None) };
    PILL.with(|cell| *cell.borrow_mut() = Some(pill));

    // Placed and shown only once the compositor has the first frame, so it never appears blank.
    let handle = hwnd.0 as isize;
    let (w, h) = (w as i32, h as i32);
    let show = move || {
        let hwnd = HWND(handle as *mut _);
        if is_current(handle) {
            // If Windows refuses, the pill stays hidden; recording goes on and the record key still stops it.
            let _ = unsafe { SetWindowPos(hwnd, Some(HWND_TOPMOST), x, y, w, h, SWP_NOACTIVATE | SWP_SHOWWINDOW) };
        }
    };
    sill::commit::after(&compositor, move |commit| {
        if let Some(line) = commit.note("recording pill") {
            app::log(&line);
        }
        show();
    });
    Ok(())
}

fn is_current(handle: isize) -> bool {
    PILL.with(|cell| cell.try_borrow().is_ok_and(|p| p.as_ref().is_some_and(|p| p.hwnd.0 as isize == handle)))
}

/// Repaints after a toggle changed, so the click shows at once.
pub fn refresh() {
    with(Pill::refresh);
}

/// The recording is being finished: the buttons stop responding, and "Saving" shows if it takes a moment.
pub fn saving() {
    with(|p| {
        p.saving_since.get_or_insert_with(Instant::now);
        p.hover = None;
        p.pressed = None;
        p.hide_tip();
        p.refresh();
    });
}

pub fn close() {
    let pill = PILL.with(|cell| cell.borrow_mut().take());
    drop(pill);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cancelled_press_cannot_click_on_release() {
        let mut pressed = Some(Button::Stop);
        assert_eq!(released_button(&mut pressed, Some(Button::Pause)), None);
        assert_eq!(pressed, None);
        assert_eq!(released_button(&mut pressed, Some(Button::Stop)), None);
        pressed = Some(Button::Pause);
        assert_eq!(released_button(&mut pressed, Some(Button::Pause)), Some(Button::Pause));
        assert_eq!(released_button(&mut pressed, Some(Button::Pause)), None);
    }

    const WORK: Rect = Rect { x: 0, y: 0, w: 1920, h: 1150 };

    #[test]
    fn sits_below_then_above_then_inside() {
        let area = Rect { x: 100, y: 100, w: 400, h: 300 };
        assert_eq!(place(area, WORK, 255, 44, 10), (173, 410));
        let low = Rect { x: 100, y: 800, w: 400, h: 340 };
        assert_eq!(place(low, WORK, 255, 44, 10), (173, 746));
        let full = Rect { x: 0, y: 0, w: 1920, h: 1200 };
        assert_eq!(place(full, WORK, 255, 44, 10), (833, 1096));
    }

    #[test]
    fn stays_inside_the_work_area_sideways() {
        let edge = Rect { x: 0, y: 100, w: 50, h: 50 };
        assert_eq!(place(edge, WORK, 255, 44, 10).0, 10);
        let right = Rect { x: 1900, y: 100, w: 20, h: 50 };
        assert_eq!(place(right, WORK, 255, 44, 10).0, 1655);
    }

    fn state() -> State {
        State {
            seconds: 0,
            paused: false,
            system: false,
            mic: false,
            system_failure: None,
            mic_failure: None,
            hover: None,
            pressed: None,
            saving: false,
        }
    }

    #[test]
    fn labels_say_what_a_click_does_now() {
        let on = State { paused: true, system: true, mic: true, ..state() };
        let key = Some("Win+Shift+R");
        assert_eq!(label(Button::Pause, &state(), key), "Pause recording");
        assert_eq!(label(Button::Pause, &on, key), "Resume recording");
        assert_eq!(label(Button::Stop, &on, key), "Stop recording (Win+Shift+R)");
        assert_eq!(label(Button::Stop, &on, Some("F9")), "Stop recording (F9)");
        assert_eq!(label(Button::Stop, &on, None), "Stop recording");
        assert_eq!(label(Button::System, &state(), key), "Turn on system audio");
        assert_eq!(label(Button::System, &on, key), "Turn off system audio");
        assert_eq!(label(Button::Mic, &state(), key), "Turn on microphone");
        assert_eq!(label(Button::Mic, &on, key), "Turn off microphone");
    }

    #[test]
    fn buttons_fit_inside_the_pill() {
        assert!(button_x(0) > TIMER_LEFT + TIMER_W);
        assert!(button_x(3) + BUTTON < width());
    }
}
