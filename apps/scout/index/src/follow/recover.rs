//! How the follower survives failures: a panic in one pass becomes an error instead of ending the thread, and
//! repeated failures wait longer each time instead of retrying at full cost.
use anyhow::Result;
use std::{
    any::Any,
    panic::{self, AssertUnwindSafe},
    time::{Duration, Instant},
};

/// Wait after the first failure: short, since the usual causes pass quickly (a busy file, a cancelled call).
pub const FIRST_RETRY_DELAY: Duration = Duration::from_secs(1);
/// The longest wait between retries. A rebuild that keeps failing costs a full `$MFT` read (about 565 MiB peak
/// memory, 6 to 8 s) each time, so after a few failures this is a slow poll, not a loop; five minutes still
/// notices a fixed cause (a cleared disk error, a reconnected drive) soon.
pub const MAX_RETRY_DELAY: Duration = Duration::from_secs(300);
/// Doubling stops here: 2^16 seconds is far past `MAX_RETRY_DELAY`, and the cap keeps the shift from overflowing.
const MAX_DOUBLINGS: u32 = 16;
/// A panic this long after the previous one starts a fresh streak. A pass that panics on every change would
/// otherwise reset the wait each time a recovery rebuild succeeds and rebuild every few seconds forever.
const PANIC_MEMORY: Duration = MAX_RETRY_DELAY;

/// Consecutive failures and how long to wait after the latest.
#[derive(Debug, Default)]
pub struct Backoff {
    /// Failed passes since the last success.
    failures: u32,
    /// Panics, and rebuilds that left changes failing, in the current streak, which a success doesn't clear
    /// (see `PANIC_MEMORY`).
    panics: u32,
    last_panic: Option<Instant>,
}

impl Backoff {
    pub fn failures(&self) -> u32 {
        self.failures
    }

    pub fn failed(&mut self) {
        self.failures += 1;
    }

    pub fn panicked(&mut self, now: Instant) {
        self.failures += 1;
        self.repeated(now);
    }

    /// A rebuild worked but left changes failing, so the next one (after they run out of attempts again)
    /// waits like a panic's recovery does: without this, a change that fails every time would cost a full
    /// `$MFT` read every few seconds, since the passes between rebuilds succeed and reset `failures`.
    pub fn repeated(&mut self, now: Instant) {
        if self
            .last_panic
            .is_some_and(|last| now.duration_since(last) > PANIC_MEMORY)
        {
            self.panics = 0;
        }
        self.panics += 1;
        self.last_panic = Some(now);
    }

    /// A pass worked: the failures are over. A panic streak stays until it has been quiet for a while.
    pub fn succeeded(&mut self) {
        self.failures = 0;
    }

    /// The wait before the next try: `FIRST_RETRY_DELAY`, doubling with each consecutive failure (or each panic
    /// in the streak, whichever is more) up to `MAX_RETRY_DELAY`. Zero when nothing has failed.
    pub fn delay(&self) -> Duration {
        let count = self.failures.max(self.panics);
        if count == 0 {
            return Duration::ZERO;
        }
        let doublings = (count - 1).min(MAX_DOUBLINGS);
        FIRST_RETRY_DELAY
            .saturating_mul(1 << doublings)
            .min(MAX_RETRY_DELAY)
    }
}

/// An error that stands for a panic caught by `guard`.
#[derive(Debug)]
pub struct Panicked(pub String);

impl std::fmt::Display for Panicked {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "panic: {}", self.0)
    }
}

impl std::error::Error for Panicked {}

/// Run `f`, turning a panic into a `Panicked` error. The caller must treat any data `f` was editing as
/// suspect: here, the store, which a panic under its write lock leaves half edited (and the lock poisoned).
pub fn guard<T>(f: impl FnOnce() -> Result<T>) -> Result<T> {
    match panic::catch_unwind(AssertUnwindSafe(f)) {
        Ok(result) => result,
        Err(payload) => Err(Panicked(panic_message(payload.as_ref())).into()),
    }
}

/// The text a panic carried: `panic!("...")` gives a `&str` or a `String`.
fn panic_message(payload: &(dyn Any + Send)) -> String {
    payload
        .downcast_ref::<&str>()
        .map(|s| s.to_string())
        .or_else(|| payload.downcast_ref::<String>().cloned())
        .unwrap_or_else(|| "(no message)".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn waits_double_to_the_cap_and_reset_on_success() {
        let mut backoff = Backoff::default();
        assert_eq!(backoff.delay(), Duration::ZERO);
        let waits: Vec<u64> = (0..12)
            .map(|_| {
                backoff.failed();
                backoff.delay().as_secs()
            })
            .collect();
        assert_eq!(waits, [1, 2, 4, 8, 16, 32, 64, 128, 256, 300, 300, 300]);
        backoff.succeeded();
        assert_eq!(backoff.delay(), Duration::ZERO);
        backoff.failed();
        assert_eq!(backoff.delay(), FIRST_RETRY_DELAY);
        // Many failures never overflow the shift.
        for _ in 0..1_000 {
            backoff.failed();
        }
        assert_eq!(backoff.delay(), MAX_RETRY_DELAY);
    }

    #[test]
    fn a_panic_streak_survives_the_recovery_succeeding() {
        let mut backoff = Backoff::default();
        let start = Instant::now();
        let mut at = start;
        let mut waits = Vec::new();
        for _ in 0..4 {
            backoff.panicked(at);
            waits.push(backoff.delay().as_secs());
            // The recovery rebuild works, then the next pass panics again soon after.
            backoff.succeeded();
            at += Duration::from_secs(10);
        }
        assert_eq!(waits, [1, 2, 4, 8]);
        // Quiet for longer than the memory: the streak starts over.
        backoff.panicked(at + PANIC_MEMORY + Duration::from_secs(1));
        assert_eq!(backoff.delay(), FIRST_RETRY_DELAY);
    }

    #[test]
    fn rebuilds_that_leave_changes_failing_wait_longer_each_time() {
        let mut backoff = Backoff::default();
        let at = Instant::now();
        let mut waits = Vec::new();
        for i in 0..4 {
            // The rebuild leaves a change failing, the passes after it succeed, and the change runs out of
            // attempts again: that failure waits before the next rebuild.
            backoff.repeated(at + Duration::from_secs(10 * i));
            backoff.succeeded();
            backoff.failed();
            waits.push(backoff.delay().as_secs());
            backoff.succeeded();
        }
        assert_eq!(waits, [1, 2, 4, 8]);
    }

    #[test]
    fn guard_turns_a_panic_into_an_error() {
        let message: &str = "bad batch";
        let error = guard::<()>(|| panic!("{message}")).unwrap_err();
        assert_eq!(error.downcast_ref::<Panicked>().unwrap().0, "bad batch");
        let error = guard::<()>(|| std::panic::panic_any(7u8)).unwrap_err();
        assert_eq!(error.downcast_ref::<Panicked>().unwrap().0, "(no message)");
        assert_eq!(guard(|| Ok(3)).unwrap(), 3);
        // A plain error passes through and isn't a panic.
        let error = guard::<()>(|| anyhow::bail!("nope")).unwrap_err();
        assert!(!error.is::<Panicked>());
    }
}
