//! What the current card's work asks of the app: following a file it wrote in Explorer's selection, and copying its
//! file to the clipboard (Ctrl+C, on a worker thread). What its buttons, menus, and keys mean is the deck's
//! (`preview_card::deck::input`) with Peep's side in `kept.rs`.

use super::{App, SELECTION_TIMER, log};
use crate::source::Source;
use std::{
    path::PathBuf,
    time::{Duration, Instant},
};
use windows::Win32::{
    Foundation::{HWND, LPARAM, WPARAM},
    UI::WindowsAndMessaging::{PostMessageW, SetTimer, WM_NULL},
};

/// Selecting the result of the card's own write in Explorer again, until it has taken or `deadline` passes.
pub(super) struct Reselect {
    pub(super) file: PathBuf,
    pub(super) deadline: Instant,
}

/// How long Explorer gets to catch up with a rename and show the new file, and how often to look again.
const RESELECT_PATIENCE: Duration = Duration::from_secs(2);
const RESELECT_RETRY_MS: u32 = 100;

impl App {
    /// The card wrote a file (Rotate, Markup, Convert, or an Undo). Explorer drops a replaced file from its
    /// selection, which would look like a click on empty space, so select the result again and keep the card until
    /// that has taken (`Session::reselect`). Only Explorer is followed: a file dialog and a standalone preview keep
    /// their own rules.
    pub(super) fn follow_written(&mut self) {
        let Some(file) = self.deck.current_mut().and_then(|card| card.take_written()) else { return };
        let Some(session) = self.session.as_mut() else { return };
        if !matches!(session.view, Some(Source::Explorer(_))) {
            return;
        }
        session.reselect = Some(Reselect { file, deadline: Instant::now() + RESELECT_PATIENCE });
        self.select_written();
    }

    /// Asks Explorer to select the file the card wrote, and looks at the selection again shortly, since Explorer
    /// may not have caught up with the rename yet (the look retries until `Reselect::deadline`).
    pub(super) fn select_written(&mut self) {
        let Some(session) = self.session.as_ref() else { return };
        let (Some(Source::Explorer(view)), Some(reselect)) = (session.view.as_ref(), session.reselect.as_ref()) else { return };
        if let Err(error) = view.select_path(&reselect.file) {
            log(&format!("reselect {}: {error}", reselect.file.display()));
        }
        unsafe { SetTimer(Some(self.host), SELECTION_TIMER, RESELECT_RETRY_MS, None) };
    }

    pub(super) fn copy_current(&mut self) {
        if self.copy_pending {
            return;
        }
        let Some(session) = self.session.as_ref() else { return };
        let path = session.current().to_path_buf();
        self.copy_epoch = self.copy_epoch.wrapping_add(1);
        let epoch = self.copy_epoch;
        let host = self.host.0 as isize;
        let tx = self.copy_tx.clone();
        self.copy_pending = true;
        self.notice("Copying");
        std::thread::spawn(move || {
            let host = HWND(host as *mut _);
            let result = crate::clipboard::copy_file(host, &path);
            // The app may have exited and dropped its receiver while the clipboard operation finished.
            let _ = tx.send((epoch, result));
            if let Err(error) = unsafe { PostMessageW(Some(host), WM_NULL, WPARAM(0), LPARAM(0)) } {
                log(&format!("copy: couldn't wake the preview after clipboard work: {error}"));
            }
        });
    }

    pub(super) fn finish_copy(&mut self) {
        while let Ok((epoch, result)) = self.copy_rx.try_recv() {
            self.copy_pending = false;
            if let Err(error) = &result {
                log(&format!("copy: {error}"));
            }
            if epoch != self.copy_epoch {
                continue;
            }
            match (result, self.deck.current_mut()) {
                (Err(_), _) => self.notice("Couldn't copy"),
                // "Copied" passes as a tip under the name, and fades by itself.
                (Ok(()), Some(card)) => card.flash("Copied"),
                (Ok(()), None) => {}
            }
        }
    }
}
