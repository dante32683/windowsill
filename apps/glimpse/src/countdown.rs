//! The capture timer: "Capture in 3 s" and "Capture in 10 s" in the tray, and the timer key (Ctrl+Print Screen by
//! default) for 3 s. A small glass tip beside the pointer counts down ("Capture in 3"), following it so a menu can
//! be opened meanwhile, and at zero the normal screenshot starts: the screen freezes first (`capture::grab`), so the
//! open menu is in the frozen frame, and the area picker opens over it. The tip is excluded from capture like every
//! Glimpse tooltip (`tip.rs`), so it is never in the shot.
//!
//! The timer key or a tray item pressed again while counting stops the countdown; the screenshot key captures at
//! once (`App::start_capture` calls [`cancel`]). While it runs, the host's loop calls [`frame`] once per display
//! refresh (`sill::motion::wait_for_refresh`, as for a moving card), so the tip keeps up with the pointer; a Win32 timer
//! comes on the system's 15.6 ms clock, and the 33 ms one this used moved the tip only every 31 to 47 ms, which read
//! as choppy. A frame where the pointer and the number are unchanged does nothing, and one where only the pointer
//! moved just moves the tip's window; the label is drawn again only when the number changes. Once the countdown
//! ends, the loop waits for messages again.

use crate::{
    app::{self, Event},
    capture::Rect,
    tip::{Side, Tip},
};
use std::{
    cell::RefCell,
    time::{Duration, Instant},
};
use windows::{
    UI::Composition::{CompositionGraphicsDevice, Compositor},
    Win32::{
        Foundation::{HWND, POINT},
        Graphics::Gdi::{GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromPoint},
        UI::{
            HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI},
            WindowsAndMessaging::{GetCursorPos, USER_DEFAULT_SCREEN_DPI},
        },
    },
};

/// The hook's wParam for the timer key (`app::WM_CAPTURE`; 0 is the screenshot, `RECORD` 1, `COLOR` 2).
pub const TIMER: usize = 3;
/// The timer key's delay, and the tray's two choices (chosen 2026-11-15).
pub const KEY_SECONDS: u32 = 3;
pub const TRAY_SECONDS: [u32; 2] = [3, 10];
/// The pointer's box the tip sits below, in pixels at 100% scale: about a pointer's size, so the tip clears the arrow.
const POINTER_BOX: f64 = 24.0;

struct Running {
    ends: Instant,
    /// None when the tip couldn't be made: the countdown still runs, unseen.
    tip: Option<CountdownTip>,
    /// The seconds and pointer position the tip last showed, so it moves only when one changes.
    shown: Option<Shown>,
}

/// What the tip last showed.
#[derive(Clone, Copy, PartialEq)]
struct Shown {
    seconds: u64,
    x: i32,
    y: i32,
}

/// What a frame does to the tip: nothing, move it, or draw it again with a new number.
#[derive(Debug, PartialEq)]
enum Update {
    None,
    Move,
    Redraw,
}

fn update(before: Option<Shown>, now: Shown) -> Update {
    match before {
        Some(before) if before == now => Update::None,
        Some(before) if before.seconds == now.seconds => Update::Move,
        _ => Update::Redraw,
    }
}

struct CountdownTip {
    tip: Tip,
    /// The tip draws through these; kept alive for its lifetime.
    _compositor: Compositor,
    _device: CompositionGraphicsDevice,
}

thread_local! {
    static RUNNING: RefCell<Option<Running>> = const { RefCell::new(None) };
}

/// Starts a countdown of `seconds`, or stops the one under way.
pub fn toggle(host: HWND, seconds: u32) {
    if cancel() {
        app::log("capture timer: stopped");
        return;
    }
    let tip = make_tip()
        .map_err(|e| {
            app::log(&format!("capture timer: no tip ({e})"));
            crate::tray::notify(host, "Couldn't show the countdown. The screenshot will still be taken on time");
        })
        .ok();
    let ends = Instant::now() + Duration::from_secs(u64::from(seconds));
    RUNNING.with(|running| *running.borrow_mut() = Some(Running { ends, tip, shown: None }));
    app::log(&format!("capture timer: {seconds} s"));
    follow();
}

fn make_tip() -> windows::core::Result<CountdownTip> {
    let compositor = Compositor::new()?;
    let device = crate::surface::graphics_device(&compositor)?;
    let tip = Tip::new(scale_at_cursor(), &compositor, &device)?;
    Ok(CountdownTip { tip, _compositor: compositor, _device: device })
}

/// Whether a countdown is under way (Glimpse isn't idle while one is).
pub fn is_running() -> bool {
    RUNNING.with(|running| running.borrow().is_some())
}

/// Stops a countdown under way. True if one was.
pub fn cancel() -> bool {
    let Some(running) = RUNNING.with(|running| running.borrow_mut().take()) else {
        return false;
    };
    if let Some(drawn) = &running.tip {
        drawn.tip.hide();
    }
    true
}

/// One display frame of a countdown: at zero it ends and starts the capture, otherwise the tip follows the pointer.
/// True while a countdown is still under way, so the host's loop waits for the next frame rather than a message.
pub fn frame() -> bool {
    let Some(ends) = RUNNING.with(|running| running.borrow().as_ref().map(|r| r.ends)) else {
        return false;
    };
    if Instant::now() >= ends {
        cancel();
        app::push(Event::Capture);
        return false;
    }
    follow();
    true
}

/// The whole seconds still to wait, rounded up: 3, 2, 1.
fn seconds_left(now: Instant, ends: Instant) -> u64 {
    ends.saturating_duration_since(now).as_millis().div_ceil(1000) as u64
}

fn label(seconds: u64) -> String {
    format!("Capture in {seconds}")
}

/// The name of a timed capture: the tray's item and the shortcut card's row for the timer key ("Capture in 3 s"), one
/// wording for both (cohesion rule 10).
pub fn action_label(seconds: u32) -> String {
    format!("Capture in {seconds} s")
}

/// Moves the tip under the pointer and updates its number.
fn follow() {
    RUNNING.with(|running| {
        let mut running = running.borrow_mut();
        let Some(running) = running.as_mut() else { return };
        let Some(drawn) = &running.tip else { return };
        let mut pt = POINT::default();
        // SAFETY: the out-pointer is a local.
        if unsafe { GetCursorPos(&mut pt) }.is_err() {
            return;
        }
        let now = Shown { seconds: seconds_left(Instant::now(), running.ends), x: pt.x, y: pt.y };
        let change = update(running.shown, now);
        if change == Update::None {
            return;
        }
        running.shown = Some(now);
        let size = (POINTER_BOX * scale_at(pt)).round() as i32;
        let anchor = Rect { x: pt.x, y: pt.y, w: size, h: size };
        if change == Update::Move {
            drawn.tip.move_to(anchor, work_area(pt), Side::Below);
        } else {
            drawn.tip.show(&label(now.seconds), anchor, work_area(pt), Side::Below);
        }
    });
}

fn scale_at_cursor() -> f64 {
    let mut pt = POINT::default();
    // SAFETY: the out-pointer is a local.
    let _ = unsafe { GetCursorPos(&mut pt) };
    scale_at(pt)
}

/// The DPI scale of the monitor at `pt` (1.0 at 100%).
fn scale_at(pt: POINT) -> f64 {
    let (mut x, mut y) = (USER_DEFAULT_SCREEN_DPI, USER_DEFAULT_SCREEN_DPI);
    // SAFETY: a monitor handle from the system and two locals.
    unsafe {
        let monitor = MonitorFromPoint(pt, MONITOR_DEFAULTTONEAREST);
        if GetDpiForMonitor(monitor, MDT_EFFECTIVE_DPI, &mut x, &mut y).is_err() {
            return 1.0;
        }
    }
    f64::from(x) / f64::from(USER_DEFAULT_SCREEN_DPI)
}

fn work_area(pt: POINT) -> Rect {
    let mut info = MONITORINFO { cbSize: size_of::<MONITORINFO>() as u32, ..Default::default() };
    // SAFETY: a monitor handle from the system and a sized local.
    let found = unsafe { GetMonitorInfoW(MonitorFromPoint(pt, MONITOR_DEFAULTTONEAREST), &mut info) }.as_bool();
    let r = info.rcWork;
    if found {
        Rect { x: r.left, y: r.top, w: r.right - r.left, h: r.bottom - r.top }
    } else {
        Rect { x: pt.x, y: pt.y, w: 1, h: 1 }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_count_rounds_up_to_whole_seconds() {
        let now = Instant::now();
        assert_eq!(seconds_left(now, now + Duration::from_millis(3000)), 3);
        assert_eq!(seconds_left(now, now + Duration::from_millis(2001)), 3);
        assert_eq!(seconds_left(now, now + Duration::from_millis(2000)), 2);
        assert_eq!(seconds_left(now, now + Duration::from_millis(1)), 1);
        assert_eq!(seconds_left(now + Duration::from_millis(5), now), 0);
        assert_eq!(label(3), "Capture in 3");
        assert_eq!(action_label(10), "Capture in 10 s");
    }

    #[test]
    fn a_frame_moves_the_tip_and_draws_it_again_only_for_a_new_number() {
        let at = |seconds, x, y| Shown { seconds, x, y };
        assert_eq!(update(None, at(3, 10, 10)), Update::Redraw);
        assert_eq!(update(Some(at(3, 10, 10)), at(3, 10, 10)), Update::None);
        assert_eq!(update(Some(at(3, 10, 10)), at(3, 11, 10)), Update::Move);
        assert_eq!(update(Some(at(3, 10, 10)), at(2, 10, 10)), Update::Redraw);
        assert_eq!(update(Some(at(3, 10, 10)), at(2, 40, 30)), Update::Redraw);
    }
}
