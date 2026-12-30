//! Following Explorer's selection while a preview is open: a new pick steps the card, an empty selection closes it,
//! except right after the card's own write (Rotate, Markup, Convert, Undo), when Explorer drops or still names the
//! replaced file until the result is selected again (`Session::reselect`).

use super::App;
use crate::explorer::Selection;
use std::time::Instant;
use windows::core::Result;

impl App {
    /// Explorer's selection may have moved (a click, a held arrow, Explorer's own events, once they settle): follow
    /// it.
    pub(super) fn follow_selection(&mut self) -> Result<()> {
        let stepped = self.follow_selection_now()?;
        if !stepped && std::mem::take(&mut self.arrow_pending) {
            // An arrow whose move the card never saw has no frame coming; dropping its measure keeps its old start
            // from timing the next real step.
            sill::latency::cancel(preview_card::timed::STEP);
        }
        Ok(())
    }

    /// Reads Explorer's selection and follows it now; whether the card stepped to another file.
    fn follow_selection_now(&mut self) -> Result<bool> {
        let Some(view) = self.session.as_ref().and_then(|session| session.view.as_ref()) else { return Ok(false) };
        let selection = view.selection()?;
        let stepped = self.apply_selection(selection, view.is_dialog())?;
        if stepped {
            self.arrow_pending = false;
        }
        Ok(stepped)
    }

    /// Applies the selection; whether the card stepped to another file.
    pub(super) fn apply_selection(&mut self, selection: Selection, in_dialog: bool) -> Result<bool> {
        let Some((selection, index)) = pick(selection) else {
            let Some(session) = self.session.as_mut() else { return Ok(false) };
            if !session.keeps_preview_without_selection(in_dialog) {
                self.dismiss();
            } else if session.reselect.is_some() {
                self.select_written();
            }
            return Ok(false);
        };
        let Some(session) = self.session.as_mut() else { return Ok(false) };
        // Right after the card's own write, Explorer can still list the file it replaced (Convert's old name):
        // that selection is stale, not a pick, so keep the card on the result and select it again.
        let pending = session.reselect.as_ref().is_some_and(|reselect| Instant::now() < reselect.deadline);
        if pending && selection.items.iter().any(|item| !item.exists()) {
            self.select_written();
            return Ok(false);
        }
        session.subject_lost = false;
        if session.reselect.is_some() && selection.items == session.items {
            // Explorer shows the file the card already shows; its display name may differ, which needs no redraw.
            // The reselect stays until its deadline: Explorer can apply our select before it handles the rename
            // that replaced the file, and then drops the selection again (quick repeated Rotates did this).
            session.names = selection.names;
            return Ok(false);
        }
        // The user picked something else: the card's own write no longer explains an empty selection.
        session.reselect = None;
        if selection.items == session.items && selection.names == session.names {
            return Ok(false);
        }
        session.items = selection.items;
        session.names = selection.names;
        self.show_index(index)?;
        Ok(true)
    }
}

/// With several files selected, the preview steps through those, starting at the focused one.
pub(super) fn pick(selection: Selection) -> Option<(Selection, usize)> {
    if selection.items.is_empty() {
        return None;
    }
    let index = selection.focused.as_ref().and_then(|f| selection.items.iter().position(|i| i == f)).unwrap_or(0);
    Some((selection, index))
}

/// Reading selection is fallible; every unhandled Space must go back to Explorer.
pub(super) fn selection_for_preview(selection: Result<Selection>, replay: impl FnOnce()) -> Option<(Selection, usize)> {
    let picked = selection.ok().and_then(pick);
    if picked.is_none() {
        crate::app::log("space: nothing selected that Peep can preview; Space goes back to the list");
        replay();
    }
    picked
}
