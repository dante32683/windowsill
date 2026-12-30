//! The index sheet (G): with several files selected, the card shows them all as a grid of thumbnails. The grid is
//! the viewer's (`peep_viewer::sheet`); this side swaps it in and out and follows what it reports through shared
//! cells, because the card hands the host no content-specific reactions. The keys (Peep `docs/design.md`, Index
//! sheet): G shows the highlighted file (or the sheet, from a file); Enter or a click on a tile shows that file;
//! Esc goes back to the file the preview was on; Tab moves between the grid and the title-row buttons. The card's
//! index sheet button does what G does. A card kept on top keeps its files with it (`KeptSet`), so its sheet keeps
//! working in that same card.

use super::{App, Session};
use peep_viewer::{SheetThumbs, Size, style::HEADER_H};
use preview_card::{Card, IndexButton, Subject, place::Layout};
use std::{
    cell::Cell,
    collections::BTreeMap,
    path::{Path, PathBuf},
    rc::Rc,
};
use windows::{
    Win32::UI::Input::KeyboardAndMouse::{VK_ESCAPE, VK_G},
    core::Result,
};

/// What links one card to its index sheet: the button's cells, and the sheet's while it shows.
#[derive(Default)]
pub(super) struct SheetLinks {
    /// Set by a press on the index sheet button, until the host takes it.
    pressed: Rc<Cell<bool>>,
    /// The card says whether the keyboard is on the grid (`IndexButton::grid_focus`).
    grid_focus: Rc<Cell<bool>>,
    /// While the sheet shows: its pick, until the host takes it.
    picked: Option<Rc<Cell<Option<usize>>>>,
    /// While the sheet shows: where its highlight is.
    highlight: Rc<Cell<usize>>,
}

impl SheetLinks {
    pub(super) fn showing(&self) -> bool {
        self.picked.is_some()
    }

    fn button(&self, showing: bool) -> IndexButton {
        IndexButton { showing, pressed: self.pressed.clone(), grid_focus: self.grid_focus.clone() }
    }

    /// What the sheet asks for since the last look: the file it picked, else the highlighted file when the button
    /// was pressed while it shows. `Some(None)` is the button pressed on a file: show the sheet.
    fn take_request(&self) -> Option<Option<usize>> {
        if let Some(index) = self.picked.as_ref().and_then(|picked| picked.take()) {
            return Some(Some(index));
        }
        if !self.pressed.take() {
            return None;
        }
        Some(self.showing().then(|| self.highlight.get()))
    }
}

/// The files a kept card steps through, from the preview it was kept from (`DeckHost::keep_current`, `kept.rs`).
pub(super) struct KeptSet {
    items: Vec<PathBuf>,
    names: BTreeMap<PathBuf, String>,
    /// The file the card shows, or showed before its sheet came up.
    index: usize,
    links: SheetLinks,
    /// The session's thumbnails, so this card's sheet opens with them loaded (`Session::thumbs`).
    thumbs: SheetThumbs,
}

impl Session {
    /// The session's thumbnail store, made on first use.
    fn thumbs(&mut self) -> SheetThumbs {
        self.thumbs.get_or_insert_with(SheetThumbs::new).clone()
    }
}

/// Starts loading the thumbnails the sheet's first view shows, when a preview of several files starts outside a file
/// dialog (where there is no sheet, `index_button`), in the room `show` is about to give the card: the layout's room
/// less the title row, the content room `Card::room_for_next` hands the sheet. G then finds them loaded.
pub(super) fn preload(session: &mut Session, layout: &Layout) {
    if session.items.len() < 2 || session.in_dialog() {
        return;
    }
    let room = Size { w: layout.room.w, h: (layout.room.h - HEADER_H).max(1.0) };
    session.thumbs().preload(&session.items, session.index, room, layout.scale);
}

/// The index sheet button for a card showing one of `session`'s files: offered with several files selected, outside
/// file dialogs, whose keyboard never reaches the card (so the sheet's arrows and G wouldn't either). It is never lit
/// here, even when the sheet is what the card is leaving (`links.showing()` is still true until `show_file`), as the
/// kept card's `show_kept_file` builds it too.
pub(super) fn index_button(session: &Session, links: &SheetLinks) -> Option<IndexButton> {
    (session.items.len() > 1 && !session.in_dialog()).then(|| links.button(false))
}

/// The title row's subject for `items[index]`: its name (or the name Explorer shows for it) and "2 of 5".
pub(super) fn file_subject(items: &[PathBuf], names: &BTreeMap<PathBuf, String>, index: usize) -> Subject {
    let path = &items[index];
    let mut subject = Subject::file(path);
    if let Some(name) = names.get(path) {
        subject.name = name.clone();
    }
    if items.len() > 1 {
        subject.counter = format!("{} of {}", index + 1, items.len());
    }
    subject
}

/// Puts the sheet for `items`, highlighting `index`, into `card`.
fn show_sheet(card: &mut Card<()>, items: &[PathBuf], index: usize, links: &mut SheetLinks, thumbs: SheetThumbs) -> Result<()> {
    let picked = Rc::new(Cell::new(None));
    let subject = Subject {
        name: format!("{} files", items.len()),
        file: None,
        watch: false,
        drag: None,
        counter: String::new(),
        index: Some(links.button(true)),
        ..Subject::default()
    };
    let (items, reported, highlight, focus) = (items.to_vec(), picked.clone(), links.highlight.clone(), links.grid_focus.clone());
    card.set_content(subject, (), None, move |gfx| peep_viewer::sheet(gfx, thumbs, items, index, reported, highlight, focus))?;
    links.picked = Some(picked);
    Ok(())
}

/// Puts `path` into `card` with `subject`, and the sheet's cells go.
pub(super) fn show_file(card: &mut Card<()>, subject: Subject, path: &Path, links: &mut SheetLinks) -> Result<()> {
    links.picked = None;
    card.set_content(subject, (), None, |gfx| peep_viewer::open(gfx, path))
}

impl App {
    /// G: from a file, the sheet; from the sheet, the highlighted file. With one file there is nothing to index.
    pub(super) fn toggle_sheet(&mut self) -> Result<()> {
        if self.links.showing() {
            return self.show_index(self.links.highlight.get());
        }
        let Some(session) = self.session.as_mut() else { return Ok(()) };
        if session.items.len() < 2 {
            return Ok(());
        }
        let Some(card) = self.deck.current_mut() else { return Ok(()) };
        let thumbs = session.thumbs();
        show_sheet(card, &session.items, session.index, &mut self.links, thumbs)
    }

    /// Esc on the sheet's grid: back to the file the preview was on.
    pub(super) fn leave_sheet(&mut self) -> Result<()> {
        match self.session.as_ref() {
            Some(session) => self.show_index(session.index),
            None => Ok(()),
        }
    }

    /// The file the sheet picked, or what its button asked for, since the last look.
    pub(super) fn follow_sheet(&mut self) -> Result<()> {
        match self.links.take_request() {
            Some(Some(index)) => self.show_index(index),
            Some(None) => self.toggle_sheet(),
            None => Ok(()),
        }
    }

    /// The current card's files go with it when it is kept, so its sheet keeps working there; the current card's
    /// links start fresh.
    pub(super) fn keep_set(&mut self, id: u64, session: Option<&mut Session>) {
        let links = std::mem::take(&mut self.links);
        if let Some(session) = session.filter(|s| s.items.len() > 1 && !s.in_dialog()) {
            let thumbs = session.thumbs();
            let set = KeptSet { items: session.items.clone(), names: session.names.clone(), index: session.index, links, thumbs };
            self.kept_sets.insert(id, set);
        }
    }

    /// G and Esc on a kept card with files: G toggles its sheet, and Esc on its grid goes back to the file it was on.
    /// The deck asks once the card's own keys have passed on it (`DeckHost::key`); true when the key was the sheet's.
    pub(super) fn kept_sheet_key(&mut self, id: u64, vk: u16, repeat: bool) -> Result<bool> {
        let (Some(set), Some(card)) = (self.kept_sets.get_mut(&id), self.deck.card_mut(id)) else { return Ok(false) };
        let busy = repeat || card.is_editing() || card.is_trimming() || card.has_text_field() || card.info_open();
        if busy || super::ctrl_held() {
            return Ok(false);
        }
        let showing = set.links.showing();
        match vk {
            k if k == VK_G.0 && showing => show_kept_file(card, set, set.links.highlight.get()).map(|()| true),
            k if k == VK_G.0 => show_sheet(card, &set.items, set.index, &mut set.links, set.thumbs.clone()).map(|()| true),
            k if k == VK_ESCAPE.0 && showing && !card.strip_focused() => show_kept_file(card, set, set.index).map(|()| true),
            _ => Ok(false),
        }
    }

    /// A Convert or its Undo renamed a card's file (`Deck::take_renamed`, after each deck tick): the session's list
    /// follows for the current card, and a kept card's set for a kept one, so the sheet and G still reach that file.
    pub(super) fn follow_renames(&mut self) {
        for preview_card::Renamed { slot, old, new } in self.deck.take_renamed() {
            let list = match slot {
                preview_card::Slot::Current => self.session.as_mut().map(|session| (&mut session.items, &mut session.names)),
                preview_card::Slot::Kept(id) => self.kept_sets.get_mut(&id).map(|set| (&mut set.items, &mut set.names)),
            };
            if let Some((items, names)) = list {
                follow_rename(items, names, &old, &new);
            }
        }
    }

    /// What a kept card's sheet asked for since the last look; and a kept card that closed drops its files.
    pub(super) fn follow_kept_sheet(&mut self, id: u64) -> Result<()> {
        let Some(card) = self.deck.card_mut(id) else {
            self.kept_sets.remove(&id);
            return Ok(());
        };
        let Some(set) = self.kept_sets.get_mut(&id) else { return Ok(()) };
        match set.links.take_request() {
            Some(Some(index)) => show_kept_file(card, set, index),
            Some(None) => show_sheet(card, &set.items, set.index, &mut set.links, set.thumbs.clone()),
            None => Ok(()),
        }
    }
}

/// A file in a list of files got a new name: the list names the new file, and a shell display name of the old one no
/// longer applies.
pub(super) fn follow_rename(items: &mut [PathBuf], names: &mut BTreeMap<PathBuf, String>, old: &Path, new: &Path) {
    for item in items.iter_mut().filter(|item| *item == old) {
        *item = new.to_path_buf();
    }
    names.remove(old);
}

/// Shows `set.items[index]` in its kept card.
fn show_kept_file(card: &mut Card<()>, set: &mut KeptSet, index: usize) -> Result<()> {
    set.index = index;
    let subject = Subject { index: Some(set.links.button(false)), ..file_subject(&set.items, &set.names, index) };
    let path = set.items[index].clone();
    show_file(card, subject, &path, &mut set.links)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_renamed_file_keeps_its_place_in_the_list() {
        let (a, b, c) = (PathBuf::from(r"C:\p\a.heic"), PathBuf::from(r"C:\p\b.png"), PathBuf::from(r"C:\p\a.png"));
        let mut items = vec![a.clone(), b.clone()];
        let mut names = BTreeMap::from([(a.clone(), "a".to_owned()), (b.clone(), "b".to_owned())]);
        follow_rename(&mut items, &mut names, &a, &c);
        assert_eq!(items, [c, b.clone()]);
        assert_eq!(names.keys().collect::<Vec<_>>(), [&b]);
    }
}
