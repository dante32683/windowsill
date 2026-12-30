//! The Start-menu mask for an app whose hook claims a Win chord (Stash's Win+V, Glimpse's Win+Shift+S and
//! Win+Shift+R). Windows opens Start (or Search) when Win is released with nothing typed since its press, and the
//! claimed key was swallowed, so the app taps an unassigned key, [`MENU_MASK_KEY`], to make the press a chord.
//! The same tap after an Alt chord keeps the front app's menu bar from taking focus.
//!
//! The mask key must reach the shell before Win's release. `SendInput` can enter other processes' hooks, so it never
//! runs inside the time-limited hook callback; it runs on a mask thread of its own, which owns no UI state, so only
//! its own `SendInput` can delay it (on a UI thread, synchronous work would leave Win logically held and turn typed
//! keys into Win shortcuts). With an instant chord (a macro or a remapper, which send the whole chord at once) Win's
//! release can reach the hook before the mask thread has run, so the hook holds that release back and the mask
//! thread replays it after the mask.
//!
//! The hook callback calls [`holds_back`] on every key event before its own policy, and [`chord_fired`] when it
//! claims a chord with Win or Alt held. The app calls [`start`] once, before installing the hook.

use std::sync::atomic::{AtomicIsize, AtomicU32, AtomicUsize, Ordering};
use windows::{
    Win32::{
        Foundation::{E_FAIL, HANDLE, WAIT_OBJECT_0},
        System::Threading::{CreateEventW, INFINITE, SetEvent, WaitForSingleObject},
        UI::{
            Input::KeyboardAndMouse::{
                INPUT, INPUT_0, INPUT_KEYBOARD, KEYBD_EVENT_FLAGS, KEYBDINPUT,
                KEYEVENTF_EXTENDEDKEY, KEYEVENTF_KEYUP, SendInput, VIRTUAL_KEY, VK_LWIN, VK_RWIN,
            },
            WindowsAndMessaging::KBDLLHOOKSTRUCT,
        },
    },
    core::{Error, Result},
};

/// An unassigned virtual-key code (0xE8 is unassigned in Win32's virtual-key table). Tapping it tells the shell the
/// Win press was a chord, so releasing Win won't open Start. An app's own windows should ignore it.
pub const MENU_MASK_KEY: u16 = 0xE8;

/// Hook-to-mask-thread hand-off of Win's release (see `send_mask_and_replay_win_up`). `MASK_IDLE`: nothing to do.
/// `MASK_PENDING`: a chord fired and the mask thread hasn't sent the mask yet. `WIN_UP_HELD | vk`: the hook swallowed
/// Win's release while the mask was pending, and the mask thread must replay it after the mask.
const MASK_IDLE: u32 = 0;
const MASK_PENDING: u32 = 1;
const WIN_UP_HELD: u32 = 1 << 16;
/// Only a release this soon after the chord is held back: holding Win longer than this means the mask has long been
/// due, so a slow mask thread must not keep a release waiting (Win would look stuck down).
const HOLD_WIN_UP_MS: u32 = 100;

static MASK_STATE: AtomicU32 = AtomicU32::new(MASK_IDLE);
/// `KBDLLHOOKSTRUCT.time` (ms) of the key-down that fired the chord, for `HOLD_WIN_UP_MS`.
static FIRED_AT: AtomicU32 = AtomicU32::new(0);
/// Auto-reset event the hook sets on each chord to wake the mask thread (a raw HANDLE, 0 until `start` has made the
/// thread).
static MASK_WAKE: AtomicIsize = AtomicIsize::new(0);
/// `dwExtraInfo` on the Win release the mask thread replays, which the hook must always pass (the app's, from
/// `start`).
static REPLAY_MARKER: AtomicUsize = AtomicUsize::new(0);

/// Starts the mask thread. `replay_marker` is the app's own `dwExtraInfo` tag for the Win release it replays, so its
/// hook passes its own replay while still holding another app's. Calling it again does nothing.
pub fn start(thread_name: &'static str, replay_marker: usize) -> Result<()> {
    if MASK_WAKE.load(Ordering::Acquire) != 0 {
        return Ok(());
    }
    REPLAY_MARKER.store(replay_marker, Ordering::Relaxed);
    // Auto-reset and initially unset: each wake runs the mask once.
    let wake = unsafe { CreateEventW(None, false, false, None) }?;
    // A HANDLE isn't Send; the thread gets the raw value.
    let wake_addr = wake.0 as isize;
    let spawned = std::thread::Builder::new()
        .name(thread_name.into())
        .spawn(move || mask_loop(HANDLE(wake_addr as *mut _)));
    if let Err(error) = spawned {
        return Err(Error::new(
            E_FAIL,
            format!("Couldn't start the mask thread: {error}"),
        ));
    }
    // Published only once the thread exists, so `chord_fired` never marks a mask pending that nothing will send.
    MASK_WAKE.store(wake_addr, Ordering::Release);
    Ok(())
}

/// From the hook callback, when it claims a chord with Win or Alt held: wakes the mask thread, and holds back Win's
/// release until the mask is out. Non-blocking. `time` is the claimed key-down's `KBDLLHOOKSTRUCT.time`.
pub fn chord_fired(time: u32) {
    let wake = MASK_WAKE.load(Ordering::Acquire);
    if wake == 0 {
        // `start` never ran or failed: nothing would send the mask or replay a held release, so hold nothing.
        return;
    }
    FIRED_AT.store(time, Ordering::Relaxed);
    // Before the wake, so the mask thread can't run ahead of it.
    MASK_STATE.store(MASK_PENDING, Ordering::Release);
    if unsafe { SetEvent(HANDLE(wake as *mut _)) }.is_err() {
        // No mask this time, so don't hold Win's release for a mask thread that isn't coming. Nothing to log from
        // the callback.
        MASK_STATE.store(MASK_IDLE, Ordering::Release);
    }
}

/// From the hook callback, for every key event before the app's own policy: true means swallow this event (return
/// `LRESULT(1)`), because it is Win's release arriving before the mask; the mask thread replays it after the mask.
pub fn holds_back(info: &KBDLLHOOKSTRUCT, down: bool) -> bool {
    if down || !is_win(info.vkCode) {
        return false;
    }
    let since_fire = info.time.wrapping_sub(FIRED_AT.load(Ordering::Relaxed));
    let state = MASK_STATE.load(Ordering::Acquire);
    let marker = REPLAY_MARKER.load(Ordering::Relaxed);
    let Some(held) = hold_win_up(state, info.vkCode, info.dwExtraInfo, marker, since_fire) else {
        return false;
    };
    // Fails only if the mask thread swapped the state to idle meanwhile; the mask is then out, so pass the release.
    MASK_STATE
        .compare_exchange(state, held, Ordering::AcqRel, Ordering::Acquire)
        .is_ok()
}

fn is_win(vk: u32) -> bool {
    vk == u32::from(VK_LWIN.0) || vk == u32::from(VK_RWIN.0)
}

/// A Win release the hook may hold back until the mask is sent: not the app's own replay, the mask still pending
/// when it arrives, and soon after the chord. Returns the state to move to, or None to pass the release through.
fn hold_win_up(
    state: u32,
    vk: u32,
    extra_info: usize,
    replay_marker: usize,
    since_fire_ms: u32,
) -> Option<u32> {
    let hold =
        state == MASK_PENDING && extra_info != replay_marker && since_fire_ms < HOLD_WIN_UP_MS;
    hold.then_some(WIN_UP_HELD | vk)
}

/// The Win key whose held-back release must be replayed now that the mask went out (the state then resets to idle).
fn win_up_to_replay(state: u32) -> Option<u16> {
    (state & WIN_UP_HELD != 0).then_some((state & !WIN_UP_HELD) as u16)
}

/// The mask thread: sleeps until the hook sets `wake`, then masks.
fn mask_loop(wake: HANDLE) {
    while unsafe { WaitForSingleObject(wake, INFINITE) } == WAIT_OBJECT_0 {
        send_mask_and_replay_win_up();
    }
}

/// Sends the mask key and replays any held Win release.
///
/// The order here leaves no gap: the mask goes out first and the state is swapped to idle after. A release that
/// reaches the hook before the swap finds the state pending, is held, and is replayed below, after the mask. One that
/// arrives after the swap passes through normally, and is also after the mask.
fn send_mask_and_replay_win_up() {
    send(&[
        mask_event(KEYBD_EVENT_FLAGS(0)),
        mask_event(KEYEVENTF_KEYUP),
    ]);
    if let Some(vk) = win_up_to_replay(MASK_STATE.swap(MASK_IDLE, Ordering::AcqRel)) {
        send(&[win_up_replay(vk, REPLAY_MARKER.load(Ordering::Relaxed))]);
    }
}

fn send(inputs: &[INPUT]) {
    // A short count means Windows blocked the input (UIPI, or the secure desktop); there is no one to tell here.
    let _ = unsafe { SendInput(inputs, size_of::<INPUT>() as i32) };
}

fn mask_event(flags: KEYBD_EVENT_FLAGS) -> INPUT {
    let ki = KEYBDINPUT {
        wVk: VIRTUAL_KEY(MENU_MASK_KEY),
        dwFlags: flags,
        ..Default::default()
    };
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 { ki },
    }
}

/// Win's release, as the replay of one the hook held. Both Win keys are extended keys.
fn win_up_replay(vk: u16, marker: usize) -> INPUT {
    let ki = KEYBDINPUT {
        wVk: VIRTUAL_KEY(vk),
        dwFlags: KEYEVENTF_KEYUP | KEYEVENTF_EXTENDEDKEY,
        dwExtraInfo: marker,
        ..Default::default()
    };
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 { ki },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MARKER: usize = 0x5445_5354; // "TEST"
    const LWIN: u32 = VK_LWIN.0 as u32;
    const RWIN: u32 = VK_RWIN.0 as u32;

    #[test]
    fn an_early_win_release_is_held_and_replayed_after_the_mask() {
        // A chord fired: the state is pending, and Win's release 5 ms later is held.
        let held = hold_win_up(MASK_PENDING, LWIN, 0, MARKER, 5).expect("held");
        assert_eq!(held, WIN_UP_HELD | LWIN);
        // The mask goes out: the held key's release is replayed.
        assert_eq!(win_up_to_replay(held), Some(VK_LWIN.0));
        let right = hold_win_up(MASK_PENDING, RWIN, 0, MARKER, 0).unwrap();
        assert_eq!(win_up_to_replay(right), Some(VK_RWIN.0));
    }

    #[test]
    fn a_release_after_the_mask_passes_and_nothing_is_replayed() {
        // The mask went out first: the state is idle, so Win's release is not held, and there is nothing to replay.
        assert_eq!(win_up_to_replay(MASK_PENDING), None);
        assert_eq!(win_up_to_replay(MASK_IDLE), None);
        assert_eq!(hold_win_up(MASK_IDLE, LWIN, 0, MARKER, 5), None);
    }

    #[test]
    fn the_apps_own_replayed_release_and_a_late_release_always_pass() {
        assert_eq!(hold_win_up(MASK_PENDING, LWIN, MARKER, MARKER, 5), None);
        // Held long enough that the mask is long overdue: don't keep Win logically down.
        assert_eq!(
            hold_win_up(MASK_PENDING, LWIN, 0, MARKER, HOLD_WIN_UP_MS),
            None
        );
        // A second release while one is already held isn't held again.
        assert_eq!(hold_win_up(WIN_UP_HELD | LWIN, LWIN, 0, MARKER, 5), None);
    }

    #[test]
    fn another_apps_replay_is_held_like_a_real_release() {
        // Its marker isn't ours, so it would otherwise reach the shell before our mask.
        let other_app = 0x4F54_4852; // "OTHR"
        assert_eq!(
            hold_win_up(MASK_PENDING, LWIN, other_app, MARKER, 5),
            Some(WIN_UP_HELD | LWIN)
        );
    }

    #[test]
    fn the_fired_time_wraps_with_the_tick_count() {
        // `KBDLLHOOKSTRUCT.time` wraps after about 49.7 days; the gap is taken with wrapping_sub.
        let fired = u32::MAX - 2;
        let since = 3u32.wrapping_sub(fired);
        assert_eq!(since, 6);
        assert!(hold_win_up(MASK_PENDING, LWIN, 0, MARKER, since).is_some());
    }

    #[test]
    fn only_win_keys_are_held() {
        assert!(is_win(LWIN) && is_win(RWIN));
        let v = 0x56;
        let alt = 0x12;
        assert!(!is_win(v) && !is_win(alt));
    }

    #[test]
    fn the_mask_is_a_tap_and_the_replay_is_a_marked_extended_release() {
        let down = mask_event(KEYBD_EVENT_FLAGS(0));
        let up = mask_event(KEYEVENTF_KEYUP);
        unsafe {
            assert_eq!(down.Anonymous.ki.wVk.0, MENU_MASK_KEY);
            assert_eq!(up.Anonymous.ki.dwFlags, KEYEVENTF_KEYUP);
            let replay = win_up_replay(VK_RWIN.0, MARKER).Anonymous.ki;
            assert_eq!(replay.wVk, VK_RWIN);
            assert_eq!(replay.dwFlags, KEYEVENTF_KEYUP | KEYEVENTF_EXTENDEDKEY);
            assert_eq!(replay.dwExtraInfo, MARKER);
        }
    }
}
