//! Handing the keyboard between the preview card and the window it came from.

use crate::{app, hook};
use std::time::{Duration, Instant};
use windows::Win32::{
    Foundation::{HWND, LPARAM, WPARAM},
    System::Threading::{AttachThreadInput, GetCurrentThreadId},
    UI::{
        Input::KeyboardAndMouse::{SetFocus, VIRTUAL_KEY},
        WindowsAndMessaging::{
            BringWindowToTop, GetForegroundWindow, GetWindowThreadProcessId, SMTO_ABORTIFHUNG, SendMessageTimeoutW,
            SetForegroundWindow, WM_NULL,
        },
    },
};

/// An unassigned virtual key; injecting it lets Windows transfer foreground permission without typing.
const FOCUS_MASK_KEY: VIRTUAL_KEY = VIRTUAL_KEY(0xE8);

/// How long the front window's thread may take to answer before Peep joins its input queue. Joined, a focus change
/// waits for that thread to take its half of the change, so a busy Explorer stalls Peep with it: once, under the
/// host's build load, an open spent 14.7 s in this step while Explorer's thread was slow to answer anything, and the
/// Space seemed lost (docs/performance.md, Interaction latency). An idle Explorer answers in well under 1 ms. A chosen
/// bound: past it the card shows without the keyboard (Space and Esc still close it through the hook) rather than
/// waiting.
const FRONT_ANSWER_TIMEOUT_MS: u32 = 100;

/// A hand-off slower than this is logged with where its time went.
const SLOW_FOCUS: Duration = Duration::from_millis(100);

/// Brings `hwnd` to the front with the keyboard; whether it is in front afterwards. Peep isn't the app in front
/// when Space is pressed, so Windows may refuse a plain request. The mask key often earns the permission; failing
/// that, joining the front window's input queue for a moment makes the switch Explorer's own. Joined, the focus
/// calls wait on Explorer's thread, so Peep joins only when the plain request failed and Explorer has just
/// answered (`FRONT_ANSWER_TIMEOUT_MS`); a thread that stalls in between still holds Peep, which no probe can rule
/// out.
pub fn bring_to_front(hwnd: HWND) -> bool {
    let started = Instant::now();
    if take_front(hwnd) {
        log_if_slow(started, "direct", None);
        return true;
    }
    hook::replay(FOCUS_MASK_KEY);
    if take_front(hwnd) {
        log_if_slow(started, "after the mask key", None);
        return true;
    }
    // SAFETY: plain foreground and focus requests for live windows; the input queues are detached again below.
    unsafe {
        let front = GetForegroundWindow();
        let theirs = GetWindowThreadProcessId(front, None);
        let mine = GetCurrentThreadId();
        let probe = Instant::now();
        let answers = theirs != mine && answers_within(front, FRONT_ANSWER_TIMEOUT_MS);
        let probed = probe.elapsed();
        let joined = answers && AttachThreadInput(mine, theirs, true).as_bool();
        // Windows controls foreground permission; this handoff is best-effort after replaying the mask key.
        let _ = BringWindowToTop(hwnd);
        let _ = SetForegroundWindow(hwnd);
        // SetFocus returns the previous HWND; NULL is valid when no window previously had focus.
        let _ = SetFocus(Some(hwnd));
        if joined && !AttachThreadInput(mine, theirs, false).as_bool() {
            app::log("focus: couldn't detach the temporary input queue link");
        }
        if theirs != mine && !answers {
            app::log(&format!(
                "focus: the front window didn't answer within {FRONT_ANSWER_TIMEOUT_MS} ms; asked for the front without joining its input"
            ));
        }
        log_if_slow(started, if joined { "joined" } else { "unjoined" }, Some(probed));
        GetForegroundWindow() == hwnd
    }
}

/// How long after a card showed without the keyboard it asks once more (`Retry`). A chosen bound: past a busy
/// Explorer's usual stall, short of a user's next arrow or Enter.
const RETRY_AFTER: Duration = Duration::from_millis(250);

/// A card that showed without the keyboard (`bring_to_front` false) asks for it once more after `RETRY_AFTER`, if
/// the window that kept it is still in front.
#[derive(Default)]
pub struct Retry(Option<(Instant, HWND)>);

impl Retry {
    /// The retry for a card that just showed: none if it has the keyboard; else one after `RETRY_AFTER`, unless
    /// `front` (the window in front now) has lost the front by then.
    pub fn after_show(has_keyboard: bool, front: HWND) -> Retry {
        Retry((!has_keyboard).then(|| (Instant::now() + RETRY_AFTER, front)))
    }

    /// Called on the loop's turns while `card` is open: asks once more when it's time.
    pub fn run(&mut self, card: HWND) {
        let Some((at, front)) = self.0 else { return };
        if Instant::now() < at {
            return;
        }
        self.0 = None;
        // SAFETY: a plain query.
        if unsafe { GetForegroundWindow() } == front && !bring_to_front(card) {
            app::log("focus: the card still hasn't the keyboard; Space and Esc close it through the hook");
        }
    }
}

/// Asks for `hwnd` in front without joining any input queue (nothing here waits on another thread), and gives it
/// the keyboard if Windows agreed.
fn take_front(hwnd: HWND) -> bool {
    // SAFETY: plain foreground and focus requests for a live window.
    unsafe {
        if SetForegroundWindow(hwnd).as_bool() && GetForegroundWindow() == hwnd {
            // SetFocus returns the previous HWND; NULL is valid when no window previously had focus.
            let _ = SetFocus(Some(hwnd));
            return true;
        }
    }
    false
}

/// Whether `window`'s thread answers a no-op message within `timeout_ms` (and isn't hung).
fn answers_within(window: HWND, timeout_ms: u32) -> bool {
    let mut result = 0;
    // SAFETY: WM_NULL carries no pointers; a dead or hung window just fails the call.
    unsafe { SendMessageTimeoutW(window, WM_NULL, WPARAM(0), LPARAM(0), SMTO_ABORTIFHUNG, timeout_ms, Some(&mut result)).0 != 0 }
}

fn log_if_slow(started: Instant, path: &str, probed: Option<Duration>) {
    let took = started.elapsed();
    if took >= SLOW_FOCUS {
        let probe = probed.map_or(String::new(), |p| format!(", front window answered in {} ms", p.as_millis()));
        app::log(&format!("focus: the hand-off took {} ms ({path}{probe})", took.as_millis()));
    }
}
