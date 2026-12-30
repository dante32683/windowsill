//! Space presses Peep couldn't keep up with. Each press toggles the preview, so on a loaded machine a burst of
//! presses used to replay as a fast run of opens and closes once the window thread caught up (seen 2026-11-16).
//! A backlog of presses on the same list now acts once for each odd count and not at all for an even one: the
//! card ends where the presses left it, without showing the steps between.

use super::{Event, WM_HOOK, log, push};
use std::collections::VecDeque;
use windows::Win32::{
    Foundation::{HWND, LPARAM, WPARAM},
    UI::WindowsAndMessaging::{MSG, PM_REMOVE, PeekMessageW},
};

/// The event a `WM_HOOK` message carries: a zero list means Escape (`hook::start`).
pub(super) fn hook_event(wparam: WPARAM, lparam: LPARAM) -> Event {
    if lparam.0 == 0 { Event::Escape } else { Event::Space { window: HWND(wparam.0 as *mut _), list: HWND(lparam.0 as *mut _) } }
}

/// Queues every `WM_HOOK` message still waiting for `host`, in order, so a burst reaches the event queue together
/// and [`pop`] can see it whole.
pub(super) fn take_waiting(host: HWND) {
    let mut msg = MSG::default();
    // SAFETY: the host window is this thread's own; `msg` is a stack MSG the call fills.
    while unsafe { PeekMessageW(&mut msg, Some(host), WM_HOOK, WM_HOOK, PM_REMOVE) }.as_bool() {
        push(hook_event(msg.wParam, msg.lParam));
    }
}

/// The next event, with a run of Space presses on the same list at the front folded to its parity.
pub(super) fn pop(queue: &mut VecDeque<Event>) -> Option<Event> {
    let first = queue.pop_front()?;
    let Event::Space { window, list } = first else { return Some(first) };
    let mut presses = 1;
    while matches!(queue.front(), Some(Event::Space { window: w, list: l }) if *w == window && *l == list) {
        queue.pop_front();
        presses += 1;
    }
    if presses > 1 {
        log(&format!("space: {presses} presses arrived together; acting on their parity"));
    }
    if presses % 2 == 1 { Some(Event::Space { window, list }) } else { pop(queue) }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn space(list: isize) -> Event {
        Event::Space { window: HWND(std::ptr::dangling_mut()), list: HWND(list as *mut _) }
    }

    fn is_space(event: &Option<Event>, list: isize) -> bool {
        matches!(event, Some(Event::Space { list: l, .. }) if l.0 as isize == list)
    }

    #[test]
    fn an_odd_burst_acts_once_and_an_even_one_not_at_all() {
        let mut queue = VecDeque::from([space(2), space(2), space(2), Event::Escape]);
        assert!(is_space(&pop(&mut queue), 2));
        assert!(matches!(pop(&mut queue), Some(Event::Escape)));
        let mut queue = VecDeque::from([space(2), space(2), Event::Escape]);
        assert!(matches!(pop(&mut queue), Some(Event::Escape)));
        assert!(pop(&mut queue).is_none());
    }

    #[test]
    fn presses_on_another_list_or_after_another_event_stay_apart() {
        let mut queue = VecDeque::from([space(2), space(3), Event::Escape, space(2)]);
        assert!(is_space(&pop(&mut queue), 2));
        assert!(is_space(&pop(&mut queue), 3));
        assert!(matches!(pop(&mut queue), Some(Event::Escape)));
        assert!(is_space(&pop(&mut queue), 2));
    }
}
