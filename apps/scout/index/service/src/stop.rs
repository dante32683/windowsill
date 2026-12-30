//! The host's stop request: a flag the index's own loops read between chunks, and a wake for the threads that
//! only wait for it. The host's main thread sleeps here for as long as the service runs, so an idle service
//! has no timer of its own (`docs/performance.md`, "Idle CPU").
use std::{
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread::JoinHandle,
    time::Duration,
};

#[derive(Default)]
pub struct Stop {
    /// Shared with `scout_index`, which checks it inside a build and in the follower.
    flag: Arc<AtomicBool>,
    /// Held while the flag is set and while a waiter checks it, so a wake can't fall between a waiter's check
    /// and its sleep.
    gate: Mutex<()>,
    wake: Condvar,
}

impl Stop {
    /// The flag alone, for code that polls it while it works.
    pub fn flag(&self) -> Arc<AtomicBool> {
        self.flag.clone()
    }

    pub fn is_set(&self) -> bool {
        self.flag.load(Ordering::SeqCst)
    }

    /// Ask for the stop and wake every waiter. Called from the service control handler or the console
    /// control handler, each on a thread of its own.
    pub fn set(&self) {
        let _gate = self.gate.lock().unwrap_or_else(|e| e.into_inner());
        self.flag.store(true, Ordering::SeqCst);
        self.wake.notify_all();
    }

    /// Sleep until the stop is asked for.
    pub fn wait(&self) {
        let mut gate = self.gate.lock().unwrap_or_else(|e| e.into_inner());
        while !self.is_set() {
            gate = self.wake.wait(gate).unwrap_or_else(|e| e.into_inner());
        }
    }

    /// Sleep for `delay` or until the stop is asked for; true when it was.
    pub fn wait_for(&self, delay: Duration) -> bool {
        let gate = self.gate.lock().unwrap_or_else(|e| e.into_inner());
        let _gate = self
            .wake
            .wait_timeout_while(gate, delay, |()| !self.is_set())
            .unwrap_or_else(|e| e.into_inner());
        self.is_set()
    }
}

/// A watchdog over a stop: `late` runs on a thread of its own once `after` has passed, unless the `Deadline` is
/// dropped first (the stop finished in time). Not every wait in a stop can see the stop flag (a search blocked on
/// the store's lock, a query slot, or a stalled volume call), so this bounds the whole stop instead.
pub struct Deadline {
    /// Set when the deadline is dropped in time; the condvar wakes the watchdog for it.
    done: Arc<(Mutex<bool>, Condvar)>,
    watchdog: Option<JoinHandle<()>>,
}

impl Deadline {
    pub fn start(after: Duration, late: impl FnOnce() + Send + 'static) -> std::io::Result<Self> {
        let done = Arc::new((Mutex::new(false), Condvar::new()));
        let watchdog = {
            let done = done.clone();
            std::thread::Builder::new()
                .name("scout-index stop deadline".into())
                .spawn(move || {
                    let (finished, wake) = &*done;
                    let finished = finished.lock().unwrap_or_else(|e| e.into_inner());
                    let (finished, _) = wake
                        .wait_timeout_while(finished, after, |finished| !*finished)
                        .unwrap_or_else(|e| e.into_inner());
                    if !*finished {
                        drop(finished);
                        late();
                    }
                })?
        };
        Ok(Self {
            done,
            watchdog: Some(watchdog),
        })
    }
}

impl Drop for Deadline {
    fn drop(&mut self) {
        let (finished, wake) = &*self.done;
        *finished.lock().unwrap_or_else(|e| e.into_inner()) = true;
        wake.notify_all();
        if let Some(watchdog) = self.watchdog.take() {
            let _ = watchdog.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{sync::mpsc, time::Instant};

    use crate::UNHURRIED;

    /// Long enough that only a wake, never the timeout, can end a wait within `UNHURRIED`.
    const LONG: Duration = Duration::from_secs(2 * UNHURRIED.as_secs());
    /// Lets the waiting thread reach its sleep before the stop is set.
    const SETTLE: Duration = Duration::from_millis(50);

    #[test]
    fn a_wait_ends_when_the_stop_is_set() {
        let stop = Arc::new(Stop::default());
        let waiter = {
            let stop = stop.clone();
            std::thread::spawn(move || {
                let started = Instant::now();
                stop.wait();
                started.elapsed()
            })
        };
        std::thread::sleep(SETTLE);
        stop.set();
        assert!(waiter.join().unwrap() < UNHURRIED);
        assert!(stop.flag().load(Ordering::SeqCst));
    }

    #[test]
    fn a_timed_wait_reports_which_came_first() {
        let stop = Arc::new(Stop::default());
        // clock: a wait that must time out: nothing has stopped yet.
        assert!(!stop.wait_for(Duration::from_millis(10)));
        let waiter = {
            let stop = stop.clone();
            std::thread::spawn(move || {
                let started = Instant::now();
                (stop.wait_for(LONG), started.elapsed())
            })
        };
        std::thread::sleep(SETTLE);
        stop.set();
        let (stopped, took) = waiter.join().unwrap();
        assert!(stopped && took < UNHURRIED);
        // Already set: no sleep at all.
        assert!(stop.wait_for(LONG));
    }

    /// A stop that overruns its deadline gets `late` called at the deadline (the host exits there), however
    /// long the stop itself would have hung.
    #[test]
    fn a_stop_that_hangs_is_cut_off_at_its_deadline() {
        const AFTER: Duration = Duration::from_millis(100);
        let (late, called) = mpsc::channel();
        let started = Instant::now();
        let _deadline = Deadline::start(AFTER, move || late.send(Instant::now()).unwrap()).unwrap();
        let at = called
            .recv_timeout(UNHURRIED)
            .expect("late was never called");
        let took = at - started;
        assert!(took >= AFTER && took < AFTER + UNHURRIED, "{took:?}");
    }

    #[test]
    fn a_stop_that_finishes_in_time_never_calls_late() {
        let (late, called) = mpsc::channel::<()>();
        let started = Instant::now();
        drop(Deadline::start(LONG, move || late.send(()).unwrap()).unwrap());
        // The drop wakes the watchdog at once instead of waiting out `LONG`.
        assert!(started.elapsed() < UNHURRIED);
        assert!(called.try_recv().is_err());
    }
}
