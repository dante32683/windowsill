//! Every preview card a host has, held and driven in one place for Peep, Scout, Stash, and Glimpse's editor: the
//! current card that follows the selection, the cards kept on top (Keep on top, `docs/actions.md`) with their input
//! ids, and the cards playing their close motion. What a card's input means is `deck/route.rs`.
//!
//! A host holds one [`Deck`] as a field and implements [`DeckHost`] for what differs: how a file opens, which window
//! owns its menus, and what it does once the deck changed (arm the next turn, quit a `peep view` run). Input from a
//! kept card's sink goes to [`input`] with its `Slot`; the host's loop calls [`Deck::tick`] every turn. The deck also
//! holds the current card (the one that follows the selection, [`Deck::set_current`]): its turn runs in the same
//! tick, Keep on top moves it to the kept list ([`Deck::keep_current`]), and its close motion is held with the others
//! ([`Deck::retire_current`]). Its input can go to [`input`] with `Slot::Current` too, and a current card that never
//! has the keyboard is offered the host's keys with [`offer_key`] and [`offer_char`]; what input means is in
//! `deck/route.rs`.
//!
//! The deck's calls that need the host are free functions over the trait, so the host's `&mut self` and its deck
//! field are never borrowed at once. Menus run a nested message loop while [`input`] waits for them; a sink only
//! queues, so this holds as long as no host handles a kept card's queued input from inside its menu call.

use crate::{Action, Card, InputSink, News, Pick};
use peep_viewer::Key;
use std::time::Instant;
use windows::{
    Win32::Foundation::{HWND, RECT},
    core::Result,
};

mod route;
pub use route::{input, offer_char, offer_key};

/// The first kept card's input id; ids count up from here and are never reused.
const FIRST_ID: u64 = 1;

/// A card kept on top, and the id its input arrives with.
struct Kept<T> {
    id: u64,
    card: Card<T>,
}

/// Which card: the one that follows the selection, or a kept one by its input id.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Slot {
    Current,
    Kept(u64),
}

/// A card playing its close motion, dropped once it ends.
struct Closing<T> {
    card: Card<T>,
    /// It was the current card (`drop_closing_current` drops these, an idle release cutting their motion short).
    was_current: bool,
}

/// The current card, the cards kept on top, and those playing their close motion (kept or current), which are
/// dropped once it ends.
pub struct Deck<T> {
    /// Where the deck reports non-fatal trouble (the host's log).
    log: fn(&str),
    current: Option<Card<T>>,
    kept: Vec<Kept<T>>,
    closing: Vec<Closing<T>>,
    next_id: u64,
    /// A typed high surrogate, waiting for its low half (`CardInput::Char` comes in UTF-16 units). One serves the
    /// current card and the kept ones, since only one card has the keyboard at a time.
    surrogate: Option<u16>,
    /// Clips' edits the cards saved (`News::Edited`), until the host takes them (`take_edited`).
    edited: Vec<std::path::PathBuf>,
    /// Cards' files that a Convert or its Undo renamed (`News::Replaced`) in the last `tick`, until the host takes
    /// them (`take_renamed`); the next tick starts over, so a host that never looks keeps none.
    renamed: Vec<Renamed>,
}

/// A card's file got a new name (`Deck::take_renamed`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Renamed {
    pub slot: Slot,
    pub old: std::path::PathBuf,
    pub new: std::path::PathBuf,
}

/// What a turn of [`Deck::tick`] found.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Tick {
    /// When the current card or a kept card next needs a turn, or a closing card's motion ends.
    pub next: Option<Instant>,
    /// A kept card's turn failed and the card was dropped (a host that quits with its last card looks again).
    pub dropped: bool,
    /// The current card's turn failed: the deck logged it and dropped the card, and the host says so its way.
    pub current_failed: bool,
}

impl<T> Deck<T> {
    /// An empty deck that reports trouble to `log`.
    pub fn new(log: fn(&str)) -> Deck<T> {
        Deck {
            log,
            current: None,
            kept: Vec::new(),
            closing: Vec::new(),
            next_id: FIRST_ID,
            surrogate: None,
            edited: Vec::new(),
            renamed: Vec::new(),
        }
    }

    /// Keeps `card` on top (`Card::keep_on_top`: Close takes Keep on top's place) with the input sink `sink` makes for
    /// its new id; the id, which its input arrives with from then on.
    pub fn keep(&mut self, mut card: Card<T>, sink: impl FnOnce(u64) -> InputSink) -> Result<u64> {
        card.keep_on_top()?;
        Ok(self.push_kept(card, sink))
    }

    /// Adds `card`, already pinned (`Card::keep_on_top`), to the kept list with a new id and its sink.
    fn push_kept(&mut self, mut card: Card<T>, sink: impl FnOnce(u64) -> InputSink) -> u64 {
        let id = self.next_id;
        self.next_id += 1;
        card.set_input(sink(id));
        self.kept.push(Kept { id, card });
        id
    }

    /// Makes `card` the current card; one already there is dropped at once, without motion.
    pub fn set_current(&mut self, card: Card<T>) {
        self.current = Some(card);
    }

    pub fn current(&self) -> Option<&Card<T>> {
        self.current.as_ref()
    }

    pub fn current_mut(&mut self) -> Option<&mut Card<T>> {
        self.current.as_mut()
    }

    pub fn has_current(&self) -> bool {
        self.current.is_some()
    }

    pub fn at(&self, slot: Slot) -> Option<&Card<T>> {
        match slot {
            Slot::Current => self.current(),
            Slot::Kept(id) => self.card(id),
        }
    }

    pub fn at_mut(&mut self, slot: Slot) -> Option<&mut Card<T>> {
        match slot {
            Slot::Current => self.current_mut(),
            Slot::Kept(id) => self.card_mut(id),
        }
    }

    /// Shows the current card if `token` is its reveal token (`Card::reveal_token`, posted once its first frame
    /// committed) and it isn't shown yet. True when it showed.
    pub fn reveal(&mut self, token: u64) -> Result<bool> {
        match self.current.as_mut() {
            Some(card) if card.reveal_token == token && !card.shown => card.show().map(|()| true),
            _ => Ok(false),
        }
    }

    /// Moves the current card to the kept list (`keep`); its new id. None with no current card.
    /// The card is pinned while it is still current, so a failed pin leaves it current and the host as it was.
    pub fn keep_current(&mut self, sink: impl FnOnce(u64) -> InputSink) -> Result<Option<u64>> {
        let Some(card) = self.current.as_mut() else { return Ok(None) };
        card.keep_on_top()?;
        let Some(card) = self.current.take() else { return Ok(None) };
        Ok(Some(self.push_kept(card, sink)))
    }

    /// Frees every kept card from its host's window (`Card::free_layout`), where it is: a host calls it once its
    /// popup or panel has hidden, so a card pinned beside it can be moved and resized like Peep's. A card that
    /// fails to free is logged and stays as it is.
    pub fn free_kept(&mut self) {
        for kept in &mut self.kept {
            if let Err(error) = kept.card.free_layout() {
                (self.log)(&format!("kept card {}: couldn't free it from its host: {error}", kept.id));
            }
        }
    }

    /// Starts the current card's close motion toward `to` (as `retire`); a card never shown just goes.
    pub fn retire_current(&mut self, to: Option<RECT>) {
        let Some(card) = self.current.take().filter(|card| card.shown) else { return };
        self.start_closing(card, to, true);
    }

    /// Drops the current card at once, without motion.
    pub fn drop_current(&mut self) {
        self.current = None;
    }

    /// Drops the closing cards that were current, cutting their motion short (a host's idle graphics release, which
    /// leaves a closing kept card to finish).
    pub fn drop_closing_current(&mut self) {
        self.closing.retain(|closing| !closing.was_current);
    }

    /// The current card, or one that was current and is still closing, is on screen (a host keeps its window under
    /// it, Scout's popup and Stash's panel).
    pub fn current_on_screen(&self) -> bool {
        self.current.is_some() || self.closing.iter().any(|closing| closing.was_current)
    }

    pub fn card(&self, id: u64) -> Option<&Card<T>> {
        self.kept.iter().find(|kept| kept.id == id).map(|kept| &kept.card)
    }

    pub fn card_mut(&mut self, id: u64) -> Option<&mut Card<T>> {
        self.kept.iter_mut().find(|kept| kept.id == id).map(|kept| &mut kept.card)
    }

    /// The file the kept card `id` shows now (`Card::file`: a conversion's new name once it has one).
    pub fn file(&self, id: u64) -> Option<std::path::PathBuf> {
        self.card(id)?.file().map(std::path::Path::to_path_buf)
    }

    /// Whether any card is kept on top.
    pub fn has_kept(&self) -> bool {
        !self.kept.is_empty()
    }

    /// No card is current, kept, or closing: the deck holds no window (a host's idle release and quit checks).
    pub fn is_empty(&self) -> bool {
        self.current.is_none() && self.kept.is_empty() && self.closing.is_empty()
    }

    /// Whether `hwnd` is a kept card's window (Peep's foreground check keeps its current card up for them).
    pub fn owns(&self, hwnd: HWND) -> bool {
        self.kept.iter().any(|kept| kept.card.hwnd() == hwnd)
    }

    /// Where the most recently kept card is on screen, which a new card is placed beside (`place::free_beside`,
    /// `place::Beside::avoiding`).
    pub fn last_kept_rect(&self) -> Option<RECT> {
        self.kept.last().map(|kept| kept.card.screen_rect())
    }

    /// Closes the kept card `id` with its motion; it is dropped once the motion ends (`tick`).
    pub fn close(&mut self, id: u64) {
        let Some(at) = self.kept.iter().position(|kept| kept.id == id) else { return };
        let card = self.kept.remove(at).card;
        self.retire(card, None);
    }

    /// Starts `card`'s close motion toward `to` (screen pixels; None scales around its center) and holds the card
    /// until the motion ends. A card whose motion can't start just goes. The current card's is `retire_current`.
    pub fn retire(&mut self, card: Card<T>, to: Option<RECT>) {
        self.start_closing(card, to, false);
    }

    fn start_closing(&mut self, mut card: Card<T>, to: Option<RECT>, was_current: bool) {
        match card.close(to) {
            Ok(_) => self.closing.push(Closing { card, was_current }),
            Err(error) => (self.log)(&format!("card close motion failed: {error}")),
        }
    }

    /// When the last closing card's motion ends (a quitting host waits for it).
    pub fn closed_by(&self) -> Option<Instant> {
        self.closing.iter().filter_map(|closing| closing.card.close_wait()).max().map(|wait| Instant::now() + wait)
    }

    /// Drops every card at once, without motion (a host going away).
    pub fn clear(&mut self) {
        self.current = None;
        self.kept.clear();
        self.closing.clear();
    }

    /// Runs the current card's and every kept card's turn, collects the conversions that renamed a card's file
    /// (`take_renamed`), and drops the closing cards whose motion has ended. A card whose turn fails is dropped (the
    /// current one sets `Tick::current_failed`).
    pub fn tick(&mut self) -> Tick {
        let log = self.log;
        self.closing.retain(|closing| !closing.card.has_closed());
        let mut next: Option<Instant> = None;
        let before = self.kept.len();
        self.renamed.clear();
        let mut current_failed = false;
        let (edited, renamed) = (&mut self.edited, &mut self.renamed);
        if let Some(card) = self.current.as_mut() {
            match card.tick() {
                Ok(due) => {
                    next = earliest(next, due);
                    collect_news(log, card, Slot::Current, edited, renamed);
                }
                Err(error) => {
                    log(&format!("preview draw failed: {error}"));
                    self.current = None;
                    current_failed = true;
                }
            }
        }
        self.kept.retain_mut(|kept| match kept.card.tick() {
            Ok(due) => {
                next = earliest(next, due);
                collect_news(log, &mut kept.card, Slot::Kept(kept.id), edited, renamed);
                true
            }
            Err(error) => {
                log(&format!("kept card draw failed: {error}"));
                false
            }
        });
        let now = Instant::now();
        for wait in self.closing.iter().filter_map(|closing| closing.card.close_wait()) {
            next = earliest(next, Some(now + wait));
        }
        Tick { next, dropped: self.kept.len() < before, current_failed }
    }

    /// The PNGs of clips' edits the cards saved since the last call (`Edits::Handoff`): the host adds each as a
    /// new item and removes the file.
    pub fn take_edited(&mut self) -> Vec<std::path::PathBuf> {
        std::mem::take(&mut self.edited)
    }

    /// The files a Convert or its Undo renamed in the last `tick`, so a host that keeps a list of a card's files
    /// (Peep's session and index sheets) follows the new name. Call it after each tick.
    pub fn take_renamed(&mut self) -> Vec<Renamed> {
        std::mem::take(&mut self.renamed)
    }

    fn forget(&mut self, id: u64) {
        self.kept.retain(|kept| kept.id != id);
    }
}

/// What `card`'s last turn said: a rename goes to `renamed` (and the log), a clip's edit to `edited`.
fn collect_news<T>(
    log: fn(&str),
    card: &mut Card<T>,
    slot: Slot,
    edited: &mut Vec<std::path::PathBuf>,
    renamed: &mut Vec<Renamed>,
) {
    let who = route::who(slot);
    for news in card.take_news() {
        match news {
            News::Replaced { old, new } => {
                log(&format!("{who}: {} is now {}", old.display(), new.display()));
                renamed.push(Renamed { slot, old, new });
            }
            News::Added { new } => log(&format!("{who}: now shows the new {}", new.display())),
            News::Edited(png) => edited.push(png),
        }
    }
}

fn earliest(a: Option<Instant>, b: Option<Instant>) -> Option<Instant> {
    [a, b].into_iter().flatten().min()
}

/// What differs between the hosts. Every method gets the card's `Slot`; the card itself is
/// `self.deck().at_mut(slot)`. The defaults of the current card's methods suit a host with kept cards only (Glimpse's
/// editor); a host that routes its current card through [`input`] implements them.
pub trait DeckHost<T> {
    fn deck(&mut self) -> &mut Deck<T>;
    /// Opens the card's file the host's way (Explorer from the desktop, Scout's action, Stash's `open_file`).
    fn open(&mut self, slot: Slot) -> Opened;
    /// The right-click menu at the screen pixel `at` ("Open with…" and "Reset size"). True asks the deck to close the
    /// card as its Close button would; a host that closes another way (Peep's current card after Open with, Scout
    /// hiding its popup, Stash's panel leaving) does that and returns false. Peep and Glimpse show `Card::show_menu`
    /// on the card's own window; Scout and Stash show `Card::menu_items` on their own and run the pick with
    /// `Card::menu_picked`.
    fn context_menu(&mut self, slot: Slot, at: (i32, i32)) -> Result<bool>;
    /// The "⋯" menu: `Card::more_menu` (Peep), or the host's own menu over `Card::more_items` at `more_anchor`.
    fn more_menu(&mut self, slot: Slot) -> Result<Option<Pick>>;
    /// A card's input was handled (a card may have closed): arm the next turn, or quit after the last card.
    fn changed(&mut self);
    /// The kept card `id` became the markup editor and has the keyboard (Scout and Stash hide their popup or panel,
    /// decision 1 in `docs/canvas.md`).
    fn edit_began(&mut self, _id: u64) {}
    /// Ctrl+C on the card outside an edit (the edit's own Ctrl+C copies its marks): the host copies what its Ctrl+C
    /// copies (`Card::copy_picture` for Glimpse's image, `Card::copy_with` for Peep's file). Nothing by default:
    /// Scout's and Stash's cards take the keyboard only while editing.
    fn copy(&mut self, _slot: Slot) -> Result<()> {
        Ok(())
    }
    /// Keep on top on the current card: `Deck::keep_current` with the host's input sink, then what the host does once
    /// the card has left the selection (Peep ends its session; Scout and Stash bring their window back). The id.
    fn keep_current(&mut self) -> Result<Option<u64>> {
        Ok(None)
    }
    /// Closes the current card the host's way (`Deck::retire_current` toward its own target).
    fn close_current(&mut self) {
        self.deck().retire_current(None)
    }
    /// A key the card didn't take, after Esc has stopped a conversion or closed File info and before the shared key
    /// map. True when the host used it (Peep: Space, G, the arrows, Esc on the index sheet).
    fn key(&mut self, _slot: Slot, _key: Key) -> Result<bool> {
        Ok(false)
    }
    /// The current card's input or draw failed, and the deck has logged it and dropped the card.
    fn current_failed(&mut self) {}
}

/// Markup on the kept card `id` (`Card::perform(Action::Markup)`): the card becomes the editor, and the host hears
/// of it (`DeckHost::edit_began`). [`input`] keeps a current card first (`DeckHost::keep_current`), then calls this.
pub fn edit<T>(host: &mut impl DeckHost<T>, id: u64) -> Result<()> {
    let Some(card) = host.deck().card_mut(id) else { return Ok(()) };
    card.perform(Action::Markup)?;
    if card.is_editing() {
        host.edit_began(id);
    }
    Ok(())
}

/// What came of `DeckHost::open`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Opened {
    /// The file opened: the deck closes the card, as Enter on a row does.
    Yes,
    /// It didn't (the host has logged why): the card says `OPEN_FAILED`.
    Failed,
    /// The card has no file to open (a text clip): nothing happens.
    NoFile,
    /// The host saw to the card too (the current card: Peep closed it, Scout's action hides the popup, Stash's
    /// panel leaves). The deck does nothing more.
    Handled,
}

#[cfg(test)]
mod tests;
