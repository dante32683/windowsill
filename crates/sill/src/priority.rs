//! Running a window's thread ahead of background work while the window is on screen.
//!
//! On a busy machine (a build on every core at normal priority) a popup's thread waits its turn with the build's
//! threads, so its first frame and its motion slip by frames (`docs/performance.md`, Worst ten, 8 and 9). While any
//! of an app's windows is shown, from the input that opens it until it is hidden again (its open and close motion
//! included), a [`Raised`] raises the window's thread to above normal and opts the thread out of power
//! throttling's execution-speed limit (EcoQoS), so Windows neither queues it behind normal-priority threads nor runs
//! it on efficiency cores at low clocks; dropping the last one on that thread puts both back. A hidden app is back
//! at normal priority and Windows' own throttling choice, so it costs nothing while idle. Only the window's thread
//! changes, not the process: the window's thread is the one a person waits on, and a per-thread claim needs no
//! count shared across threads.
//!
//! The keyboard hook's thread, where a hotkey to a hidden app starts, runs above normal for its whole life
//! ([`input_thread`]).
//!
//! [`MODE_VAR`] picks another mode, for measuring or for a user who prefers it: `always` raises the thread at its
//! first show and never lowers it again, and `off` changes nothing. `docs/performance.md`, Priority while
//! shown, has what each costs and gains.
//!
//! Sources: `SetThreadPriority` (above normal is one level over the normal class's threads, so a normal-priority
//! build's threads no longer run ahead of it), and `SetThreadInformation` with `ThreadPowerThrottling`: a control
//! mask with `EXECUTION_SPEED` and a state mask of 0 turns throttling off; both masks 0 hands the choice back to the
//! system (Microsoft Learn, "SetThreadInformation").

use std::{cell::RefCell, marker::PhantomData, sync::OnceLock};

use windows::Win32::System::Threading::{
    GetCurrentThread, GetThreadPriority, SetThreadInformation, SetThreadPriority,
    THREAD_POWER_THROTTLING_CURRENT_VERSION, THREAD_POWER_THROTTLING_EXECUTION_SPEED,
    THREAD_POWER_THROTTLING_STATE, THREAD_PRIORITY, THREAD_PRIORITY_ABOVE_NORMAL,
    ThreadPowerThrottling,
};

/// The environment variable that picks the mode: `shown` (the default; also any value not listed), `always`, or
/// `off`. Read once per process, at the first show.
pub const MODE_VAR: &str = "WINDOWSILL_PRIORITY";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    /// Raised while any window is shown, put back once none is.
    Shown,
    /// Raised at the first show and left raised.
    Always,
    /// Never changed.
    Off,
}

impl Mode {
    fn parse(value: Option<&str>) -> Mode {
        match value.map(str::trim) {
            Some(v) if v.eq_ignore_ascii_case("always") => Mode::Always,
            Some(v) if v.eq_ignore_ascii_case("off") => Mode::Off,
            _ => Mode::Shown,
        }
    }
}

/// This process's mode, from [`MODE_VAR`].
pub fn mode() -> Mode {
    static MODE: OnceLock<Mode> = OnceLock::new();
    *MODE.get_or_init(|| {
        let mode = Mode::parse(std::env::var(MODE_VAR).ok().as_deref());
        // One line per process, so a measurement can tell which mode its apps ran under.
        crate::log::note(&format!("priority mode {mode:?} ({MODE_VAR})"));
        mode
    })
}

/// `GetThreadPriority`'s failure value, `THREAD_PRIORITY_ERROR_RETURN` (`MAXLONG`), which windows-rs keeps in a
/// feature sill doesn't otherwise need.
const PRIORITY_UNKNOWN: i32 = i32::MAX;

/// Raises live on this thread, and the thread's priority before the first of them.
struct Thread {
    raised: usize,
    before: Option<THREAD_PRIORITY>,
}

thread_local! {
    static THREAD: RefCell<Thread> = const { RefCell::new(Thread { raised: 0, before: None }) };
}

/// A shown window's claim on priority: make one as the input that opens the window arrives (before its first frame
/// is drawn), on the window's own thread, and drop it once the window is hidden after its close motion. Keep it in an
/// `Option` beside the window, so a second open or a second hide changes nothing. It can't leave its thread, since
/// the thread's priority is put back by the drop.
pub struct Raised {
    _thread: PhantomData<*const ()>,
}

impl Raised {
    #[allow(clippy::new_without_default)] // Making one raises the thread: an action, not a default value.
    pub fn new() -> Raised {
        let mode = mode();
        if mode != Mode::Off {
            // Only the first live raise on this thread changes it; later ones only count, so the drop that brings
            // the count back to 0 is the one that puts the thread back.
            let first_here = THREAD.with(|thread| {
                let mut thread = thread.borrow_mut();
                thread.raised += 1;
                thread.raised == 1
            });
            if first_here {
                raise_thread();
            }
        }
        Raised {
            _thread: PhantomData,
        }
    }
}

impl Drop for Raised {
    fn drop(&mut self) {
        // `always` never puts anything back: the count only grows, and the thread keeps its raise.
        if mode() != Mode::Shown {
            return;
        }
        let last_here = THREAD.with(|thread| {
            let mut thread = thread.borrow_mut();
            thread.raised -= 1;
            thread.raised == 0
        });
        if last_here {
            lower_thread();
        }
    }
}

/// For a thread that only waits for input and hands it on (the keyboard hook's): above normal and out of the
/// execution-speed limit for its whole life, in every mode but `off`. A hook thread that waits its turn behind a
/// build delays every key in every app until the app answers, Windows drops a hook that answers late
/// (`LowLevelHooksTimeout`), and a hotkey to a hidden app starts there. It sleeps between keys, so this costs
/// nothing while idle.
pub fn input_thread() {
    let mode = mode();
    if mode == Mode::Off {
        return;
    }
    // SAFETY: the pseudo-handle of the calling thread. A refusal leaves it at normal priority, which is only slower.
    let _ = unsafe { SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_ABOVE_NORMAL) };
    set_thread_throttling(false);
}

fn raise_thread() {
    // SAFETY: the pseudo-handle of the calling thread, read and set for itself.
    let before = unsafe { GetThreadPriority(GetCurrentThread()) };
    if before == PRIORITY_UNKNOWN {
        return;
    }
    THREAD.with(|thread| thread.borrow_mut().before = Some(THREAD_PRIORITY(before)));
    if before < THREAD_PRIORITY_ABOVE_NORMAL.0 {
        // SAFETY: as above. A refusal leaves the thread at its own priority, which is only slower.
        let _ = unsafe { SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_ABOVE_NORMAL) };
    }
    set_thread_throttling(false);
}

fn lower_thread() {
    let Some(before) = THREAD.with(|thread| thread.borrow_mut().before.take()) else {
        return;
    };
    // SAFETY: the pseudo-handle of the calling thread. A refusal leaves it raised until the next hide.
    let _ = unsafe { SetThreadPriority(GetCurrentThread(), before) };
    set_thread_throttling(true);
}

/// Off: the execution-speed limit is never applied. On: Windows decides again, as for any thread.
fn set_thread_throttling(system_decides: bool) {
    let state = THREAD_POWER_THROTTLING_STATE {
        Version: THREAD_POWER_THROTTLING_CURRENT_VERSION,
        ControlMask: if system_decides {
            0
        } else {
            THREAD_POWER_THROTTLING_EXECUTION_SPEED
        },
        StateMask: 0,
    };
    // SAFETY: the struct outlives the call and its size is passed. A refusal (an older Windows) changes nothing.
    let _ = unsafe {
        SetThreadInformation(
            GetCurrentThread(),
            ThreadPowerThrottling,
            (&raw const state).cast(),
            size_of_val(&state) as u32,
        )
    };
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_mode_reads_its_variable() {
        assert_eq!(Mode::parse(None), Mode::Shown);
        assert_eq!(Mode::parse(Some("Always")), Mode::Always);
        assert_eq!(Mode::parse(Some(" off ")), Mode::Off);
        assert_eq!(Mode::parse(Some("fast")), Mode::Shown);
    }

    #[test]
    fn the_thread_is_raised_while_a_window_is_shown_and_put_back_after_the_last() {
        if mode() != Mode::Shown {
            return;
        }
        let priority = || unsafe { GetThreadPriority(GetCurrentThread()) };
        let before = priority();
        let raised = THREAD_PRIORITY_ABOVE_NORMAL.0.max(before);
        let a = Raised::new();
        let b = Raised::new();
        assert_eq!(priority(), raised);
        drop(a);
        assert_eq!(priority(), raised, "one window is still shown");
        drop(b);
        assert_eq!(priority(), before);
    }
}
