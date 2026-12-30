//! The title row's action strip: which actions a card offers, where their buttons sit, how they look, and what
//! each one is called. The design is `docs/actions.md`. Everything here is pure layout and drawing; what an action
//! does is the host's call (`Card::input` returns `Reaction::Action`), with the shared defaults in `perform.rs`.

use crate::Subject;
use peep_viewer::{Gfx, Kind, rect, style};
use std::path::Path;
use windows::{
    Win32::Graphics::{
        Direct2D::{D2D1_ROUNDED_RECT, ID2D1DeviceContext},
        DirectWrite::{
            DWRITE_FONT_WEIGHT_NORMAL, DWRITE_PARAGRAPH_ALIGNMENT_CENTER, DWRITE_TEXT_ALIGNMENT_CENTER, IDWriteTextFormat,
        },
    },
    core::Result,
};

/// One action a card can offer. `More` is the "⋯" menu holding `Convert` and `CopyText`; `Close` is the X in the
/// far-right corner of every card with a strip; `Kept` stands in Keep on top's place once the card is kept, and
/// `Fold` or `Unfold` beside it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Action {
    Rotate,
    Markup,
    /// Trim mode on a video or audio file (`trim_mode.rs`, `docs/trim.md`).
    Trim,
    More,
    KeepOnTop,
    /// Keep on top's place on a kept card: the pin in the accent color, saying the card is kept. Nothing to press.
    Kept,
    /// A kept card folds to its title row, or unfolds (the card does it itself, as for Info).
    Fold,
    Unfold,
    /// The host's index sheet (`Subject::index`, Peep's G), at the left end after Open.
    Index,
    Close,
    Open,
    Convert,
    CopyText,
    /// The file facts flyout (`info.rs`), which the card opens itself.
    Info,
}

impl Action {
    /// The button's or menu item's name, in sentence case (cohesion rule 10). "Keep on top", never "Pin", which
    /// Stash uses for clips.
    pub fn label(self) -> &'static str {
        match self {
            Action::Rotate => "Rotate",
            Action::Markup => "Markup",
            Action::Trim => "Trim",
            Action::More => "More",
            Action::KeepOnTop => "Keep on top",
            Action::Kept => "Kept on top",
            Action::Fold => "Fold",
            Action::Unfold => "Unfold",
            Action::Index => "Index sheet",
            Action::Close => "Close",
            Action::Open => "Open",
            Action::Convert => "Convert",
            Action::CopyText => "Copy text",
            Action::Info => "File info",
        }
    }

    /// The words in the button's tooltip: its name, with its key where it has one and `keys` says the card takes the
    /// keyboard (Peep's cards), as the trim row's `RowButton::tooltip(keys)` words its own. On a card that never takes
    /// the keyboard (Scout's and Stash's) the keys do nothing, so the tooltip is the name alone, except Rotate's:
    /// Shift-click turns it the other way on every card (`jobs.rs`, `rotate_turn`), so that stays.
    pub fn tooltip(self, keys: bool) -> &'static str {
        match (self, keys) {
            (Action::Rotate, true) => "Rotate (Ctrl+R, Shift for the other way)",
            (Action::Rotate, false) => "Rotate (Shift for the other way)",
            (Action::Info, true) => "File info (I)",
            (Action::Index, true) => "Index sheet (G)",
            // Peep's keys (`apps/peep/src/shortcuts.rs`), worded as the trim and markup rows' "Close trim (Esc)".
            (Action::Close, true) => "Close (Esc)",
            (Action::Open, true) => "Open (Enter)",
            (other, _) => other.label(),
        }
    }

    /// The button's Segoe Fluent Icons glyph (Microsoft Learn, "Segoe Fluent Icons font"): Rotate E7AD, Edit E70F,
    /// Cut E8C6 (the scissors), More E712, Pin E718 (the outline pin Windows uses for "keep on top"), ChromeClose
    /// E8BB, OpenFile E8E5, GridView F0E2, ChevronUp E70E and ChevronDown E70D. Keep on top's outline pin stays
    /// distinct from Stash's filled clip pin (Pinned E840); a kept card's pin is the same outline in the accent color.
    pub(crate) fn glyph(self) -> &'static str {
        match self {
            Action::Rotate => "\u{E7AD}",
            Action::Markup => "\u{E70F}",
            Action::Trim => "\u{E8C6}",
            Action::More | Action::Convert | Action::CopyText => "\u{E712}",
            Action::KeepOnTop | Action::Kept => style::PIN_GLYPH,
            Action::Fold => "\u{E70E}",
            Action::Unfold => "\u{E70D}",
            Action::Index => "\u{F0E2}",
            Action::Close => "\u{E8BB}",
            Action::Open => "\u{E8E5}",
            Action::Info => INFO_GLYPH,
        }
    }
}

/// The index sheet button a host offers on a card (Peep, for a selection of several files): whether the sheet is
/// showing now, and the cell a press sets for the host to take on its next turn (the card hands the host no
/// reaction for it, the way Peep's sheet reports its pick). It toggles the sheet as G does. While the sheet shows,
/// its grid is a Tab stop of its own (`StripLayout::next_focus`), and `grid_focus` says whether the sheet draws its
/// focus ring: the grid holds the focus (no title-row button does) and the keyboard has been used on the card since
/// its last press (`Card::note_keyboard`), so a sheet opened by a click shows no ring until an arrow, Tab, or G
/// (other keys, such as Ctrl+C, leave it off).
#[derive(Clone, Debug, Default)]
pub struct IndexButton {
    pub showing: bool,
    pub pressed: std::rc::Rc<std::cell::Cell<bool>>,
    pub grid_focus: std::rc::Rc<std::cell::Cell<bool>>,
}

/// File info's glyph: Segoe Fluent Icons Info (E946), the circled "i" Windows uses for details.
pub(crate) const INFO_GLYPH: &str = "\u{E946}";

/// The set of actions a host supports, or a file allows. A small bit set, so the two intersect with `&`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct ActionSet(u16);

impl ActionSet {
    pub const NONE: ActionSet = ActionSet(0);
    /// Everything a file on disk can have: Peep's and Scout's set.
    pub const FILE: ActionSet = ActionSet::of(&[
        Action::Rotate,
        Action::Markup,
        Action::Trim,
        Action::Convert,
        Action::CopyText,
        Action::KeepOnTop,
        Action::Open,
        Action::Info,
    ]);

    const fn bit(action: Action) -> u16 {
        match action {
            Action::Rotate => 1,
            Action::Markup => 1 << 1,
            Action::Convert => 1 << 2,
            Action::CopyText => 1 << 3,
            Action::KeepOnTop => 1 << 4,
            Action::Open => 1 << 5,
            Action::Info => 1 << 6,
            Action::Trim => 1 << 7,
            // Derived from the card's state, not offered by a host or a file (`Strip`).
            Action::More | Action::Close | Action::Kept | Action::Fold | Action::Unfold | Action::Index => 0,
        }
    }

    pub const fn of(actions: &[Action]) -> ActionSet {
        let mut bits = 0;
        let mut i = 0;
        while i < actions.len() {
            bits |= ActionSet::bit(actions[i]);
            i += 1;
        }
        ActionSet(bits)
    }

    pub const fn has(self, action: Action) -> bool {
        match action {
            Action::More => self.has(Action::Convert) || self.has(Action::CopyText),
            Action::Close | Action::Kept | Action::Fold | Action::Unfold | Action::Index => false,
            _ => self.0 & ActionSet::bit(action) != 0,
        }
    }

    pub fn is_empty(self) -> bool {
        self.0 == 0
    }
}

impl std::ops::BitAnd for ActionSet {
    type Output = ActionSet;
    fn bitand(self, other: ActionSet) -> ActionSet {
        ActionSet(self.0 & other.0)
    }
}

/// Raster formats Rotate rewrites without loss (Flip's list: a JPEG through its EXIF orientation tag, the rest
/// decoded and re-encoded losslessly).
const ROTATES: [&str; 7] = flip::rotate::EXTENSIONS;
/// Raster formats WIC decodes for markup and OCR (GIF's first frame).
const MARKS_UP: [&str; 8] = ["jpg", "jpeg", "png", "bmp", "tif", "tiff", "webp", "gif"];
/// Videos Trim cuts: the MP4 family only, since both of its cutters can write it (ffmpeg's smart cut, and
/// MediaComposition, which always writes MP4, so an MKV or WebM it re-encoded would be MP4 under the old name).
const TRIMS_VIDEO: [&str; 3] = ["mp4", "m4v", "mov"];

/// Whether Trim applies to `path`: a video in `TRIMS_VIDEO`, a WAV (cut in-process, no tools), or compressed audio in
/// `trim::AUDIO_EXTENSIONS` when `media_tools` (ffmpeg and ffprobe, which re-encode the kept range: Windows'
/// MediaComposition cuts only video).
pub fn trims(path: &Path, media_tools: bool) -> bool {
    let ext = extension_of(path);
    TRIMS_VIDEO.contains(&ext.as_str()) || ext == "wav" || (media_tools && trim::AUDIO_EXTENSIONS.contains(&ext.as_str()))
}

fn extension_of(path: &Path) -> String {
    path.extension().map(|e| e.to_string_lossy().to_ascii_lowercase()).unwrap_or_default()
}

/// The actions a card shows for `subject`: the host's set `host` narrowed to what a file of this `kind` allows.
/// Keep on top always; Open for any file; Rotate and Markup by extension (above), Copy text with a picture's Markup,
/// Markup on a PDF (`docs/canvas.md`, section 13); Trim for
/// the media `trims` takes, compressed audio only when `can_encode` says the media tools are here; Convert when
/// Flip's codec-free guess has a target and `can_encode` says its codec is here (only asked when the host offers
/// Convert or Trim; the card answers it from `encoders.rs`, never from a disk search).
pub fn for_subject(subject: &Subject, kind: Kind, host: ActionSet, can_encode: impl Fn(flip::plan::Format) -> bool) -> ActionSet {
    let mut set = ActionSet::of(&[Action::KeepOnTop]);
    if let Some(path) = subject.file.as_deref() {
        set.0 |= ActionSet::bit(Action::Open) | ActionSet::bit(Action::Info);
        let ext = extension_of(path);
        if kind == Kind::Image {
            if ROTATES.contains(&ext.as_str()) {
                set.0 |= ActionSet::bit(Action::Rotate);
            }
            if MARKS_UP.contains(&ext.as_str()) {
                set.0 |= ActionSet::bit(Action::Markup) | ActionSet::bit(Action::CopyText);
            }
        }
        if kind == Kind::Pdf && ext == "pdf" {
            set.0 |= ActionSet::bit(Action::Markup);
        }
        // Flip encodes audio only with its media tools, so an audio target's answer says whether they are here.
        if host.has(Action::Trim) && kind == Kind::Media && trims(path, can_encode(flip::plan::Format::Mp3)) {
            set.0 |= ActionSet::bit(Action::Trim);
        }
        if host.has(Action::Convert) && matches!(kind, Kind::Image | Kind::Media | Kind::Text | Kind::Markdown) {
            let available = flip::plan::guess(std::slice::from_ref(&path.to_path_buf()));
            if available.targets.iter().any(|&target| can_encode(target)) {
                set.0 |= ActionSet::bit(Action::Convert);
            }
        }
    }
    set & host
}

/// A button's square, in DIPs (`style::ACTION_SIZE`, which the viewer's own buttons share).
pub const ACTION_SIZE: f32 = style::ACTION_SIZE;
/// Between buttons.
const ACTION_GAP: f32 = 4.0;
/// Room on each side of the divider between the edit group and the window group.
const DIVIDER_GAP: f32 = 6.0;
/// The divider's height, centered on the row.
const DIVIDER_H: f32 = 16.0;
const GLYPH_SIZE: f32 = style::ACTION_GLYPH_SIZE;
/// Fold's chevrons at this size: in the 16 DIP grid ChevronUp and ChevronDown are 12 DIPs wide (measured from
/// SegoeIcons.ttf's outlines), where the pin, Open, and File info beside them are 14 to 16, so the chevron read
/// smaller than its neighbors (review of card-fixes, 2026-11-16). At 20 it is 15 wide, as they are.
const FOLD_GLYPH_SIZE: f32 = 20.0;
const HOVER_FILL: f32 = style::ACTION_HOVER_FILL;
const PRESSED_FILL: f32 = style::ACTION_PRESSED_FILL;
/// Draws the keyboard focus ring of a control with the control radius filling `area` (DIPs), on the `place` side
/// of its edge (`sill::shape::focus_ring`). Every focusable control on the card draws it so: the strip, the edit
/// row, and the trim row outside their buttons, the discard question outside its answers, and File info's Path row
/// inside, since that row touches the rows above and below it.
pub(crate) fn draw_focus_ring(
    dc: &ID2D1DeviceContext,
    area: windows::Win32::Graphics::Direct2D::Common::D2D_RECT_F,
    place: sill::shape::RingPlace,
) -> Result<()> {
    peep_viewer::focus_ring(dc, area, sill::shape::CONTROL_RADIUS, place)
}

/// One button's place: the action and its x range in DIPs from the card's left edge.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Slot {
    pub action: Action,
    pub left: f32,
    pub right: f32,
}

/// What decides which buttons a card's strip shows besides the file's actions: the card's own state.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Shape {
    pub set: ActionSet,
    /// Kept on top: the pin shows as `Kept`, with `Fold` (or `Unfold`, when `folded`) beside it.
    pub kept: bool,
    pub folded: bool,
    /// The card has a save of its own to take back, so "⋯" shows to hold its Undo even with nothing else in it.
    pub undo: bool,
    /// The host offers an index sheet for the subject (`Subject::index`).
    pub index: bool,
}

/// Where the strip's buttons sit on a card `card_w` DIPs wide: the window end at the left (Keep on top, Open, then
/// the index sheet or the fold chevron), and at the right the edits, a divider, File info, and Close in the far-right
/// corner (chosen 2026-11-16: "X always far right", Pin far left, Open by Pin). Slots run left to right, which is
/// also the Tab order.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct StripLayout {
    pub slots: Vec<Slot>,
    pub divider: Option<f32>,
    /// From the right group's first button to the card's right edge, so the title row can keep clear of it.
    pub width: f32,
    /// Where the row's other content may start after the left group (its last button and `GROUP_GAP`); zero without
    /// one.
    pub lead_end: f32,
    /// The buttons that didn't fit the card's width, in `OVERFLOW_ORDER`: they are the first items of "⋯".
    pub overflow: Vec<Action>,
}

/// The buttons in order: the left group, the edits, then File info and Close.
fn buttons(shape: Shape) -> (Vec<Action>, Vec<Action>, Vec<Action>) {
    let Shape { set, kept, folded, undo, index } = shape;
    let mut lead = Vec::new();
    if set.has(Action::KeepOnTop) {
        lead.push(if kept { Action::Kept } else { Action::KeepOnTop });
    }
    // Beside the pin, only on a kept card ("like a minimize but stays pinned"; `fold.rs`).
    if kept {
        lead.push(if folded { Action::Unfold } else { Action::Fold });
    }
    if set.has(Action::Open) {
        lead.push(Action::Open);
    }
    if index {
        lead.push(Action::Index);
    }
    let more = set.has(Action::More) || undo;
    let edits: Vec<Action> = [Action::Rotate, Action::Markup, Action::Trim, Action::More]
        .into_iter()
        .filter(|&a| if a == Action::More { more } else { set.has(a) })
        .collect();
    let mut window = Vec::new();
    if set.has(Action::Info) {
        window.push(Action::Info);
    }
    // Every card with a strip closes from its far-right corner.
    if !set.is_empty() {
        window.push(Action::Close);
    }
    (lead, edits, window)
}

/// The least room the title keeps for its icon and name between the two button groups (each `GROUP_GAP` away),
/// in DIPs: the icon and about twelve letters. Below it, buttons go into "⋯" (`OVERFLOW_ORDER`) rather than the
/// name being squeezed to an ellipsis (cohesion rule 3; the ledger's "title trimmed far too early").
pub const NAME_MIN_W: f32 = 120.0;
/// Between a button group and the title's icon, name, or counter, in DIPs: the same 12 DIPs as the divider's room
/// between the two right-hand groups (`DIVIDER_GAP` on each side), so every group on the row is set apart alike.
pub const GROUP_GAP: f32 = 2.0 * DIVIDER_GAP;
/// Which buttons move into "⋯" first when the row is short of room: the content tools, then the index sheet, then
/// Open. WinUI's CommandBar moves primary commands into its overflow menu in a set order as the bar narrows
/// (`IsDynamicOverflowEnabled`, `DynamicOverflowOrder`); the pin, Fold, "⋯" itself, File info (its flyout hangs
/// from its button), and Close always stay.
const OVERFLOW_ORDER: [Action; 5] = [Action::Trim, Action::Markup, Action::Rotate, Action::Index, Action::Open];

/// Where the strip's buttons sit on a card `card_w` DIPs wide, with the buttons that didn't fit in `overflow`
/// (shown in "⋯", which then always shows).
pub fn strip_layout(card_w: f32, shape: Shape) -> StripLayout {
    let (mut lead, mut edits, window) = buttons(shape);
    let mut overflow = Vec::new();
    let mut layout = place(card_w, &lead, &edits, &window);
    for action in OVERFLOW_ORDER {
        if layout.slots.is_empty() || name_room(card_w, &layout) >= NAME_MIN_W {
            break;
        }
        let before = lead.len() + edits.len();
        lead.retain(|&a| a != action);
        edits.retain(|&a| a != action);
        if lead.len() + edits.len() == before {
            continue;
        }
        overflow.push(action);
        if !edits.contains(&Action::More) {
            edits.push(Action::More);
        }
        layout = place(card_w, &lead, &edits, &window);
    }
    layout.overflow = overflow;
    layout
}

/// The room left for the title between the groups, each `GROUP_GAP` away.
fn name_room(card_w: f32, layout: &StripLayout) -> f32 {
    let right_start = if layout.width > 0.0 { card_w - layout.width - GROUP_GAP } else { card_w - style::HEADER_INSET };
    let left_end = if layout.lead_end > 0.0 { layout.lead_end } else { style::HEADER_INSET };
    right_start - left_end
}

fn place(card_w: f32, lead: &[Action], edits: &[Action], window: &[Action]) -> StripLayout {
    let mut slots = Vec::new();
    let mut lead_end = 0.0;
    let mut x = style::HEADER_INSET;
    for &action in lead {
        slots.push(Slot { action, left: x, right: x + ACTION_SIZE });
        lead_end = x + ACTION_SIZE + GROUP_GAP;
        x += ACTION_SIZE + ACTION_GAP;
    }
    if edits.is_empty() && window.is_empty() {
        return StripLayout { slots, lead_end, ..StripLayout::default() };
    }
    let mut right = Vec::new();
    let mut x = card_w - style::HEADER_INSET;
    let mut place_group = |group: &[Action], x: &mut f32| {
        for &action in group.iter().rev() {
            right.push(Slot { action, left: *x - ACTION_SIZE, right: *x });
            *x -= ACTION_SIZE + ACTION_GAP;
        }
        // The gap after the last button of a group is not part of the strip.
        *x += ACTION_GAP;
    };
    place_group(window, &mut x);
    let divider = (!edits.is_empty() && !window.is_empty()).then(|| {
        x -= DIVIDER_GAP;
        let at = x;
        x -= DIVIDER_GAP;
        at
    });
    place_group(edits, &mut x);
    right.reverse();
    slots.extend(right);
    StripLayout { slots, divider, width: card_w - x, lead_end, overflow: Vec::new() }
}

impl StripLayout {
    /// The button under (x, y), in DIPs from the card's top-left corner.
    pub fn hit(&self, x: f32, y: f32) -> Option<Action> {
        let top = (style::HEADER_H - ACTION_SIZE) / 2.0;
        if !(top..top + ACTION_SIZE).contains(&y) {
            return None;
        }
        self.slots.iter().find(|slot| (slot.left..slot.right).contains(&x)).map(|slot| slot.action)
    }

    /// A button's square (left, top, right, bottom) in DIPs.
    pub fn bounds(&self, action: Action) -> Option<(f32, f32, f32, f32)> {
        let slot = self.slots.iter().find(|slot| slot.action == action)?;
        let top = (style::HEADER_H - ACTION_SIZE) / 2.0;
        Some((slot.left, top, slot.right, top + ACTION_SIZE))
    }

    /// The button after `current` in Tab order (before it with `back`); the first (or last) from None. With
    /// `content_stop` the content is a stop of its own (None), between the last button and the first: the index
    /// sheet's grid, which WinUI's GridView and the WAI-ARIA grid pattern make one Tab stop. Without it the buttons
    /// wrap.
    pub fn next_focus(&self, current: Option<Action>, back: bool, content_stop: bool) -> Option<Action> {
        let order: Vec<Action> = self.slots.iter().map(|slot| slot.action).collect();
        next_in(&order, current, back, content_stop)
    }
}

/// The stop after `current` in `order` (before it with `back`), the first (or last) from None, as
/// `StripLayout::next_focus` walks the buttons; with `content_stop`, None (the content) sits between the last stop
/// and the first, and without it the stops wrap. A `current` that isn't in `order` counts as None.
pub(crate) fn next_in<S: Copy + PartialEq>(order: &[S], current: Option<S>, back: bool, content_stop: bool) -> Option<S> {
    if order.is_empty() {
        return None;
    }
    let n = order.len();
    let at = current.and_then(|c| order.iter().position(|s| *s == c));
    let index = match (at, back) {
        (None, false) => 0,
        (None, true) => n - 1,
        (Some(i), false) if i + 1 == n && content_stop => return None,
        (Some(0), true) if content_stop => return None,
        (Some(i), false) => (i + 1) % n,
        (Some(i), true) => (i + n - 1) % n,
    };
    Some(order[index])
}

/// The strip's state: the actions it shows and how each button looks right now.
#[derive(Debug, Default)]
pub struct Strip {
    /// The host's set intersected with the file's.
    pub set: ActionSet,
    /// The card is kept on top: the pin shows it (`Action::Kept`), and the fold chevron sits after Open.
    pub kept: bool,
    /// A kept card is folded to its title row (`Card::toggle_fold`).
    pub folded: bool,
    /// The host's index sheet button for the subject: None without one, else whether the sheet is showing (its
    /// glyph is then in the accent color).
    pub index: Option<bool>,
    /// File info's flyout is open, so its button shows it as the index button shows its sheet (`lit`).
    pub info_open: bool,
    pub hover: Option<Action>,
    pub pressed: Option<Action>,
    /// The button the keyboard focus ring is on (a card that takes the keyboard).
    pub focus: Option<Action>,
    /// A job is running: the buttons are dimmed and take no press.
    pub busy: bool,
    /// The card has a save of its own to take back, so "⋯" shows to hold its Undo (`buttons`).
    pub undo: bool,
    /// Built before the process's encoder search answered (`encoders.rs`); rebuilt once it has.
    pub provisional: bool,
    glyphs: Option<IDWriteTextFormat>,
    fold_glyphs: Option<IDWriteTextFormat>,
}

impl Strip {
    pub fn shape(&self) -> Shape {
        Shape { set: self.set, kept: self.kept, folded: self.folded, undo: self.undo, index: self.index.is_some() }
    }

    pub fn layout(&self, card_w: f32) -> StripLayout {
        strip_layout(card_w, self.shape())
    }

    /// Whether `action`'s glyph is in the accent color, the toggled-on state (docs/design.md, the accent marks
    /// toggled-on states): a kept card's pin, the index sheet button while the sheet shows, and File info while its
    /// flyout is open.
    fn lit(&self, action: Action) -> bool {
        match action {
            Action::Kept => true,
            Action::Index => self.index == Some(true),
            Action::Info => self.info_open,
            _ => false,
        }
    }

    /// The glyph format is made on the first draw and again after a device change (`forget_device`).
    pub fn forget_device(&mut self) {
        self.glyphs = None;
        self.fold_glyphs = None;
    }

    /// The glyph format for `action`, made on first use.
    fn glyphs(&mut self, gfx: &Gfx, action: Action) -> Result<IDWriteTextFormat> {
        let fold = matches!(action, Action::Fold | Action::Unfold);
        let (cached, size) = if fold { (&mut self.fold_glyphs, FOLD_GLYPH_SIZE) } else { (&mut self.glyphs, GLYPH_SIZE) };
        if let Some(format) = cached {
            return Ok(format.clone());
        }
        let format = gfx.format(style::ICON_FONT, size, DWRITE_FONT_WEIGHT_NORMAL)?;
        // SAFETY: plain configuration of a format this function just made.
        unsafe {
            format.SetTextAlignment(DWRITE_TEXT_ALIGNMENT_CENTER)?;
            format.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_CENTER)?;
        }
        *cached = Some(format.clone());
        Ok(format)
    }

    /// Draws the strip on a card `w` DIPs wide at the context's current transform.
    pub fn draw(&mut self, gfx: &Gfx, dc: &ID2D1DeviceContext, w: f32) -> Result<()> {
        let layout = self.layout(w);
        if layout.slots.is_empty() {
            return Ok(());
        }
        let radius = sill::shape::CONTROL_RADIUS;
        for slot in &layout.slots {
            let Some((left, top, right, bottom)) = layout.bounds(slot.action) else { continue };
            // On whole pixels, so the hover fill and the focus ring leave an even gap (`sill::shape::snap_rect`).
            let square = peep_viewer::snapped(dc, rect(left, top, right, bottom));
            // The kept pin only says so: no hover or press fill, as there is nothing to press.
            let live = !self.busy && slot.action != Action::Kept;
            let hovered = self.hover == Some(slot.action) && live;
            let pressed = self.pressed == Some(slot.action) && live;
            if hovered || pressed {
                let fill = style::rgba(0xFFFFFF, if pressed { PRESSED_FILL } else { HOVER_FILL });
                let tile = D2D1_ROUNDED_RECT { rect: square, radiusX: radius, radiusY: radius };
                // SAFETY: a plain fill on the open drawing session's context.
                unsafe { dc.FillRoundedRectangle(&tile, &peep_viewer::brush(dc, fill)?) };
            }
            let ink = if self.lit(slot.action) {
                style::accent()
            } else if self.busy {
                // A job is running: every button is disabled.
                style::TEXT_DISABLED
            } else if hovered || pressed || self.focus == Some(slot.action) {
                style::TEXT
            } else {
                style::TEXT_DIM
            };
            let format = self.glyphs(gfx, slot.action)?;
            peep_viewer::draw_text(dc, slot.action.glyph(), &format, square, ink)?;
            if self.focus == Some(slot.action) {
                draw_focus_ring(dc, square, sill::shape::RingPlace::Outside)?;
            }
        }
        if let Some(x) = layout.divider {
            let top = (style::HEADER_H - DIVIDER_H) / 2.0;
            // SAFETY: a plain fill on the open drawing session's context.
            unsafe { dc.FillRectangle(&rect(x, top, x + 1.0, top + DIVIDER_H), &peep_viewer::brush(dc, style::HAIRLINE)?) };
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn subject(name: &str) -> Subject {
        Subject::file(&PathBuf::from(format!(r"C:\pictures\{name}")))
    }

    #[test]
    fn a_jpeg_gets_every_action_and_a_gif_keeps_its_animation() {
        let jpeg = for_subject(&subject("photo.JPG"), Kind::Image, ActionSet::FILE, |_| true);
        for action in
            [Action::Rotate, Action::Markup, Action::More, Action::Convert, Action::CopyText, Action::KeepOnTop, Action::Open]
        {
            assert!(jpeg.has(action), "{action:?}");
        }
        let gif = for_subject(&subject("loop.gif"), Kind::Image, ActionSet::FILE, |_| true);
        assert!(!gif.has(Action::Rotate) && gif.has(Action::Markup) && gif.has(Action::CopyText));
        let pdf = for_subject(&subject("paper.pdf"), Kind::Pdf, ActionSet::FILE, |_| true);
        assert!(pdf.has(Action::Markup) && !pdf.has(Action::Rotate) && !pdf.has(Action::CopyText));
    }

    #[test]
    fn tooltips_name_a_key_only_where_the_card_takes_the_keyboard() {
        assert_eq!(Action::Rotate.tooltip(true), "Rotate (Ctrl+R, Shift for the other way)");
        assert_eq!(Action::Info.tooltip(true), "File info (I)");
        assert_eq!(Action::Index.tooltip(true), "Index sheet (G)");
        assert_eq!(Action::Close.tooltip(true), "Close (Esc)");
        assert_eq!(Action::Open.tooltip(true), "Open (Enter)");
        assert_eq!(Action::Rotate.tooltip(false), "Rotate (Shift for the other way)");
        for action in [Action::Info, Action::Index, Action::Markup, Action::Fold, Action::Close, Action::Open] {
            assert_eq!(action.tooltip(false), action.label(), "{action:?}");
        }
        assert_eq!(Action::Markup.tooltip(true), Action::Markup.label());
    }

    #[test]
    fn text_clips_and_documents_keep_only_what_applies() {
        let clip = for_subject(&Subject { name: "Text".into(), ..Subject::default() }, Kind::Text, ActionSet::FILE, |_| true);
        assert_eq!(clip, ActionSet::of(&[Action::KeepOnTop]));
        let pdf = for_subject(&subject("paper.pdf"), Kind::Pdf, ActionSet::FILE, |_| true);
        assert_eq!(pdf, ActionSet::of(&[Action::KeepOnTop, Action::Open, Action::Info, Action::Markup]));
        assert!(!pdf.has(Action::More));
        // A video converts only when its codec is here.
        let video = for_subject(&subject("clip.mp4"), Kind::Media, ActionSet::FILE, |_| false);
        assert!(!video.has(Action::Convert) && video.has(Action::Open));
    }

    #[test]
    fn trim_takes_mp4_videos_wav_always_and_compressed_audio_with_the_tools() {
        let video = for_subject(&subject("clip.MP4"), Kind::Media, ActionSet::FILE, |_| false);
        assert!(video.has(Action::Trim) && !video.has(Action::Rotate) && !video.has(Action::Markup));
        let webm = for_subject(&subject("clip.webm"), Kind::Media, ActionSet::FILE, |_| true);
        assert!(!webm.has(Action::Trim));
        assert!(for_subject(&subject("take.wav"), Kind::Media, ActionSet::FILE, |_| false).has(Action::Trim));
        assert!(!for_subject(&subject("song.mp3"), Kind::Media, ActionSet::FILE, |_| false).has(Action::Trim));
        assert!(for_subject(&subject("song.mp3"), Kind::Media, ActionSet::FILE, |_| true).has(Action::Trim));
        // A file that failed to preview isn't media, and a host without Trim never shows it.
        assert!(!for_subject(&subject("clip.mp4"), Kind::Other, ActionSet::FILE, |_| true).has(Action::Trim));
        let host = ActionSet::of(&[Action::Open]);
        assert!(!for_subject(&subject("clip.mp4"), Kind::Media, host, |_| true).has(Action::Trim));
    }

    #[test]
    fn the_host_set_narrows_the_files_set() {
        let stash = ActionSet::of(&[Action::Open, Action::KeepOnTop, Action::Convert, Action::CopyText]);
        let shown = for_subject(&subject("photo.png"), Kind::Image, stash, |_| true);
        assert!(!shown.has(Action::Rotate) && !shown.has(Action::Markup) && shown.has(Action::More));
        // A host without Convert never asks about codecs.
        let window = ActionSet::of(&[Action::Open, Action::KeepOnTop]);
        let shown = for_subject(&subject("photo.png"), Kind::Image, window, |_| panic!("asked about a codec"));
        assert_eq!(shown, window);
    }

    #[test]
    fn the_strip_ends_at_the_inset_with_a_divider_between_the_groups() {
        let shape = |set| Shape { set, ..Shape::default() };
        let layout = strip_layout(800.0, shape(ActionSet::FILE));
        let actions: Vec<Action> = layout.slots.iter().map(|s| s.action).collect();
        assert_eq!(
            actions,
            [
                Action::KeepOnTop,
                Action::Open,
                Action::Rotate,
                Action::Markup,
                Action::Trim,
                Action::More,
                Action::Info,
                Action::Close
            ]
        );
        // Pin in the far-left corner, X in the far-right one.
        assert_eq!(layout.slots[0].left, style::HEADER_INSET);
        assert_eq!(layout.slots.last().unwrap().right, 800.0 - style::HEADER_INSET);
        assert_eq!(layout.lead_end, layout.slots[1].right + GROUP_GAP);
        let divider = layout.divider.unwrap();
        assert!(layout.slots[5].right < divider && divider < layout.slots[6].left);
        assert!((layout.width - (800.0 - layout.slots[2].left)).abs() < 1e-3);
        assert!(layout.overflow.is_empty());
    }

    #[test]
    fn a_narrow_card_moves_content_tools_into_more_before_the_name_is_squeezed() {
        let shape = Shape { set: ActionSet::FILE, kept: true, index: true, ..Shape::default() };
        let wide = strip_layout(800.0, shape);
        assert!(wide.overflow.is_empty() && name_room(800.0, &wide) >= NAME_MIN_W);
        // A small kept card, like the deck journey's second card.
        let narrow = strip_layout(360.0, shape);
        assert!(name_room(360.0, &narrow) >= NAME_MIN_W, "room {}", name_room(360.0, &narrow));
        assert_eq!(narrow.overflow[0], Action::Trim);
        assert!(narrow.overflow.contains(&Action::Markup));
        let shown: Vec<Action> = narrow.slots.iter().map(|s| s.action).collect();
        for action in [Action::Kept, Action::Fold, Action::More, Action::Info, Action::Close] {
            assert!(shown.contains(&action), "{action:?} stays");
        }
        // Nothing left to move: the pin, Fold, "⋯", File info, and Close stay even when the name can't get its room.
        let tiny = strip_layout(200.0, shape);
        assert_eq!(tiny.overflow, OVERFLOW_ORDER);
    }

    #[test]
    fn a_kept_card_keeps_x_in_its_corner() {
        let normal = strip_layout(800.0, Shape { set: ActionSet::FILE, index: true, ..Shape::default() });
        let kept = strip_layout(800.0, Shape { set: ActionSet::FILE, kept: true, index: true, ..Shape::default() });
        let actions = |layout: &StripLayout| layout.slots.iter().map(|s| s.action).collect::<Vec<_>>();
        assert_eq!(actions(&normal)[..3], [Action::KeepOnTop, Action::Open, Action::Index]);
        assert_eq!(actions(&kept)[..4], [Action::Kept, Action::Fold, Action::Open, Action::Index]);
        let folded = strip_layout(800.0, Shape { set: ActionSet::FILE, kept: true, folded: true, ..Shape::default() });
        assert_eq!(actions(&folded)[..3], [Action::Kept, Action::Unfold, Action::Open]);
        assert_eq!(kept.slots.last().unwrap().action, Action::Close);
        assert_eq!(kept.width, normal.width);
    }

    #[test]
    fn one_group_alone_has_no_divider_and_no_set_has_no_strip() {
        let window = strip_layout(600.0, Shape { set: ActionSet::of(&[Action::KeepOnTop, Action::Open]), ..Shape::default() });
        assert_eq!(window.divider, None);
        // Pin and Open at the left, X at the right.
        assert_eq!(window.slots.len(), 3);
        assert_eq!(strip_layout(600.0, Shape::default()), StripLayout::default());
    }

    #[test]
    fn hits_land_on_buttons_and_tab_wraps_both_ways() {
        let layout = strip_layout(800.0, Shape { set: ActionSet::FILE, ..Shape::default() });
        let (left, top, _, _) = layout.bounds(Action::Open).unwrap();
        assert_eq!(layout.hit(left + 1.0, top + 1.0), Some(Action::Open));
        assert_eq!(layout.hit(left + 1.0, top - 1.0), None);
        assert_eq!(layout.hit(layout.divider.unwrap(), style::HEADER_H / 2.0), None);
        // Tab runs left to right: Pin first, X last.
        assert_eq!(layout.next_focus(None, false, false), Some(Action::KeepOnTop));
        assert_eq!(layout.next_focus(None, true, false), Some(Action::Close));
        assert_eq!(layout.next_focus(Some(Action::Close), false, false), Some(Action::KeepOnTop));
        assert_eq!(layout.next_focus(Some(Action::KeepOnTop), true, false), Some(Action::Close));
    }

    #[test]
    fn the_index_sheet_grid_is_a_tab_stop_between_the_last_button_and_the_first() {
        let layout = strip_layout(800.0, Shape { set: ActionSet::FILE, index: true, ..Shape::default() });
        assert_eq!(layout.next_focus(None, false, true), Some(Action::KeepOnTop));
        assert_eq!(layout.next_focus(Some(Action::Close), false, true), None);
        assert_eq!(layout.next_focus(Some(Action::KeepOnTop), true, true), None);
        assert_eq!(layout.next_focus(None, true, true), Some(Action::Close));
    }
}
