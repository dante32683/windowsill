//! Waking an app's message loop when a callback queues work for it.
//!
//! The apps queue events from window procedures, WinEvent callbacks, and low-level hooks, then drain the queue after
//! `GetMessageW` returns. Windows calls those for sent messages and out-of-context events from inside `GetMessageW`
//! without it returning, so an idle app left the event waiting for some unrelated posted message: Peep's foreground
//! event for an admin app's file dialog sat unhandled until another window came to the front (2026-11-12). Scout's
//! `WindowState::push` solves the same with a posted `WM_DRAIN`.

use windows::Win32::{
    Foundation::{LPARAM, WPARAM},
    System::Threading::GetCurrentThreadId,
    UI::WindowsAndMessaging::{PostThreadMessageW, WM_NULL},
};

/// Makes this thread's `GetMessageW` or `MsgWaitForMultipleObjects` return so the loop drains its queue. Call it
/// when an event lands in an empty queue. The posted `WM_NULL` has no window, so dispatching it does nothing.
pub fn wake() {
    // SAFETY: posting a message with no pointers to the calling thread's own queue.
    // A full queue (10,000 messages) is the only failure, and that loop is already awake.
    let _ = unsafe { PostThreadMessageW(GetCurrentThreadId(), WM_NULL, WPARAM(0), LPARAM(0)) };
}
