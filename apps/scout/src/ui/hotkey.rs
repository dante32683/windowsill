//! Scout's global key (`"hotkey"` in settings.json, Win+F by default). The resident registers it at start; a
//! press shows the popup, or hides it when it is in front, exactly as launching `scout.exe` does.
//!
//! A chord without Win uses `RegisterHotKey`, which posts `WM_HOTKEY` to the popup window. Windows reserves some Win
//! chords (Win+Shift+S, for one), so a chord with Win is claimed by a low-level keyboard hook instead (`sill::hook`),
//! with the Start-menu mask (`sill::hook::mask`) so the Win release doesn't open Start. Keys are read once at start.
use super::*;
use sill::{
    hook::mask,
    hotkey::{self, Chord, Modifiers},
};
use std::sync::{
    OnceLock,
    atomic::{AtomicBool, AtomicIsize, AtomicU32, Ordering},
};

/// The `RegisterHotKey` id; `procedure` shows the popup on a `WM_HOTKEY` with it.
pub(super) const HOTKEY_ID: i32 = 1;
/// `dwExtraInfo` on the Win release the mask thread replays, which this hook must always pass. Arbitrary; "SCOU".
const WIN_UP_REPLAY_MARKER: usize = 0x5343_4F55;

/// The chord the hook claims, set once before the hook is installed.
static CHORD: OnceLock<Chord> = OnceLock::new();
static HOOK_INSTALLED: AtomicBool = AtomicBool::new(false);
static POPUP: AtomicIsize = AtomicIsize::new(0);
/// The key whose repeats and release the hook hides, or 0.
static CLAIMED: AtomicU32 = AtomicU32::new(0);

#[derive(Debug, PartialEq)]
enum Action {
    Pass,
    Swallow,
    Fire,
}

/// The same claim policy as Stash's hook: the chord's press fires once, then its repeats and release are hidden.
fn decide(chord: &Chord, vk: u32, down: bool, m: Modifiers, claimed: &mut u32) -> Action {
    if *claimed == vk {
        if !down {
            *claimed = 0;
        }
        return Action::Swallow;
    }
    if down && chord.matches(vk, m) {
        *claimed = vk;
        return Action::Fire;
    }
    Action::Pass
}

unsafe extern "system" fn callback(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code == HC_ACTION as i32
        && let Some(chord) = CHORD.get()
    {
        let info = unsafe { &*(lparam.0 as *const KBDLLHOOKSTRUCT) };
        let message = wparam.0 as u32;
        let down = message == WM_KEYDOWN || message == WM_SYSKEYDOWN;
        if down || message == WM_KEYUP || message == WM_SYSKEYUP {
            // Win's release while the mask thread hasn't sent the mask yet is held and replayed after it.
            if mask::holds_back(info, down) {
                return LRESULT(1);
            }
            let mut claimed = CLAIMED.load(Ordering::Relaxed);
            let action = decide(chord, info.vkCode, down, Modifiers::held(), &mut claimed);
            CLAIMED.store(claimed, Ordering::Relaxed);
            match action {
                Action::Pass => {}
                Action::Swallow => return LRESULT(1),
                Action::Fire => {
                    sill::latency::begin_hooked(super::timed::HOTKEY, info.time, info.dwExtraInfo);
                    mask::chord_fired(info.time);
                    let popup = HWND(POPUP.load(Ordering::Relaxed) as *mut _);
                    // The popup may be closing. Never block or log from this time-limited callback.
                    let _ = unsafe { PostMessageW(Some(popup), WM_SHOW, WPARAM(0), LPARAM(0)) };
                    return LRESULT(1);
                }
            }
        }
    }
    unsafe { CallNextHookEx(None, code, wparam, lparam) }
}

/// After each install: a key claimed under a removed hook never sent its release here.
fn reset_claims() {
    HOOK_INSTALLED.store(true, Ordering::Relaxed);
    CLAIMED.store(0, Ordering::Relaxed);
}

fn start_hook(popup: HWND, chord: Chord) -> windows::core::Result<()> {
    // `start` runs once; a second call keeps the first chord.
    let _ = CHORD.set(chord);
    POPUP.store(popup.0 as isize, Ordering::Relaxed);
    // Before the hook, so the first press already has a mask thread.
    mask::start("scout-mask", WIN_UP_REPLAY_MARKER)?;
    sill::hook::start(sill::hook::Config {
        thread_name: "scout-keyboard",
        callback,
        on_install: reset_claims,
        log,
        // A failed reinstall is logged on each retry, which is all Scout does: its popup has no standing UI for it.
        on_health: Box::new(|health| {
            HOOK_INSTALLED.store(health == sill::hook::Health::Restored, Ordering::Relaxed);
        }),
    })
}

/// Whether the hook swallowed a key's press and waits for its release: a quiet restart (`sill::recycle`) waits, so
/// the release never leaks to the focused app.
pub(super) fn key_claimed() -> bool {
    CLAIMED.load(Ordering::Relaxed) != 0
}

/// Idle trimming must not page out the installed keyboard hook.
pub(super) fn hook_installed() -> bool {
    HOOK_INSTALLED.load(Ordering::Relaxed)
}

/// Starts the key for the resident whose popup window is `popup`. `chord` is the setting (None for "none") and
/// `problem` is the sentence for a setting that didn't parse. Returns what to tell the user at the next open: the
/// problem, and a key that another app holds or a hook Windows refused.
pub(super) fn start(popup: HWND, chord: Option<Chord>, problem: Option<String>) -> Option<String> {
    let mut notices = Vec::new();
    if let Some(problem) = problem {
        log(&problem);
        notices.push(problem);
    }
    match chord {
        None => log("hotkey is none: only scout.exe opens the popup"),
        Some(chord) if chord.needs_hook() => {
            if let Err(error) = start_hook(popup, chord) {
                log(&format!("keyboard hook for {chord} failed: {error}"));
                notices.push(hotkey::hook_refused_notice(chord, "Scout"));
            }
        }
        Some(chord) => {
            if let Err(error) = hotkey::register(popup, HOTKEY_ID, &chord) {
                log(&format!("hotkey {chord} not registered: {error}"));
                notices.push(hotkey::taken_notice(chord, "hotkey", "Scout"));
            }
        }
    }
    (!notices.is_empty()).then(|| notices.join(" "))
}

#[cfg(test)]
mod tests {
    use super::*;

    const NONE: Modifiers = Modifiers {
        win: false,
        shift: false,
        ctrl: false,
        alt: false,
    };
    const SPACE: u32 = 0x20;

    #[test]
    fn a_win_chord_fires_once_and_hides_its_repeats_and_release() {
        let chord: Chord = "Win+Space".parse().unwrap();
        let win = Modifiers { win: true, ..NONE };
        let mut claimed = 0;
        assert_eq!(decide(&chord, SPACE, true, win, &mut claimed), Action::Fire);
        assert_eq!(
            decide(&chord, SPACE, true, win, &mut claimed),
            Action::Swallow
        );
        assert_eq!(
            decide(&chord, SPACE, false, NONE, &mut claimed),
            Action::Swallow
        );
        assert_eq!(claimed, 0);
    }

    #[test]
    fn other_keys_and_modifier_sets_are_left_alone() {
        let chord: Chord = "Win+Space".parse().unwrap();
        let win = Modifiers { win: true, ..NONE };
        let mut claimed = 0;
        assert_eq!(
            decide(&chord, SPACE, true, NONE, &mut claimed),
            Action::Pass
        );
        assert_eq!(
            decide(
                &chord,
                SPACE,
                true,
                Modifiers { shift: true, ..win },
                &mut claimed
            ),
            Action::Pass
        );
        assert_eq!(decide(&chord, 0x41, true, win, &mut claimed), Action::Pass);
    }

    #[test]
    fn a_chord_with_win_needs_the_hook_and_one_without_registers() {
        assert!("Win+Shift+F9".parse::<Chord>().unwrap().needs_hook());
        assert!(!"Ctrl+Alt+Space".parse::<Chord>().unwrap().needs_hook());
    }
}
