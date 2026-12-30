//! Claims the screenshot key (Win+Shift+S by default), Print Screen, the record key (Win+Shift+R), and the color
//! picker key (Alt+Shift+C) with a low-level keyboard hook on its own thread. The three chords are settings
//! (`config.rs`); Print Screen is a switch.
//! `RegisterHotKey` can't take Win+Shift+S, and Print Screen didn't reach it either.
//! The hook's thread, its reinstall after a pause, and the
//! Start-menu mask are `sill::hook` and `sill::hook::mask`, shared with Stash; this file is Glimpse's key policy.
//!
//! Don't register keyboard Raw Input in this process to watch the hook instead (`docs/decisions.md`, 2026-11-13,
//! measured on a desktop PC): once a process has registered keyboard Raw Input, even if it removes
//! the registration right away, then while it owns the foreground and its hook is first in the chain, Windows
//! calls neither that hook nor any hook behind it (another program's). The keys still reach the focused window. The picker
//! owns the foreground, so the chord's own Shift and Win releases were lost: the other program kept Win+Shift held, and
//! Glimpse's claim swallowed the next screenshot.

use sill::{
    hook::mask,
    hotkey::{Chord, Modifiers},
    shortcuts::{self, Shortcut},
};
use std::sync::{
    OnceLock,
    atomic::{AtomicIsize, AtomicU32, Ordering},
    mpsc::Sender,
};
use windows::Win32::{
    Foundation::{HWND, LPARAM, LRESULT, WPARAM},
    UI::WindowsAndMessaging::{
        CallNextHookEx, HC_ACTION, KBDLLHOOKSTRUCT, PostMessageW, WM_KEYDOWN, WM_KEYUP, WM_SYSKEYDOWN, WM_SYSKEYUP,
    },
};

/// Print Screen (`VK_SNAPSHOT`, as the u32 the hook receives in `vkCode`), alone: the `"printScreen"` switch.
pub const PRINT_SCREEN: Chord = Chord::key(0x2C);
/// `S`, which some laptop keyboards send with Win+Shift for their screenshot key ([`pressed`]).
const VK_S: u32 = 0x53;
/// `dwExtraInfo` on the Win release the mask thread replays, which this hook must always pass. Arbitrary; "GLIM".
const WIN_UP_REPLAY_MARKER: usize = 0x474C_494D;

static HOST: AtomicIsize = AtomicIsize::new(0);
static MESSAGE: AtomicIsize = AtomicIsize::new(0);
static CLAIMED: AtomicU32 = AtomicU32::new(0);
/// `KBDLLHOOKSTRUCT.time` of the claimed key's latest event, for [`release_was_lost`].
static CLAIMED_AT: AtomicU32 = AtomicU32::new(0);
/// The keys Glimpse claims, set once by `start` before the hook is installed.
static KEYS: OnceLock<Keys> = OnceLock::new();
/// What the hook callback sends to the log. A hook callback must return at once, so the formatting and the file
/// write happen on another thread (`start`).
static KEY_LOG: OnceLock<Sender<KeyLog>> = OnceLock::new();

enum KeyLog {
    Line(&'static str),
    Claimed(Chord),
}
/// A held key repeats within the keyboard delay, at most 1 s (Control Panel's longest setting, SPI_GETKEYBOARDDELAY
/// 3). A claimed key pressed again after a longer silence is a new press whose release never reached the hook.
const LOST_RELEASE_GAP_MS: u32 = 1100;

/// Which keys Glimpse claims; None means that key is off.
#[derive(Clone, Copy)]
pub struct Keys {
    pub screenshot: Option<Chord>,
    /// `PRINT_SCREEN` when the switch is on. It captures like the screenshot key.
    pub print_screen: Option<Chord>,
    pub record: Option<Chord>,
    /// The color picker. Alt+Shift+C was the shortcut set for PowerToys Color Picker, which this replaces.
    pub color: Option<Chord>,
    /// The capture timer (`countdown.rs`), Ctrl+Print Screen by default.
    pub timer: Option<Chord>,
}

/// The file whose existence means the shortcut card has shown once; it sits beside the log.
const SHORTCUTS_MARKER: &str = "shortcuts-shown";
/// The screenshot or color key to the picker on screen (`sill::latency`; `docs/performance.md`, Interaction
/// latency). The overlay ends it once painted and uncloaked.
pub(crate) const PICKER: sill::latency::Kind = sill::latency::Kind::open("glimpse.picker");

impl Keys {
    /// The shortcut card's rows for the keys that are on, spelled as the log and pill spell them.
    pub fn shortcut_rows(&self) -> Vec<Shortcut> {
        let timer = crate::countdown::action_label(crate::countdown::KEY_SECONDS);
        let rows = [
            ("Screenshot", self.screenshot),
            ("Screenshot", self.print_screen),
            (timer.as_str(), self.timer),
            ("Record the screen", self.record),
            ("Pick a color", self.color),
        ];
        rows.into_iter().filter_map(|(action, chord)| Some(Shortcut::new(action, chord?.to_string()))).collect()
    }

    /// What the tray says when Windows refuses the keyboard hook: every key that is on won't work.
    pub fn refused_notice(&self) -> String {
        let keys = [self.screenshot, self.print_screen, self.record, self.color, self.timer];
        let chords: Vec<String> = keys.iter().flatten().map(ToString::to_string).collect();
        sill::hotkey::hook_refused_notice(chords.join(" or "), "Glimpse")
    }
}

/// The tray's "Keyboard shortcuts": shows the card for the keys the hook was started with (none before it starts, or
/// with every key off, so nothing shows).
pub fn show_shortcuts() {
    if let Some(keys) = KEYS.get() {
        shortcuts::show("Glimpse", keys.shortcut_rows(), crate::app::log);
    }
}

/// Arms the card for the end of the first capture (`sill::shortcuts::used`). Not with every key off: nothing would
/// show, and the marker would keep it from showing once a key is on.
pub fn arm_shortcuts_first_use() {
    let (Some(keys), Some(log)) = (KEYS.get(), crate::app::log_path()) else { return };
    if !keys.shortcut_rows().is_empty() {
        let marker = log.with_file_name(SHORTCUTS_MARKER);
        shortcuts::arm_first_use(marker, "Glimpse", || keys.shortcut_rows(), crate::app::log);
    }
}

/// The spelling of the record key, for the pill's tooltip; None when Glimpse has no hook (`record-test`) or the key is
/// off.
pub fn record_key_label() -> Option<String> {
    KEYS.get()?.record.map(|chord| chord.to_string())
}

#[derive(Debug, PartialEq)]
enum Action {
    Pass,
    Swallow,
    Capture,
    Record,
    Color,
    Timer,
}

/// Modifiers are read from the system on each press rather than tracked, so a release the hook
/// never saw (Win+L, for one) can't leave the screenshot key capturing forever. `claimed` is the key whose
/// repeats and release are being hidden, or 0.
fn decide(vk: u32, down: bool, m: Modifiers, keys: Keys, claimed: &mut u32) -> Action {
    if *claimed == vk {
        if !down {
            *claimed = 0;
        }
        return Action::Swallow;
    }
    if !down {
        return Action::Pass;
    }
    let fires = |chord: Option<Chord>| chord.is_some_and(|chord| pressed(chord, vk, m));
    let action = if fires(keys.screenshot) || fires(keys.print_screen) {
        Action::Capture
    } else if fires(keys.record) {
        Action::Record
    } else if fires(keys.color) {
        Action::Color
    } else if fires(keys.timer) {
        Action::Timer
    } else {
        return Action::Pass;
    };
    *claimed = vk;
    action
}

/// Whether this key press is `chord`. A Print Screen chord with other modifiers (the timer's Ctrl+Print Screen) also
/// matches Win+Shift+S with those modifiers, because some laptop keyboards send Win+Shift+S for their screenshot key
/// instead of Print Screen: one test laptop does (glimpse.log logs every press of it as Win+Shift+S;
/// its guide gives the real Print Screen only as Fn+T), so Ctrl with it arrives as Ctrl+Win+Shift+S. Plain
/// Print Screen gets no such twin: Win+Shift+S alone is the screenshot key, with its own setting. A chord that
/// already holds Win or Shift gets none either, since the twin would need them for itself.
fn pressed(chord: Chord, vk: u32, m: Modifiers) -> bool {
    if chord.matches(vk, m) {
        return true;
    }
    let own = chord.modifiers;
    let has_twin = chord.vk == PRINT_SCREEN.vk && (own.ctrl || own.alt) && !own.win && !own.shift;
    has_twin && vk == VK_S && m == Modifiers { win: true, shift: true, ..own }
}

/// Whether a press of the claimed key is a new press rather than a repeat, because the claimed press's release never
/// arrived (another hook can swallow it, or a hook ahead can make Windows skip this one; see the module doc). Left
/// alone, the claim would swallow the next screenshot.
fn release_was_lost(claimed: u32, vk: u32, down: bool, ms_since_claimed_event: u32) -> bool {
    claimed != 0 && claimed == vk && down && ms_since_claimed_event > LOST_RELEASE_GAP_MS
}

/// The log line for a claimed press, so a press that never reached the host is visible in the log.
fn claimed_line(chord: &Chord) -> String {
    format!("key claimed: {chord}")
}

fn log_from_hook(entry: KeyLog) {
    if let Some(log) = KEY_LOG.get() {
        // The receiver lives as long as the process; a failed send only loses one diagnostic line.
        let _ = log.send(entry);
    }
}

unsafe extern "system" fn callback(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code == HC_ACTION as i32
        && let Some(keys) = KEYS.get()
    {
        let info = unsafe { &*(lparam.0 as *const KBDLLHOOKSTRUCT) };
        let message = wparam.0 as u32;
        let down = message == WM_KEYDOWN || message == WM_SYSKEYDOWN;
        if down || message == WM_KEYUP || message == WM_SYSKEYUP {
            // Win's release while the mask thread hasn't sent the mask yet is held and replayed after it.
            if mask::holds_back(info, down) {
                return LRESULT(1);
            }
            let modifiers = Modifiers::held();
            let mut claimed = CLAIMED.load(Ordering::Relaxed);
            if release_was_lost(claimed, info.vkCode, down, info.time.wrapping_sub(CLAIMED_AT.load(Ordering::Relaxed))) {
                log_from_hook(KeyLog::Line("a claimed key's release never arrived; treating this press as new"));
                claimed = 0;
            }
            let action = decide(info.vkCode, down, modifiers, *keys, &mut claimed);
            if claimed == info.vkCode {
                CLAIMED_AT.store(info.time, Ordering::Relaxed);
            }
            CLAIMED.store(claimed, Ordering::Relaxed);
            match action {
                Action::Pass => {}
                Action::Swallow => return LRESULT(1),
                Action::Capture | Action::Record | Action::Color | Action::Timer => unsafe {
                    // The mask thread taps an unassigned key so the chord's Win or Alt release is a chord: Start
                    // doesn't open and the front app's menu bar doesn't take focus (`sill::hook::mask`).
                    if modifiers.win || modifiers.alt {
                        mask::chord_fired(info.time);
                    }
                    // Record's key also stops a recording, which opens nothing; the screenshot and color keys always
                    // open the picker (a press while it is open leaves a measure dropped as stale).
                    if matches!(action, Action::Capture | Action::Color) {
                        sill::latency::begin_hooked(PICKER, info.time, info.dwExtraInfo);
                    }
                    let host = HWND(HOST.load(Ordering::Relaxed) as *mut _);
                    let which = match action {
                        Action::Record => crate::app::RECORD,
                        Action::Color => crate::app::COLOR,
                        Action::Timer => crate::countdown::TIMER,
                        _ => 0,
                    };
                    // A hook callback must return at once, so there's no retry here. Posting fails only when
                    // the host window is gone or its queue is full; the key press is then lost, as with any
                    // hotkey pressed while an app hangs.
                    let posted = PostMessageW(Some(host), MESSAGE.load(Ordering::Relaxed) as u32, WPARAM(which), LPARAM(0));
                    // The pressed key and modifiers are the chord that matched.
                    log_from_hook(KeyLog::Claimed(Chord { modifiers, vk: info.vkCode }));
                    if posted.is_err() {
                        log_from_hook(KeyLog::Line("key press lost: the host window didn't take it"));
                    }
                    return LRESULT(1);
                },
            }
        }
    }
    unsafe { CallNextHookEx(None, code, wparam, lparam) }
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

/// Starts the hook. It posts `message` to `host` on each enabled key, with `app::RECORD` in wParam for the record key.
/// Its own thread keeps typing responsive while the main thread captures and encodes.
pub fn start(host: HWND, message: u32, keys: Keys) -> windows::core::Result<()> {
    sill::latency::init(crate::app::log);
    // `start` runs once; a second call keeps the first keys.
    let _ = KEYS.set(keys);
    HOST.store(host.0 as isize, Ordering::Relaxed);
    MESSAGE.store(message as isize, Ordering::Relaxed);
    let (log_lines, log_receiver) = std::sync::mpsc::channel::<KeyLog>();
    if KEY_LOG.set(log_lines).is_ok() {
        std::thread::spawn(move || {
            for entry in log_receiver {
                match entry {
                    KeyLog::Line(line) => crate::app::log(line),
                    KeyLog::Claimed(chord) => crate::app::log(&claimed_line(&chord)),
                }
            }
        });
    }
    // Before the hook, so the first chord already has a mask thread.
    mask::start("glimpse-mask", WIN_UP_REPLAY_MARKER)?;
    let started = sill::hook::start(sill::hook::Config {
        thread_name: "glimpse-keyboard",
        callback,
        on_install: reset_claims,
        log: crate::app::log,
        // A failed reinstall is logged on each retry, which is all Glimpse does: it has no UI for it.
        on_health: Box::new(|_| {}),
    });
    // With "recycle: exiting" from the copy before, this line times the gap without the hook.
    if started.is_ok() && sill::supervise::recycled() {
        crate::app::log("recycle: keyboard hook back");
    }
    started
}

#[cfg(test)]
mod tests {
    use super::*;

    // Win32 virtual-key codes, as the u32 the hook receives in `vkCode`.
    const VK_S: u32 = 0x53;
    const VK_R: u32 = 0x52;
    const VK_PRINT: u32 = 0x2C;
    const VK_C: u32 = 0x43;

    const CHORD: Modifiers = Modifiers { win: true, shift: true, ctrl: false, alt: false };
    const NONE: Modifiers = Modifiers { win: false, shift: false, ctrl: false, alt: false };

    fn chord(text: &str) -> Option<Chord> {
        Some(text.parse().unwrap())
    }

    /// The default keys, with Print Screen on.
    fn both() -> Keys {
        Keys {
            screenshot: chord("Win+Shift+S"),
            print_screen: Some(PRINT_SCREEN),
            record: chord("Win+Shift+R"),
            color: chord("Alt+Shift+C"),
            timer: chord("Ctrl+PrintScreen"),
        }
    }

    #[test]
    fn the_shortcut_rows_follow_the_keys_that_are_on() {
        let row = |action: &str, keys: &str| Shortcut::new(action, keys);
        assert_eq!(
            both().shortcut_rows(),
            [
                row("Screenshot", "Win+Shift+S"),
                row("Screenshot", "PrintScreen"),
                row("Capture in 3 s", "Ctrl+PrintScreen"),
                row("Record the screen", "Win+Shift+R"),
                row("Pick a color", "Alt+Shift+C"),
            ]
        );
        let some_off = Keys { print_screen: None, timer: None, color: None, ..both() };
        assert_eq!(some_off.shortcut_rows(), [row("Screenshot", "Win+Shift+S"), row("Record the screen", "Win+Shift+R")]);
    }

    #[test]
    fn a_refused_hook_names_every_key_that_is_on() {
        let keys = Keys { record: None, color: None, timer: None, ..both() };
        assert_eq!(
            keys.refused_notice(),
            "Windows didn't let Glimpse use Win+Shift+S or PrintScreen. Restart Glimpse to try again."
        );
    }

    #[test]
    fn ctrl_print_screen_starts_the_timer_and_print_screen_alone_still_captures() {
        let ctrl = Modifiers { ctrl: true, ..NONE };
        let mut claimed = 0;
        assert_eq!(decide(0x2C, true, ctrl, both(), &mut claimed), Action::Timer);
        assert_eq!(decide(0x2C, false, ctrl, both(), &mut claimed), Action::Swallow);
        assert_eq!(decide(0x2C, true, NONE, both(), &mut claimed), Action::Capture);
        let off = Keys { timer: None, ..both() };
        let mut claimed = 0;
        assert_eq!(decide(0x2C, true, ctrl, off, &mut claimed), Action::Pass);
    }

    #[test]
    fn a_screenshot_key_that_sends_win_shift_s_starts_the_timer_with_ctrl() {
        // Some laptops send Win+Shift+S for their screenshot key, so Ctrl with it is Ctrl+Win+Shift+S.
        let ctrl_chord = Modifiers { ctrl: true, ..CHORD };
        let mut claimed = 0;
        assert_eq!(decide(VK_S, true, ctrl_chord, both(), &mut claimed), Action::Timer);
        assert_eq!(decide(VK_S, true, ctrl_chord, both(), &mut claimed), Action::Swallow);
        assert_eq!(decide(VK_S, false, ctrl_chord, both(), &mut claimed), Action::Swallow);
        // The key alone still captures at once.
        assert_eq!(decide(VK_S, true, CHORD, both(), &mut claimed), Action::Capture);
        let mut claimed = 0;
        // Off, or set to a chord that isn't Print Screen's, the timer leaves Ctrl+Win+Shift+S alone.
        assert_eq!(decide(VK_S, true, ctrl_chord, Keys { timer: None, ..both() }, &mut claimed), Action::Pass);
        assert_eq!(decide(VK_S, true, ctrl_chord, Keys { timer: chord("Ctrl+F9"), ..both() }, &mut claimed), Action::Pass);
        // Only the timer's own modifiers count: Ctrl+Alt with the key isn't Ctrl+Print Screen.
        let ctrl_alt_chord = Modifiers { alt: true, ..ctrl_chord };
        assert_eq!(decide(VK_S, true, ctrl_alt_chord, both(), &mut claimed), Action::Pass);
        // A timer on Alt+Print Screen gets the same twin.
        let alt_timer = Keys { timer: chord("Alt+PrintScreen"), ..both() };
        assert_eq!(decide(VK_S, true, Modifiers { alt: true, ..CHORD }, alt_timer, &mut claimed), Action::Timer);
    }

    #[test]
    fn plain_print_screen_has_no_win_shift_s_twin() {
        // With the screenshot key off, Win+Shift+S stays Windows' own even while the Print Screen switch is on.
        let keys = Keys { screenshot: None, ..both() };
        let mut claimed = 0;
        assert_eq!(decide(VK_S, true, CHORD, keys, &mut claimed), Action::Pass);
        assert_eq!(decide(VK_PRINT, true, NONE, keys, &mut claimed), Action::Capture);
    }

    #[test]
    fn a_claimed_press_after_a_long_silence_is_new() {
        // Held: the first repeat comes within the keyboard delay, so it stays a repeat.
        assert!(!release_was_lost(VK_S, VK_S, true, 1000));
        // The release was lost and the key pressed again later.
        assert!(release_was_lost(VK_S, VK_S, true, 1500));
        // Releases, other keys, and nothing claimed never count.
        assert!(!release_was_lost(VK_S, VK_S, false, 1500));
        assert!(!release_was_lost(VK_S, VK_R, true, 1500));
        assert!(!release_was_lost(0, 0, true, 1500));
    }

    #[test]
    fn a_claimed_key_is_logged_by_its_spelling() {
        let chord = |modifiers, vk| claimed_line(&Chord { modifiers, vk });
        assert_eq!(chord(CHORD, VK_S), "key claimed: Win+Shift+S");
        assert_eq!(chord(NONE, VK_PRINT), "key claimed: PrintScreen");
        assert_eq!(chord(CHORD, VK_R), "key claimed: Win+Shift+R");
        assert_eq!(chord(Modifiers { alt: true, shift: true, ..NONE }, VK_C), "key claimed: Alt+Shift+C");
    }

    #[test]
    fn the_chord_fires_once_and_hides_repeats_and_release() {
        let mut claimed = 0;
        assert_eq!(decide(VK_S, true, CHORD, both(), &mut claimed), Action::Capture);
        assert_eq!(decide(VK_S, true, CHORD, both(), &mut claimed), Action::Swallow);
        assert_eq!(decide(VK_S, false, CHORD, both(), &mut claimed), Action::Swallow);
        assert_eq!(claimed, 0);
    }

    #[test]
    fn a_held_chord_still_hides_s_after_modifiers_lift() {
        let mut claimed = 0;
        decide(VK_S, true, CHORD, both(), &mut claimed);
        assert_eq!(decide(VK_S, false, NONE, both(), &mut claimed), Action::Swallow);
    }

    #[test]
    fn typing_is_left_alone() {
        let mut claimed = 0;
        let shift_only = Modifiers { shift: true, ..NONE };
        assert_eq!(decide(VK_S, true, shift_only, both(), &mut claimed), Action::Pass);
        assert_eq!(decide(VK_S, false, shift_only, both(), &mut claimed), Action::Pass);
        assert_eq!(decide(0x41, true, CHORD, both(), &mut claimed), Action::Pass);
    }

    #[test]
    fn other_chords_are_left_alone() {
        let mut claimed = 0;
        // Ctrl+Win+Shift+S is the timer's twin (`a_screenshot_key_that_sends_win_shift_s_starts_the_timer_with_ctrl`).
        assert_eq!(decide(VK_S, true, Modifiers { alt: true, ..CHORD }, both(), &mut claimed), Action::Pass);
        assert_eq!(decide(VK_PRINT, true, Modifiers { alt: true, ..NONE }, both(), &mut claimed), Action::Pass);
    }

    #[test]
    fn print_screen_fires_alone_and_respects_the_config() {
        let mut claimed = 0;
        assert_eq!(decide(VK_PRINT, true, NONE, both(), &mut claimed), Action::Capture);
        assert_eq!(decide(VK_PRINT, false, NONE, both(), &mut claimed), Action::Swallow);
        let off = Keys { print_screen: None, ..both() };
        assert_eq!(decide(VK_PRINT, true, NONE, off, &mut claimed), Action::Pass);
    }

    #[test]
    fn win_shift_r_records_and_respects_the_config() {
        let mut claimed = 0;
        assert_eq!(decide(VK_R, true, CHORD, both(), &mut claimed), Action::Record);
        assert_eq!(decide(VK_R, false, CHORD, both(), &mut claimed), Action::Swallow);
        assert_eq!(decide(VK_R, true, Modifiers { shift: true, ..NONE }, both(), &mut claimed), Action::Pass);
        let off = Keys { record: None, ..both() };
        assert_eq!(decide(VK_R, true, CHORD, off, &mut claimed), Action::Pass);
    }

    #[test]
    fn alt_shift_c_picks_a_color_and_leaves_alt_c_alone() {
        let alt_shift = Modifiers { alt: true, shift: true, ..NONE };
        let mut claimed = 0;
        assert_eq!(decide(VK_C, true, alt_shift, both(), &mut claimed), Action::Color);
        assert_eq!(decide(VK_C, false, alt_shift, both(), &mut claimed), Action::Swallow);
        // Other programs map Alt+C to copy; Win+Shift+C and Ctrl+Shift+C (a terminal's copy) aren't ours either.
        assert_eq!(decide(VK_C, true, Modifiers { alt: true, ..NONE }, both(), &mut claimed), Action::Pass);
        assert_eq!(decide(VK_C, true, CHORD, both(), &mut claimed), Action::Pass);
        assert_eq!(decide(VK_C, true, Modifiers { ctrl: true, shift: true, ..NONE }, both(), &mut claimed), Action::Pass);
        let off = Keys { color: None, ..both() };
        assert_eq!(decide(VK_C, true, alt_shift, off, &mut claimed), Action::Pass);
    }

    #[test]
    fn each_key_can_be_set_to_another_chord() {
        let keys = Keys {
            screenshot: chord("Ctrl+Alt+S"),
            print_screen: None,
            record: chord("Win+F9"),
            color: chord("Ctrl+Shift+Win+C"),
            timer: None,
        };
        let ctrl_alt = Modifiers { ctrl: true, alt: true, ..NONE };
        let win = Modifiers { win: true, ..NONE };
        let mut claimed = 0;
        assert_eq!(decide(VK_S, true, ctrl_alt, keys, &mut claimed), Action::Capture);
        assert_eq!(decide(VK_S, false, ctrl_alt, keys, &mut claimed), Action::Swallow);
        assert_eq!(decide(0x78, true, win, keys, &mut claimed), Action::Record);
        assert_eq!(decide(0x78, false, win, keys, &mut claimed), Action::Swallow);
        let ctrl_shift_win = Modifiers { ctrl: true, shift: true, win: true, ..NONE };
        assert_eq!(decide(VK_C, true, ctrl_shift_win, keys, &mut claimed), Action::Color);
        assert_eq!(decide(VK_C, false, ctrl_shift_win, keys, &mut claimed), Action::Swallow);
        // The old defaults no longer fire, and neither does Print Screen, which is off.
        assert_eq!(decide(VK_S, true, CHORD, keys, &mut claimed), Action::Pass);
        assert_eq!(decide(VK_R, true, CHORD, keys, &mut claimed), Action::Pass);
        assert_eq!(decide(VK_PRINT, true, NONE, keys, &mut claimed), Action::Pass);
    }
}
