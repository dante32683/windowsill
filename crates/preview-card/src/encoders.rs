//! Which of Flip's targets this machine can encode, found once per process off the UI thread (`docs/actions.md`,
//! Threading). `flip::Encoders::found` looks for libheif beside the exe and for ffmpeg and ffprobe on PATH and in
//! WinGet's folders, which can stall on an unreachable network folder on PATH, so the card never asks it on the UI
//! thread. The first card that needs the answer starts the search on a worker and is woken (`WM_NULL`) when it
//! ends; until then a target that needs a tool counts as missing (`flip::Encoders::default`), so a media file's
//! Convert shows a moment after its card opens, the first time.

use std::sync::{Mutex, OnceLock};

static FOUND: OnceLock<flip::Encoders> = OnceLock::new();
/// The windows to wake when the search ends; `None` until a search has started.
static WAITING: Mutex<Option<Vec<isize>>> = Mutex::new(None);

/// What is known now: the search's answer, or nothing found while it runs (or before it starts).
pub(crate) fn known() -> flip::Encoders {
    FOUND.get().copied().unwrap_or_default()
}

/// Whether the search has answered.
pub(crate) fn settled() -> bool {
    FOUND.get().is_some()
}

/// Starts the search if no card has yet, and has `window` woken when it ends. Nothing when it already has.
pub(crate) fn search(window: isize) {
    // The worker sets the answer and takes the list under this lock, so a window added here is always woken.
    let mut waiting = WAITING.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    if settled() {
        return;
    }
    let start = waiting.is_none();
    waiting.get_or_insert_with(Vec::new).push(window);
    if start {
        std::thread::spawn(|| {
            let found = flip::Encoders::found();
            let mut waiting = WAITING.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            let _ = FOUND.set(found);
            for window in waiting.take().into_iter().flatten() {
                crate::jobs::wake(window);
            }
            // Leave an empty list, so a later call sees a search was made and starts none.
            *waiting = Some(Vec::new());
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    /// Every positive wait in a test takes this bound: it exists only to end a hang, so it is long enough for a
    /// loaded gate machine (`docs/testing.md`, intro). The same name and value as `peep_viewer::style::UNHURRIED`;
    /// this test module is the crate's only user, so it lives here.
    const UNHURRIED: Duration = Duration::from_secs(60);

    #[test]
    fn one_search_answers_on_its_own_thread_with_flips_lookup() {
        // A null window: the wake goes to the worker's own queue, which no one reads.
        search(0);
        search(0);
        let started = Instant::now();
        while !settled() && started.elapsed() < UNHURRIED {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(settled());
        assert_eq!(known(), flip::Encoders::found());
        // A card opened after the answer starts nothing and is told nothing.
        search(0);
        assert!(WAITING.lock().unwrap().as_ref().is_some_and(Vec::is_empty));
    }
}
