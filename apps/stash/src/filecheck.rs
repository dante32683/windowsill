//! Whether copied files still exist, answered off the UI thread: `GetFileAttributes` on a share whose server is
//! asleep or behind a dropped VPN blocks until the SMB redirector gives up, which can take tens of seconds.

use std::{
    collections::HashMap,
    path::PathBuf,
    sync::{
        atomic::{AtomicUsize, Ordering},
        mpsc,
    },
    time::Duration,
};
use windows::Win32::{
    Foundation::{HWND, LPARAM, WPARAM},
    UI::WindowsAndMessaging::{PostMessageW, WM_APP},
};

/// The worker posts a `Box<Checked>` in LPARAM to the host window (`app.rs` takes it back).
pub const WM_FILES_CHECKED: u32 = WM_APP + 6;
/// How long a paste waits for its file check. After that it pastes anyway: the target app reports a missing
/// file itself, which is simpler than a new failure message.
pub const PASTE_CHECK_TIMEOUT: Duration = Duration::from_millis(1500);
/// Filesystem calls cannot be canceled. Keep their slots until they actually finish, including after a paste timeout.
/// Four permits a panel scan and repeated paste checks without an unbounded dead-share backlog.
const MAX_FILE_CHECKS: usize = 4;
static FILE_CHECKS: AtomicUsize = AtomicUsize::new(0);

struct CheckSlot<'a>(&'a AtomicUsize);

impl<'a> CheckSlot<'a> {
    fn take(live: &'a AtomicUsize) -> Option<Self> {
        live.try_update(Ordering::AcqRel, Ordering::Acquire, |count| (count < MAX_FILE_CHECKS).then_some(count + 1))
            .ok()
            .map(|_| Self(live))
    }
}

impl Drop for CheckSlot<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

/// How many of `paths` don't exist. Blocks as long as the file system does: call it off the UI thread.
pub fn count_missing(paths: &[PathBuf]) -> usize {
    paths.iter().filter(|p| !p.exists()).count()
}

/// Runs `work` on its own thread and waits at most `timeout` for its answer. A thread still blocked on a dead
/// share is left to finish by itself.
fn within<T: Send + 'static>(timeout: Duration, work: impl FnOnce() -> T + Send + 'static) -> Option<T> {
    let Some(slot) = CheckSlot::take(&FILE_CHECKS) else {
        crate::app::log("file check: all four workers are still busy; using the paste timeout policy");
        return None;
    };
    let (sender, answer) = mpsc::channel();
    std::thread::spawn(move || {
        let _slot = slot;
        // The receiver is gone after a timeout; nobody needs the late answer.
        let _ = sender.send(work());
    });
    answer.recv_timeout(timeout).ok()
}

/// The missing count for `paths`, or None when the file system didn't answer within `timeout`.
pub fn count_missing_within(paths: &[PathBuf], timeout: Duration) -> Option<usize> {
    let paths = paths.to_vec();
    within(timeout, move || count_missing(&paths))
}

/// Missing counts for some entries, from the open numbered `open`.
pub struct Checked {
    pub open: u64,
    pub counts: Vec<(u64, usize)>,
}

/// Checks each entry's files on a thread and posts one answer per entry to `host`. With `report_present` false
/// (the scan at open, where no answer already means "present") only entries with something missing are posted.
pub fn check_later(host: HWND, open: u64, files: Vec<(u64, Vec<PathBuf>)>, report_present: bool) {
    if files.is_empty() {
        return;
    }
    let Some(slot) = CheckSlot::take(&FILE_CHECKS) else {
        crate::app::log("file check: skipped panel scan while all four workers are still busy");
        return;
    };
    let host = host.0 as isize;
    // Entries with any network path go last, so one dead share delays only the entries behind it. The sort is stable,
    // so the panel's order is kept within each group.
    let mut files = files;
    files.sort_by_key(|(_, paths)| paths.iter().any(|p| crate::icons::is_remote(p)));
    std::thread::spawn(move || {
        let _slot = slot;
        for (id, paths) in files {
            let missing = count_missing(&paths);
            if missing == 0 && !report_present {
                continue;
            }
            let answer = Box::into_raw(Box::new(Checked { open, counts: vec![(id, missing)] }));
            // SAFETY: on success the host takes the Box back; on failure it is freed here.
            unsafe {
                if PostMessageW(Some(HWND(host as *mut _)), WM_FILES_CHECKED, WPARAM(0), LPARAM(answer as isize)).is_err() {
                    drop(Box::from_raw(answer));
                }
            }
        }
    });
}

/// The panel's view of which file entries are missing files, and how many. A path counts as present until a
/// check says otherwise, and an answer for an earlier open is ignored.
#[derive(Default)]
pub struct Missing {
    open: u64,
    counts: HashMap<u64, usize>,
}

impl Missing {
    /// Starts a new open: forgets every answer and returns the number to tag its checks with.
    pub fn begin_open(&mut self) -> u64 {
        self.open += 1;
        self.counts.clear();
        self.open
    }

    /// The current open's number, for a check started after it began.
    pub fn open(&self) -> u64 {
        self.open
    }

    pub fn clear(&mut self) {
        self.counts.clear();
    }

    /// Takes the answer if it belongs to the current open; true when it did.
    pub fn apply(&mut self, checked: &Checked) -> bool {
        if checked.open != self.open {
            return false;
        }
        for &(id, missing) in &checked.counts {
            if missing == 0 {
                self.counts.remove(&id);
            } else {
                self.counts.insert(id, missing);
            }
        }
        true
    }

    pub fn count(&self, id: u64) -> usize {
        self.counts.get(&id).copied().unwrap_or(0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_answer_for_an_earlier_open_is_ignored() {
        let mut missing = Missing::default();
        let first = missing.begin_open();
        let second = missing.begin_open();
        assert!(!missing.apply(&Checked { open: first, counts: vec![(7, 2)] }));
        assert_eq!(missing.count(7), 0);
        assert!(missing.apply(&Checked { open: second, counts: vec![(7, 2)] }));
        assert_eq!(missing.count(7), 2);
        // A later check that finds the files again clears the entry.
        assert!(missing.apply(&Checked { open: second, counts: vec![(7, 0)] }));
        assert_eq!(missing.count(7), 0);
        // A new open starts from "everything present".
        missing.apply(&Checked { open: second, counts: vec![(8, 1)] });
        missing.begin_open();
        assert_eq!(missing.count(8), 0);
    }

    #[test]
    fn blocked_checks_keep_their_slots_until_the_work_finishes() {
        let live = AtomicUsize::new(0);
        let mut held: Vec<_> = (0..MAX_FILE_CHECKS).map(|_| CheckSlot::take(&live).unwrap()).collect();
        assert!(CheckSlot::take(&live).is_none());
        // A caller's timeout does not drop the worker's guard. Only the worker returning frees the slot.
        assert_eq!(live.load(Ordering::Acquire), MAX_FILE_CHECKS);
        held.pop();
        assert!(CheckSlot::take(&live).is_some());
        drop(held);
        assert_eq!(live.load(Ordering::Acquire), 0);
    }

    #[test]
    fn counting_finds_only_the_missing_paths() {
        let here = std::env::current_exe().unwrap();
        let gone = here.with_file_name("no-such-file-for-the-stash-test");
        assert_eq!(count_missing(&[here.clone(), gone.clone(), gone]), 2);
        assert_eq!(count_missing_within(&[here], Duration::from_secs(10)), Some(0));
    }

    #[test]
    fn a_blocked_check_gives_up_at_the_deadline() {
        let slow = within(Duration::from_millis(50), || {
            std::thread::sleep(Duration::from_millis(500));
            1
        });
        assert_eq!(slow, None);
        assert_eq!(within(Duration::from_secs(10), || 2), Some(2));
    }
}
