//! A deadline for calls that can block forever, which the Everything SDK's can: it waits with `INFINITE` on its
//! pipe, and only `Everything3_ShutdownClient` from another thread breaks the wait.
//!
//! One thread watches one armed call at a time (the SDK lock already allows only one query). `arm` records
//! the client and a deadline; if the deadline passes before `disarm`, the thread runs the cancel action on the
//! client and marks the call fired. `disarm` and the cancel take the same mutex, so once `disarm` returns the
//! cancel can no longer touch the client and the caller may destroy it.
//!
//! The handle is a plain `usize` so this file holds no raw pointers and its tests need no SDK.
use std::{
    sync::{Arc, Condvar, Mutex},
    time::{Duration, Instant},
};

struct Armed {
    client: usize,
    deadline: Instant,
    fired: bool,
    id: u64,
}

#[derive(Default)]
struct State {
    armed: Option<Armed>,
    next_id: u64,
    closed: bool,
}

type Shared = (Mutex<State>, Condvar);

pub struct Watchdog {
    shared: Arc<Shared>,
}

impl Watchdog {
    /// Starts the watching thread. `cancel` runs on that thread, under the watchdog's mutex, for a call that
    /// outlived its deadline.
    pub fn new(cancel: impl Fn(usize) + Send + 'static) -> Self {
        let shared: Arc<Shared> = Arc::default();
        let thread_shared = Arc::clone(&shared);
        std::thread::spawn(move || watch(&thread_shared, cancel));
        Self { shared }
    }

    /// Starts the clock on a call against `client`; returns the id `disarm` needs.
    pub fn arm(&self, client: usize, limit: Duration) -> u64 {
        let (lock, wake) = &*self.shared;
        let mut state = lock.lock().unwrap();
        state.next_id += 1;
        let id = state.next_id;
        state.armed = Some(Armed {
            client,
            deadline: Instant::now() + limit,
            fired: false,
            id,
        });
        wake.notify_one();
        id
    }

    /// Stops the clock. True when the deadline had already fired and cancelled the call. An id that a later
    /// `arm` replaced reports false and leaves the newer call armed.
    pub fn disarm(&self, id: u64) -> bool {
        let mut state = self.shared.0.lock().unwrap();
        match state.armed.take_if(|armed| armed.id == id) {
            Some(armed) => armed.fired,
            None => false,
        }
    }
}

impl Drop for Watchdog {
    fn drop(&mut self) {
        let (lock, wake) = &*self.shared;
        lock.lock().unwrap().closed = true;
        wake.notify_one();
    }
}

fn watch(shared: &Shared, cancel: impl Fn(usize)) {
    let (lock, wake) = shared;
    let mut state = lock.lock().unwrap();
    while !state.closed {
        let wait = match state.armed.as_mut() {
            Some(armed) if !armed.fired => {
                let now = Instant::now();
                if now >= armed.deadline {
                    cancel(armed.client);
                    armed.fired = true;
                    continue;
                }
                Some(armed.deadline - now)
            }
            _ => None,
        };
        state = match wait {
            Some(wait) => wake.wait_timeout(state, wait).unwrap().0,
            None => wake.wait(state).unwrap(),
        };
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    const SHORT: Duration = Duration::from_millis(50);
    const LONG: Duration = Duration::from_secs(60);
    /// Long enough for the watch thread to act on a SHORT deadline, even on a loaded machine.
    const SETTLE: Duration = Duration::from_millis(600);

    fn counting() -> (Watchdog, Arc<AtomicUsize>) {
        let cancelled = Arc::new(AtomicUsize::new(0));
        let seen = Arc::clone(&cancelled);
        let dog = Watchdog::new(move |client| seen.store(client, Ordering::SeqCst));
        (dog, cancelled)
    }

    #[test]
    fn an_overdue_call_is_cancelled_and_disarm_reports_it() {
        let (dog, cancelled) = counting();
        let id = dog.arm(7, SHORT);
        std::thread::sleep(SETTLE);
        assert_eq!(cancelled.load(Ordering::SeqCst), 7);
        assert!(dog.disarm(id));
    }

    #[test]
    fn a_call_that_finishes_in_time_is_never_cancelled() {
        let (dog, cancelled) = counting();
        let id = dog.arm(7, LONG);
        assert!(!dog.disarm(id));
        // A deadline this short, armed and then disarmed at once, must not fire after the fact.
        let id = dog.arm(8, SHORT);
        assert!(!dog.disarm(id));
        std::thread::sleep(SETTLE);
        assert_eq!(cancelled.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn re_arming_replaces_a_pending_deadline() {
        let (dog, cancelled) = counting();
        let old = dog.arm(1, SHORT);
        let new = dog.arm(2, LONG);
        std::thread::sleep(SETTLE);
        assert_eq!(
            cancelled.load(Ordering::SeqCst),
            0,
            "the old deadline was replaced"
        );
        assert!(!dog.disarm(old), "the old id no longer owns the watchdog");
        assert!(!dog.disarm(new));
    }

    #[test]
    fn the_new_call_after_a_fired_one_gets_its_own_clock() {
        let (dog, cancelled) = counting();
        let first = dog.arm(1, SHORT);
        std::thread::sleep(SETTLE);
        assert!(dog.disarm(first));
        let second = dog.arm(2, LONG);
        std::thread::sleep(SETTLE);
        assert_eq!(cancelled.load(Ordering::SeqCst), 1);
        assert!(!dog.disarm(second));
    }
}
