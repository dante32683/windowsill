//! Scroll memory: a file reopened soon after its card left it opens where the user was reading (text, code,
//! Markdown, PDF, and the other views that scroll, through `Content::view_state`). Each card notes its file's view
//! when it moves to another file, closes, or goes away, and a card that opens the file again within `REMEMBER_FOR`
//! looks at the same place. Kept in memory on the UI thread only: a path and two numbers a file, at most
//! `MAX_VIEWS`, gone when the process ends. Why: PDF readers and editors reopen a document where it was left
//! (Preview's "Start on the last viewed page", Edge's "Open PDFs to last viewed location", Acrobat's "Restore last
//! view settings", VS Code's editor view state); the ten minutes were chosen (2026-11-16), for going back and forth
//! between files, not a reading history.

use peep_viewer::ViewState;
use std::{
    cell::RefCell,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

/// How long a file's place is kept after its card left it.
const REMEMBER_FOR: Duration = Duration::from_secs(10 * 60);
/// The most files remembered at once; the oldest goes first. Far more than ten minutes of previews usually visit.
const MAX_VIEWS: usize = 64;

thread_local! {
    /// The remembered places, oldest first.
    static VIEWS: RefCell<Vec<(PathBuf, ViewState, Instant)>> = const { RefCell::new(Vec::new()) };
}

/// Notes where the view of `file` is now.
pub(crate) fn remember(file: &Path, view: ViewState) {
    let now = Instant::now();
    VIEWS.with_borrow_mut(|views| {
        views.retain(|(path, _, at)| path != file && now.duration_since(*at) < REMEMBER_FOR);
        if views.len() == MAX_VIEWS {
            views.remove(0);
        }
        views.push((file.to_path_buf(), view, now));
    });
}

/// Where the view of `file` was, if a card left it less than `REMEMBER_FOR` ago.
pub(crate) fn recall(file: &Path) -> Option<ViewState> {
    let now = Instant::now();
    VIEWS.with_borrow(|views| {
        views.iter().rev().find(|(path, _, at)| path == file && now.duration_since(*at) < REMEMBER_FOR).map(|(_, view, _)| *view)
    })
}

impl<T> crate::card::Card<T> {
    /// Notes where this card's file is being read, before it leaves it.
    pub(crate) fn remember_view(&self) {
        if let (Some(file), Some(view)) = (self.subject.file.as_deref(), self.content.view_state()) {
            remember(file, view);
        }
    }

    /// Opens the content at the place its file was left, if that was recent.
    pub(crate) fn recall_view(&mut self) {
        if let Some(view) = self.subject.file.as_deref().and_then(recall) {
            self.content.restore_view(view);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_file_is_recalled_where_it_was_last_left_and_the_oldest_goes_past_the_cap() {
        let place = |scroll| ViewState { scroll, at_end: false };
        remember(Path::new("a.txt"), place(10.0));
        remember(Path::new("a.txt"), place(20.0));
        assert_eq!(recall(Path::new("a.txt")), Some(place(20.0)));
        assert_eq!(recall(Path::new("b.txt")), None);
        for i in 0..MAX_VIEWS {
            remember(&PathBuf::from(format!("{i}.txt")), place(1.0));
        }
        assert_eq!(recall(Path::new("a.txt")), None, "pushed out by newer files");
        VIEWS.with_borrow(|views| assert_eq!(views.len(), MAX_VIEWS));
    }
}
