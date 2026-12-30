//! UI-thread sequencing; the compositor may finish before its callback is dispatched.

#[derive(Default)]
pub(super) struct Commit {
    generation: usize,
    again: bool,
    /// A requested frame's callback hasn't run yet.
    outstanding: bool,
}

#[derive(Debug, PartialEq)]
pub(super) enum Completion {
    Stale,
    Retry,
    Ready,
}

impl Commit {
    pub(super) fn is_current(&self, generation: usize) -> bool {
        generation == self.generation
    }

    pub(super) fn is_outstanding(&self) -> bool {
        self.outstanding
    }

    pub(super) fn request(&mut self, in_flight: bool) -> Option<usize> {
        if in_flight {
            self.again = true;
            return None;
        }
        self.again = false;
        self.outstanding = true;
        self.generation = self.generation.wrapping_add(1);
        Some(self.generation)
    }

    pub(super) fn complete(&mut self, generation: usize) -> Completion {
        if !self.is_current(generation) {
            return Completion::Stale;
        }
        self.outstanding = false;
        if self.again {
            self.again = false;
            return Completion::Retry;
        }
        Completion::Ready
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn painting_during_detach_commit_waits_for_a_commit_covering_new_ink() {
        let mut commit = Commit::default();
        let detach = commit.request(false).unwrap();
        assert_eq!(commit.request(true), None);
        assert_eq!(commit.complete(detach), Completion::Retry);
        let painted = commit.request(false).unwrap();
        assert_eq!(commit.complete(detach), Completion::Stale);
        assert_eq!(commit.complete(painted), Completion::Ready);
    }

    #[test]
    fn queued_callback_cannot_accept_a_later_request() {
        let mut commit = Commit::default();
        let queued = commit.request(false).unwrap();
        assert_eq!(commit.request(true), None);
        // Completion clears the atomic in-flight flag before posting its callback.
        // A new paint can therefore request its own commit before that callback runs.
        let latest = commit.request(false).unwrap();
        assert_eq!(commit.complete(queued), Completion::Stale);
        assert_eq!(commit.complete(latest), Completion::Ready);
    }

    #[test]
    fn a_frame_is_outstanding_from_request_until_its_current_callback() {
        let mut commit = Commit::default();
        assert!(!commit.is_outstanding());
        let first = commit.request(false).unwrap();
        assert!(commit.is_outstanding());
        assert_eq!(commit.complete(first.wrapping_sub(1)), Completion::Stale);
        assert!(commit.is_outstanding());
        assert_eq!(commit.complete(first), Completion::Ready);
        assert!(!commit.is_outstanding());
    }
}
