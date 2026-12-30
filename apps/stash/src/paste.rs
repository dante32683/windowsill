//! Handing focus back and sending the paste keys. Each step reports whether it really happened,
//! so a paste that didn't land never looks like one that did.

use crate::config::PasteKeys;
use std::time::{Duration, Instant};
use windows::Win32::{
    Foundation::HWND,
    Graphics::Dwm::{DWMWA_CLOAKED, DwmGetWindowAttribute},
    System::Threading::GetCurrentThreadId,
    UI::{
        Input::KeyboardAndMouse::{
            GetAsyncKeyState, INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE, KEYBD_EVENT_FLAGS, KEYBDINPUT, KEYEVENTF_EXTENDEDKEY,
            KEYEVENTF_KEYUP, SendInput, SetFocus, VIRTUAL_KEY, VK_CONTROL, VK_INSERT, VK_LMENU, VK_LSHIFT, VK_LWIN, VK_RMENU,
            VK_RSHIFT, VK_RWIN, VK_SHIFT, VK_V,
        },
        WindowsAndMessaging::{
            BringWindowToTop, GA_ROOTOWNER, GUITHREADINFO, GetAncestor, GetForegroundWindow, GetGUIThreadInfo,
            GetWindowThreadProcessId, IsIconic, IsWindow, IsWindowVisible, SW_RESTORE, SetForegroundWindow, ShowWindow,
        },
    },
};

/// How long to wait for the app to come back to the front before calling the paste failed.
const FRONT_TIMEOUT: Duration = Duration::from_millis(400);
/// Poll often enough to return promptly without busy-waiting for foreground activation.
const FRONT_POLL: Duration = Duration::from_millis(4);
/// After the target is in front, how long to wait for it to put keyboard focus on one of its windows before
/// sending the keys anyway. Ditto sends after 100 ms and CopyQ after 150 ms; this waits only as long as needed,
/// and `stash.log` records the wait so the limit can be tuned.
const FOCUS_SETTLE: Duration = Duration::from_millis(100);

fn same_window(a: HWND, b: HWND) -> bool {
    a == b || unsafe { GetAncestor(a, GA_ROOTOWNER) == GetAncestor(b, GA_ROOTOWNER) }
}

/// Brings a window to the front. Windows allows that only for the app that had the last input, so if
/// the plain call is refused, the thread joins the front window's input for a moment, the usual workaround.
pub fn bring_forward(hwnd: HWND) -> bool {
    unsafe {
        // An empty mouse input makes this process the last one with input.
        let nudge = INPUT { r#type: INPUT_MOUSE, ..Default::default() };
        SendInput(&[nudge], size_of::<INPUT>() as i32);
        if SetForegroundWindow(hwnd).as_bool() && same_window(GetForegroundWindow(), hwnd) {
            // Foreground ownership is the success criterion; child focus may be managed by the target.
            let _ = SetFocus(Some(hwnd));
            return true;
        }
        let front = GetForegroundWindow();
        let theirs = GetWindowThreadProcessId(front, None);
        let mine = GetCurrentThreadId();
        let joined =
            theirs != 0 && theirs != mine && windows::Win32::System::Threading::AttachThreadInput(mine, theirs, true).as_bool();
        // Activation APIs can refuse individual steps; verify the resulting foreground window below.
        let _ = BringWindowToTop(hwnd);
        let _ = SetForegroundWindow(hwnd);
        let _ = SetFocus(Some(hwnd));
        if joined && !windows::Win32::System::Threading::AttachThreadInput(mine, theirs, false).as_bool() {
            crate::app::log("Could not detach foreground input threads after activation.");
            return false;
        }
        same_window(GetForegroundWindow(), hwnd)
    }
}

#[derive(Debug, PartialEq)]
pub enum Failure {
    /// The app closed while the panel was open.
    Gone,
    /// It wouldn't come back to the front.
    NotFront,
    /// The window is invisible or cloaked (a flyout that vanished), so keys sent to it would go nowhere.
    Hidden,
    /// The window runs at a higher integrity level than Stash, so Windows would drop the keys silently.
    Elevated,
    /// Win+V was pressed with no usable window in front, so there is nowhere to paste.
    NoTarget,
    /// Windows refused the key presses.
    Keys,
}

fn key(vk: u16, up: bool) -> INPUT {
    let mut flags = if up { KEYEVENTF_KEYUP } else { KEYBD_EVENT_FLAGS(0) };
    if vk == VK_INSERT.0 {
        flags |= KEYEVENTF_EXTENDEDKEY;
    }
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT { wVk: VIRTUAL_KEY(vk), dwFlags: flags, dwExtraInfo: crate::hook::STASH_INPUT, ..Default::default() },
        },
    }
}

fn held(vk: VIRTUAL_KEY) -> bool {
    unsafe { GetAsyncKeyState(i32::from(vk.0)) < 0 }
}

fn chord(keys: PasteKeys) -> (u16, u16) {
    match keys {
        PasteKeys::CtrlV => (VK_CONTROL.0, VK_V.0),
        PasteKeys::ShiftInsert => (VK_SHIFT.0, VK_INSERT.0),
    }
}

/// A short SendInput may leave the paste chord in an intermediate state.
fn send_paste(
    keys: PasteKeys,
    released: &[u16],
    mut send: impl FnMut(&[INPUT]) -> u32,
    mut still_held: impl FnMut(VIRTUAL_KEY) -> bool,
) -> Result<(), Failure> {
    let inputs = sequence(keys, released);
    let mut complete = send(&inputs) as usize == inputs.len();
    if !complete {
        let (modifier, main) = chord(keys);
        send(&[key(main, true), key(modifier, true)]);
    }
    // Never restore Win or Alt: their eventual lone release opens Start or a menu.
    for vk in released.iter().copied().filter(|vk| *vk == VK_LSHIFT.0 || *vk == VK_RSHIFT.0) {
        if still_held(VIRTUAL_KEY(vk)) && send(&[key(vk, false)]) != 1 {
            complete = false;
        }
    }
    if complete { Ok(()) } else { Err(Failure::Keys) }
}

/// Release held modifiers so they cannot change the paste chord. Shift is checked again afterward.
fn sequence(keys: PasteKeys, released: &[u16]) -> Vec<INPUT> {
    let mut out: Vec<INPUT> = released.iter().map(|vk| key(*vk, true)).collect();
    let (modifier, main) = chord(keys);
    out.extend([key(modifier, false), key(main, false), key(main, true), key(modifier, true)]);
    out
}

/// A window can take a paste only when it's visible and not cloaked (DWM hides a dismissed flyout by cloaking it).
fn shown(visible: bool, cloaked: u32) -> bool {
    visible && cloaked == 0
}

/// True when `window` is visible and not cloaked, so activating it and typing into it reaches the user.
pub fn usable_target(window: HWND) -> bool {
    let mut cloaked = 0u32;
    // If DWM can't say, the window counts as not cloaked: a failed query must not block a working paste.
    let _ = unsafe { DwmGetWindowAttribute(window, DWMWA_CLOAKED, (&raw mut cloaked).cast(), size_of::<u32>() as u32) };
    shown(unsafe { IsWindowVisible(window) }.as_bool(), cloaked)
}

/// Polls `ready` every `poll` for at most `limit`; returns how long it waited.
fn wait_until(mut ready: impl FnMut() -> bool, limit: Duration, poll: Duration) -> Duration {
    let started = Instant::now();
    while !ready() && started.elapsed() < limit {
        std::thread::sleep(poll);
    }
    started.elapsed()
}

/// Whether the window's thread has put keyboard focus on one of its windows.
fn has_focus(window: HWND) -> bool {
    let thread = unsafe { GetWindowThreadProcessId(window, None) };
    let mut info = GUITHREADINFO { cbSize: size_of::<GUITHREADINFO>() as u32, ..Default::default() };
    // A thread that can't be queried is treated as ready: waiting for it would only add delay.
    unsafe { GetGUIThreadInfo(thread, &mut info) }.is_err() || !info.hwndFocus.is_invalid()
}

/// UIPI drops keys sent to a more privileged process. An unreadable level on either side never blocks.
fn blocked_by_uipi(own: Option<u32>, target: Option<u32>) -> bool {
    matches!((own, target), (Some(own), Some(target)) if target > own)
}

/// How a paste reaches the target.
#[derive(Debug, PartialEq)]
enum Route {
    /// The target still has the foreground (the panel never took it): send the keys straight away.
    Focused,
    /// Something else took the foreground (a menu or dialog activated the panel): bring the target back first.
    Reactivate,
}

fn route(target_is_foreground: bool) -> Route {
    if target_is_foreground { Route::Focused } else { Route::Reactivate }
}

/// Sends the paste keys to `target`, bringing it back to the front first only if it isn't there. On success, how long
/// it waited for the target's keyboard focus to settle.
pub fn paste_into(target: HWND, keys: PasteKeys) -> Result<Duration, Failure> {
    unsafe {
        if !IsWindow(Some(target)).as_bool() {
            return Err(Failure::Gone);
        }
        if !usable_target(target) {
            return Err(Failure::Hidden);
        }
        if IsIconic(target).as_bool() {
            // ShowWindow returns the previous visibility state, not whether restore succeeded.
            let _ = ShowWindow(target, SW_RESTORE);
        }
        if route(same_window(GetForegroundWindow(), target)) == Route::Reactivate {
            // Windows may refuse the first activation; the bounded foreground check retries with bring_forward.
            let _ = SetForegroundWindow(target);
            let until = Instant::now() + FRONT_TIMEOUT;
            while !same_window(GetForegroundWindow(), target) {
                if Instant::now() > until {
                    if !bring_forward(target) {
                        return Err(Failure::NotFront);
                    }
                    break;
                }
                std::thread::sleep(FRONT_POLL);
            }
        }
        // The foreground flips before the target gives focus to its edit control; keys sent in that gap can be lost.
        let focus_wait = wait_until(|| has_focus(target), FOCUS_SETTLE, FRONT_POLL);
        // UIAccess (the installed resident) lets injected keys reach higher windows; a dev build still refuses.
        if !sill::uiaccess::active() && blocked_by_uipi(crate::integrity::own(), crate::integrity::of_window(target)) {
            return Err(Failure::Elevated);
        }
        let modifiers = [VK_LSHIFT, VK_RSHIFT, VK_LMENU, VK_RMENU, VK_LWIN, VK_RWIN];
        let released: Vec<u16> = modifiers.iter().filter(|vk| held(**vk)).map(|vk| vk.0).collect();
        send_paste(keys, &released, |inputs| SendInput(inputs, size_of::<INPUT>() as i32), held).map(|()| focus_wait)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn keys_of(inputs: &[INPUT]) -> Vec<(u16, bool)> {
        inputs.iter().map(|i| unsafe { (i.Anonymous.ki.wVk.0, i.Anonymous.ki.dwFlags.0 & KEYEVENTF_KEYUP.0 != 0) }).collect()
    }

    #[test]
    fn paste_restores_only_shift_that_is_still_held() {
        let released = [VK_LSHIFT.0, VK_RSHIFT.0, VK_LMENU.0, VK_RMENU.0, VK_LWIN.0, VK_RWIN.0];
        for keys in [PasteKeys::CtrlV, PasteKeys::ShiftInsert] {
            let planned = sequence(keys, &released);
            for sent in 0..=planned.len() {
                for shift_still_held in [false, true] {
                    let mut calls = Vec::new();
                    let result = send_paste(
                        keys,
                        &released,
                        |inputs| {
                            calls.push(keys_of(inputs));
                            if calls.len() == 1 { sent as u32 } else { inputs.len() as u32 }
                        },
                        |vk| {
                            assert!(vk == VK_LSHIFT || vk == VK_RSHIFT);
                            shift_still_held
                        },
                    );
                    let complete = sent == planned.len();
                    assert_eq!(result, if complete { Ok(()) } else { Err(Failure::Keys) });
                    assert_eq!(calls[0], keys_of(&planned));
                    let mut expected = Vec::new();
                    if !complete {
                        let (modifier, main) = chord(keys);
                        expected.push(vec![(main, true), (modifier, true)]);
                    }
                    if shift_still_held {
                        expected.push(vec![(VK_LSHIFT.0, false)]);
                        expected.push(vec![(VK_RSHIFT.0, false)]);
                    }
                    assert_eq!(calls[1..], expected);
                }
            }
        }
    }

    #[test]
    fn invisible_and_cloaked_targets_cannot_take_a_paste() {
        assert!(shown(true, 0));
        assert!(!shown(false, 0));
        // DWM_CLOAKED_APP, _SHELL, and _INHERITED are nonzero bit flags.
        for cloaked in [1, 2, 4, 7] {
            assert!(!shown(true, cloaked));
        }
    }

    #[test]
    fn only_a_higher_readable_integrity_level_blocks_the_keys() {
        const MEDIUM: u32 = 0x2000;
        const HIGH: u32 = 0x3000;
        assert!(blocked_by_uipi(Some(MEDIUM), Some(HIGH)));
        assert!(!blocked_by_uipi(Some(HIGH), Some(HIGH)));
        assert!(!blocked_by_uipi(Some(HIGH), Some(MEDIUM)));
        assert!(!blocked_by_uipi(None, Some(HIGH)));
        assert!(!blocked_by_uipi(Some(MEDIUM), None));
    }

    #[test]
    fn the_focus_wait_ends_when_ready_or_at_the_limit() {
        let mut calls = 0;
        wait_until(
            || {
                calls += 1;
                calls == 3
            },
            crate::UNHURRIED,
            Duration::from_millis(1),
        );
        assert_eq!(calls, 3);
        let waited = wait_until(|| false, Duration::from_millis(30), Duration::from_millis(5));
        assert!(waited >= Duration::from_millis(30) && waited < crate::UNHURRIED);
    }

    #[test]
    fn a_target_that_kept_the_foreground_is_pasted_into_without_reactivation() {
        assert_eq!(route(true), Route::Focused);
        assert_eq!(route(false), Route::Reactivate);
    }

    #[test]
    fn every_paste_key_carries_the_marker_the_hook_lets_through() {
        for input in sequence(PasteKeys::CtrlV, &[VK_LSHIFT.0]) {
            assert_eq!(unsafe { input.Anonymous.ki.dwExtraInfo }, crate::hook::STASH_INPUT);
        }
    }

    #[test]
    fn shift_insert_uses_the_extended_insert_key() {
        let s = sequence(PasteKeys::ShiftInsert, &[]);
        assert_eq!(keys_of(&s)[1], (VK_INSERT.0, false));
        assert!(unsafe { s[1].Anonymous.ki.dwFlags.0 } & KEYEVENTF_EXTENDEDKEY.0 != 0);
    }
}
