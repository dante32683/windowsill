//! Real pointer movement versus the WM_MOUSEMOVE that Windows synthesizes when a
//! window moves, resizes, or changes z-order under a still pointer. Animating a
//! window's position produces one of these every frame, so treating them as the
//! user moving the mouse wakes extra frames and flashes pointer-driven UI.

use std::cell::Cell;
use windows::Win32::{
    Foundation::POINT,
    UI::WindowsAndMessaging::{GetCursorPos, GetMessagePos},
};

thread_local!(static LAST: Cell<Option<(i32, i32)>> = const { Cell::new(None) });

/// Call while handling WM_MOUSEMOVE. Returns whether the pointer's screen position
/// changed since the previous WM_MOUSEMOVE on this thread; false means Windows
/// synthesized the move. Client coordinates can't tell, since they change as the
/// window itself moves.
pub fn moved() -> bool {
    // GetMessagePos packs the current message's screen position as two signed 16-bit values.
    let pos = unsafe { GetMessagePos() };
    let point = (
        i32::from(pos as u16 as i16),
        i32::from((pos >> 16) as u16 as i16),
    );
    LAST.with(|last| last.replace(Some(point)) != Some(point))
}

/// Call on the window's thread when a window appears under the pointer (a panel or popup showing). `moved`
/// compares against the last WM_MOUSEMOVE this thread saw, which may be from the window's previous showing, or
/// none at all; the pointer has usually moved since, so the move Windows synthesizes for the new window would read
/// as the user moving the mouse and light the row under a still pointer (2026-11-15: Stash's Enter pasted the
/// image under the pointer instead of the newest entry). Seeding the current position makes that move read as
/// still.
pub fn settle() {
    let mut point = POINT::default();
    // SAFETY: a stack-owned POINT for the call to fill.
    if unsafe { GetCursorPos(&mut point) }.is_ok() {
        LAST.with(|last| last.set(Some((point.x, point.y))));
    }
}
