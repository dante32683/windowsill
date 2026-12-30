//! The preview's "does this file still exist" check, off the window thread. `Path::exists` touches the disk: a
//! sleeping USB disk or a dead mapped drive would freeze the popup if it ran while the selection stepped.
//!
//! One check runs at a time and only the newest wanted path matters: stepping the selection quickly leaves the
//! checks for the rows passed over unstarted (or their answers dropped), and a disk that hangs holds one thread,
//! not one per keypress. The answer comes back through a slot and a wake, as the icon loader's does.
use super::host::UiWake;
use std::{
    path::PathBuf,
    sync::{Arc, Mutex},
};

#[derive(Default)]
pub struct ExistsCheck {
    wake: Option<UiWake>,
    answer: Arc<Mutex<Option<(PathBuf, bool)>>>,
    /// The path whose answer the popup is waiting for; None when nothing is wanted.
    wanted: Option<PathBuf>,
    /// A thread is out and its answer hasn't been taken.
    running: bool,
}

impl ExistsCheck {
    pub fn new(wake: UiWake) -> Self {
        Self {
            wake: Some(wake),
            ..Self::default()
        }
    }

    /// Whether a check's answer is still wanted: the card is, to the user, already opening.
    pub fn pending(&self) -> bool {
        self.wanted.is_some()
    }

    /// Wants the answer for `path`, replacing any other wanted path. Asking again for the same path is a no-op.
    pub fn request(&mut self, path: PathBuf) {
        if self.wanted.as_ref() == Some(&path) {
            return;
        }
        self.wanted = Some(path);
        self.start_if_idle();
    }

    /// No answer is wanted any more (the card closed or the popup hid); one in flight is dropped when it lands.
    pub fn cancel(&mut self) {
        self.wanted = None;
    }

    /// The answer for the wanted path, if it has come. An answer for a path no longer wanted is dropped and the
    /// wanted one is started.
    pub fn take(&mut self) -> Option<(PathBuf, bool)> {
        let (path, found) = self.answer.lock().unwrap().take()?;
        self.running = false;
        if self.wanted.as_ref() == Some(&path) {
            self.wanted = None;
            return Some((path, found));
        }
        self.start_if_idle();
        None
    }

    fn start_if_idle(&mut self) {
        let Some(path) = self.wanted.clone().filter(|_| !self.running) else {
            return;
        };
        self.running = true;
        let answer = Arc::clone(&self.answer);
        let wake = self.wake.clone();
        std::thread::spawn(move || {
            let found = path.exists();
            *answer.lock().unwrap() = Some((path, found));
            if let Some(wake) = wake {
                wake.post();
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    /// Polls `take` until an answer comes, as the tick would after a wake.
    fn answer(check: &mut ExistsCheck) -> Option<(PathBuf, bool)> {
        let deadline = Instant::now() + crate::UNHURRIED;
        while Instant::now() < deadline {
            if let Some(answer) = check.take() {
                return Some(answer);
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        None
    }

    #[test]
    fn answers_for_an_existing_and_a_missing_file() {
        let dir = tempfile::tempdir().unwrap();
        let there = dir.path().join("there.txt");
        std::fs::write(&there, "x").unwrap();
        let mut check = ExistsCheck::default();
        check.request(there.clone());
        assert!(check.pending());
        assert_eq!(answer(&mut check), Some((there, true)));
        assert!(!check.pending());
        let gone = dir.path().join("gone.txt");
        check.request(gone.clone());
        assert_eq!(answer(&mut check), Some((gone, false)));
    }

    #[test]
    fn a_newer_path_replaces_the_one_in_flight_and_the_old_answer_is_dropped() {
        let dir = tempfile::tempdir().unwrap();
        let (first, second) = (dir.path().join("a.txt"), dir.path().join("b.txt"));
        std::fs::write(&second, "x").unwrap();
        let mut check = ExistsCheck::default();
        check.request(first);
        check.request(second.clone());
        assert_eq!(answer(&mut check), Some((second, true)));
    }

    #[test]
    fn a_cancelled_check_gives_no_answer() {
        let dir = tempfile::tempdir().unwrap();
        let mut check = ExistsCheck::default();
        check.request(dir.path().to_path_buf());
        check.cancel();
        assert!(!check.pending());
        std::thread::sleep(Duration::from_millis(100));
        assert_eq!(check.take(), None);
    }
}
