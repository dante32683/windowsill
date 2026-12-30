//! Cards kept on top (the title row's Keep on top, `preview-card/docs/actions.md`), held in the shared
//! `preview_card::Deck`: each stays where it is, above everything, until its Close button or Alt+F4, through the
//! panel closing and its idle graphics release. The card takes the keyboard only while it is the markup editor, and
//! the panel hides then (`edit_began`); an image clip's edit comes back as a new entry (`add_edited`).

use super::*;
use preview_card::{Deck, DeckHost, Opened, Pick, Slot};

impl App {
    /// The image clips' edits kept cards saved (`Deck::take_edited`) become new entries at the top, stored as any
    /// copied image is (off the window thread); each edit's own PNG goes once it is read.
    pub(super) fn add_edited(&mut self) {
        for png in self.deck.take_edited() {
            let bytes = std::fs::read(&png);
            if let Err(error) = std::fs::remove_file(&png) {
                log(&format!("markup: couldn't remove {}: {error}", png.display()));
            }
            match bytes {
                // Kept in history, never shared: it is an edit here, not something the user copied.
                Ok(bytes) => self.store_image_later(local_images::ImageSource::Png(bytes), true, now_ms(), EDIT_APP.into(), 0),
                Err(error) => {
                    log(&format!("markup: couldn't read the edit {}: {error}", png.display()));
                    self.remember_failure("Couldn't add the marked-up image. Try saving it again.");
                }
            }
        }
    }
}

impl App {
    /// Cards pinned beside the panel stop being a sidebar once it has hidden: they move and resize like Peep's from
    /// then on (`Deck::free_kept`). Cheap when nothing is kept or they are free already, so the loop calls it after
    /// every event; a card kept while the panel is open stays docked until it hides.
    pub(super) fn free_kept_if_hidden(&mut self) {
        if !self.panel.is_open() {
            self.deck.free_kept();
        }
    }
}

/// The source app an edit's new entry names.
const EDIT_APP: &str = "Markup";

impl DeckHost<preview::Shown> for App {
    fn deck(&mut self) -> &mut Deck<preview::Shown> {
        &mut self.deck
    }

    /// The current card's file opens as Enter does: the panel leaves, card and all.
    fn open(&mut self, slot: Slot) -> Opened {
        let Some(path) = self.deck.at(slot).and_then(|card| card.tag.path.clone()) else { return Opened::NoFile };
        // `open_file` reports its own failure, after the fact.
        open_file(&path);
        if slot == Slot::Current {
            self.panel.leave();
            return Opened::Handled;
        }
        Opened::Yes
    }

    /// The current card's menu is `card_menu`, whose Open with makes the panel leave, card and all.
    fn context_menu(&mut self, slot: Slot, (x, y): (i32, i32)) -> Result<bool> {
        let Slot::Kept(id) = slot else {
            self.card_menu(x, y);
            return Ok(false);
        };
        let Some(items) = self.deck.card(id).map(|card| card.menu_items()) else { return Ok(false) };
        let picked = self.card_menu_pick(&items, x, y);
        self.deck.card_mut(id).map_or(Ok(false), |card| card.menu_picked(picked, notification::late_failure))
    }

    fn more_menu(&mut self, slot: Slot) -> Result<Option<Pick>> {
        let shown = self.deck.at(slot).and_then(|card| card.more_anchor().map(|at| (card.more_items(), at)));
        Ok(shown.and_then(|(items, (x, y))| self.card_more_menu(&items, x, y)))
    }

    fn changed(&mut self) {
        self.arm_preview();
    }

    /// Keep on top on the open card: it leaves the selection and stays where it is, on top, with its own input. The
    /// panel comes back to its place, as after a close. The kept card's id.
    fn keep_current(&mut self) -> Result<Option<u64>> {
        let Some(id) = self.deck.keep_current(|id| Box::new(move |input| push(Event::Kept(id, input))))? else {
            return Ok(None);
        };
        self.note_card_on_screen();
        self.panel.move_aside(0);
        self.arm_preview();
        Ok(Some(id))
    }

    fn close_current(&mut self) {
        self.close_preview();
    }

    fn current_failed(&mut self) {
        self.drop_preview();
        self.fail("Couldn't draw this preview. Try again.".into());
    }

    /// The panel hides while a card edits (decision 1, `preview-card/docs/canvas.md`): the card has the
    /// keyboard, and the panel's list would only sit behind it.
    fn edit_began(&mut self, _id: u64) {
        self.panel.leave();
    }
}
