//! Scout's side of the cards kept on top (`preview_card::Deck`, `preview-card/docs/actions.md`): how a kept card
//! opens its file and shows its menus. Each stays where it is, above everything, until its Close button or Alt+F4,
//! through the popup hiding and its idle graphics release; it takes the keyboard only while it is the markup editor,
//! and the popup hides then (`edit_began`). Keep on top itself is `DeckHost::keep_current` here.

use super::*;
use preview_card::{Deck, DeckHost, Opened, Pick, Slot};

impl DeckHost<PathBuf> for Popup {
    fn deck(&mut self) -> &mut Deck<PathBuf> {
        &mut self.deck
    }

    /// Opens with the default app here, not on the action worker, which belongs to the selected row. A folder's
    /// new window is found and placed on the card's monitor on a launch thread (`sill::launch::open_folder`),
    /// since that waits for Explorer's window.
    ///
    /// The current card's file opens as Enter on its row does, on the action worker, which hides the popup, card and
    /// all: the card's own file, not the row's, since a Convert renames it before the results catch up.
    fn open(&mut self, slot: Slot) -> Opened {
        let Slot::Kept(id) = slot else {
            let shown = self
                .deck
                .current()
                .and_then(|card| card.file())
                .map(names::from_os);
            let started = match shown {
                Some(path) => self.action_on(super::Action::Open, path),
                None => self.action(super::Action::Open),
            };
            if let Err(error) = started {
                log(&format!("card open: {error:#}"));
            }
            return Opened::Handled;
        };
        let Some(path) = self.deck.file(id) else {
            return Opened::NoFile;
        };
        if path.is_dir() {
            let near = self.deck.card(id).map_or(0, |card| card.hwnd().0 as isize);
            let shown = path.display().to_string();
            sill::launch::open_folder(&path, near, move |error| {
                log(&format!("open {shown}: {error}"))
            });
            return Opened::Yes;
        }
        match actions::open(&path, 0) {
            Ok(()) => Opened::Yes,
            Err(error) => {
                log(&format!("open {}: {error:#}", path.display()));
                Opened::Failed
            }
        }
    }

    /// From the popup's window (the card never has the foreground), owned like the popup's own menus. Open with
    /// waits here for Explorer to take the request, as `open` does, so a failure stays on the card's title row
    /// (the popup may be hidden) with the row action's wording, and the card closes only once the dialog is coming.
    ///
    /// The current card's menu is `preview_menu`, which hides the popup or closes the card itself.
    fn context_menu(&mut self, slot: Slot, at: (i32, i32)) -> windows::core::Result<bool> {
        let Slot::Kept(id) = slot else {
            self.preview_menu(at.0, at.1);
            return Ok(false);
        };
        let Some(items) = self.deck.card(id).map(|card| card.menu_items()) else {
            return Ok(false);
        };
        let picked = self.owned_menu(|hwnd| preview_card::context_menu(hwnd, at, &items));
        let Some(card) = self.deck.card_mut(id) else {
            return Ok(false);
        };
        if !card.picks_open_with(picked) {
            // Only Reset size is left, which never launches anything.
            return card.menu_picked(picked, |_| {});
        }
        let Some(path) = card.file().map(Path::to_path_buf) else {
            return Ok(false);
        };
        match actions::run(actions::Action::OpenWith, &path, 0) {
            Ok(_) => Ok(true),
            Err(error) => {
                log(&format!("open with {}: {error:#}", path.display()));
                let notice = actions::Action::OpenWith.failure(&error, &path);
                card.set_notice(notice).map(|()| false)
            }
        }
    }

    fn more_menu(&mut self, slot: Slot) -> windows::core::Result<Option<Pick>> {
        let shown = self.deck.at(slot).and_then(preview_control::more_of);
        Ok(shown.and_then(|(items, at)| self.card_more_menu(&items, at)))
    }

    fn changed(&mut self) {
        self.arm_preview();
    }

    /// Keep on top on the open card: it leaves the selection and stays where it is, on top, with its own input.
    /// The popup stays aside, where the card was laid out against it. The kept card's id.
    fn keep_current(&mut self) -> windows::core::Result<Option<u64>> {
        let queue: *const host::WindowState = &*self.host;
        // SAFETY: the popup drops its deck before its window state (`Drop for Popup`), so `queue` outlives every
        // card (`preview::open`).
        let sink =
            |id| Box::new(move |input| unsafe { (*queue).push(Event::Kept(id, input)) }) as _;
        let Some(id) = self.deck.keep_current(sink)? else {
            return Ok(None);
        };
        self.arm_preview();
        Ok(Some(id))
    }

    fn close_current(&mut self) {
        self.close_preview();
    }

    fn current_failed(&mut self) {
        self.fail_preview("Couldn't draw this preview");
    }

    /// The popup hides while a card edits (decision 1, `preview-card/docs/canvas.md`): the card has the
    /// keyboard, and the popup's search would only sit behind it.
    fn edit_began(&mut self, _id: u64) {
        if self.visible {
            self.leave();
        }
    }
}
