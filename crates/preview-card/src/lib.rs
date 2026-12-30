//! The one preview card Peep, Scout, and Stash share: a file or clip shown with Peep's viewer (`peep-viewer`) on a
//! card with a title row, which grows out of the row or file it came from, morphs in place when the content steps,
//! resizes from its edges, and closes back into its source.
//!
//! # Interface
//!
//! A host builds a card with [`Card::open`] from four things:
//!
//! - [`Config`]: what the host wants of the card for its whole life. Its [`Look`] (Peep's solid dark card, or Smoke
//!   glass with the host's tint and rim), whether it takes the keyboard (`activates`), whether F and double-click
//!   fill the screen (`full_screen`), the sizes the user gave each kind of content (`sizes`) and the hook that saves a
//!   new one or forgets a reset one (`sized`; the crate never reads or writes an app's settings itself, though [`sizes::read`] and
//!   [`sizes::save`] do the common JSON job), the [`InputSink`] its windows report to, and the reveal handshake.
//! - [`place::Layout`]: where it may go. [`place::free`] is Peep's (centered in the work area, movable by its title
//!   row, resizable on every edge); [`place::Beside`] puts it beside a host window on the roomier side, resizable only
//!   on the edges away from that window (Scout's popup, Stash's panel); [`place::centered`] is the fallback when no
//!   side has room.
//! - [`Subject`]: what it shows: the title row's name and counter, the file whose icon leads the name and that is
//!   watched for changes, and what the title icon drags out ([`drag::DragOut`]).
//! - A closure that builds the `peep_viewer::Content` with the card's graphics context (`peep_viewer::open`,
//!   `open_text`, ...).
//!
//! The card then follows the host's calls:
//!
//! - `show` once (right away, or on the reveal message once the first frame has committed: `Config::reveal`), after
//!   `grow_from` names the rectangle it grows out of. Content that isn't ready for its first complete frame
//!   (`Content::ready`, a picture still decoding, a video before its first frame) leaves the shown card cloaked, and
//!   a step to such content keeps the old content drawn until it is ready (`card/step.rs`); `tick` uncloaks it and
//!   starts the open motion once a draw makes it ready, and `close` while cloaked plays unseen.
//! - `set_content` when the selection steps: same windows, new content (and a new layout, when the host window
//!   changed), and a morph to the new size and place. `read_ahead` names the files the next arrow may show (Peep:
//!   Explorer's neighbors); the card decodes the still pictures among them while it rests, and a step to one uses
//!   that content (`card/ahead.rs`).
//! - The content itself can ask for room: a size that arrived late (`Content::take_resize`) relayouts the card, and a
//!   pinned side list coming or going (a PDF's Contents, `Content::take_dock`) widens or narrows it on its left, so
//!   the rest keeps its place on screen (`card/layout.rs`). Neither needs the host.
//! - Input: the windows report [`CardInput`] to the sink, which should only queue it; the host's loop hands pointer and content-ready
//!   input to `input`, keeps `Key`, `Char`, and `Close` for its own shortcuts, and offers keys to `handle_key` and
//!   `type_char` first so the find box gets them while it's open. On a card that never takes the keyboard (Scout,
//!   Stash), those pass only Ctrl chords and the open find box's typing to the content, so the rest stays the host's
//!   search typing (`pointer.rs`, `offers_typing`). `key` takes zoom and scroll keys ([`zoom_key`]).
//! - A right-click arrives as [`CardInput::Menu`]: the host shows the card's menu, the same on every card: "Open
//!   with…" ([`OPEN_WITH`]) and "Reset size" ([`RESET_SIZE`]), `Card::menu_items`. `Card::show_menu` shows it on the
//!   card's own window (Peep, Glimpse); a host whose card never takes the foreground shows those items in a menu of
//!   its own ([`context_menu`] for Scout, its panel's for Stash) and hands the pick to `Card::menu_picked`. Either
//!   way a true answer means the file went to the Open with dialog: the host closes the card, as after Open.
//! - The title row's action strip ([`actions`], `docs/actions.md`): `Config::actions` says which actions the host
//!   offers, the card shows those the file allows, and a press comes back from `input` as
//!   [`Reaction::Action`] (Open as [`Reaction::Open`], like a click on the content). The host does what the action
//!   means: Keep on top moves the card to its kept list and calls `Card::keep_on_top` (the pin turns the accent
//!   color; Close is the X in the far-right corner of every card, the host's Esc on a normal one) and
//!   `Card::set_input` for the kept card's own sink; the "⋯" menu is `Card::more_menu` on the card's window (Peep)
//!   or the host's own menu over `Card::more_items` ([`menu`]). [`Deck`] does all of that for every card: it holds
//!   the host's current card (`Deck::set_current`), its kept cards, and the cards closing; the host hands each card's
//!   input to [`deck::input`] with its [`Slot`] (a current card that never has the keyboard is offered the host's keys
//!   through `deck::offer_key` and `deck::offer_char`) and implements [`DeckHost`] for opening a file, showing the
//!   menus, keeping and closing the current card, and its own keys, its way.
//! - Markup is edit mode in place (`docs/canvas.md`): the host keeps the card first, then
//!   `Card::perform(Action::Markup)` calls `Card::begin_edit`; `is_editing` and `end_edit` follow it. A card that
//!   never takes the keyboard borrows it for the edit, and the deck tells the host (`DeckHost::edit_began`; Scout and
//!   Stash hide their popup or panel). Keys and pointer go to the editor while it is on, through the same
//!   `handle_key`, `type_char`, and `input` calls. A Stash clip's Save comes back as `News::Edited`
//!   (`Subject::edits`, `Deck::take_edited`); a card closed mid-edit keeps its marks as a copy, and a quitting host's
//!   `shutdown` waits for that.
//! - Trim (`docs/trim.md`) is a mode on every card: `Card::perform(Action::Trim)` calls `begin_trim`, and
//!   `is_trimming` and `end_trim` follow it. Peep keeps the card first, as for Markup, so its keys reach the card;
//!   Scout's and Stash's cards trim by pointer alone.
//! - `flash("Copied")` after an action on the subject whose result the card can't show: the suite's glass tip
//!   under the name fades in, stays a moment, and fades out by itself (`flash.rs`). Failures go to `set_notice`
//!   and stay until the next action.
//! - `tick` every turn of the host's loop (or on its timer): it follows grabs, reloads a changed file, and redraws
//!   moving content. It returns when it next needs a turn, which a host driven by window messages (Scout, Stash)
//!   hands to its [`Pacer`] and a host with its own wait loop (Peep, Glimpse's editor) checks with [`frame_due`].
//! - `close` toward the source, then drop the card once `has_closed`. A closing card takes no keys or clicks: if it
//!   had the keyboard, the app under it gets it back, and clicks reach the card or window under it while the close
//!   motion plays.
//!
//! The card lives on the host's UI thread and uses two windows: a click-through render window over the card's
//! monitor that draws the card and its shadow wherever the motion takes them, and an input window over the card
//! itself. The card draws with the software renderer and moves itself onto the GPU when its content is a video or a
//! large still picture (`Card::use_hardware_if_needed`). A host that keeps that GPU device warm between previews
//! (Peep) names how long in `keep_device` and calls [`drop_expired_spare`] from its loop; with no device kept, its
//! picture draws in software while a worker makes one, and the card moves when it lands (`spare::start_warming`).
//!
//! Modules: `card` (the card, drawing, layout, and its life), `deck` (the current card, the cards kept on top, and
//! those closing; `deck/route.rs`, what a card's input means), `pointer` (grabs, clicks, keys), `place` (where cards
//! go), `frame` (edges, resize, and move arithmetic), `geometry` (pixel rectangles and motion poses), `motion`
//! (the composition animations), `tree` (the composition tree), `title` (the title row), `window` (the two windows
//! and their procedure), `drag` (dragging the file out), `watch` (noticing the file change), `sizes` (the remembered
//! sizes), `spare` (the warm graphics device), `keys` (the zoom shortcuts), `edit` (edit mode: the markup layer on
//! the picture, its input, Save, and Copy) and `edit_row` (the edit row's drawing), `markup_save` (the workers
//! behind Markup's Save and Copy), and trim mode (`docs/trim.md`): `trim_mode` (its state, input, and hooks),
//! `trim_view` (the trim row's and strip's layout and drawing), `trim_scan` (the filmstrip and waveform, decoded
//! on a worker), and `trim_save` (the worker behind its Save).

mod across;
pub mod actions;
mod card;
mod clipboard;
pub mod deck;
pub mod drag;
mod edit;
mod edit_demo;
mod edit_keys;
mod edit_pdf;
mod edit_pointer;
mod edit_rotate;
mod edit_row;
mod edit_zoom;
mod encoders;
mod fade;
mod flash;
mod fold;
pub mod frame;
pub mod geometry;
mod info;
mod jobs;
mod keys;
mod markup_save;
mod motion;
mod own_saves;
mod pacer;
mod page;
pub mod place;
mod pointer;
mod question;
mod reload;
mod session;
pub mod sizes;
mod spare;
mod strip;
mod title;
mod tree;
mod trim_mode;
mod trim_save;
mod trim_scan;
mod trim_view;
mod turns;
pub mod undo_history;
mod views;
mod watch;
mod window;

/// The interactions the card times (`sill::latency`; `docs/performance.md`, Interaction latency). The card ends
/// them; a host starts `OPEN` and `STEP`, whose inputs arrive at the host.
pub mod timed {
    use sill::latency::Kind;
    /// The host's key or click to the card's first visible frame (Peep's Space, Glimpse's corner card, Scout's
    /// Space).
    pub const OPEN: Kind = Kind::open("card.open");
    /// An arrow to the frame that shows the next file.
    pub const STEP: Kind = Kind::press("card.step");
    /// Page Up, Page Down, Home, or End to its frame.
    pub const PAGE: Kind = Kind::press("card.page");
    /// Ctrl+= or Ctrl+- (or Ctrl+0) to its frame.
    pub const ZOOM: Kind = Kind::press("card.zoom");
    /// A wheel notch (a scroll, or a picture's zoom) to its frame.
    pub const WHEEL: Kind = Kind::rapid("card.wheel");
    /// A press on a button (or anything the press redraws) to the frame that shows it.
    pub const PRESS: Kind = Kind::press("card.press");
    /// A move that changes what is lit (a button, a link) to its frame.
    pub const HOVER: Kind = Kind::hover("card.hover");
    /// A pen's move while drawing a markup stroke to the frame that shows it.
    pub const MARKUP_DRAW: Kind = Kind::rapid("card.markup_draw");
    /// A character typed into a markup text mark to the frame that shows it.
    pub const MARKUP_TYPE: Kind = Kind::rapid("card.markup_type");
    pub use peep_viewer::timed::FIND;
}

pub use actions::{Action, ActionSet, IndexButton};
pub use card::Card;
pub use deck::{Deck, DeckHost, Opened, Renamed, Slot};
pub use jobs::{News, Pick, on_work_done, wait_for_work, work_running};
pub use keys::zoom_key;
pub use motion::animations_enabled;
pub use pacer::Pacer;
pub use spare::{drop_expired_spare, drop_spare, shutdown, spare_expiry};
pub use title::name_of;

/// The card menu's command that goes back to the size the content asks for, forgetting the size saved for its kind.
pub const RESET_SIZE: &str = "Reset size";
/// The card menu's item for Windows' own "Open with" dialog (`sill::launch::open_with`), with Scout's row menu's
/// words.
pub const OPEN_WITH: &str = "Open with…";
/// What passes after a path is copied: File info's folder row (`info.rs`) and Scout's row menu say the same, as
/// `sill::about::DIAGNOSTICS_COPIED` is one wording for Copy diagnostics (cohesion rule 10).
pub const PATH_COPIED: &str = "Path copied";

use sill::palette::Rgba;
use std::{
    path::{Path, PathBuf},
    time::{Duration, Instant},
};
use windows::Win32::{Foundation::HWND, Graphics::Direct2D::Common::D2D1_COLOR_F};

/// What the card's input window reports, with pointer positions in screen pixels. It arrives on the UI thread from
/// inside the window procedure, so a sink should only queue it.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum CardInput {
    /// Background content may be ready. Offer this to `input`, then tick/arm the card as after pointer input.
    ContentReady,
    /// Ctrl went down or up while the card had the keyboard, or it lost the keyboard (`false`).
    Ctrl(bool),
    /// A key went down while the card had the keyboard; `repeat` when it was already down, and `ctrl` and `shift`
    /// as they were when the key went down.
    Key {
        vk: u16,
        repeat: bool,
        ctrl: bool,
        shift: bool,
    },
    /// A UTF-16 unit typed while the card had the keyboard (a surrogate pair comes as two).
    Char(u16),
    /// The pointer moved over the card, or left it (None).
    Hover(Option<(i32, i32)>),
    PointerDown(i32, i32),
    PointerUp(i32, i32),
    /// The right button was released on the card, at this screen pixel: the host shows the card's menu there
    /// (`Card::show_menu`, or its own menu of `Card::menu_items`).
    Menu(i32, i32),
    /// The press was lost (capture taken away): drop any grab or press.
    PointerCancel,
    DoubleClick(i32, i32),
    /// The wheel, in notches (positive scrolls up).
    Wheel(f32),
    /// Alt+F4, a system close request, or a display/DPI change.
    Close,
}

/// The host's receiver of `CardInput`. The card keeps it alive until both windows are destroyed.
pub type InputSink = Box<dyn Fn(CardInput)>;

/// What `Card::input` asks of the host after pointer input.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reaction {
    None,
    /// Open the file in its default app: the Open button, or the content's own open gesture.
    Open,
    /// An action button was pressed (never `Action::Open`, which is `Open` above).
    Action(Action),
}

/// The host's receiver of a kind of content's new card size in DIPs, or None when the user reset it.
pub type SizeSink = Box<dyn Fn(sizes::SizeSlot, Option<(f32, f32)>)>;

/// What fills the card behind its drawing.
#[derive(Clone, Copy, Debug)]
pub enum Backdrop {
    /// Smoke glass (`sill::glass`) tinted by the host.
    Glass(Rgba),
    Solid(D2D1_COLOR_F),
}

/// How the card looks: its backdrop, the title row's own fill (None: the row sits on the backdrop), and the
/// one-pixel rim around the card and under the title row. `Look::solid` and `Look::glass` are the two in use.
#[derive(Clone, Copy, Debug)]
pub struct Look {
    pub backdrop: Backdrop,
    pub header: Option<D2D1_COLOR_F>,
    pub rim: D2D1_COLOR_F,
}

impl Look {
    /// The viewer's solid dark card with its own header strip (Peep: "its surfaces stay solid and dark").
    pub fn solid() -> Look {
        Look {
            backdrop: Backdrop::Solid(peep_viewer::style::CARD),
            header: Some(peep_viewer::style::HEADER),
            rim: peep_viewer::style::RIM,
        }
    }

    /// Smoke glass with the host's tint and rim (Scout, Stash): the title row sits on the glass, set off by a rim line.
    pub fn glass(tint: sill::palette::Rgba, rim: sill::palette::Rgba) -> Look {
        let rim = D2D1_COLOR_F {
            r: f32::from(rim.r) / f32::from(u8::MAX),
            g: f32::from(rim.g) / f32::from(u8::MAX),
            b: f32::from(rim.b) / f32::from(u8::MAX),
            a: rim.a as f32,
        };
        Look { backdrop: Backdrop::Glass(tint), header: None, rim }
    }
}

/// What the host wants of the card for its whole life.
pub struct Config {
    /// The host window and message posted to it (with the card's `reveal_token` as `wparam`) once the first frame has
    /// committed; the host shows the card then. None: the host shows the card right after `open`.
    pub reveal: Option<(HWND, u32)>,
    pub look: Look,
    /// The card takes the foreground and keyboard when the host brings it to the front (Peep outside file dialogs).
    /// Otherwise it never activates and the host forwards keys to it.
    pub activates: bool,
    /// F and double-click fill the monitor (Peep).
    pub full_screen: bool,
    /// Names the input window "<name> - <app>" for screen readers and smoke tests; None leaves "Preview card".
    pub app_name: Option<&'static str>,
    /// The sizes the user gave each kind of content, in DIPs.
    pub sizes: sizes::CardSizes,
    /// Called when the user finishes resizing, with the content's kind and the new size in DIPs, and when they
    /// reset the size, with None; the host saves or forgets it (`sizes::save` does either).
    pub sized: SizeSink,
    /// Called with `true` before the title icon's shell drag starts and `false` after it ends (Peep stands its
    /// keyboard hook down so Esc can cancel the drag).
    pub around_drag: Box<dyn Fn(bool)>,
    /// Keeps a card's GPU device (one that played video) this long after the card closes, so the next video opens
    /// faster (Peep's 20 s). Software devices are never kept.
    pub keep_device: Option<Duration>,
    pub input: InputSink,
    /// The actions the host offers in the title row (`actions`); the card shows those the file allows.
    /// `ActionSet::NONE` leaves the row as it was.
    pub actions: ActionSet,
    /// Where the card reports timings and non-fatal trouble.
    pub log: fn(&str),
}

/// What the card shows, besides the content itself.
#[derive(Clone, Debug, Default)]
pub struct Subject {
    /// The title row's name.
    pub name: String,
    /// The file the content comes from: its shell icon leads the name, and an icon card stands in if the content
    /// fails to draw.
    pub file: Option<PathBuf>,
    /// Reload the content when `file` changes on disk (Peep, Scout).
    pub watch: bool,
    /// What dragging the title icon drags out; None leaves the icon still.
    pub drag: Option<drag::DragOut>,
    /// The title row's right slot ("2 of 5").
    pub counter: String,
    /// Where a markup edit's Save goes.
    pub edits: Edits,
    /// The index sheet button at the title row's left end (Peep, for a selection of several files); None without
    /// one.
    pub index: Option<IndexButton>,
}

/// Where a markup edit's Save goes (`docs/canvas.md`, section 4).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Edits {
    /// Over the file, through Flip's journal (Undo takes it back), as every card action saves.
    #[default]
    InPlace,
    /// To the host as a new PNG (`News::Edited`), which it adds as a new item; the file is a clip's private copy
    /// (Stash's history image), so nothing is written over it.
    Handoff,
}

impl Subject {
    /// A file shown as itself: named for it, its icon dragging it out, reloading when it changes.
    pub fn file(path: &Path) -> Subject {
        Subject {
            name: name_of(path),
            file: Some(path.to_path_buf()),
            watch: true,
            drag: Some(drag::DragOut::File(path.to_path_buf())),
            counter: String::new(),
            edits: Edits::InPlace,
            index: None,
        }
    }

    /// The file to watch, if any.
    pub(crate) fn watched(&self) -> Option<&Path> {
        self.file.as_deref().filter(|_| self.watch)
    }
}

/// What every card host runs once as it starts: clears the day-old copies image drags left behind
/// (`drag::clear_copies`) and starts the undo history's hourly expiry (`undo_history::keep_expiring`).
pub fn start_upkeep(log: fn(&str)) {
    drag::clear_copies();
    undo_history::keep_expiring(log);
}

/// A turn due within this long is the next frame of content that is moving (a wheel glide, a zoom, a video), not a
/// deadline to sleep until. Two milliseconds is Peep's long-standing line between the two.
const FRAME_DUE: Duration = Duration::from_millis(2);

/// Whether what `tick` returned is a frame to draw now, for hosts that wait in their own loop (Peep, Glimpse's
/// editor). A host draws such frames once per display refresh instead of setting a timer; [`Pacer`] says why and
/// schedules turns for hosts driven by window messages.
pub fn frame_due(next: Option<Instant>) -> bool {
    next.is_some_and(|at| at <= Instant::now() + FRAME_DUE)
}

/// Shows the card's right-click menu (`Card::menu_items`) at the screen pixel `at`, owned by the host's window
/// `owner`, and waits for it. The index of the item picked, for `Card::menu_picked`. For hosts whose card never takes
/// the foreground (Scout), whose own window can own a menu.
pub fn context_menu(owner: HWND, at: (i32, i32), items: &[(&str, bool)]) -> Option<usize> {
    window::popup_menu(owner, at, sill::dropdown::Align::Left, items)
}

/// Shows the "⋯" menu of `items` (label, enabled) with its top-right corner at the screen pixel `at`
/// (`Card::more_anchor`), owned by the host's window `owner`, in the suite's dark style, and waits for it. The index
/// of the item picked, if one was. For hosts whose card never takes the foreground, showing the menu over
/// `Card::more_items`.
pub fn menu(owner: HWND, at: (i32, i32), items: &[(&str, bool)]) -> Option<usize> {
    window::popup_menu(owner, at, sill::dropdown::Align::Right, items)
}

/// An engine for tests that convert: its undo store in `store` (the test's own folder) and, for the whole test
/// process, the encoding registry in a temporary folder instead of the real `%LOCALAPPDATA%\Flip\encoding`.
#[cfg(test)]
pub(crate) fn test_engine(store: std::path::PathBuf) -> flip::Engine {
    flip::isolate_registry_for_tests();
    flip::Engine { store: flip::undo::StoreOptions { root: Some(store), ..Default::default() } }
}
