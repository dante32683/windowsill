//! Claims Space (and Esc while a preview is up) in a file list, in Explorer or an Open or Save dialog, with a
//! low-level keyboard hook on its own thread. The thread and its reinstall after a pause are `sill::hook`, shared
//! with Glimpse and Stash; this file is Peep's key policy and focus checks. Never register keyboard Raw Input in
//! Peep: it stops Windows calling this hook, and every hook after it, while Peep is in front (`docs/decisions.md`,
//! 2026-11-13).
//!
//! Space only counts when an Explorer folder window or file dialog is in front, its focus is the file list (not
//! the rename box, the address bar, the File name box, or the search box), no modifier is held, and the user isn't
//! in the middle of type-ahead (typing a name to jump to it, where Space is part of the name).
//!
//! While a file dialog's preview is up the dialog keeps the keyboard (the card never takes focus), so its own
//! keys work. The hook then also claims Enter in the list (open in the default app, not accept the file in the
//! dialog) and pokes Peep after every other key so it can follow the dialog's moving selection.
//!
//! Where the focus is gets read live, and only for the keys that need it (Space, and Esc and, over a dialog,
//! Enter during a preview). An
//! earlier version kept it cached from focus WinEvents; those events can arrive before their window is in front
//! (a desktop switch by another program's hotkey did this, 2026-11-12), so the cache said "not in the list" until the next
//! focus change and Space did nothing. The reads in `file_list` are in-kernel lookups that never wait on another
//! app, unlike `SendMessage`, so they are safe in the hook.

use sill::hook::Health;
use std::{
    sync::atomic::{AtomicBool, AtomicIsize, AtomicU32, Ordering},
    time::Instant,
};
use windows::Win32::{
    Foundation::{HWND, LPARAM, LRESULT, WPARAM},
    UI::{
        Input::KeyboardAndMouse::{
            GetAsyncKeyState, INPUT, INPUT_0, INPUT_KEYBOARD, KEYBD_EVENT_FLAGS, KEYBDINPUT, KEYEVENTF_KEYUP, SendInput,
            VIRTUAL_KEY, VK_0, VK_9, VK_A, VK_CONTROL, VK_DIVIDE, VK_ESCAPE, VK_LSHIFT, VK_LWIN, VK_MENU, VK_NUMPAD0, VK_OEM_1,
            VK_OEM_3, VK_OEM_4, VK_OEM_8, VK_OEM_102, VK_RETURN, VK_RSHIFT, VK_RWIN, VK_SHIFT, VK_SPACE, VK_Z,
        },
        WindowsAndMessaging::{
            CallNextHookEx, GUI_INMENUMODE, GUI_POPUPMENUMODE, GUITHREADINFO, GetClassNameW, GetForegroundWindow,
            GetGUIThreadInfo, GetParent, GetWindowThreadProcessId, HC_ACTION, KBDLLHOOKSTRUCT, PostMessageW, WM_KEYDOWN,
            WM_KEYUP, WM_SYSKEYDOWN, WM_SYSKEYUP,
        },
    },
};

/// Window class of an Explorer folder window.
pub const EXPLORER_CLASS: &str = "CabinetWClass";
/// Window class of a dialog box, including the common Open and Save dialogs. Other dialogs share it, but have no
/// focused `SHELLDLL_DefView` list, which `file_list` also requires.
pub const DIALOG_CLASS: &str = "#32770";
/// `PEEP` tag in `dwExtraInfo` marks keys Peep sends itself, so the hook lets them through.
pub const TAG: usize = 0x5045_4550;
/// Explorer's list resets type-ahead after a fixed second between keys (documented for the list view). There is
/// no system setting for it, unlike the double-click time the card gets through `CS_DBLCLKS`.
const TYPE_AHEAD_MS: u32 = 1000;

static HOST: AtomicIsize = AtomicIsize::new(0);
static MESSAGE: AtomicU32 = AtomicU32::new(0);
static CLAIMED: AtomicU32 = AtomicU32::new(0);
static LAST_CHAR: AtomicU32 = AtomicU32::new(0);
static SHOWING: AtomicBool = AtomicBool::new(false);
/// The preview that is up belongs to a file dialog (only meaningful while `SHOWING`).
static DIALOG_PREVIEW: AtomicBool = AtomicBool::new(false);
static PRESSED: std::sync::Mutex<Option<Instant>> = std::sync::Mutex::new(None);

/// Internal decision tags; the posted message carries the front window and list HWNDs (zero list means Escape).
pub const SPACE: usize = 1;
pub const ESCAPE: usize = 2;
pub const ENTER: usize = 3;

#[derive(Clone, Copy, Default)]
struct Modifiers {
    win: bool,
    shift: bool,
    ctrl: bool,
    alt: bool,
}

impl Modifiers {
    fn any(self) -> bool {
        self.win || self.shift || self.ctrl || self.alt
    }
}

#[derive(Clone, Copy)]
struct Press {
    vk: u32,
    down: bool,
    time: u32,
    modifiers: Modifiers,
    /// An Explorer window or file dialog is in front with its file list focused. Only looked up for the keys
    /// `needs_list` names; false for every other key.
    in_list: bool,
    showing: bool,
    /// The preview that is up belongs to a file dialog.
    dialog: bool,
}

#[derive(Debug, PartialEq)]
enum Action {
    Pass,
    Swallow,
    Fire(usize),
}

/// Whether `decide` needs to know where the focus is for this key-down: Space, Esc while a preview is up, and
/// Enter while a file dialog's preview is up.
fn needs_list(vk: u32, showing: bool, dialog: bool) -> bool {
    vk == u32::from(VK_SPACE.0)
        || (showing && vk == u32::from(VK_ESCAPE.0))
        || (showing && dialog && vk == u32::from(VK_RETURN.0))
}

/// Whether a key Peep let through should make it re-read a file dialog's selection: any key press while a
/// dialog's preview is up, since the dialog may have moved its selection.
fn pokes_selection(p: Press, action: &Action) -> bool {
    p.down && p.showing && p.dialog && *action == Action::Pass
}

/// Keys that type a character and so feed Explorer's type-ahead.
fn types_a_character(vk: u32) -> bool {
    [(VK_0, VK_9), (VK_A, VK_Z), (VK_NUMPAD0, VK_DIVIDE), (VK_OEM_1, VK_OEM_3), (VK_OEM_4, VK_OEM_8)]
        .iter()
        .any(|(first, last)| (u32::from(first.0)..=u32::from(last.0)).contains(&vk))
        || vk == u32::from(VK_OEM_102.0)
}

/// `claimed` is the key whose repeats and release are being hidden, or 0. `last_char` is when a
/// character was last typed into the list.
fn decide(p: Press, claimed: &mut u32, last_char: &mut u32) -> Action {
    if *claimed == p.vk {
        if !p.down {
            *claimed = 0;
        }
        return Action::Swallow;
    }
    if !p.down {
        return Action::Pass;
    }
    if p.vk == VK_SPACE.0 as u32 && !p.modifiers.any() {
        if p.time.wrapping_sub(*last_char) < TYPE_AHEAD_MS {
            *last_char = p.time;
            return Action::Pass;
        }
        if !p.in_list {
            return Action::Pass;
        }
        *claimed = p.vk;
        return Action::Fire(SPACE);
    }
    if p.vk == VK_ESCAPE.0 as u32 && p.showing && p.in_list && !p.modifiers.any() {
        *claimed = p.vk;
        return Action::Fire(ESCAPE);
    }
    // The dialog keeps the keyboard, so Enter would accept the file there; open it in its default app instead.
    if p.vk == VK_RETURN.0 as u32 && p.showing && p.dialog && p.in_list && !p.modifiers.any() {
        *claimed = p.vk;
        return Action::Fire(ENTER);
    }
    // Type-ahead is tracked for keys anywhere: a name typed elsewhere ages out within the second anyway, and
    // knowing where the focus is for every key would cost a lookup per keystroke.
    if types_a_character(p.vk) && !(p.modifiers.ctrl || p.modifiers.alt || p.modifiers.win) {
        *last_char = p.time;
    } else if ![VK_SHIFT, VK_LSHIFT, VK_RSHIFT].iter().any(|key| p.vk == u32::from(key.0)) {
        // Any other key (an arrow, Enter, Backspace) ends type-ahead.
        *last_char = p.time.wrapping_sub(TYPE_AHEAD_MS);
    }
    Action::Pass
}

fn held(key: VIRTUAL_KEY) -> bool {
    unsafe { GetAsyncKeyState(i32::from(key.0)) < 0 }
}

pub fn class_of(hwnd: HWND) -> String {
    let mut buf = [0u16; 64];
    let n = unsafe { GetClassNameW(hwnd, &mut buf) };
    String::from_utf16_lossy(&buf[..n.max(0) as usize])
}

/// The front window and its focused file list, if that's where the keyboard is: an Explorer window, or an Open or
/// Save dialog, whose list has the same `SHELLDLL_DefView` parent as Explorer's.
pub fn file_list() -> Option<(HWND, HWND)> {
    unsafe {
        let front = GetForegroundWindow();
        if front.is_invalid() || ![EXPLORER_CLASS, DIALOG_CLASS].contains(&class_of(front).as_str()) {
            return None;
        }
        let thread = GetWindowThreadProcessId(front, None);
        let mut info = GUITHREADINFO { cbSize: size_of::<GUITHREADINFO>() as u32, ..Default::default() };
        GetGUIThreadInfo(thread, &mut info).ok()?;
        if info.flags.0 & (GUI_INMENUMODE.0 | GUI_POPUPMENUMODE.0) != 0 {
            return None;
        }
        let focus = info.hwndFocus;
        if focus.is_invalid() || class_of(focus) != "DirectUIHWND" {
            return None;
        }
        let parent = GetParent(focus).ok()?;
        (class_of(parent) == "SHELLDLL_DefView").then_some((front, focus))
    }
}

unsafe extern "system" fn callback(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code == HC_ACTION as i32 {
        let info = unsafe { &*(lparam.0 as *const KBDLLHOOKSTRUCT) };
        let message = wparam.0 as u32;
        let down = message == WM_KEYDOWN || message == WM_SYSKEYDOWN;
        if info.dwExtraInfo != TAG && (down || message == WM_KEYUP || message == WM_SYSKEYUP) {
            let mut claimed = CLAIMED.load(Ordering::Relaxed);
            let showing = SHOWING.load(Ordering::Relaxed);
            let dialog = DIALOG_PREVIEW.load(Ordering::Relaxed);
            let list =
                if down && claimed != info.vkCode && needs_list(info.vkCode, showing, dialog) { file_list() } else { None };
            let press = Press {
                vk: info.vkCode,
                down,
                time: info.time,
                modifiers: Modifiers {
                    win: held(VK_LWIN) || held(VK_RWIN),
                    shift: held(VK_SHIFT),
                    ctrl: held(VK_CONTROL),
                    alt: held(VK_MENU),
                },
                in_list: list.is_some(),
                showing,
                dialog,
            };
            let mut last_char = LAST_CHAR.load(Ordering::Relaxed);
            let action = decide(press, &mut claimed, &mut last_char);
            CLAIMED.store(claimed, Ordering::Relaxed);
            LAST_CHAR.store(last_char, Ordering::Relaxed);
            if pokes_selection(press, &action) {
                post_to_host(crate::app::WM_HOOK_KEY, 0, 0);
            }
            match action {
                Action::Pass => {}
                Action::Swallow => return LRESULT(1),
                Action::Fire(what) => {
                    if let Ok(mut at) = PRESSED.lock() {
                        *at = Some(Instant::now());
                    }
                    if what != ESCAPE && what != ENTER {
                        sill::latency::begin_hooked(preview_card::timed::OPEN, info.time, info.dwExtraInfo);
                    }
                    let (front, focus) = list.unwrap_or_default();
                    // Plain handles need no allocation or shutdown drain owner.
                    let posted = match what {
                        // Zero list means Escape.
                        ESCAPE => post_to_host(MESSAGE.load(Ordering::Relaxed), front.0 as usize, 0),
                        ENTER => post_to_host(crate::app::WM_HOOK_ENTER, front.0 as usize, 0),
                        _ => post_to_host(MESSAGE.load(Ordering::Relaxed), front.0 as usize, focus.0 as isize),
                    };
                    if posted {
                        return LRESULT(1);
                    }
                    CLAIMED.store(0, Ordering::Relaxed);
                }
            }
        }
    }
    unsafe { CallNextHookEx(None, code, wparam, lparam) }
}

/// Posts to Peep's host window; false if the post failed.
fn post_to_host(message: u32, wparam: usize, lparam: isize) -> bool {
    let host = HWND(HOST.load(Ordering::Relaxed) as *mut _);
    unsafe { PostMessageW(Some(host), message, WPARAM(wparam), LPARAM(lparam)) }.is_ok()
}

/// Whether the hook swallowed a key whose release hasn't come yet. A restart then would leak the release to the
/// focused app, so `sill::recycle` waits.
pub fn key_claimed() -> bool {
    CLAIMED.load(Ordering::Relaxed) != 0
}

/// After each install: a key claimed under a removed hook never sent its release here; don't let it hide the next
/// press.
fn reset_claims() {
    CLAIMED.store(0, Ordering::Relaxed);
}

/// Starts the hook. Each claimed key posts `message` with the front window in wParam and its list in lParam;
/// a zero list means Escape. No message carries owned memory. The hook's thread also reinstalls the hook after a
/// pause (`sill::hook`). A failed install, first or after a pause, posts `WM_HOOK_FAILED` once.
pub fn start(host: HWND, message: u32) {
    HOST.store(host.0 as isize, Ordering::Relaxed);
    MESSAGE.store(message, Ordering::Relaxed);
    let started = sill::hook::start(sill::hook::Config {
        thread_name: "peep-keyboard",
        callback,
        on_install: reset_claims,
        log: crate::app::log,
        on_health: Box::new(|health| {
            // A reinstall that comes back needs no message: Space simply works again.
            if health == Health::Lost {
                report_unavailable();
            }
        }),
    });
    match started {
        // With "recycle: exiting" from the copy before, this line times the gap without the hook.
        Ok(()) if sill::supervise::recycled() => crate::app::log("recycle: keyboard hook back"),
        Ok(()) => {}
        Err(error) => {
            crate::app::log(&format!("hook: keyboard hook failed: {error}"));
            report_unavailable();
        }
    }
}

/// Tells the hook whether a preview is up, so Esc in Explorer or a file dialog closes it, and whether it
/// belongs to a file dialog (see the module doc).
pub fn set_showing(on: bool, dialog: bool) {
    DIALOG_PREVIEW.store(on && dialog, Ordering::Relaxed);
    SHOWING.store(on, Ordering::Relaxed);
}

/// A file dialog's preview is up.
pub fn dialog_preview() -> bool {
    SHOWING.load(Ordering::Relaxed) && DIALOG_PREVIEW.load(Ordering::Relaxed)
}

/// When the last claimed key was pressed, for timing how fast the preview appears.
pub fn take_pressed() -> Option<Instant> {
    PRESSED.lock().ok().and_then(|mut at| at.take())
}

/// Sends a key press Peep claimed back to whatever is in front, marked so the hook lets it through.
pub fn replay(vk: VIRTUAL_KEY) {
    let event = |flags: KEYBD_EVENT_FLAGS| INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 { ki: KEYBDINPUT { wVk: vk, dwFlags: flags, dwExtraInfo: TAG, ..Default::default() } },
    };
    unsafe {
        SendInput(&[event(KEYBD_EVENT_FLAGS(0)), event(KEYEVENTF_KEYUP)], size_of::<INPUT>() as i32);
    }
}

fn report_unavailable() {
    let host = HWND(HOST.load(Ordering::Relaxed) as *mut _);
    if let Err(error) = unsafe { PostMessageW(Some(host), crate::app::WM_HOOK_FAILED, WPARAM(0), LPARAM(0)) } {
        crate::app::log(&format!("hook: couldn't report that keyboard hook is unavailable: {error}"));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::UI::Input::KeyboardAndMouse::{VK_DOWN, VK_F, VK_M, VK_NEXT, VK_Y};

    const SPACE_VK: u32 = VK_SPACE.0 as u32;
    const ENTER_VK: u32 = VK_RETURN.0 as u32;
    const ESC_VK: u32 = VK_ESCAPE.0 as u32;

    fn press(vk: u32, time: u32) -> Press {
        Press { vk, down: true, time, modifiers: Modifiers::default(), in_list: true, showing: false, dialog: false }
    }

    #[test]
    fn space_in_the_list_fires_once_and_hides_repeats_and_release() {
        let (mut claimed, mut last) = (0, 0);
        assert_eq!(decide(press(SPACE_VK, 5000), &mut claimed, &mut last), Action::Fire(SPACE));
        assert_eq!(decide(press(SPACE_VK, 5030), &mut claimed, &mut last), Action::Swallow);
        assert_eq!(decide(Press { down: false, ..press(SPACE_VK, 5060) }, &mut claimed, &mut last), Action::Swallow);
        assert_eq!(claimed, 0);
    }

    #[test]
    fn space_outside_the_list_or_with_modifiers_types_normally() {
        let (mut claimed, mut last) = (0, 0);
        assert_eq!(decide(Press { in_list: false, ..press(SPACE_VK, 5000) }, &mut claimed, &mut last), Action::Pass);
        let ctrl = Modifiers { ctrl: true, ..Default::default() };
        assert_eq!(decide(Press { modifiers: ctrl, ..press(SPACE_VK, 5000) }, &mut claimed, &mut last), Action::Pass);
        let shift = Modifiers { shift: true, ..Default::default() };
        assert_eq!(decide(Press { modifiers: shift, ..press(SPACE_VK, 5000) }, &mut claimed, &mut last), Action::Pass);
    }

    #[test]
    fn space_during_type_ahead_is_part_of_the_name() {
        let (mut claimed, mut last) = (0, 0);
        assert_eq!(decide(press(VK_M.0 as u32, 5000), &mut claimed, &mut last), Action::Pass); // M
        assert_eq!(decide(press(VK_Y.0 as u32, 5200), &mut claimed, &mut last), Action::Pass); // Y
        assert_eq!(decide(press(SPACE_VK, 5500), &mut claimed, &mut last), Action::Pass);
        assert_eq!(decide(press(VK_F.0 as u32, 5700), &mut claimed, &mut last), Action::Pass); // F
        // A pause longer than type-ahead's memory makes Space a preview again.
        assert_eq!(decide(press(SPACE_VK, 6800), &mut claimed, &mut last), Action::Fire(SPACE));
    }

    #[test]
    fn an_arrow_ends_type_ahead() {
        let (mut claimed, mut last) = (0, 0);
        decide(press(VK_A.0 as u32, 5000), &mut claimed, &mut last);
        assert_eq!(decide(press(VK_DOWN.0 as u32, 5100), &mut claimed, &mut last), Action::Pass); // Down
        assert_eq!(decide(press(SPACE_VK, 5200), &mut claimed, &mut last), Action::Fire(SPACE));
    }

    #[test]
    fn only_space_and_escape_during_a_preview_look_up_the_focus() {
        assert!(needs_list(SPACE_VK, false, false));
        assert!(needs_list(ESC_VK, true, false));
        assert!(!needs_list(ESC_VK, false, false));
        assert!(!needs_list(VK_A.0 as u32, true, true));
        assert!(!needs_list(VK_DOWN.0 as u32, false, false));
        assert!(!needs_list(VK_DOWN.0 as u32, true, true));
    }

    #[test]
    fn enter_looks_up_the_focus_only_during_a_dialog_preview() {
        assert!(needs_list(ENTER_VK, true, true));
        assert!(!needs_list(ENTER_VK, true, false));
        assert!(!needs_list(ENTER_VK, false, true));
    }

    fn dialog_press(vk: u32) -> Press {
        Press { showing: true, dialog: true, ..press(vk, 5000) }
    }

    #[test]
    fn enter_in_a_dialog_list_during_its_preview_is_claimed_with_its_release() {
        let (mut claimed, mut last) = (0, 0);
        assert_eq!(decide(dialog_press(ENTER_VK), &mut claimed, &mut last), Action::Fire(ENTER));
        assert_eq!(decide(dialog_press(ENTER_VK), &mut claimed, &mut last), Action::Swallow);
        assert_eq!(decide(Press { down: false, ..dialog_press(ENTER_VK) }, &mut claimed, &mut last), Action::Swallow);
        assert_eq!(claimed, 0);
    }

    #[test]
    fn enter_passes_outside_a_dialog_preview_its_list_or_with_modifiers() {
        let (mut claimed, mut last) = (0, 0);
        // Explorer's preview: Enter goes to the focused card, or to Explorer if the list has the focus.
        let explorer = Press { showing: true, ..press(ENTER_VK, 5000) };
        assert_eq!(decide(explorer, &mut claimed, &mut last), Action::Pass);
        assert_eq!(decide(press(ENTER_VK, 5000), &mut claimed, &mut last), Action::Pass);
        let elsewhere = Press { in_list: false, ..dialog_press(ENTER_VK) };
        assert_eq!(decide(elsewhere, &mut claimed, &mut last), Action::Pass);
        let alt = Modifiers { alt: true, ..Default::default() };
        assert_eq!(decide(Press { modifiers: alt, ..dialog_press(ENTER_VK) }, &mut claimed, &mut last), Action::Pass);
    }

    #[test]
    fn space_and_escape_are_still_claimed_in_a_dialog_preview() {
        let (mut claimed, mut last) = (0, 0);
        assert_eq!(decide(dialog_press(SPACE_VK), &mut claimed, &mut last), Action::Fire(SPACE));
        claimed = 0;
        assert_eq!(decide(dialog_press(ESC_VK), &mut claimed, &mut last), Action::Fire(ESCAPE));
    }

    #[test]
    fn other_keys_pass_through_a_dialog_preview_and_poke_the_selection_read() {
        let (mut claimed, mut last) = (0, 0);
        for vk in [VK_DOWN.0 as u32, VK_A.0 as u32, VK_NEXT.0 as u32] {
            let press = dialog_press(vk);
            let action = decide(press, &mut claimed, &mut last);
            assert_eq!(action, Action::Pass);
            assert!(pokes_selection(press, &action));
        }
    }

    #[test]
    fn no_selection_read_is_poked_without_a_dialog_preview_or_for_a_claimed_key() {
        let down = press(VK_DOWN.0 as u32, 5000);
        assert!(!pokes_selection(down, &Action::Pass));
        assert!(!pokes_selection(Press { showing: true, ..down }, &Action::Pass));
        assert!(!pokes_selection(Press { dialog: true, ..down }, &Action::Pass));
        assert!(!pokes_selection(dialog_press(ENTER_VK), &Action::Fire(ENTER)));
        assert!(!pokes_selection(Press { down: false, ..dialog_press(VK_DOWN.0 as u32) }, &Action::Pass));
    }

    #[test]
    fn type_ahead_counts_without_a_focus_lookup() {
        // Letters arrive with in_list false (no lookup), yet still make a following Space part of the name.
        let (mut claimed, mut last) = (0, 0);
        assert_eq!(decide(Press { in_list: false, ..press(VK_M.0 as u32, 5000) }, &mut claimed, &mut last), Action::Pass);
        assert_eq!(decide(press(SPACE_VK, 5300), &mut claimed, &mut last), Action::Pass);
    }

    #[test]
    fn escape_is_claimed_only_while_a_preview_is_up() {
        let (mut claimed, mut last) = (0, 0);
        assert_eq!(decide(press(ESC_VK, 5000), &mut claimed, &mut last), Action::Pass);
        assert_eq!(decide(Press { showing: true, ..press(ESC_VK, 5000) }, &mut claimed, &mut last), Action::Fire(ESCAPE));
    }
}
