//! Journal gap injection, for the churn example and the live host (`inject` feature): it moves the follower's
//! position as if the journal had wrapped, been replaced, or gone back in time, to test the rebuild without
//! touching the volume's journal. The shipping build leaves all of it out.
use super::{Follower, Live};
use crate::{journal::JournalInfo, os};
use anyhow::{Context, Result};

/// How far past the journal's end `Inject::Rollback` puts the position (any distance past the end is a
/// rollback; this is one read buffer's worth).
const ROLLBACK_PAST_END: i64 = 64 << 10;

/// A gap to simulate.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Inject {
    /// Move the position below the journal's first record, as if it wrapped past the follower.
    Wrap,
    /// Change the journal ID, as if the journal were deleted and created again.
    Replace,
    /// Move the position past the journal's end, as if the volume went back in time.
    Rollback,
    /// Panic inside the next pass, as a bug in applying a batch would; the follower must catch it and rebuild.
    Panic,
}

impl Live {
    /// Simulate a journal gap; the follower sees it on its next pass and rebuilds.
    pub fn inject(&self, gap: Inject) {
        *self.shared.inject.lock().unwrap_or_else(|e| e.into_inner()) = Some(gap);
        if let Some(thread) = &self.thread {
            os::cancel_blocking_io(thread);
        }
    }
}

impl Follower {
    /// Whether an injected gap is waiting for the follower's next pass.
    pub(super) fn injection_pending(&self) -> bool {
        self.shared
            .inject
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_some()
    }

    /// At the start of a pass: move the position for a waiting gap, and on the pass after it record what a
    /// read from the moved position really answers, before the journal check names the gap.
    pub(super) fn inject_pass(&mut self) -> Result<()> {
        self.take_injected()?;
        if self.verify_injected {
            self.verify_injected = false;
            let answer = match self.read(false) {
                Ok(n) => format!("read returned {n} bytes"),
                Err(e) => e.to_string(),
            };
            self.status().injected_read = Some(answer);
        }
        Ok(())
    }

    fn take_injected(&mut self) -> Result<()> {
        let Some(gap) = self
            .shared
            .inject
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        else {
            return Ok(());
        };
        let JournalInfo {
            first_usn,
            lowest_valid_usn,
            next_usn,
            ..
        } = self
            .disk
            .volume
            .query_journal()?
            .context("no active journal")?;
        match gap {
            Inject::Wrap => self.position.next_usn = first_usn.max(lowest_valid_usn) - 1,
            Inject::Replace => self.position.journal_id ^= 1,
            Inject::Rollback => self.position.next_usn = next_usn + ROLLBACK_PAST_END,
            Inject::Panic => panic!("injected panic"),
        }
        self.verify_injected = true;
        Ok(())
    }
}
