//! Admission covers the image through both output stages, including the currently running jobs.

use std::sync::{Arc, Mutex};

/// Eight full 4K BGRA captures (31.64 MiB each), or two 8K captures, fit without refusing normal bursts.
/// Encoder scratch and the frozen picker are separate; this bounds retained queued pixel buffers only.
const MAX_SHOT_BYTES: usize = 256 * 1024 * 1024;
/// Tiny captures also have per-job paths and bookkeeping; keep their queue finite independently of pixels.
const MAX_SHOTS: usize = 32;

#[derive(Default)]
struct Usage {
    bytes: usize,
    shots: usize,
}

#[derive(Default)]
pub(super) struct ShotBudget(Arc<Mutex<Usage>>);

pub(super) struct ShotPermit {
    usage: Arc<Mutex<Usage>>,
    bytes: usize,
}

impl ShotBudget {
    /// No capture is waiting on the output thread or the saver.
    pub(super) fn is_empty(&self) -> bool {
        self.0.lock().unwrap_or_else(|p| p.into_inner()).shots == 0
    }

    pub(super) fn reserve(&self, bytes: usize) -> Option<ShotPermit> {
        let mut usage = self.0.lock().unwrap_or_else(|p| p.into_inner());
        // One unusually large desktop still works when idle. No second image enters until it finishes.
        if usage.shots >= MAX_SHOTS || (usage.shots != 0 && bytes > MAX_SHOT_BYTES.saturating_sub(usage.bytes)) {
            return None;
        }
        usage.bytes += bytes;
        usage.shots += 1;
        Some(ShotPermit { usage: self.0.clone(), bytes })
    }
}

impl Drop for ShotPermit {
    fn drop(&mut self) {
        let mut usage = self.usage.lock().unwrap_or_else(|p| p.into_inner());
        usage.bytes -= self.bytes;
        usage.shots -= 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn full_4k_burst_is_bounded_across_both_stages_and_reopens_after_completion() {
        let budget = ShotBudget::default();
        let image_bytes = 3840 * 2160 * 4;
        let mut jobs = Vec::new();
        for _ in 0..8 {
            jobs.push(budget.reserve(image_bytes).unwrap());
        }
        assert!(budget.reserve(image_bytes).is_none());
        drop(jobs.pop());
        assert!(budget.reserve(image_bytes).is_some());
        drop(jobs);
        assert_eq!(budget.0.lock().unwrap().bytes, 0);
    }

    #[test]
    fn oversized_screen_is_allowed_alone_and_tiny_jobs_have_a_count_limit() {
        let budget = ShotBudget::default();
        let large = budget.reserve(MAX_SHOT_BYTES + 1).unwrap();
        assert!(budget.reserve(4).is_none());
        drop(large);
        let tiny: Vec<_> = (0..MAX_SHOTS).map(|_| budget.reserve(4).unwrap()).collect();
        assert!(budget.reserve(4).is_none());
        drop(tiny);
        assert!(budget.reserve(MAX_SHOT_BYTES).is_some());
    }
}
