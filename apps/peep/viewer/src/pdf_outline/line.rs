//! The line outline reads wait in, so at most `MAX_RUNNING` children run at once. Each child may commit up to
//! `reader::MEMORY_LIMIT_MAX`, and every card keeps its own read (kept cards included), so without the line several
//! slow PDFs could add their limits together. Reads start in the order they asked, and one whose card stopped wanting
//! it leaves the line.

use std::{
    collections::VecDeque,
    sync::{
        Condvar, Mutex, PoisonError,
        atomic::{AtomicBool, Ordering},
    },
};

/// The most outline children running at once. Two, not one: a slow read (a big PDF on a kept card, up to its whole
/// deadline) then can't hold the current card's read back on its own, and two worst-case children stay within 4 GiB.
pub(super) const MAX_RUNNING: usize = 2;

/// Peep's one line.
pub(super) static LINE: Line = Line::new();

pub(super) struct Line {
    state: Mutex<State>,
    changed: Condvar,
}

struct State {
    running: usize,
    /// The reads waiting, oldest first, by `next`'s number.
    waiting: VecDeque<u64>,
    next: u64,
}

/// A running read's place; dropping it lets the next read start.
pub(super) struct Turn<'a>(&'a Line);

impl Line {
    pub(super) const fn new() -> Line {
        Line { state: Mutex::new(State { running: 0, waiting: VecDeque::new(), next: 0 }), changed: Condvar::new() }
    }

    /// Waits for this read's turn, or None as soon as `stopped` is set (the caller then sends `wake`).
    pub(super) fn wait_turn(&self, stopped: &AtomicBool) -> Option<Turn<'_>> {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        let me = state.next;
        state.next += 1;
        state.waiting.push_back(me);
        loop {
            if stopped.load(Ordering::SeqCst) {
                state.waiting.retain(|id| *id != me);
                // The read behind this one may be first now.
                self.changed.notify_all();
                return None;
            }
            if state.running < MAX_RUNNING && state.waiting.front() == Some(&me) {
                state.waiting.pop_front();
                state.running += 1;
                // The next in line may fit too.
                self.changed.notify_all();
                return Some(Turn(self));
            }
            state = self.changed.wait(state).unwrap_or_else(PoisonError::into_inner);
        }
    }

    /// Wakes the waiting reads to check their `stopped` flags. Called after setting one.
    pub(super) fn wake(&self) {
        // Taking the lock orders this after a waiter's check of its flag, so the waiter is already waiting.
        drop(self.state.lock().unwrap_or_else(PoisonError::into_inner));
        self.changed.notify_all();
    }
}

impl Drop for Turn<'_> {
    fn drop(&mut self) {
        self.0.state.lock().unwrap_or_else(PoisonError::into_inner).running -= 1;
        self.0.changed.notify_all();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{sync::mpsc, time::Duration};

    /// Long enough for a thread that could start to have started.
    const SETTLE: Duration = Duration::from_millis(200);

    #[test]
    fn reads_past_the_cap_wait_their_turn_and_a_stopped_one_leaves() {
        static TEST_LINE: Line = Line::new();
        let never = AtomicBool::new(false);
        let turns: Vec<_> = (0..MAX_RUNNING).map(|_| TEST_LINE.wait_turn(&never).unwrap()).collect();
        let (started, starts) = mpsc::channel();
        static GIVE_UP: AtomicBool = AtomicBool::new(false);
        // First in line, then stopped while it waits.
        let quitter = std::thread::spawn(move || TEST_LINE.wait_turn(&GIVE_UP).is_some());
        std::thread::sleep(SETTLE);
        let waiter = std::thread::spawn(move || {
            let turn = TEST_LINE.wait_turn(&AtomicBool::new(false));
            started.send(()).unwrap();
            drop(turn);
        });
        assert!(starts.recv_timeout(SETTLE).is_err(), "a read started past the cap");
        GIVE_UP.store(true, Ordering::SeqCst);
        TEST_LINE.wake();
        assert!(!quitter.join().unwrap(), "the stopped read got a turn");
        assert!(starts.recv_timeout(SETTLE).is_err(), "a read started past the cap");
        drop(turns);
        starts.recv_timeout(crate::style::UNHURRIED).expect("the waiting read never started");
        waiter.join().unwrap();
    }
}
