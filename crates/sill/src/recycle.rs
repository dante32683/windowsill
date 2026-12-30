//! A quiet restart once a resident is idle after hardware GPU use, to give back the vendor driver's memory.
//!
//! A hardware Direct3D device leaves the GPU driver's DLL pages, heap, and private data in the process after the
//! device is released, for as long as the process runs (`sill::gfx`; 17 to 25 MiB measured with `tools/gfx-floor`,
//! and `IDXGIDevice3::Trim` gives back under 2 MiB of it, `docs/performance.md`). Only a new process sheds it. So a
//! supervised app that has used a hardware device asks its loop here, each turn, whether to restart: once it has
//! been idle for `QUIET_BEFORE_RECYCLE` and nobody has touched a keyboard or mouse for `INPUT_QUIET`, it runs its
//! ordinary quit path and exits with `supervise::RECYCLE_EXIT_CODE`, and the supervisor starts it again at once.
//!
//! Each turn, the host passes its own idle test (no card, job, recording, or claimed key). `poll` returns when to
//! ask again, which the host folds into the wait it already makes, so nothing polls on a timer.

use crate::{gfx, supervise};
use std::time::{Duration, Instant};
use windows::Win32::{
    System::SystemInformation::GetTickCount,
    UI::Input::KeyboardAndMouse::{
        GetAsyncKeyState, GetLastInputInfo, LASTINPUTINFO, VIRTUAL_KEY, VK_CONTROL, VK_LWIN,
        VK_MENU, VK_RWIN, VK_SHIFT,
    },
};

/// How long the app must stay idle after hardware use before it restarts (2 minutes, chosen 2026-11-16). Longer
/// than every idle release (20 to 21 s), so the release and the spare device's expiry have run first.
pub const QUIET_BEFORE_RECYCLE: Duration = Duration::from_secs(120);
/// No keyboard or mouse input anywhere for this long (`GetLastInputInfo`), so no one is mid-keypress when the
/// hooks and hotkeys are briefly gone.
pub const INPUT_QUIET: Duration = Duration::from_secs(10);
/// Seconds; overrides `QUIET_BEFORE_RECYCLE` for measurements and journeys, like `gfx::RENDERER_VARIABLE`.
pub const QUIET_VARIABLE: &str = "WINDOWSILL_RECYCLE_QUIET";
/// The modifiers whose held state blocks a restart: a restart would leak their release to the focused app.
const MODIFIERS: [VIRTUAL_KEY; 5] = [VK_SHIFT, VK_CONTROL, VK_MENU, VK_LWIN, VK_RWIN];

/// What `Recycle::poll` tells the host loop.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Poll {
    /// Nothing to do: no hardware use, not supervised, already requested, or the app is busy. Ask again next turn.
    Never,
    /// Ask again at this time (fold it into the loop's wait).
    At(Instant),
    /// Restart now: call `start`, then run the app's ordinary quit.
    Due,
}

/// The idle clock one host loop keeps.
pub struct Recycle {
    idle_since: Option<Instant>,
    quiet: Duration,
}

impl Default for Recycle {
    fn default() -> Self {
        Self::new()
    }
}

impl Recycle {
    pub fn new() -> Self {
        let quiet = std::env::var(QUIET_VARIABLE)
            .ok()
            .and_then(|seconds| seconds.parse().ok())
            .map_or(QUIET_BEFORE_RECYCLE, Duration::from_secs);
        Self {
            idle_since: None,
            quiet,
        }
    }

    /// Call each turn of the host loop with the app's own idle test.
    pub fn poll(&mut self, now: Instant, app_idle: bool) -> Poll {
        let eligible =
            gfx::hardware_used() && supervise::supervised() && !supervise::recycle_requested();
        if !eligible || !app_idle {
            self.idle_since = None;
            return Poll::Never;
        }
        let idle_since = *self.idle_since.get_or_insert(now);
        next(
            now,
            idle_since + self.quiet,
            input_idle_for(),
            modifier_down(),
        )
    }
}

/// When the restart can happen: once the app's quiet time is over and input has been quiet for `INPUT_QUIET`.
/// A modifier still down (a stuck key; holding one repeats, which counts as input) waits another `INPUT_QUIET`.
fn next(now: Instant, idle_due: Instant, input_idle_for: Duration, modifier_down: bool) -> Poll {
    let input_due = now + INPUT_QUIET.saturating_sub(input_idle_for);
    let due = idle_due.max(input_due);
    if due > now {
        Poll::At(due)
    } else if modifier_down {
        Poll::At(now + INPUT_QUIET)
    } else {
        Poll::Due
    }
}

/// Logs the memory being given back and asks the supervisor for the restart. The host then runs its quit path.
pub fn start(log: fn(&str)) {
    let private = crate::memory::usage().map_or_else(
        || "unknown".into(),
        |usage| crate::memory::mib_label(usage.private_bytes),
    );
    log(&format!(
        "recycle: private {private} after GPU use; restarting to give it back"
    ));
    supervise::request_recycle();
}

/// How long since the last keyboard or mouse input in this session. Zero when Windows can't say, so the restart
/// waits rather than risking a keypress.
fn input_idle_for() -> Duration {
    let mut info = LASTINPUTINFO {
        cbSize: size_of::<LASTINPUTINFO>() as u32,
        dwTime: 0,
    };
    // SAFETY: `info` is a live struct with its size set, as the call requires; GetTickCount only reads a counter.
    unsafe {
        if !GetLastInputInfo(&mut info).as_bool() {
            return Duration::ZERO;
        }
        // Both are milliseconds on the same 32-bit tick counter, so the wrapping difference is the age.
        Duration::from_millis(u64::from(GetTickCount().wrapping_sub(info.dwTime)))
    }
}

fn modifier_down() -> bool {
    // SAFETY: GetAsyncKeyState only reads key state. The high bit (a negative value) means down now.
    MODIFIERS
        .iter()
        .any(|key| unsafe { GetAsyncKeyState(i32::from(key.0)) } < 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn seconds(n: u64) -> Duration {
        Duration::from_secs(n)
    }

    #[test]
    fn it_waits_for_the_quiet_time() {
        let now = Instant::now();
        let idle_due = now + seconds(30);
        assert_eq!(next(now, idle_due, seconds(60), false), Poll::At(idle_due));
    }

    #[test]
    fn it_waits_for_input_to_go_quiet() {
        let now = Instant::now();
        assert_eq!(
            next(now, now, seconds(3), false),
            Poll::At(now + INPUT_QUIET - seconds(3))
        );
    }

    #[test]
    fn it_waits_out_the_later_of_the_two() {
        let now = Instant::now();
        let idle_due = now + seconds(1);
        assert_eq!(
            next(now, idle_due, Duration::ZERO, false),
            Poll::At(now + INPUT_QUIET)
        );
    }

    #[test]
    fn a_held_modifier_waits_another_input_quiet() {
        let now = Instant::now();
        assert_eq!(
            next(now, now, INPUT_QUIET, true),
            Poll::At(now + INPUT_QUIET)
        );
    }

    #[test]
    fn it_is_due_once_everything_is_quiet() {
        let now = Instant::now();
        assert_eq!(next(now, now, INPUT_QUIET, false), Poll::Due);
        assert_eq!(next(now, now - seconds(5), seconds(600), false), Poll::Due);
    }

    #[test]
    fn a_process_without_hardware_use_or_a_supervisor_never_recycles() {
        // Unit tests run unsupervised, so `poll` must stay out of the way even after a hardware mark.
        let mut recycle = Recycle::new();
        let now = Instant::now();
        assert_eq!(recycle.poll(now, true), Poll::Never);
        gfx::note_hardware_used();
        assert_eq!(recycle.poll(now + seconds(600), true), Poll::Never);
    }

    #[test]
    fn a_busy_turn_restarts_the_idle_clock() {
        let mut recycle = Recycle {
            idle_since: Some(Instant::now()),
            quiet: QUIET_BEFORE_RECYCLE,
        };
        assert_eq!(recycle.poll(Instant::now(), false), Poll::Never);
        assert_eq!(recycle.idle_since, None);
    }
}
