//! Work that can't check the clock itself (SQLite's schema parse and row counts, a PKCS#12 password check) runs on
//! a worker thread, and the card waits for it only so long. A worker that overruns is left to finish by itself, and
//! its answer is dropped: the card shows what it shows for a file it can't read, and never waits on it again.
//! An overrun keeps its slot until its thread exits, bounding work even when a native call cannot be cancelled.

use std::{
    sync::{
        atomic::{AtomicUsize, Ordering},
        mpsc,
    },
    thread,
    time::Duration,
};

/// One stalled native parser can coexist with another preview; repeated opens can never accumulate threads.
/// Tests run in parallel and share the one `JOBS`, so under test the limit is raised past what they can hold at
/// once (about a dozen SQLite tests); `a_slow_job_is_given_up_on` still checks the refusal at the limit.
const MAX_ACTIVE_JOBS: usize = if cfg!(test) { 32 } else { 2 };
static JOBS: Slots = Slots(AtomicUsize::new(0));

struct Slots(AtomicUsize);

impl Slots {
    fn acquire(&'static self) -> Option<Slot> {
        self.0.try_update(Ordering::AcqRel, Ordering::Acquire, |active| (active < MAX_ACTIVE_JOBS).then_some(active + 1)).ok()?;
        Some(Slot(self))
    }
}

struct Slot(&'static Slots);

impl Drop for Slot {
    fn drop(&mut self) {
        self.0.0.fetch_sub(1, Ordering::AcqRel);
    }
}

/// The result of `work`, or None when all slots are busy, spawning failed, the budget elapsed, or work panicked.
pub(crate) fn run<T: Send + 'static>(budget: Duration, work: impl FnOnce() -> T + Send + 'static) -> Option<T> {
    run_with_slots(&JOBS, budget, work)
}

fn run_with_slots<T: Send + 'static>(
    slots: &'static Slots,
    budget: Duration,
    work: impl FnOnce() -> T + Send + 'static,
) -> Option<T> {
    let slot = slots.acquire()?;
    let (send, receive) = mpsc::channel();
    // A reply to a card that stopped waiting goes nowhere, which is the point: the send result is ignored.
    // Moving the guard into the closure releases it on spawn failure, completion, and unwinding, never on timeout.
    thread::Builder::new()
        .name("peep-bounded".to_owned())
        .spawn(move || {
            drop(send.send(work()));
            drop(slot);
        })
        .ok()?;
    receive.recv_timeout(budget).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_quick_job_answers() {
        static SLOTS: Slots = Slots(AtomicUsize::new(0));
        assert_eq!(run_with_slots(&SLOTS, Duration::from_secs(10), || 7), Some(7));
    }

    #[test]
    fn a_slow_job_is_given_up_on() {
        static SLOTS: Slots = Slots(AtomicUsize::new(0));
        let mut releases = Vec::new();
        for _ in 0..MAX_ACTIVE_JOBS {
            let (release, wait) = mpsc::channel();
            releases.push(release);
            assert_eq!(
                run_with_slots(&SLOTS, Duration::from_millis(20), move || {
                    wait.recv().unwrap();
                    7
                }),
                None
            );
        }
        assert_eq!(SLOTS.0.load(Ordering::Acquire), MAX_ACTIVE_JOBS);
        let (attempted, started) = mpsc::channel();
        assert_eq!(
            run_with_slots(&SLOTS, Duration::from_secs(10), move || {
                attempted.send(()).unwrap();
                7
            }),
            None
        );
        assert_eq!(started.try_recv(), Err(mpsc::TryRecvError::Disconnected));
        for release in releases {
            release.send(()).unwrap();
        }
        wait_for_release(&SLOTS);
        assert_eq!(run_with_slots(&SLOTS, Duration::from_secs(10), || 8), Some(8));
    }

    #[test]
    fn a_panicking_job_is_none() {
        static SLOTS: Slots = Slots(AtomicUsize::new(0));
        assert_eq!(run_with_slots(&SLOTS, Duration::from_secs(10), || -> u32 { panic!("hostile input") }), None);
        wait_for_release(&SLOTS);
        assert_eq!(run_with_slots(&SLOTS, Duration::from_secs(10), || 9), Some(9));
    }

    fn wait_for_release(slots: &Slots) {
        let deadline = std::time::Instant::now() + crate::style::UNHURRIED;
        while slots.0.load(Ordering::Acquire) != 0 {
            assert!(std::time::Instant::now() < deadline, "worker did not release its slot");
            thread::yield_now();
        }
    }
}
