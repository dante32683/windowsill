//! Showing a window once the compositor has committed its first frame, with a bound on that wait.
//!
//! Every popup in the suite draws its first frame while hidden and shows only once Windows.UI.Composition has
//! committed it (`Compositor::RequestCommitAsync`), so it never appears blank or stale. That completion is not
//! guaranteed: under the host's build load on 2026-11-17 one of Stash's opens logged its drawn frame and then nothing,
//! since the completion that would have shown the panel never ran, so the panel stayed invisible and the next Win+V
//! closed it (`docs/performance.md`, Worst ten, 10). [`after`] runs its closure exactly once, on whichever comes
//! first: the completion, or [`WAIT_LIMIT`] on the calling thread's message loop. A window shown at the limit may
//! show a frame the compositor hasn't caught up with, which beats a hotkey that does nothing.
//!
//! [`after`] also keeps the compositor alive past its completion. A window that owns its compositor and closes first
//! would otherwise leave the pending completion holding the last reference, and Windows ends the process (0xC0000602
//! in dcomp.dll) when a compositor is released from inside its own completion. Glimpse's recorder bar did that
//! whenever a recording failed at once (VM, 2026-12-21).

use std::{
    cell::{Cell, RefCell},
    sync::{Arc, Mutex, PoisonError},
    time::Duration,
};

use windows::{
    UI::Composition::Compositor,
    Win32::{
        Foundation::HWND,
        UI::WindowsAndMessaging::{KillTimer, SetTimer},
    },
};
use windows_future::AsyncActionCompletedHandler;

/// How long a show waits for the compositor's completion before going ahead. A commit takes one or two refreshes
/// (16 to 31 ms on the VM's software DWM, 6.5 to 13 ms on a desktop PC), and the slowest reveal measured, a warm Scout
/// open on the VM under build+disk, took 97 ms from the hotkey (`docs/performance.md`, Interaction latency), so
/// 500 ms is five times anything seen and still short enough that a person waits instead of pressing again.
pub const WAIT_LIMIT: Duration = Duration::from_millis(500);

/// How long after its completion a compositor is let go. Any later turn of the message loop will do, so this is
/// Windows' shortest timer (USER_TIMER_MINIMUM).
const RELEASE_DELAY: Duration = Duration::from_millis(10);

/// How the wait ended, for the caller's log: anything but [`Commit::Done`] is worth a line.
#[derive(Debug)]
pub enum Commit {
    /// The compositor committed the frame.
    Done,
    /// [`WAIT_LIMIT`] passed first.
    Late,
    /// The compositor refused the request; the closure ran at once.
    Unavailable(windows::core::Error),
}

impl Commit {
    /// A log line for an open that didn't get its commit (`what` names the window), or None when it did.
    pub fn note(&self, what: &str) -> Option<String> {
        match self {
            Commit::Done => None,
            Commit::Late => Some(format!(
                "{what}: the compositor's commit hadn't completed after {} ms, showing anyway",
                WAIT_LIMIT.as_millis()
            )),
            Commit::Unavailable(error) => Some(format!(
                "{what}: couldn't wait for the compositor, showing anyway: {error}"
            )),
        }
    }
}

/// Runs `then` once `compositor` has committed what was drawn so far, or after [`WAIT_LIMIT`], whichever is first,
/// and never twice. Call it on the compositor's thread, which must run a message loop that dispatches messages (the
/// limit is a thread timer). The completion runs on that thread too, from its dispatcher queue.
pub fn after<F>(compositor: &Compositor, then: F)
where
    F: FnOnce(Commit) + Send + 'static,
{
    // Two pieces hold the outcome. The shared `Option` lets the completion, the limit, and a failed request each
    // take `then`, and whichever is first runs it, so it never runs twice. The thread-local `ARMED` registry holds
    // the limit's closure because a `SetTimer` callback gets only the timer id, not a closure; the id also lets the
    // completion disarm it.
    let then = Arc::new(Mutex::new(Some(then)));
    let late = then.clone();
    let timer = arm(WAIT_LIMIT, Box::new(move || run(&late, Commit::Late)));
    let done = then.clone();
    let kept = keep(compositor);
    let waiting = compositor.RequestCommitAsync().and_then(|commit| {
        commit.SetCompleted(&AsyncActionCompletedHandler::new(move |_, _| {
            disarm(timer);
            run(&done, Commit::Done);
            // Not here: this is the compositor's own completion. Without a timer it stays until the app exits.
            arm(RELEASE_DELAY, Box::new(move || release(kept)));
            Ok(())
        }))
    });
    if let Err(error) = waiting {
        disarm(timer);
        release(kept);
        run(&then, Commit::Unavailable(error));
    }
}

fn run<F: FnOnce(Commit)>(then: &Mutex<Option<F>>, outcome: Commit) {
    // A panic in another run leaves only the taken closure behind, which is safe to read.
    let taken = then.lock().unwrap_or_else(PoisonError::into_inner).take();
    if let Some(then) = taken {
        then(outcome);
    }
}

/// What runs when a timer from [`arm`] fires.
type Late = Box<dyn FnOnce()>;

thread_local! {
    /// The timers armed on this thread, by timer id. A few at most: one or two per window still opening.
    static ARMED: RefCell<Vec<(usize, Late)>> = const { RefCell::new(Vec::new()) };
    /// The compositors with a completion still to come, by the key [`keep`] gave.
    static KEPT: RefCell<Vec<(u64, Compositor)>> = const { RefCell::new(Vec::new()) };
    static NEXT_KEY: Cell<u64> = const { Cell::new(0) };
}

/// Holds a reference to `compositor` on this thread until [`release`] gets the returned key.
fn keep(compositor: &Compositor) -> u64 {
    let key = NEXT_KEY.get();
    NEXT_KEY.set(key + 1);
    KEPT.with(|kept| kept.borrow_mut().push((key, compositor.clone())));
    key
}

fn release(key: u64) {
    let compositor = KEPT.with(|kept| {
        let mut kept = kept.borrow_mut();
        let at = kept.iter().position(|(kept_key, _)| *kept_key == key);
        at.map(|at| kept.swap_remove(at))
    });
    // Dropped once the list is free again, since this may be the last reference.
    drop(compositor);
}

/// Starts this thread's timer that runs `late` once after `wait`, returning its id, or 0 when Windows has no timer to
/// give (then `late` never runs).
fn arm(wait: Duration, late: Late) -> usize {
    // SAFETY: a thread timer with no window; `fired` runs on this thread from its message loop.
    let id = unsafe { SetTimer(None, 0, wait.as_millis() as u32, Some(fired)) };
    if id != 0 {
        ARMED.with(|armed| armed.borrow_mut().push((id, late)));
    }
    id
}

/// Stops the timer `id` when the completion came first. On another thread than the one that armed it this does
/// nothing, and the timer's own run finds the closure already taken.
fn disarm(id: usize) {
    if id == 0 {
        return;
    }
    let found = ARMED.with(|armed| {
        let mut armed = armed.borrow_mut();
        let at = armed.iter().position(|(armed_id, _)| *armed_id == id);
        at.map(|at| armed.swap_remove(at))
    });
    if found.is_some() {
        // SAFETY: the timer is this thread's own; a timer already gone only fails.
        let _ = unsafe { KillTimer(None, id) };
    }
}

unsafe extern "system" fn fired(_: HWND, _: u32, id: usize, _: u32) {
    // SAFETY: thread timers repeat until killed; this one is this thread's own.
    let _ = unsafe { KillTimer(None, id) };
    let late = ARMED.with(|armed| {
        let mut armed = armed.borrow_mut();
        let at = armed.iter().position(|(armed_id, _)| *armed_id == id);
        at.map(|at| armed.swap_remove(at).1)
    });
    if let Some(late) = late {
        late();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        rc::Rc,
        sync::atomic::{AtomicBool, Ordering},
        time::{Duration, Instant},
    };
    use windows::Win32::{
        System::WinRT::{
            CreateDispatcherQueueController, DQTAT_COM_NONE, DQTYPE_THREAD_CURRENT,
            DispatcherQueueOptions,
        },
        UI::WindowsAndMessaging::{DispatchMessageW, MSG, PM_REMOVE, PeekMessageW},
    };

    /// Pumps this thread's messages for `long`, as an app's loop would.
    fn pump(long: Duration) {
        pump_until(long, || false);
    }

    /// Pumps this thread's messages until `done` holds or `limit` passes.
    fn pump_until(limit: Duration, done: impl Fn() -> bool) {
        let started = Instant::now();
        // clock: callers pass `UNHURRIED` to wait for an outcome, or a short run to see that nothing happens in it.
        while !done() && started.elapsed() < limit {
            let mut msg = MSG::default();
            // SAFETY: plain message pumping on this test's own thread.
            unsafe {
                while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                    DispatchMessageW(&msg);
                }
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn the_limit_runs_once_after_the_wait() {
        let runs = Rc::new(Cell::new(0));
        let counted = runs.clone();
        let started = Instant::now();
        assert_ne!(
            arm(WAIT_LIMIT, Box::new(move || counted.set(counted.get() + 1))),
            0
        );
        pump(WAIT_LIMIT / 2);
        assert_eq!(runs.get(), 0, "ran before the limit");
        pump_until(crate::UNHURRIED, || runs.get() > 0);
        pump(WAIT_LIMIT * 2);
        assert_eq!(runs.get(), 1, "the limit runs once, and the timer stops");
        assert!(started.elapsed() >= WAIT_LIMIT);
    }

    #[test]
    fn a_disarmed_limit_never_runs() {
        let runs = Rc::new(Cell::new(0));
        let counted = runs.clone();
        let id = arm(WAIT_LIMIT, Box::new(move || counted.set(counted.get() + 1)));
        disarm(id);
        pump(WAIT_LIMIT * 2);
        assert_eq!(runs.get(), 0);
        ARMED.with(|armed| assert!(armed.borrow().is_empty()));
    }

    #[test]
    fn the_closure_runs_for_the_first_outcome_only() {
        let then = Mutex::new(Some(|commit: Commit| {
            assert!(matches!(commit, Commit::Late))
        }));
        run(&then, Commit::Late);
        run(&then, Commit::Done);
        assert!(then.lock().unwrap().is_none());
    }

    /// A window closed before its first frame is committed drops its compositor with the completion still to come.
    /// Without `keep`, Windows ends this test's process. No window is shown.
    #[test]
    fn desktop_a_compositor_dropped_before_its_commit_is_released_safely()
    -> windows::core::Result<()> {
        // SAFETY: a dispatcher queue for this test's thread, which a compositor needs; it lives until the test ends.
        let _queue = unsafe {
            CreateDispatcherQueueController(DispatcherQueueOptions {
                dwSize: size_of::<DispatcherQueueOptions>() as u32,
                threadType: DQTYPE_THREAD_CURRENT,
                apartmentType: DQTAT_COM_NONE,
            })?
        };
        let compositor = Compositor::new()?;
        let committed = Arc::new(AtomicBool::new(false));
        let done = committed.clone();
        after(&compositor, move |commit| {
            done.store(matches!(commit, Commit::Done), Ordering::Release)
        });
        drop(compositor);
        pump_until(crate::UNHURRIED, || {
            KEPT.with(|kept| kept.borrow().is_empty())
        });
        assert!(committed.load(Ordering::Acquire), "the commit completed");
        assert!(
            KEPT.with(|kept| kept.borrow().is_empty()),
            "and the compositor was let go"
        );
        Ok(())
    }
}
