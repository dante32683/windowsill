//! Closing the panel when the user goes elsewhere. The panel never takes focus, so it gets no `WM_ACTIVATE` when a
//! click or Alt+Tab moves on; two out-of-context WinEvent hooks on the UI thread say so instead. Both skip this
//! process's own windows, so the panel's menus and dialogs (which do take focus) never trip them.
//!
//! - `EVENT_SYSTEM_FOREGROUND` for every process: any window other than the target coming to the front (Alt+Tab, a
//!   click on another window or the desktop, Start).
//! - `EVENT_OBJECT_FOCUS` for the target's process: focus moving inside the target (a click on Explorer's file list
//!   while a rename box was open) invalidates the paste's caret. Only focus reaching a different window control than
//!   the one focused at open counts, and not a move from the target's own top-level window into one of its child
//!   windows. Stash's caret lookup wakes Chromium's accessibility (Chrome, Edge, Electron): it announces the focus it
//!   already had on objects inside its one window, and it creates its page window (`Chrome_RenderWidgetHostHWND`)
//!   on the spot and moves focus there from the frame. Both closed the panel before it showed (seen 2026-11-14 in
//!   Chrome smoke runs).
//! - A low-level mouse hook on a thread of its own: a button press on any window outside this process closes the
//!   panel, which covers the click inside the target that neither event reports (seen 2026-11-14: a click
//!   elsewhere in an admin window left the panel up). Its own thread, so a busy UI thread never stalls the pointer
//!   or misses `LowLevelHooksTimeout`; it lets every event through and only posts `hook::post_close`.
//!
//! The callbacks run on the UI thread through its message loop and queue `Input::Deactivated`, which an already
//! closed panel ignores.

use crate::app::{self, Input};
use std::sync::{
    atomic::{AtomicIsize, Ordering},
    mpsc,
};
use windows::Win32::{
    Foundation::{HWND, LPARAM, LRESULT, WPARAM},
    System::Threading::{GetCurrentProcessId, GetCurrentThreadId},
    UI::{
        Accessibility::{HWINEVENTHOOK, SetWinEventHook, UnhookWinEvent},
        WindowsAndMessaging::{
            CallNextHookEx, EVENT_OBJECT_FOCUS, EVENT_SYSTEM_FOREGROUND, GA_ROOT, GUITHREADINFO, GetAncestor, GetClassNameW,
            GetGUIThreadInfo, GetMessageW, GetWindowThreadProcessId, HC_ACTION, MSG, MSLLHOOKSTRUCT, PM_NOREMOVE, PeekMessageW,
            PostThreadMessageW, SetWindowsHookExW, UnhookWindowsHookEx, WH_MOUSE_LL, WINEVENT_OUTOFCONTEXT,
            WINEVENT_SKIPOWNPROCESS, WM_LBUTTONDOWN, WM_MBUTTONDOWN, WM_QUIT, WM_RBUTTONDOWN, WM_XBUTTONDOWN, WindowFromPoint,
        },
    },
};

/// The window Win+V was pressed in, as an `isize`; 0 when the panel has no target.
static TARGET: AtomicIsize = AtomicIsize::new(0);

/// The target thread's focused window control at open, as an `isize`; 0 when it couldn't be read, so any focus event
/// closes the panel.
static FOCUS: AtomicIsize = AtomicIsize::new(0);

/// Whether a focus event on `event_hwnd` (whose top-level window is `event_root`) means focus left the control the
/// panel was opened over. Focus leaving the target's own top-level window for a window inside it doesn't count.
fn focus_moved(event_hwnd: isize, event_root: isize, focus_at_open: isize, target: isize) -> bool {
    if focus_at_open == 0 {
        return true;
    }
    if event_hwnd == focus_at_open {
        return false;
    }
    !(focus_at_open == target && event_root == target)
}

/// Whether a window coming to the front means the user left the target. The target itself coming to the front (it
/// already is, or the panel just handed focus back) does not.
fn leaves_target(root_of_foreground: isize, target: isize) -> bool {
    root_of_foreground != target
}

unsafe extern "system" fn on_foreground(_: HWINEVENTHOOK, _: u32, hwnd: HWND, _: i32, _: i32, _: u32, _: u32) {
    let root = unsafe { GetAncestor(hwnd, GA_ROOT) };
    let root = if root.is_invalid() { hwnd } else { root };
    if leaves_target(root.0 as isize, TARGET.load(Ordering::Relaxed)) {
        app::log(&format!("closing: {:#x} came to the front", root.0 as isize));
        app::push(app::Event::Panel(Input::Deactivated));
    }
}

unsafe extern "system" fn on_focus(_: HWINEVENTHOOK, _: u32, hwnd: HWND, _: i32, _: i32, _: u32, _: u32) {
    let focus_at_open = FOCUS.load(Ordering::Relaxed);
    let root = unsafe { GetAncestor(hwnd, GA_ROOT) };
    let (event, root) = (hwnd.0 as isize, root.0 as isize);
    if !focus_moved(event, root, focus_at_open, TARGET.load(Ordering::Relaxed)) {
        if event != focus_at_open {
            // Focus went from the frame into its own child window: that child is now the control to watch.
            FOCUS.store(event, Ordering::Relaxed);
        }
        return;
    }
    let from = HWND(focus_at_open as *mut _);
    app::log(&format!("closing: focus moved in the target from {} to {}", describe(from), describe(hwnd)));
    app::push(app::Event::Panel(Input::Deactivated));
}

unsafe extern "system" fn on_mouse(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    let press = matches!(wparam.0 as u32, WM_LBUTTONDOWN | WM_RBUTTONDOWN | WM_MBUTTONDOWN | WM_XBUTTONDOWN);
    if code == HC_ACTION as i32 && press {
        // SAFETY: for HC_ACTION, Windows passes a valid MSLLHOOKSTRUCT for the duration of the call.
        let point = unsafe { (*(lparam.0 as *const MSLLHOOKSTRUCT)).pt };
        let mut pid = 0;
        // SAFETY: plain window lookups; a point over no window gives a null handle and pid 0, which closes the panel.
        unsafe { GetWindowThreadProcessId(WindowFromPoint(point), Some(&mut pid)) };
        if pid != unsafe { GetCurrentProcessId() } {
            crate::hook::post_close();
        }
    }
    unsafe { CallNextHookEx(None, code, wparam, lparam) }
}

/// Runs the mouse hook on a thread of its own until `WM_QUIT`; returns that thread's id, or None when Windows refused
/// the hook (the panel then closes only by the two events).
fn start_mouse_watch() -> Option<u32> {
    let (sender, receiver) = mpsc::channel();
    std::thread::spawn(move || {
        // SAFETY: the hook is removed on this thread before it ends; the message loop only waits for WM_QUIT.
        unsafe {
            let mut msg = MSG::default();
            // Creates this thread's message queue, so a WM_QUIT posted as soon as the id is known isn't lost.
            let _ = PeekMessageW(&mut msg, None, 0, 0, PM_NOREMOVE);
            let Ok(hook) = SetWindowsHookExW(WH_MOUSE_LL, Some(on_mouse), None, 0) else {
                let _ = sender.send(None);
                return;
            };
            let _ = sender.send(Some(GetCurrentThreadId()));
            while GetMessageW(&mut msg, None, 0, 0).as_bool() {}
            let _ = UnhookWindowsHookEx(hook);
        }
    });
    receiver.recv().ok().flatten()
}

/// The two event hooks and the mouse hook's thread, all removed when dropped.
pub struct Dismiss {
    hooks: Vec<HWINEVENTHOOK>,
    mouse_thread: Option<u32>,
}

impl Dismiss {
    /// Watches for the user leaving `target` (invalid when the panel has none, so only a foreground change counts).
    pub fn start(target: HWND) -> Self {
        TARGET.store(target.0 as isize, Ordering::Relaxed);
        FOCUS.store(focused_control(target).0 as isize, Ordering::Relaxed);
        let flags = WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS;
        let mut hooks = Vec::new();
        // SAFETY: the callbacks are free functions that only read an atomic and queue an event.
        unsafe {
            hooks.push(SetWinEventHook(EVENT_SYSTEM_FOREGROUND, EVENT_SYSTEM_FOREGROUND, None, Some(on_foreground), 0, 0, flags));
            if !target.is_invalid() {
                let mut pid = 0;
                GetWindowThreadProcessId(target, Some(&mut pid));
                if pid != 0 {
                    hooks.push(SetWinEventHook(EVENT_OBJECT_FOCUS, EVENT_OBJECT_FOCUS, None, Some(on_focus), pid, 0, flags));
                }
            }
        }
        // A hook Windows refused is a null handle; without it that way of closing is simply missing.
        hooks.retain(|hook| !hook.is_invalid());
        let mouse_thread = start_mouse_watch();
        if mouse_thread.is_none() {
            app::log("Windows refused the mouse hook; a click inside the target won't close the panel");
        }
        Self { hooks, mouse_thread }
    }
}

/// A window's handle and class name, for the log.
fn describe(hwnd: HWND) -> String {
    let mut class = [0u16; 128];
    // SAFETY: GetClassNameW writes at most the buffer's length into a local buffer.
    let len = unsafe { GetClassNameW(hwnd, &mut class) } as usize;
    format!("{:#x} ({})", hwnd.0 as isize, String::from_utf16_lossy(&class[..len]))
}

/// The window control holding keyboard focus on `target`'s thread; invalid when there's no target or it can't be read.
fn focused_control(target: HWND) -> HWND {
    if target.is_invalid() {
        return HWND::default();
    }
    // SAFETY: plain reads of another thread's GUI state into a local struct sized by cbSize.
    unsafe {
        let thread = GetWindowThreadProcessId(target, None);
        let mut info = GUITHREADINFO { cbSize: size_of::<GUITHREADINFO>() as u32, ..Default::default() };
        if GetGUIThreadInfo(thread, &mut info).is_err() {
            return HWND::default();
        }
        info.hwndFocus
    }
}

impl Drop for Dismiss {
    fn drop(&mut self) {
        for hook in &self.hooks {
            // Nothing to do if Windows already dropped it.
            let _ = unsafe { UnhookWinEvent(*hook) };
        }
        if let Some(thread) = self.mouse_thread {
            // The thread removes its hook and ends; nothing waits for it.
            let _ = unsafe { PostThreadMessageW(thread, WM_QUIT, WPARAM(0), LPARAM(0)) };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_another_window_coming_to_the_front_leaves_the_target() {
        assert!(!leaves_target(5, 5));
        assert!(leaves_target(6, 5));
        assert!(leaves_target(6, 0));
    }

    #[test]
    fn focus_counts_as_moved_only_when_it_reaches_another_control() {
        // Same control (Chrome announcing focus on objects inside its page window).
        assert!(!focus_moved(5, 1, 5, 1));
        // Edit box to file list, both inside the target (Explorer's rename): moved.
        assert!(focus_moved(6, 1, 5, 1));
        // Frame to its own child window (Chromium creating its page window): not moved.
        assert!(!focus_moved(7, 1, 1, 1));
        // Frame to a window in another top-level window: moved.
        assert!(focus_moved(7, 2, 1, 1));
        // Focus at open unknown: any event counts.
        assert!(focus_moved(5, 1, 0, 1));
    }
}
