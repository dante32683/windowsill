//! Claims Stash's key (Win+V by default, `"hotkey"` in settings) with a low-level keyboard hook, so Windows' clipboard
//! panel never opens on Win+V. The hook's thread, its reinstall after a pause, and the Start-menu mask are
//! `sill::hook` and `sill::hook::mask`, shared with Glimpse; this file is Stash's key policy and its messages to the
//! UI.
//!
//! Don't register keyboard Raw Input in this process to watch the hook instead (`docs/decisions.md`, 2026-11-13,
//! measured on a desktop PC): once a process has registered keyboard Raw Input, even if it removes the registration at
//! once, Windows calls neither this process's hook nor any hook behind it while this process owns the foreground.

use sill::{
    hook::{Health, mask},
    hotkey::{Chord, Modifiers},
};
use std::sync::{
    OnceLock,
    atomic::{AtomicBool, AtomicIsize, AtomicU32, AtomicU64, Ordering},
    mpsc::{self, Receiver, Sender},
};
use windows::Win32::{
    Foundation::{HWND, LPARAM, LRESULT, WPARAM},
    System::Performance::QueryPerformanceCounter,
    UI::{
        Input::KeyboardAndMouse::{
            GetKeyState, VK_BROWSER_BACK, VK_CAPITAL, VK_CONTROL, VK_F13, VK_F24, VK_LAUNCH_APP2, VK_LCONTROL, VK_LMENU,
            VK_LSHIFT, VK_LWIN, VK_MENU, VK_RCONTROL, VK_RMENU, VK_RSHIFT, VK_RWIN, VK_SHIFT, VK_SNAPSHOT,
        },
        WindowsAndMessaging::{
            CallNextHookEx, HC_ACTION, KBDLLHOOKSTRUCT, LLKHF_EXTENDED, PostMessageW, WM_KEYDOWN, WM_KEYUP, WM_SYSKEYDOWN,
            WM_SYSKEYUP,
        },
    },
};

/// The default key, and the spelling `"hotkey"` in settings.json takes. Windows' own clipboard panel is Win+V.
pub const DEFAULT_HOTKEY: &str = "Win+V";
/// `dwExtraInfo` on the Win release the mask thread replays, which this hook must always pass. Arbitrary; "STAS".
const WIN_UP_REPLAY_MARKER: usize = 0x5354_4153;
/// `dwExtraInfo` on every key Stash sends with `SendInput` (the paste keys), which panel mode must let through. "STSH".
pub const STASH_INPUT: usize = 0x5354_5348;
/// The `vk` posted to the host as a panel key to mean "close the panel": an Alt press, a key meant for another program
/// (`panel_action`), or a click outside Stash (`dismiss.rs`).
pub const CLOSES_PANEL: u16 = VK_MENU.0;
/// Bits of the `lparam` a panel key carries: the scan code in the low 16 bits, then these flags.
pub const KEY_EXTENDED: isize = 1 << 16;
pub const KEY_CTRL: isize = 1 << 17;
pub const KEY_SHIFT: isize = 1 << 18;
pub const KEY_CAPS: isize = 1 << 19;

/// The key Stash claims, set once by `start` before the hook is installed.
static CHORD: OnceLock<Chord> = OnceLock::new();
static HOST: AtomicIsize = AtomicIsize::new(0);
static MESSAGE: AtomicU32 = AtomicU32::new(0);
static CLAIMED: AtomicU32 = AtomicU32::new(0);
/// The message that carries a typed key to the host while the panel is open (`WM_PANEL_KEY` in `app.rs`).
static PANEL_MESSAGE: AtomicU32 = AtomicU32::new(0);
/// While set, the callback swallows every key except modifiers and Stash's own input, and posts it to the host: the
/// panel never takes focus, so this is how it hears the keyboard. Set from the callback when the key fires (before the
/// UI thread has run) and from the UI thread when the panel opens; cleared by the UI thread whenever it hides or a
/// menu or dialog (which take real focus and keys) is up.
static PANEL_KEYS: AtomicBool = AtomicBool::new(false);
/// Whether the hook is installed, so the panel can fall back to taking focus when it can't hear keys.
static KEYS_AVAILABLE: AtomicBool = AtomicBool::new(false);
/// The keys whose press panel mode posted to the panel and hid from everything else, one bit per virtual key (0 to
/// 255): only their releases are hidden too. Every other release passes, in panel mode or not, so Windows always sees
/// a key it saw go down come back up. A key whose press went through before panel mode started (Enter picking a menu
/// item, which runs with panel mode off, `App::with_real_focus`) and whose release came after it had its release
/// swallowed, and Windows then kept the key down: the next Enter or Esc anywhere arrived as a repeat, which the
/// preview card ignores (HuntPeepKeep's lost Keep on top, batch journey runs of 2026-11-26).
static POSTED: PostedKeys = PostedKeys::new();

/// A set of virtual keys (0 to 255), one bit each, safe to change from the hook callback.
struct PostedKeys([AtomicU64; 4]);

impl PostedKeys {
    const fn new() -> PostedKeys {
        PostedKeys([const { AtomicU64::new(0) }; 4])
    }

    /// Marks or clears `vk`: marked on a press panel mode posted, cleared on any other press.
    fn set(&self, vk: u32, posted: bool) {
        let Some(word) = self.0.get((vk / 64) as usize) else { return };
        let bit = 1u64 << (vk % 64);
        if posted {
            word.fetch_or(bit, Ordering::Relaxed);
        } else {
            word.fetch_and(!bit, Ordering::Relaxed);
        }
    }

    /// Whether `vk`'s press was posted, clearing the mark: asked on its release.
    fn take(&self, vk: u32) -> bool {
        let Some(word) = self.0.get((vk / 64) as usize) else { return false };
        let bit = 1u64 << (vk % 64);
        word.fetch_and(!bit, Ordering::Relaxed) & bit != 0
    }

    fn clear(&self) {
        for word in &self.0 {
            word.store(0, Ordering::Relaxed);
        }
    }
}
/// Event time (ms) of the last Win key-down this hook saw, or 0 after its release.
static WIN_DOWN_AT: AtomicU32 = AtomicU32::new(0);
/// How long a seen Win press counts as held without a repeat. Holding Win repeats it well within this.
const WIN_SEEN_MS: u32 = 2000;

/// Routes the panel's keys through the hook (see `PANEL_KEYS`). Does nothing when the hook isn't running.
pub fn set_panel_keys(on: bool) {
    PANEL_KEYS.store(on && KEYS_AVAILABLE.load(Ordering::Relaxed), Ordering::Relaxed);
}

/// Asks the host to close the panel, as an Alt press does. Safe from any thread and from a hook callback: it only
/// posts a message.
pub fn post_close() {
    let host = HWND(HOST.load(Ordering::Relaxed) as *mut _);
    // The host may already be closing; nothing to do then.
    let _ =
        unsafe { PostMessageW(Some(host), PANEL_MESSAGE.load(Ordering::Relaxed), WPARAM(usize::from(CLOSES_PANEL)), LPARAM(0)) };
}

/// Whether the hook swallowed a key's press and waits for its release: a quiet restart (`sill::recycle`) waits, so
/// the release never leaks to the focused app.
pub fn key_claimed() -> bool {
    CLAIMED.load(Ordering::Relaxed) != 0
}

/// True when the hook is installed and so can feed the panel its keys.
pub fn keys_available() -> bool {
    KEYS_AVAILABLE.load(Ordering::Relaxed)
}

/// What the callback does with a key while `PANEL_KEYS` is set.
#[derive(Debug, PartialEq)]
enum PanelAction {
    /// Reaches the target untouched.
    Pass,
    /// Reaches the target, and the host closes the panel (Alt: Alt+Tab must work, and swallowing a lone Alt would
    /// leave the target's menu bar to open on the half it did see).
    PassAndClose,
    /// Goes to the panel only: posted to the host, and neither the target nor any other hook sees it. Its release is
    /// hidden as well (`POSTED`).
    Post,
}

/// Win passes untouched and doesn't close the panel, since the chord's own Win comes before its letter. Alt closes
/// unless the chord uses Alt itself. Keys meant for another program pass and close the panel: a key pressed with Win
/// held (Glimpse's Win+Shift+S, Win+D), Print Screen (Glimpse), and F13 to F24 (one laptop's extra key arrives as F20,
/// for Scout); before 2026-11-14 the panel took them, so Win+Shift+S did nothing until the panel closed. Browser,
/// volume, and media keys pass and leave it open. `win` is whether Win is held. A release reaching here is one whose
/// press was not posted (the callback hides those first, `POSTED`), so it passes.
fn panel_action(vk: u32, down: bool, extra_info: usize, chord_uses_alt: bool, win: bool) -> PanelAction {
    const PASSING: [u16; 9] =
        [VK_SHIFT.0, VK_LSHIFT.0, VK_RSHIFT.0, VK_CONTROL.0, VK_LCONTROL.0, VK_RCONTROL.0, VK_CAPITAL.0, VK_LWIN.0, VK_RWIN.0];
    const ALT: [u16; 3] = [VK_MENU.0, VK_LMENU.0, VK_RMENU.0];
    if extra_info == STASH_INPUT || vk == u32::from(sill::hook::mask::MENU_MASK_KEY) {
        return PanelAction::Pass;
    }
    if PASSING.iter().any(|m| u32::from(*m) == vk) {
        return PanelAction::Pass;
    }
    if ALT.iter().any(|m| u32::from(*m) == vk) {
        return if down && !chord_uses_alt { PanelAction::PassAndClose } else { PanelAction::Pass };
    }
    if (u32::from(VK_BROWSER_BACK.0)..=u32::from(VK_LAUNCH_APP2.0)).contains(&vk) {
        return PanelAction::Pass;
    }
    if !down {
        return PanelAction::Pass;
    }
    let for_another_program = win || vk == u32::from(VK_SNAPSHOT.0) || (u32::from(VK_F13.0)..=u32::from(VK_F24.0)).contains(&vk);
    if for_another_program { PanelAction::PassAndClose } else { PanelAction::Post }
}

/// What the panel needs to know about a key beyond its code, packed for the message's `lparam`.
fn panel_key_lparam(info: &KBDLLHOOKSTRUCT, m: Modifiers, caps: bool) -> isize {
    let mut lparam = (info.scanCode & 0xFFFF) as isize;
    if info.flags.contains(LLKHF_EXTENDED) {
        lparam |= KEY_EXTENDED;
    }
    if m.ctrl {
        lparam |= KEY_CTRL;
    }
    if m.shift {
        lparam |= KEY_SHIFT;
    }
    if caps {
        lparam |= KEY_CAPS;
    }
    lparam
}

#[derive(Debug, PartialEq)]
enum Action {
    Pass,
    Swallow,
    Fire,
}

/// Modifiers are read from the system on each press. For a Win chord, Win is also taken from the presses this hook
/// saw, since an app that holds Win back (PowerToys Grab And Move) re-sends it only after the key; that seen press
/// expires after `WIN_SEEN_MS` so a release the hook never saw (Win+L) can't leave the key opening the panel.
/// `claimed` is the key whose repeats and release are hidden.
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

pub fn now_ticks() -> i64 {
    let mut t = 0;
    unsafe {
        // QPC is guaranteed on supported Windows versions; zero is a safe timing fallback if it fails.
        let _ = QueryPerformanceCounter(&mut t);
    }
    t
}

unsafe extern "system" fn callback(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code == HC_ACTION as i32
        && let Some(chord) = CHORD.get()
    {
        let info = unsafe { &*(lparam.0 as *const KBDLLHOOKSTRUCT) };
        let message = wparam.0 as u32;
        let down = message == WM_KEYDOWN || message == WM_SYSKEYDOWN;
        if down || message == WM_KEYUP || message == WM_SYSKEYUP {
            if info.vkCode == u32::from(VK_LWIN.0) || info.vkCode == u32::from(VK_RWIN.0) {
                WIN_DOWN_AT.store(if down { info.time.max(1) } else { 0 }, Ordering::Relaxed);
            }
            // Win's release while the mask thread hasn't sent the mask yet is held and replayed after it.
            if mask::holds_back(info, down) {
                return LRESULT(1);
            }
            let seen = WIN_DOWN_AT.load(Ordering::Relaxed);
            let win_seen = seen != 0 && info.time.wrapping_sub(seen) < WIN_SEEN_MS;
            let mut modifiers = Modifiers::held();
            modifiers.win |= chord.modifiers.win && win_seen;
            let mut claimed = CLAIMED.load(Ordering::Relaxed);
            let action = decide(chord, info.vkCode, down, modifiers, &mut claimed);
            CLAIMED.store(claimed, Ordering::Relaxed);
            match action {
                Action::Pass => {
                    // A release is hidden exactly when its press was posted to the panel, whether or not the
                    // panel is still open.
                    if !down && POSTED.take(info.vkCode) {
                        return LRESULT(1);
                    }
                    let action = PANEL_KEYS.load(Ordering::Relaxed).then(|| {
                        let win = modifiers.win || win_seen;
                        panel_action(info.vkCode, down, info.dwExtraInfo, chord.modifiers.alt, win)
                    });
                    if down {
                        POSTED.set(info.vkCode, action == Some(PanelAction::Post));
                    }
                    if let Some(action) = action.filter(|action| *action != PanelAction::Pass) {
                        let post = action == PanelAction::Post;
                        let (vk, lparam) = if post {
                            let caps = unsafe { GetKeyState(i32::from(VK_CAPITAL.0)) } & 1 != 0;
                            (info.vkCode as usize, panel_key_lparam(info, modifiers, caps))
                        } else {
                            (usize::from(CLOSES_PANEL), 0)
                        };
                        // The key's own time and stamp, for the latency line of what it changes.
                        sill::latency::stamp_hooked(info.time, info.dwExtraInfo);
                        let host = HWND(HOST.load(Ordering::Relaxed) as *mut _);
                        // The host may already be closing. Never block or log from this time-limited callback.
                        let _ = unsafe {
                            PostMessageW(Some(host), PANEL_MESSAGE.load(Ordering::Relaxed), WPARAM(vk), LPARAM(lparam))
                        };
                        if post {
                            return LRESULT(1);
                        }
                    }
                }
                Action::Swallow => return LRESULT(1),
                Action::Fire => unsafe {
                    sill::latency::begin_hooked(crate::panel::timed::OPEN, info.time, info.dwExtraInfo);
                    // Before the post, so keys typed right after the press already go to the panel.
                    PANEL_KEYS.store(true, Ordering::Relaxed);
                    if chord.needs_mask() {
                        mask::chord_fired(info.time);
                    }
                    let host = HWND(HOST.load(Ordering::Relaxed) as *mut _);
                    // The host may already be closing. Never block or log from this time-limited callback.
                    let _ = PostMessageW(Some(host), MESSAGE.load(Ordering::Relaxed), WPARAM(0), LPARAM(now_ticks() as isize));
                    return LRESULT(1);
                },
            }
        }
    }
    unsafe { CallNextHookEx(None, code, wparam, lparam) }
}

/// After each install: a key claimed or posted under a removed hook never sent its release here, and a Win press it
/// saw may have been released unseen. The mask state is left alone: a Win release the old hook held is still replayed
/// by the mask thread.
fn reset_claims() {
    CLAIMED.store(0, Ordering::Relaxed);
    WIN_DOWN_AT.store(0, Ordering::Relaxed);
    POSTED.clear();
}

/// The hook thread lives until the process exits, which also releases the hook. Health changes are queued before
/// `health_message` wakes the host.
pub struct Hook {
    health: Receiver<Option<&'static str>>,
}

impl Hook {
    /// Some(reason) means the key is unavailable; None means a reinstall brought it back.
    pub fn take_health_change(&self) -> Option<Option<&'static str>> {
        self.health.try_recv().ok()
    }
}

fn report_health(sender: &Sender<Option<&'static str>>, message: u32, health: Health) {
    let reason = match health {
        Health::Lost => Some("Windows removed the keyboard hook and refused a new one."),
        Health::Restored => None,
    };
    KEYS_AVAILABLE.store(reason.is_none(), Ordering::Relaxed);
    // A disconnected receiver means the app is already shutting down.
    if sender.send(reason).is_err() {
        return;
    }
    let host = HWND(HOST.load(Ordering::Relaxed) as *mut _);
    if let Err(error) = unsafe { PostMessageW(Some(host), message, WPARAM(0), LPARAM(0)) } {
        crate::app::log(&format!("hook health notification: {error}"));
    }
}

/// Posts `message` when `chord` is pressed (QPC press time in lparam), and `health_message` when availability changes.
pub fn start(host: HWND, message: u32, health_message: u32, panel_key_message: u32, chord: Chord) -> windows::core::Result<Hook> {
    // `start` runs once; a second call keeps the first key.
    let _ = CHORD.set(chord);
    sill::latency::init(crate::app::log);
    HOST.store(host.0 as isize, Ordering::Relaxed);
    MESSAGE.store(message, Ordering::Relaxed);
    PANEL_MESSAGE.store(panel_key_message, Ordering::Relaxed);
    // Before the hook, so the first press already has a mask thread.
    mask::start("stash-mask", WIN_UP_REPLAY_MARKER)?;
    let (health_sender, health) = mpsc::channel();
    sill::hook::start(sill::hook::Config {
        thread_name: "stash-keyboard",
        callback,
        on_install: reset_claims,
        log: crate::app::log,
        on_health: Box::new(move |change| report_health(&health_sender, health_message, change)),
    })?;
    KEYS_AVAILABLE.store(true, Ordering::Relaxed);
    Ok(Hook { health })
}

#[cfg(test)]
mod tests {
    use super::*;

    const WIN: Modifiers = Modifiers { win: true, shift: false, ctrl: false, alt: false };
    const NONE: Modifiers = Modifiers { win: false, shift: false, ctrl: false, alt: false };
    const VK_V: u32 = 0x56;

    fn win_v() -> Chord {
        DEFAULT_HOTKEY.parse().unwrap()
    }

    const VK_A: u32 = 0x41;
    const VK_TAB: u32 = 0x09;

    /// `panel_action` for a key with no Win held.
    fn plain(vk: u32, down: bool, extra_info: usize, chord_uses_alt: bool) -> PanelAction {
        panel_action(vk, down, extra_info, chord_uses_alt, false)
    }

    #[test]
    fn panel_mode_posts_and_swallows_key_presses() {
        for vk in [VK_A, VK_TAB, 0x0D, 0x1B, 0x26, 0xE7] {
            assert_eq!(plain(vk, true, 0, false), PanelAction::Post);
        }
    }

    #[test]
    fn a_release_is_hidden_only_when_its_press_was_posted() {
        const ENTER: u32 = 0x0D;
        let posted = PostedKeys::new();
        // Enter typed into the panel: its press was posted, so its release is hidden, once.
        posted.set(ENTER, true);
        assert!(posted.take(ENTER));
        assert!(!posted.take(ENTER));
        // Enter picking a menu item: the press went through with panel mode off (the press clears the mark) and the
        // release came once panel mode was back. The release passes, so Windows sees Enter come back up.
        posted.set(ENTER, true);
        posted.set(ENTER, false);
        assert!(!posted.take(ENTER));
        assert_eq!(plain(ENTER, false, 0, false), PanelAction::Pass);
        // Keys are tracked one by one, across the whole range, and a reinstall forgets them all.
        for vk in [0, 63, 64, 0x1B, 255] {
            posted.set(vk, true);
        }
        assert!(posted.take(255) && posted.take(64) && !posted.take(65));
        posted.clear();
        assert!(!posted.take(0) && !posted.take(63) && !posted.take(0x1B));
        // A code past the table (never sent by Windows) is ignored rather than panicking in the callback.
        posted.set(256, true);
        assert!(!posted.take(256));
    }

    #[test]
    fn panel_mode_passes_modifiers_so_their_state_stays_true() {
        for vk in [VK_SHIFT, VK_LSHIFT, VK_RSHIFT, VK_CONTROL, VK_LCONTROL, VK_RCONTROL, VK_CAPITAL, VK_LWIN, VK_RWIN] {
            for down in [true, false] {
                assert_eq!(plain(u32::from(vk.0), down, 0, false), PanelAction::Pass);
            }
        }
    }

    #[test]
    fn panel_mode_passes_stashs_own_input_and_the_start_menu_mask() {
        assert_eq!(plain(0x56, true, STASH_INPUT, false), PanelAction::Pass);
        assert_eq!(plain(0x11, false, STASH_INPUT, false), PanelAction::Pass);
        let mask = u32::from(sill::hook::mask::MENU_MASK_KEY);
        assert_eq!(plain(mask, true, 0, false), PanelAction::Pass);
        assert_eq!(plain(mask, false, 0, false), PanelAction::Pass);
    }

    #[test]
    fn alt_closes_the_panel_and_passes_unless_the_key_itself_uses_alt() {
        for vk in [VK_MENU, VK_LMENU, VK_RMENU] {
            assert_eq!(plain(u32::from(vk.0), true, 0, false), PanelAction::PassAndClose);
            assert_eq!(plain(u32::from(vk.0), false, 0, false), PanelAction::Pass);
            assert_eq!(plain(u32::from(vk.0), true, 0, true), PanelAction::Pass);
        }
    }

    #[test]
    fn keys_for_other_programs_pass_close_the_panel_and_release_through() {
        const VK_S: u32 = 0x53;
        // Glimpse's Win+Shift+S: the S passes, and so does its release once Win is up again.
        assert_eq!(panel_action(VK_S, true, 0, false, true), PanelAction::PassAndClose);
        assert_eq!(panel_action(VK_S, false, 0, false, false), PanelAction::Pass);
        for vk in [VK_SNAPSHOT, VK_F13, VK_F24] {
            assert_eq!(plain(u32::from(vk.0), true, 0, false), PanelAction::PassAndClose);
        }
        // Volume and media keys pass and leave the panel open.
        assert_eq!(plain(0xAF, true, 0, false), PanelAction::Pass);
        assert_eq!(plain(0xAF, false, 0, false), PanelAction::Pass);
    }

    #[test]
    fn the_default_key_is_win_v() {
        assert_eq!(win_v(), Chord { modifiers: WIN, vk: VK_V });
    }

    #[test]
    fn win_v_fires_once_and_hides_repeats_and_release() {
        let mut claimed = 0;
        assert_eq!(decide(&win_v(), VK_V, true, WIN, &mut claimed), Action::Fire);
        assert_eq!(decide(&win_v(), VK_V, true, WIN, &mut claimed), Action::Swallow);
        assert_eq!(decide(&win_v(), VK_V, false, NONE, &mut claimed), Action::Swallow);
        assert_eq!(claimed, 0);
    }

    #[test]
    fn typing_and_other_chords_are_left_alone() {
        let mut claimed = 0;
        let chord = win_v();
        assert_eq!(decide(&chord, VK_V, true, NONE, &mut claimed), Action::Pass);
        assert_eq!(decide(&chord, VK_V, true, Modifiers { ctrl: true, ..NONE }, &mut claimed), Action::Pass);
        assert_eq!(decide(&chord, VK_V, true, Modifiers { shift: true, ..WIN }, &mut claimed), Action::Pass);
        assert_eq!(decide(&chord, 0x41, true, WIN, &mut claimed), Action::Pass);
    }

    #[test]
    fn another_win_chord_fires_and_win_v_no_longer_does() {
        let chord: Chord = "Win+Shift+C".parse().unwrap();
        let win_shift = Modifiers { shift: true, ..WIN };
        let mut claimed = 0;
        assert_eq!(decide(&chord, 0x43, true, win_shift, &mut claimed), Action::Fire);
        assert_eq!(decide(&chord, 0x43, false, win_shift, &mut claimed), Action::Swallow);
        assert_eq!(decide(&chord, 0x43, true, WIN, &mut claimed), Action::Pass);
        assert_eq!(decide(&chord, VK_V, true, WIN, &mut claimed), Action::Pass);
    }

    #[test]
    fn a_ctrl_alt_chord_fires_only_with_exactly_those_modifiers() {
        let chord: Chord = "Ctrl+Alt+V".parse().unwrap();
        let ctrl_alt = Modifiers { ctrl: true, alt: true, ..NONE };
        let mut claimed = 0;
        assert_eq!(decide(&chord, VK_V, true, ctrl_alt, &mut claimed), Action::Fire);
        assert_eq!(decide(&chord, VK_V, false, NONE, &mut claimed), Action::Swallow);
        assert_eq!(decide(&chord, VK_V, true, Modifiers { ctrl: true, ..NONE }, &mut claimed), Action::Pass);
        assert_eq!(decide(&chord, VK_V, true, Modifiers { shift: true, ..ctrl_alt }, &mut claimed), Action::Pass);
        assert_eq!(decide(&chord, VK_V, true, WIN, &mut claimed), Action::Pass);
    }
}
