//! The PDF's Contents: its outline (`pdf_outline.rs`), opened with T or the Contents button at the bottom left, which
//! shows only on a PDF that has an outline, and only in Peep (`pdf_outline::enable`). The list's header holds a pin.
//!
//! The button shows with the pages when the load worker's presence check finds an outline (`pdf_outline::look`), and
//! the entries are read in the background from then on (`start_read`). A list opened before they arrive shows its
//! header, and after `PDF_CONTENTS_READING_AFTER_MS` a "Reading contents…" row. A file the check can't answer for is
//! read too, and its button shows once the entries arrive.
//!
//! Unpinned, the list lies over the left side of the pages. A click on an entry, or Enter on the highlighted one, goes
//! to its page (`jump_page`, so Backspace comes back) and closes the list; Esc, T, the button, or a press on the pages
//! closes it too. While it is open it owns Enter, Esc, and the digits, so a page number can't start under it.
//!
//! Pinned (the pin, or P while the list has the keys), the list sits beside the pages instead: the card widens to the
//! left by `PDF_CONTENTS_DOCK_W` (`Content::take_dock`), so the pages keep their place on screen, and the content
//! draws the pages that much to the right (`split`). A pick goes to its page and the list stays; the keys stay the
//! pages' until T moves them into the list (T or Esc gives them back). A card too narrow to keep
//! `PDF_PINNED_MIN_PAGES_W` of pages beside it shows the list over the pages as before, the pin still on. The pin is
//! remembered per file (`pdf_pins.rs`). Why: `apps/peep/docs/design.md`, PDF contents.
use super::*;
use crate::{
    pdf_outline::{Entry, Known, Look, Poll, Presence, Reader, Stamp},
    wheel::{Glide, Turn},
};
use windows::Win32::{
    Graphics::Direct2D::Common::D2D_RECT_F,
    UI::Input::KeyboardAndMouse::{
        GetDoubleClickTime, VK_0, VK_9, VK_DOWN, VK_END, VK_ESCAPE, VK_HOME, VK_NEXT, VK_NUMPAD0, VK_NUMPAD9, VK_P, VK_PRIOR,
        VK_RETURN, VK_T, VK_UP,
    },
};

mod draw;

/// What a press landed on, kept until the release.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Press {
    Button,
    Pin,
    Row(usize),
}

pub(super) struct Contents {
    /// The read under way, until its answer arrives. Dropping it (with the card) stops the read.
    reader: Option<Reader>,
    /// When the read started, for the "Reading contents…" row (`waiting_row`).
    read_started: Option<Instant>,
    /// The presence check found an outline, so the button shows before the entries arrive. Cleared once a read
    /// finds no entries and the list has closed.
    promised: bool,
    /// The read the button promised found no entries (or failed); the open list says so until it closes.
    failed: bool,
    /// Whether the last frame drew `waiting_row`, so the frame it first shows or goes counts as a change.
    row_shown: bool,
    /// Lines for the log from starting the read, taken with the answer.
    notes: Vec<String>,
    /// The file, which the pin is remembered by (`pdf_pins`).
    path: PathBuf,
    /// The outline; empty for a PDF without one, which then shows no button.
    entries: Vec<Entry>,
    /// The list is open over the pages (unpinned, or pinned in a card too narrow to keep it beside them).
    pub open: bool,
    /// The list is pinned beside the pages: the user's choice, remembered per file.
    pinned: bool,
    /// The pinned list has the keyboard (T moved it there); else the keys are the pages'.
    focus: bool,
    /// How much the width at the content's left edge changed and the card hasn't widened or narrowed for yet
    /// (`Content::take_dock`).
    dock_change: Option<f32>,
    /// The entry the pinned list last scrolled to as the pages moved (`follow_contents`).
    followed: Option<usize>,
    /// The highlighted entry: the arrows move it, and so does the pointer, as in a menu.
    selected: usize,
    scroll: f32,
    glide: Glide,
    bar: Scrollbar,
    pressed: Option<Press>,
    /// Where the button was last drawn, for hit tests; None while the list is pinned beside the pages.
    button: Option<D2D_RECT_F>,
    /// When an entry was last picked with the pointer (`just_picked`).
    picked_at: Option<Instant>,
}

impl Contents {
    /// The Contents of the PDF at `path`, loaded with `page_count` pages, from what its load worker found (`look`;
    /// None in a host without Contents, or when the file couldn't be opened), pinned beside the pages if `pinned`
    /// (remembered from the last time it showed). A file read earlier in this process opens with its entries
    /// (`reader::remembered`); one whose catalog has an outline shows the button and starts reading the entries; one
    /// the check couldn't answer for starts reading, and shows the button once entries arrive.
    pub fn start(path: &Path, page_count: usize, look: Option<Look>, pinned: bool) -> Contents {
        let mut contents = Contents {
            reader: None,
            read_started: None,
            promised: false,
            failed: false,
            row_shown: false,
            notes: Vec::new(),
            path: path.to_owned(),
            entries: Vec::new(),
            pinned: false,
            open: false,
            focus: false,
            dock_change: None,
            followed: None,
            selected: 0,
            scroll: 0.0,
            glide: Glide::default(),
            bar: Scrollbar::default(),
            pressed: None,
            button: None,
            picked_at: None,
        };
        let Some(look) = look else { return contents };
        let checked = format!("checked in {:.0} ms, {}", look.ms, look.cost);
        let note = match look.known {
            Known::Remembered(entries) => {
                let what = crate::facts::count(entries.len(), "entry", "entries");
                contents.entries = entries;
                format!("pdf contents: {what}, remembered from an earlier read")
            }
            Known::Checked(Presence::Absent) => format!("pdf contents: none, the catalog has no outline ({checked})"),
            Known::Checked(Presence::Present) => {
                contents.promised = true;
                contents.start_read(look.stamp, page_count);
                format!("pdf contents: the catalog has an outline ({checked}); reading its entries")
            }
            Known::Checked(Presence::Unsure(why)) => {
                contents.start_read(look.stamp, page_count);
                format!("pdf contents: reading now, the presence check couldn't tell ({why}; {checked})")
            }
        };
        contents.notes.insert(0, note);
        contents.pinned = pinned && contents.offers_list();
        contents
    }

    /// Starts reading the entries of the file `stamp` describes, which Windows loaded with `page_count` pages. It
    /// starts with the card rather than when the list opens: the lazy read answers in about 0.1 s for any size of
    /// textbook, so the list is ready before a click, at the cost of one short child per PDF with an outline
    /// (`docs/performance.md`, PDF Contents).
    fn start_read(&mut self, stamp: Stamp, page_count: usize) {
        self.read_started = Some(Instant::now());
        match Reader::start(&self.path, page_count, stamp) {
            Some(Ok(reader)) => self.reader = Some(reader),
            Some(Err(why)) => {
                self.failed = self.promised;
                self.notes.push(format!("pdf contents: none, {why}"));
            }
            None => {}
        }
    }

    /// Whether the file has a list to offer: entries, an outline the presence check found, or a read under way.
    fn offers_list(&self) -> bool {
        self.has_outline() || self.promised || self.reading()
    }

    /// Whether the button shows and T opens the list: entries, or an outline the presence check found.
    pub fn shows_button(&self) -> bool {
        self.has_outline() || self.promised
    }

    /// The row the list shows in place of entries: why there are none, or, once the read has taken
    /// `PDF_CONTENTS_READING_AFTER_MS`, that it is still reading (a quick read shows no row, cohesion 1).
    pub fn waiting_row(&self) -> Option<&'static str> {
        if !self.entries.is_empty() {
            return None;
        }
        if self.failed {
            return Some(style::PDF_CONTENTS_FAILED);
        }
        let shown_at = self.read_started? + Duration::from_millis(style::PDF_CONTENTS_READING_AFTER_MS);
        (self.reading() && Instant::now() >= shown_at).then_some(style::PDF_CONTENTS_READING)
    }

    /// An entry was clicked within the system's double-click time, so a double-click that follows is the entry's
    /// (a habit from tree views), not a double-click on the page the list closed onto, which would fill the screen.
    pub fn just_picked(&self) -> bool {
        // SAFETY: GetDoubleClickTime only reads a system setting.
        let window = Duration::from_millis(u64::from(unsafe { GetDoubleClickTime() }));
        self.picked_at.is_some_and(|at| at.elapsed() < window)
    }

    /// True while the read hasn't answered.
    pub fn reading(&self) -> bool {
        self.reader.is_some()
    }

    pub fn has_outline(&self) -> bool {
        !self.entries.is_empty()
    }

    /// The width the pinned list wants beside the pages (`Pdf::fit` adds it where it fits): while pinned on a PDF with
    /// an outline, or one still being read, so a remembered pin opens the card wide at once instead of widening it a
    /// moment later.
    pub fn dock_wanted(&self) -> f32 {
        let wanted = self.has_outline() || self.reading() || (self.promised && !self.failed);
        if self.pinned && wanted { style::PDF_CONTENTS_DOCK_W } else { 0.0 }
    }

    /// Whether the list takes its place beside the pages now, where it fits. A widening the card hasn't made yet
    /// doesn't count, and a narrowing it hasn't made still does, so no frame lays the pages out for a width the card
    /// doesn't have yet.
    fn wants_dock(&self) -> bool {
        match self.dock_change {
            Some(change) => change < 0.0,
            None => self.dock_wanted() > 0.0,
        }
    }

    /// The width the list takes beside the pages in a content area `w` DIPs wide (`Content::dock`): its width while
    /// it wants the dock and the pages keep their least room beside it, else 0 (the list, if open, lies over them).
    pub fn dock_in(&self, w: f32) -> f32 {
        if self.wants_dock() && dock_fits(w) { style::PDF_CONTENTS_DOCK_W } else { 0.0 }
    }

    /// `Content::take_dock`.
    pub fn take_dock(&mut self) -> Option<f32> {
        self.dock_change.take()
    }

    /// Takes in the read's answer if it has arrived; its log line goes to `notes`. True when what shows changed: the
    /// entries arrived, or the read the button promised found none.
    pub fn collect(&mut self, notes: &mut Vec<String>) -> bool {
        notes.append(&mut self.notes);
        let Some(reader) = &self.reader else { return false };
        let Poll::Done(outline) = reader.poll() else { return false };
        notes.push(outline.note);
        self.entries = outline.entries;
        self.reader = None;
        self.failed = self.promised && self.entries.is_empty();
        self.has_outline() || self.promised
    }

    /// Now once the answer (or a note) waits to be taken in, which a draw does (`prepare_contents`), or a widening
    /// waits for the card; else the next look while the read runs, and the list's motion.
    pub fn due(&self) -> Option<Instant> {
        let now = Instant::now();
        let waiting = !self.notes.is_empty() || self.dock_change.is_some() || self.reader.as_ref().is_some_and(Reader::has_news);
        let reading =
            if waiting { Some(now) } else { self.reading().then(|| now + Duration::from_millis(style::PDF_MEASURE_POLL_MS)) };
        // The "Reading contents…" row's moment, while it hasn't shown.
        let row = self
            .read_started
            .map(|started| started + Duration::from_millis(style::PDF_CONTENTS_READING_AFTER_MS))
            .filter(|at| self.reading() && *at > now);
        [reading, row, self.glide.due(), self.bar.due()].into_iter().flatten().min()
    }
}

/// A digit key, on the main keys or the number pad.
fn is_digit(vk: u16) -> bool {
    (VK_0.0..=VK_9.0).contains(&vk) || (VK_NUMPAD0.0..=VK_NUMPAD9.0).contains(&vk)
}

/// The open list's width over a page column `main_w` wide: `PDF_CONTENTS_W`, leaving at least
/// `PDF_CONTENTS_PAGE_PEEK` of the pages in view.
fn panel_width(main_w: f32) -> f32 {
    style::PDF_CONTENTS_W.min(main_w - style::PDF_CONTENTS_PAGE_PEEK).max(0.0)
}

/// Whether a content area `w` wide keeps `PDF_PINNED_MIN_PAGES_W` of pages beside the pinned list.
pub(super) fn dock_fits(w: f32) -> bool {
    w - style::PDF_CONTENTS_DOCK_W >= style::PDF_PINNED_MIN_PAGES_W
}

/// Where row `i` starts, in DIPs from the top of the unscrolled rows (below the header).
fn row_top(i: usize) -> f32 {
    style::PDF_CONTENTS_TOP + i as f32 * style::PDF_CONTENTS_ROW_H
}

fn list_height(count: usize) -> f32 {
    row_top(count) + style::PDF_CONTENTS_TOP
}

fn max_scroll(count: usize, view_h: f32) -> f32 {
    (list_height(count) - view_h).max(0.0)
}

/// The rows in a view `view_h` tall scrolled to `scroll`.
fn rows(scroll: f32, view_h: f32, count: usize) -> Range<usize> {
    let first = ((scroll - style::PDF_CONTENTS_TOP).max(0.0) / style::PDF_CONTENTS_ROW_H).floor() as usize;
    let end = ((scroll + view_h - style::PDF_CONTENTS_TOP).max(0.0) / style::PDF_CONTENTS_ROW_H).ceil() as usize;
    first.min(count)..end.min(count)
}

/// The scroll that brings row `i` fully into a view `view_h` tall, moving as little as it can.
fn keep_visible(scroll: f32, i: usize, view_h: f32, count: usize) -> f32 {
    let (top, bottom) = (row_top(i), row_top(i) + style::PDF_CONTENTS_ROW_H);
    let next = if top < scroll {
        top - style::PDF_CONTENTS_TOP
    } else if bottom > scroll + view_h {
        bottom + style::PDF_CONTENTS_TOP - view_h
    } else {
        scroll
    };
    next.clamp(0.0, max_scroll(count, view_h))
}

/// The entry the view is in: of the entries on `page` or before it, the one on the latest page, and of several on
/// that page the last (the most specific: a chapter and its first section often share a page).
fn current_entry(entries: &[Entry], page: usize) -> Option<usize> {
    let mut best: Option<(u32, usize)> = None;
    for (i, entry) in entries.iter().enumerate() {
        if entry.page as usize <= page && best.is_none_or(|(at, _)| entry.page >= at) {
            best = Some((entry.page, i));
        }
    }
    best.map(|(_, i)| i)
}

fn contains(area: D2D_RECT_F, x: f32, y: f32) -> bool {
    x >= area.left && x < area.right && y >= area.top && y < area.bottom
}

/// The pin's square at the right end of the header of the list at `area`, placed as a title-row button is.
fn pin_area(area: D2D_RECT_F) -> D2D_RECT_F {
    let top = (style::PDF_CONTENTS_HEADER_H - style::ACTION_SIZE) / 2.0;
    let right = area.right - style::PDF_STRIP_DIVIDER_W - style::PDF_CONTENTS_INSET;
    rect(right - style::ACTION_SIZE, top, right, top + style::ACTION_SIZE)
}

/// The pin's tooltip: what a click does, and P when the key would do it too.
fn pin_tip(pinned: bool, key: bool) -> &'static str {
    match (pinned, key) {
        (false, false) => style::PDF_CONTENTS_PIN_TIP,
        (true, false) => style::PDF_CONTENTS_UNPIN_TIP,
        (false, true) => style::PDF_CONTENTS_PIN_KEY_TIP,
        (true, true) => style::PDF_CONTENTS_UNPIN_KEY_TIP,
    }
}

impl Pdf {
    /// The width the pinned list takes at the content's left in a content area `size` (0 while it isn't pinned
    /// beside the pages), and the room right of it, where the pages, the strip, and the counter lay out as in a card
    /// without it.
    pub(super) fn split(&self, size: Size) -> (f32, Size) {
        let dock = self.contents.dock_in(size.w);
        (dock, Size { w: size.w - dock, h: size.h })
    }

    fn docked(&self, size: Size) -> bool {
        self.split(size).0 > 0.0
    }

    /// The pointer in content coordinates (`self.pointer` is the pages', right of the pinned list).
    pub(super) fn list_pointer(&self, size: Size) -> Option<(f32, f32)> {
        let dock = self.split(size).0;
        self.pointer.map(|(x, y)| (x + dock, y))
    }

    /// Whether the list takes the card's keys: open over the pages, or pinned with the keyboard moved into it.
    pub(super) fn list_has_keys(&self, size: Size) -> bool {
        self.contents.shows_button() && if self.docked(size) { self.contents.focus } else { self.contents.open }
    }

    /// The list's area in the content while it shows: beside the pages while pinned, else over them while open.
    pub(super) fn contents_area(&self, size: Size) -> Option<D2D_RECT_F> {
        if self.docked(size) {
            return Some(rect(0.0, 0.0, style::PDF_CONTENTS_DOCK_W, size.h));
        }
        (self.contents.open && self.contents.shows_button()).then(|| rect(0.0, 0.0, panel_width(self.main_size(size).w), size.h))
    }

    /// Where the rows end: the list's bottom less the button's row, while the button shows.
    fn rows_bottom(&self, size: Size) -> f32 {
        let reserved = self.contents.button.map_or(0.0, |b| size.h - b.top + style::PILL_MARGIN);
        (size.h - reserved).max(style::PDF_CONTENTS_HEADER_H)
    }

    /// The height the rows scroll in: between the header and `rows_bottom`.
    fn contents_view_h(&self, size: Size) -> f32 {
        self.rows_bottom(size) - style::PDF_CONTENTS_HEADER_H
    }

    /// The row under content point (`x`, `y`), while the list shows.
    fn contents_row(&self, x: f32, y: f32, size: Size) -> Option<usize> {
        let area = self.contents_area(size)?;
        if !contains(area, x, y) || y < style::PDF_CONTENTS_HEADER_H || y >= self.rows_bottom(size) || self.over_button(x, y) {
            return None;
        }
        let along = y - style::PDF_CONTENTS_HEADER_H + self.contents.scroll - style::PDF_CONTENTS_TOP;
        let i = (along / style::PDF_CONTENTS_ROW_H).floor();
        (along >= 0.0 && (i as usize) < self.contents.entries.len()).then_some(i as usize)
    }

    fn over_button(&self, x: f32, y: f32) -> bool {
        self.contents.shows_button() && self.contents.button.is_some_and(|b| contains(b, x, y))
    }

    fn over_pin(&self, x: f32, y: f32, size: Size) -> bool {
        self.contents_area(size).is_some_and(|area| contains(pin_area(area), x, y))
    }

    /// True over the list or the button: a press there is theirs, the wheel scrolls the list, and the cursor is the
    /// arrow.
    pub(super) fn over_contents(&self, x: f32, y: f32, size: Size) -> bool {
        self.over_button(x, y) || self.contents_area(size).is_some_and(|area| contains(area, x, y))
    }

    pub(super) fn pointer_over_contents(&self, size: Size) -> bool {
        self.list_pointer(size).is_some_and(|(x, y)| self.over_contents(x, y, size))
    }

    /// `Content::tip`: the pin's words while the pointer rests on it, naming P when it would pin: the card takes the
    /// keyboard (`keys`) and the list has it (`list_has_keys`).
    pub(super) fn contents_tip(&self, size: Size, keys: bool) -> Option<([f32; 4], &'static str)> {
        let (x, y) = self.list_pointer(size)?;
        let pin = pin_area(self.contents_area(size)?);
        let words = pin_tip(self.contents.pinned, keys && self.list_has_keys(size));
        contains(pin, x, y).then_some(([pin.left, pin.top, pin.right, pin.bottom], words))
    }

    /// Highlights the entry the view is in and scrolls the list to show it.
    fn select_current(&mut self, size: Size) {
        // A page number half typed would otherwise take the list's Enter.
        self.jump.clear();
        let pages = self.split(size).1;
        let page = self.column_layout(pages).current(self.scroll, pages.h);
        let count = self.contents.entries.len();
        self.contents.selected = current_entry(&self.contents.entries, page).unwrap_or(0);
        let view_h = self.contents_view_h(size);
        self.contents.scroll = keep_visible(self.contents.scroll, self.contents.selected, view_h, count);
        self.contents.bar.poke();
    }

    /// T: opens the list over the pages or closes it, or, while it is pinned beside them, moves the keys into it or
    /// gives them back.
    fn toggle_contents(&mut self, size: Size) {
        if !self.contents.shows_button() {
            return;
        }
        self.contents.pressed = None;
        self.contents.glide = Glide::default();
        let on = if self.docked(size) {
            self.contents.focus = !self.contents.focus;
            self.contents.focus
        } else {
            self.contents.open = !self.contents.open;
            self.contents.open
        };
        if on {
            self.select_current(size);
        }
        self.page_revision += 1;
    }

    /// The pin (or P): pins the list beside the pages or unpins it, remembers that for the file, and asks the card to
    /// widen to the left by the list's width (`take_dock`; the card does only where the list then fits, else the
    /// list opens over the pages), or, unpinning a list beside the pages, to narrow by what it gained. A change the
    /// card hasn't made yet and its opposite cancel out.
    fn toggle_pin(&mut self, size: Size) {
        let was_docked = self.docked(size);
        let contents = &mut self.contents;
        contents.pinned = !contents.pinned;
        contents.pressed = None;
        crate::pdf_pins::set_pinned(&contents.path, contents.pinned);
        let wanted = contents.offers_list();
        contents.dock_change = match (contents.dock_change.take(), contents.pinned) {
            (Some(_), _) => None,
            (None, true) => wanted.then_some(style::PDF_CONTENTS_DOCK_W),
            (None, false) => was_docked.then_some(-style::PDF_CONTENTS_DOCK_W),
        };
        // Pinned in a card too narrow for it, the list stays open over the pages; unpinned, it closes.
        contents.open = contents.pinned;
        contents.focus = false;
        contents.followed = None;
        let word = if contents.pinned { "pinned" } else { "unpinned" };
        self.notes.push(format!("pdf contents: {word}"));
        self.page_revision += 1;
    }

    /// Goes to entry `i`'s page; the list closes unless it is pinned beside the pages.
    fn pick_contents(&mut self, i: usize, size: Size) {
        let Some(page) = self.contents.entries.get(i).map(|entry| entry.page as usize) else { return };
        if !self.docked(size) {
            self.contents.open = false;
        }
        self.contents.pressed = None;
        let pages = self.split(size).1;
        self.jump_page(page.min(self.aspects.len().saturating_sub(1)), pages);
        self.notes.push(format!("pdf contents: went to page {}", page + 1));
    }

    /// T, and the list's keys while it has them (the arrows, Page Up and Down, Home, End, Enter, Esc, and P, and the
    /// digits, which it swallows). None for any other key, and for every key on a PDF without an outline. A held T
    /// toggles once.
    pub(super) fn contents_key(&mut self, key: crate::Key, size: Size) -> Option<bool> {
        if key.ctrl || !self.contents.shows_button() {
            return None;
        }
        if key.vk == VK_T.0 {
            if !key.repeat {
                self.toggle_contents(size);
            }
            return Some(!key.repeat);
        }
        if !self.list_has_keys(size) {
            return None;
        }
        if is_digit(key.vk) {
            return Some(false);
        }
        let count = self.contents.entries.len();
        let page_rows = ((self.contents_view_h(size) / style::PDF_CONTENTS_ROW_H).floor() as usize).max(1);
        let at = self.contents.selected;
        let to = match key.vk {
            k if k == VK_P.0 => {
                if !key.repeat {
                    self.toggle_pin(size);
                }
                return Some(!key.repeat);
            }
            k if k == VK_ESCAPE.0 => {
                // Esc gives the pinned list's keys back to the pages and never unpins; over the pages it closes it.
                if self.docked(size) {
                    self.contents.focus = false;
                } else {
                    self.contents.open = false;
                }
                return Some(true);
            }
            // Until the entries arrive, the list's other keys do nothing (and don't reach the pages).
            _ if count == 0 => return Some(false),
            k if k == VK_RETURN.0 => {
                self.pick_contents(at, size);
                return Some(true);
            }
            k if k == VK_UP.0 => at.saturating_sub(1),
            k if k == VK_DOWN.0 => (at + 1).min(count - 1),
            k if k == VK_PRIOR.0 => at.saturating_sub(page_rows),
            k if k == VK_NEXT.0 => (at + page_rows).min(count - 1),
            k if k == VK_HOME.0 => 0,
            k if k == VK_END.0 => count - 1,
            _ => return None,
        };
        self.contents.selected = to;
        self.contents.glide = Glide::default();
        self.contents.scroll = keep_visible(self.contents.scroll, to, self.contents_view_h(size), count);
        self.contents.bar.poke();
        Some(true)
    }

    /// A press: on the pin, the button, or a row it is kept for the release (true: capture and redraw). A press on
    /// the pages closes a list open over them, or gives the pinned list's keys back to the pages, and goes on to the
    /// pages.
    pub(super) fn contents_press(&mut self, x: f32, y: f32, size: Size) -> bool {
        let press = if self.over_pin(x, y, size) {
            Some(Press::Pin)
        } else if self.over_button(x, y) {
            Some(Press::Button)
        } else {
            self.contents_row(x, y, size).map(Press::Row)
        };
        self.contents.pressed = press;
        if press.is_some() || self.over_contents(x, y, size) {
            return true;
        }
        if self.docked(size) {
            if std::mem::take(&mut self.contents.focus) {
                self.page_revision += 1;
            }
        } else if self.contents.open && x < self.main_size(size).w {
            self.contents.open = false;
            self.page_revision += 1;
        }
        false
    }

    /// The release of a press `contents_press` kept: the pin pins or unpins, the button toggles the list, a row goes
    /// to its page, each only when the release is on what was pressed. None when the press wasn't the list's.
    pub(super) fn contents_release(&mut self, x: f32, y: f32, size: Size) -> Option<crate::Click> {
        let press = self.contents.pressed.take()?;
        match press {
            Press::Pin if self.over_pin(x, y, size) => self.toggle_pin(size),
            Press::Button if self.over_button(x, y) => self.toggle_contents(size),
            Press::Row(i) if self.contents_row(x, y, size) == Some(i) => {
                self.pick_contents(i, size);
                self.contents.picked_at = Some(Instant::now());
            }
            _ => {}
        }
        Some(crate::Click::Redraw)
    }

    pub(super) fn cancel_contents_press(&mut self) -> bool {
        self.contents.pressed.take().is_some()
    }

    /// The wheel over the list scrolls it.
    pub(super) fn contents_wheel(&mut self, notches: f32, size: Size) -> bool {
        let view_h = self.contents_view_h(size);
        let distance = crate::wheel::distance(notches, style::PDF_CONTENTS_ROW_H, view_h);
        let max = max_scroll(self.contents.entries.len(), view_h);
        let at = f64::from(self.contents.scroll);
        let target = (self.contents.glide.target(at) - f64::from(distance)).clamp(0.0, f64::from(max));
        self.contents.bar.poke();
        match self.contents.glide.turn(at, target) {
            Turn::Jump(to) => {
                self.contents.scroll = to as f32;
                true
            }
            Turn::Glide => true,
            Turn::Still => false,
        }
    }

    /// The pointer moved from `before` (content coordinates): over a row, it moves the highlight there. True when the
    /// list, its pin, or the button needs drawing.
    pub(super) fn contents_hover(&mut self, before: Option<(f32, f32)>, size: Size) -> bool {
        let now = self.list_pointer(size);
        let on = |pdf: &Pdf, at: Option<(f32, f32)>| {
            at.map(|(x, y)| (pdf.over_button(x, y), pdf.over_pin(x, y, size), pdf.contents_row(x, y, size)))
        };
        let (was, is) = (on(self, before), on(self, now));
        let mut redraw = was != is;
        if let Some(row) = now.and_then(|(x, y)| self.contents_row(x, y, size))
            && row != self.contents.selected
        {
            self.contents.selected = row;
            redraw = true;
        }
        if now.is_some_and(|(x, y)| self.contents_area(size).is_some_and(|a| contains(a, x, y))) {
            redraw |= self.contents.bar.poke();
        }
        redraw
    }

    /// Takes in the outline read's answer (a remembered pin whose read found no outline asks the card to narrow
    /// back), and advances the list's glide by a frame. Called with the content's whole size before a draw lays the
    /// pages out (`split`).
    pub(super) fn prepare_contents(&mut self, size: Size) {
        let was_docked = self.docked(size);
        if self.contents.collect(&mut self.notes) {
            self.page_revision += 1;
            // Entries that arrive under an open list mark where the view is, as opening it with them does.
            if self.contents.has_outline() && self.contents_area(size).is_some() {
                self.select_current(size);
            }
        }
        let contents = &mut self.contents;
        if was_docked && contents.dock_change.is_none() && contents.dock_wanted() == 0.0 {
            contents.dock_change = Some(-style::PDF_CONTENTS_DOCK_W);
            self.page_revision += 1;
        }
        // A promised outline that read as empty keeps its button only while the list says so.
        if self.contents.failed && self.contents.promised && !self.contents.open && !self.docked(size) {
            self.contents.promised = false;
            self.page_revision += 1;
        }
        if self.contents.waiting_row().is_some() != self.contents.row_shown {
            self.contents.row_shown = !self.contents.row_shown;
            self.page_revision += 1;
        }
        if self.contents_area(size).is_none() {
            return;
        }
        if let Some(to) = self.contents.glide.step(f64::from(self.contents.scroll)) {
            self.contents.scroll = to as f32;
        }
        let max = max_scroll(self.contents.entries.len(), self.contents_view_h(size));
        self.contents.scroll = self.contents.scroll.clamp(0.0, max);
    }

    /// While pinned beside the pages, keeps the entry the view is in shown as the pages move to another entry. The
    /// list stays where it was scrolled until then, as the thumbnail strip does.
    pub(super) fn follow_contents(&mut self, size: Size, current_page: usize) {
        if !self.docked(size) {
            self.contents.followed = None;
            return;
        }
        let Some(current) = current_entry(&self.contents.entries, current_page) else { return };
        if self.contents.followed == Some(current) {
            return;
        }
        self.contents.followed = Some(current);
        self.contents.glide = Glide::default();
        let (view_h, count) = (self.contents_view_h(size), self.contents.entries.len());
        self.contents.scroll = keep_visible(self.contents.scroll, current, view_h, count);
    }
}

#[cfg(test)]
mod tests;
