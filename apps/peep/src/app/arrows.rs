//! The arrows: a step through the selected files, or through Explorer's folder (the card steps first, then
//! Explorer's selection follows), and the files beside the shown one named for the card to read ahead.

use super::{App, SELECTION_SETTLE_MS, SELECTION_TIMER, log, sheet};
use crate::{explorer::Target, source::Source};
use preview_card::Subject;
use windows::{
    Win32::UI::{
        Input::KeyboardAndMouse::{VK_DOWN, VK_RIGHT},
        WindowsAndMessaging::SetTimer,
    },
    core::Result,
};

impl App {
    pub(super) fn show_index(&mut self, index: usize) -> Result<()> {
        self.copy_epoch = self.copy_epoch.wrapping_add(1);
        let (Some(session), Some(card)) = (self.session.as_mut(), self.deck.current_mut()) else { return Ok(()) };
        session.index = index;
        let path = session.current().to_path_buf();
        let subject = Subject { index: sheet::index_button(session, &self.links), ..session.subject() };
        sheet::show_file(card, subject, &path, &mut self.links)?;
        self.read_ahead();
        Ok(())
    }

    /// Names the files beside the shown one for the card to read ahead (`Card::read_ahead`), Right's first: the
    /// selection's own when several files were selected, else Explorer's neighbors of the focused item. A file
    /// dialog's preview reads none (its arrows are the dialog's own, and reading its list costs a UI Automation walk).
    pub(super) fn read_ahead(&mut self) {
        let (Some(session), Some(card)) = (self.session.as_ref(), self.deck.current_mut()) else { return };
        let paths = if session.items.len() > 1 {
            [session.index.checked_add(1), session.index.checked_sub(1)]
                .into_iter()
                .flatten()
                .filter_map(|i| session.items.get(i).cloned())
                .collect()
        } else if let Some(Source::Explorer(view)) = session.view.as_ref() {
            view.neighbors(self.arrow_target).unwrap_or_else(|e| {
                log(&format!("read ahead: couldn't list the neighbors: {e}"));
                Vec::new()
            })
        } else {
            Vec::new()
        };
        card.read_ahead(paths);
    }

    pub(super) fn arrow(&mut self, vk: u16, repeat: bool) -> Result<()> {
        let Some(session) = self.session.as_ref() else { return Ok(()) };
        let (count, index) = (session.items.len(), session.index);
        if count > 1 {
            let forward = vk == VK_RIGHT.0 || vk == VK_DOWN.0;
            let next = if forward { (index + 1).min(count - 1) } else { index.saturating_sub(1) };
            if next != index {
                sill::latency::expect_later(preview_card::timed::STEP);
                self.show_index(next)?;
            }
        } else if let Some(Source::Explorer(view)) = session.view.as_ref() {
            // Arrows only reach the card over Explorer; a file dialog keeps the keyboard and moves itself.
            let view = view.clone();
            sill::latency::expect_later(preview_card::timed::STEP);
            self.arrow_pending = true;
            let target = match view.target(vk) {
                Ok(target) => target,
                Err(e) => {
                    log(&format!("arrow: {e}"));
                    self.follow_selection_later();
                    return Ok(());
                }
            };
            let Some(Target { index, selection }) = target else {
                // The end of the folder: no step, so no frame answers this arrow.
                self.arrow_pending = false;
                sill::latency::cancel(preview_card::timed::STEP);
                return Ok(());
            };
            // A fresh press steps the card first and then moves Explorer's selection to match, so the next picture
            // doesn't wait on Explorer's thread. A held arrow's repeats only move the selection, and the card follows
            // once they stop (the timer restarts with each), so a burst doesn't start a decode for every file it
            // passes; so does an item without a file path, read back once Explorer has it.
            let stepped = match selection.filter(|_| !repeat) {
                Some(selection) => {
                    self.arrow_target = Some(index);
                    let stepped = self.apply_selection(selection, false);
                    self.arrow_target = None;
                    stepped
                }
                None => Ok(false),
            };
            let selected = view.select(index);
            if let Err(e) = &selected {
                log(&format!("arrow: Explorer didn't take the selection: {e}"));
            }
            if matches!(stepped, Ok(true)) && selected.is_ok() {
                self.arrow_pending = false;
            } else {
                // A failed select leaves Explorer on the old file, and a failed step may have left the card between
                // files; the look puts the card on Explorer's selection either way.
                self.follow_selection_later();
            }
            stepped?;
        }
        Ok(())
    }

    /// Looks at Explorer's selection again once a held arrow or Explorer's own events have settled.
    pub(super) fn follow_selection_later(&self) {
        unsafe { SetTimer(Some(self.host), SELECTION_TIMER, SELECTION_SETTLE_MS * 2, None) };
    }
}
