//! What the card shows and where everything sits: plain values and arithmetic with no Windows calls,
//! so the layout is unit-tested. `card.rs` measures text, asks for a `Layout`, and paints it.

// Glimpse's card.rs constants. Its thumbnail is 120 to 300 DIPs wide inside PADDING; Flip's text
// fills the same box, so the card is never narrower or wider than a Glimpse card.
pub const THUMB_MAX_W: f64 = 300.0;
pub const THUMB_MIN_W: f64 = 120.0;
pub const PADDING: f64 = 4.0;
pub const BUTTON: f64 = 30.0;
pub const BUTTON_INSET: f64 = 6.0;
pub const BUTTON_IDLE: f64 = 0.82;
/// A disabled Undo keeps its slot, so the layout never changes, at the suite's disabled-text opacity (WinUI's
/// `TextFillColorDisabled`, about 36%; `docs/design.md`, Button states).
pub const BUTTON_DISABLED: f64 = sill::button::TEXT_FILL_DISABLED_OPACITY;
/// Glimpse's buttons sit PADDING + BUTTON_INSET from the card edge; text takes the same inset.
pub const TEXT_INSET_DIP: f32 = (PADDING + BUTTON_INSET) as f32;
/// The Undo and Cancel buttons are as wide as two Glimpse buttons, its "Copy text" and "Open folder" pair.
pub const UNDO_BUTTON_SPAN: f64 = 2.0;
/// "Undo all" is a longer word, so its header button is half a Glimpse button wider.
pub const UNDO_ALL_SPAN: f64 = 2.5;
/// A batch of 2 to this many files gets a row per file; larger batches show only the summary line.
pub const MAX_ROWS: usize = 5;
pub const MIN_ROW_FILES: usize = 2;
/// Space between the header and the first row, and between rows.
const ROW_GAP_DIP: f64 = 6.0;
const ROW_SPACING_DIP: f64 = 2.0;
/// One sweep of the indeterminate bar, and the sweeping segment's share of the track.
pub const SWEEP_PERIOD_S: f64 = 1.4;
pub const SWEEP_SEGMENT: f64 = 0.3;

/// The reserved action slot shows Cancel during conversion and Undo afterward (disabled while
/// restoring or when nothing can be undone), so the card never widens or narrows under the
/// pointer when Undo becomes available or is clicked. Only a card that can never offer Undo omits it.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum UndoButton {
    Absent,
    Disabled,
    Ready,
    Cancel,
    Canceling,
}

/// The word a button shows, and how many Glimpse buttons wide it is.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Label {
    Undo,
    UndoAll,
    Cancel,
    /// The About card's buttons (`about.rs`).
    Open,
    Copy,
    /// Copy's label for `about::COPIED_FOR` after a copy, where the pointer and eye already are (chosen
    /// after a hand check, 2026-11-23: the gray detail line's "Copied" was barely visible).
    Copied,
    Clear,
    /// The About card's Settings row: opens `settings.json` (`settings.rs`).
    Edit,
}

impl Label {
    pub fn text(self) -> &'static str {
        match self {
            Label::Undo => "Undo",
            Label::UndoAll => "Undo all",
            Label::Cancel => "Cancel",
            Label::Open => "Open",
            Label::Copy => "Copy",
            Label::Copied => "Copied",
            Label::Clear => "Clear",
            Label::Edit => "Edit",
        }
    }
    /// What the button does, shown after the hover delay: the word itself, or the full action for the About
    /// card's one-word buttons ("Open log", the suite's About item names in `sill::about`).
    pub fn tooltip(self) -> &'static str {
        match self {
            Label::Open => sill::about::OPEN_LOG,
            Label::Copy | Label::Copied => sill::about::COPY_DIAGNOSTICS,
            Label::Clear => "Clear undo history",
            // The About card's Settings button: the suite's name for opening the settings file.
            Label::Edit => sill::about::EDIT_SETTINGS,
            other => other.text(),
        }
    }
    pub fn span(self) -> f64 {
        match self {
            Label::UndoAll => UNDO_ALL_SPAN,
            _ => UNDO_BUTTON_SPAN,
        }
    }
}

impl UndoButton {
    pub fn has_slot(self) -> bool {
        self != UndoButton::Absent
    }

    /// Painted opacity. Ready is always visible, like a snackbar or Mail's Undo Send, since Undo is the
    /// card's only action and the card times out; it brightens to full under the pointer.
    pub fn opacity(self, hover: f64) -> f32 {
        (match self {
            UndoButton::Absent => 0.0,
            UndoButton::Disabled | UndoButton::Canceling => BUTTON_DISABLED,
            UndoButton::Ready | UndoButton::Cancel => {
                BUTTON_IDLE + (1.0 - BUTTON_IDLE) * hover.clamp(0.0, 1.0)
            }
        }) as f32
    }

    /// The header button's word: "Undo all" once the card has per-file rows.
    pub fn label(self, rows: bool) -> Label {
        match self {
            Self::Cancel | Self::Canceling => Label::Cancel,
            _ if rows => Label::UndoAll,
            _ => Label::Undo,
        }
    }

    /// Ready Undo and Cancel take clicks and show tooltips; a disabled slot is part of the card body.
    pub fn takes_clicks(self) -> bool {
        matches!(self, Self::Ready | Self::Cancel)
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Hit {
    Body,
    /// The header's Undo, or "Undo all" on a card with rows.
    Undo,
    Cancel,
    /// The button of the row at this index: Undo on a conversion card, the row's action on the About card.
    Row(usize),
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Area {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}

impl Area {
    pub fn contains(&self, x: i32, y: i32) -> bool {
        x >= self.x && y >= self.y && x < self.x + self.w && y < self.y + self.h
    }
}

/// Where a click lands: the clickable buttons over the card body.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Targets {
    pub body: Area,
    pub buttons: Vec<(Area, Hit)>,
}

impl Targets {
    pub fn hit(&self, (x, y): (i32, i32)) -> Option<Hit> {
        if !self.body.contains(x, y) {
            return None;
        }
        Some(
            self.buttons
                .iter()
                .find(|(area, _)| area.contains(x, y))
                .map_or(Hit::Body, |(_, hit)| *hit),
        )
    }
    pub fn area_of(&self, hit: Hit) -> Option<Area> {
        self.buttons
            .iter()
            .find(|(_, h)| *h == hit)
            .map(|(a, _)| *a)
    }
}

#[derive(Clone, PartialEq, Debug)]
pub enum Progress {
    /// No bar: no job has run, or the last one didn't do all its work.
    None,
    /// No bar once its finish has played (`track_finish`): the last job did everything it was asked to.
    Complete,
    /// Work is running but nothing is measured yet: a segment sweeps along the track.
    Indeterminate,
    Measured(f64),
}

/// The second line of a row.
#[derive(Clone, PartialEq, Debug)]
pub enum RowDetail {
    Blank,
    /// A thin measured bar in place of text.
    Progress(f64),
    Text(String),
}

#[derive(Clone, PartialEq, Debug)]
pub struct RowView {
    /// "a.png → a.webp".
    pub name: String,
    pub detail: RowDetail,
    /// The row button's state.
    pub undo: UndoButton,
    /// The row button's word: Undo on a conversion card.
    pub label: Label,
}

/// Everything one card state shows. `rows` is empty for a single file, or past `MAX_ROWS` files.
#[derive(Clone, PartialEq, Debug)]
pub struct View {
    pub title: String,
    pub line: String,
    pub progress: Progress,
    pub busy: bool,
    /// A failure card stays up until dismissed, since a timeout would hide the failure.
    pub sticky: bool,
    pub action: UndoButton,
    pub rows: Vec<RowView>,
}

impl View {
    /// A card with nothing on it, which only sizes the window before the first real state arrives.
    pub fn empty() -> View {
        View {
            title: String::new(),
            line: String::new(),
            progress: Progress::None,
            busy: false,
            sticky: false,
            action: UndoButton::Absent,
            rows: Vec::new(),
        }
    }
}

/// Measured text, in pixels: the header's two lines, a row's two lines, and each row's wider line.
#[derive(Clone, Debug, Default)]
pub struct Metrics {
    pub title_w: f32,
    pub title_h: f32,
    pub line_w: f32,
    pub line_h: f32,
    pub name_h: f32,
    pub detail_h: f32,
    pub row_w: Vec<f32>,
    /// The width the card already shows at, 0 before it shows. A shown card never narrows: a state with
    /// shorter text (Copy's "Copied" on the About card, hand check, 2026-11-23) would pull its left
    /// edge in under the pointer (`docs/design.md`, Cohesion rule 2).
    pub keep_w: f32,
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub struct ButtonSpec {
    pub hit: Hit,
    pub area: Area,
    pub state: UndoButton,
    pub label: Label,
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub struct RowLayout {
    /// Top of the row's two text lines, and the right edge their text trims at.
    pub text_top: f32,
    pub text_right: f32,
}

#[derive(Clone, PartialEq, Debug)]
pub struct Layout {
    pub w: i32,
    pub h: i32,
    pub inset: f32,
    /// Top of the title; the detail line follows it.
    pub header_top: f32,
    /// Right edge the header's text trims at.
    pub header_right: f32,
    pub rows: Vec<RowLayout>,
    pub buttons: Vec<ButtonSpec>,
}

impl Layout {
    pub fn targets(&self) -> Targets {
        Targets {
            body: Area {
                x: 0,
                y: 0,
                w: self.w,
                h: self.h,
            },
            buttons: self
                .buttons
                .iter()
                .filter(|b| b.state.takes_clicks())
                .map(|b| (b.area, b.hit))
                .collect(),
        }
    }
}

fn area(x: f32, y: f32, w: f32, h: f32) -> Area {
    Area {
        x: x as i32,
        y: y as i32,
        w: w as i32,
        h: h as i32,
    }
}

/// The card's size and the place of every line and button for `view`, whose text measures `m`, at `scale`.
/// The width is the widest text (plus the button's width and gap where a line has one) plus Glimpse's inset on
/// both sides, within Glimpse's card width range. The header is the taller of its two lines and its button;
/// each row is the taller of its two lines and its button, and every row is the same height so a row changing
/// from progress to a result never resizes the card.
pub fn layout(view: &View, m: &Metrics, scale: f64) -> Layout {
    let inset = (f64::from(TEXT_INSET_DIP) * scale).round() as f32;
    let button = (BUTTON * scale).round() as f32;
    let header_label = view.action.label(!view.rows.is_empty());
    let header_slot = view.action.has_slot();
    let header_button_w = header_label.span() as f32 * button;
    let header_beside = if header_slot {
        header_button_w + inset
    } else {
        0.0
    };
    let row_slot = view.rows.iter().any(|r| r.undo.has_slot());
    let row_button_w = view
        .rows
        .iter()
        .filter(|r| r.undo.has_slot())
        .fold(0.0f32, |w, r| w.max(r.label.span() as f32 * button));
    let row_beside = if row_slot { row_button_w + inset } else { 0.0 };

    let header_text_h = (m.title_h + m.line_h).ceil();
    let header_h = header_text_h.max(if header_slot { button } else { 0.0 });
    let row_text_h = (m.name_h + m.detail_h).ceil();
    let row_h = row_text_h.max(if row_slot { button } else { 0.0 });
    let rows = view.rows.len() as f32;
    let rows_h = if view.rows.is_empty() {
        0.0
    } else {
        (ROW_GAP_DIP * scale).round() as f32
            + rows * row_h
            + (rows - 1.0) * (ROW_SPACING_DIP * scale).round() as f32
    };

    let header_w = m.title_w.max(m.line_w).ceil() + header_beside;
    let rows_w = m
        .row_w
        .iter()
        .fold(0.0f32, |a, w| a.max(w.ceil() + row_beside));
    let (min_w, max_w) = (
        ((THUMB_MIN_W + 2.0 * PADDING) * scale) as f32,
        ((THUMB_MAX_W + 2.0 * PADDING) * scale) as f32,
    );
    let w = (header_w.max(rows_w) + 2.0 * inset)
        .max(m.keep_w)
        .clamp(min_w, max_w)
        .round();
    let h = (header_h + rows_h + 2.0 * inset).round();

    let mut buttons = Vec::new();
    if header_slot {
        buttons.push(ButtonSpec {
            hit: if view.action == UndoButton::Cancel {
                Hit::Cancel
            } else {
                Hit::Undo
            },
            area: area(
                w - inset - header_button_w,
                inset + ((header_h - button) / 2.0).round(),
                header_button_w,
                button,
            ),
            state: view.action,
            label: header_label,
        });
    }
    let spacing = (ROW_SPACING_DIP * scale).round() as f32;
    let first_row = inset + header_h + (ROW_GAP_DIP * scale).round() as f32;
    let mut row_layouts = Vec::new();
    for (i, row) in view.rows.iter().enumerate() {
        let top = first_row + i as f32 * (row_h + spacing);
        row_layouts.push(RowLayout {
            text_top: top + ((row_h - row_text_h) / 2.0).round(),
            text_right: w - inset - row_beside,
        });
        if row.undo.has_slot() {
            buttons.push(ButtonSpec {
                hit: Hit::Row(i),
                area: area(
                    w - inset - row_button_w,
                    top + ((row_h - button) / 2.0).round(),
                    row_button_w,
                    button,
                ),
                state: row.undo,
                label: row.label,
            });
        }
    }
    Layout {
        w: w as i32,
        h: h as i32,
        inset,
        header_top: inset + ((header_h - header_text_h) / 2.0).round(),
        header_right: w - inset - header_beside,
        rows: row_layouts,
        buttons,
    }
}

/// Where the sweeping segment's left edge is `seconds` into the indeterminate bar, for a track `track_w` wide
/// and a segment `segment_w` wide: it enters from the left, crosses with an ease in and out, and leaves right.
pub fn sweep_offset(seconds: f64, track_w: f64, segment_w: f64) -> f64 {
    let t = (seconds / SWEEP_PERIOD_S).fract();
    let eased = t * t * (3.0 - 2.0 * t);
    -segment_w + (track_w + segment_w) * eased
}

#[cfg(test)]
mod tests {
    use super::*;

    const INSET: i32 = TEXT_INSET_DIP as i32;
    const TEXT_H: f32 = 35.0; // a title and a detail line at 100% scale, about.

    fn metrics(text_w: f32) -> Metrics {
        Metrics {
            title_w: text_w,
            title_h: 20.0,
            line_w: text_w / 2.0,
            line_h: TEXT_H - 20.0,
            name_h: 16.0,
            detail_h: 15.0,
            row_w: Vec::new(),
            keep_w: 0.0,
        }
    }
    fn plain(action: UndoButton) -> View {
        View {
            title: String::new(),
            line: String::new(),
            progress: Progress::None,
            busy: false,
            sticky: false,
            action,
            rows: Vec::new(),
        }
    }
    fn row(undo: UndoButton) -> RowView {
        RowView {
            name: "a.png → a.webp".into(),
            detail: RowDetail::Blank,
            undo,
            label: Label::Undo,
        }
    }
    fn with_rows(n: usize, undo: UndoButton) -> (View, Metrics) {
        let mut view = plain(UndoButton::Ready);
        view.rows = (0..n).map(|_| row(undo)).collect();
        let mut m = metrics(100.0);
        m.row_w = vec![120.0; n];
        (view, m)
    }

    #[test]
    fn card_is_text_plus_inset_within_glimpse_width() {
        let l = layout(&plain(UndoButton::Absent), &metrics(150.0), 1.0);
        assert_eq!((l.w, l.h), (150 + 2 * INSET, 35 + 2 * INSET));
    }

    #[test]
    fn card_width_is_limited_to_glimpse_range() {
        let narrow = layout(&plain(UndoButton::Absent), &metrics(10.0), 1.0).w;
        let wide = layout(&plain(UndoButton::Absent), &metrics(5000.0), 1.0).w;
        assert_eq!(narrow, (THUMB_MIN_W + 2.0 * PADDING) as i32);
        assert_eq!(wide, (THUMB_MAX_W + 2.0 * PADDING) as i32);
    }

    #[test]
    fn a_shown_card_keeps_its_width_when_its_text_gets_shorter() {
        let wide = layout(&plain(UndoButton::Absent), &metrics(250.0), 1.0).w;
        let mut shorter = metrics(150.0);
        shorter.keep_w = wide as f32;
        assert_eq!(layout(&plain(UndoButton::Absent), &shorter, 1.0).w, wide);
        // Longer text still widens it.
        let mut longer = metrics(280.0);
        longer.keep_w = wide as f32;
        assert!(layout(&plain(UndoButton::Absent), &longer, 1.0).w > wide);
    }

    #[test]
    fn undo_adds_its_button_and_never_shrinks_the_card_below_it() {
        let plain_w = layout(&plain(UndoButton::Absent), &metrics(150.0), 1.0).w;
        let undo = layout(&plain(UndoButton::Ready), &metrics(150.0), 1.0);
        assert_eq!(undo.w - plain_w, 2 * BUTTON as i32 + INSET);
        assert_eq!(undo.h, 35 + 2 * INSET);
        let mut one_line = metrics(100.0);
        one_line.title_h = 19.0;
        one_line.line_h = 0.0;
        let l = layout(&plain(UndoButton::Ready), &one_line, 1.0);
        assert_eq!(l.h, BUTTON as i32 + 2 * INSET);
    }

    #[test]
    fn card_scales_with_dpi() {
        // The 10 DIP inset rounds to 13 px at 125%.
        let l = layout(&plain(UndoButton::Absent), &metrics(150.0), 1.25);
        assert_eq!((l.w, l.h), (150 + 26, 35 + 26));
    }

    #[test]
    fn cancel_and_ready_slots_are_the_same_size() {
        let cancel = layout(&plain(UndoButton::Cancel), &metrics(150.0), 1.0);
        let ready = layout(&plain(UndoButton::Ready), &metrics(150.0), 1.0);
        assert_eq!((cancel.w, cancel.h), (ready.w, ready.h));
        assert_eq!(cancel.buttons[0].area, ready.buttons[0].area);
    }

    #[test]
    fn only_a_ready_undo_takes_clicks_but_every_slot_keeps_its_space() {
        assert!(UndoButton::Cancel.takes_clicks() && UndoButton::Ready.takes_clicks());
        assert!(!UndoButton::Canceling.takes_clicks());
        assert!(!UndoButton::Absent.takes_clicks() && !UndoButton::Disabled.takes_clicks());
        assert_eq!(
            UndoButton::Cancel.opacity(0.0),
            UndoButton::Ready.opacity(0.0)
        );
        assert!(!UndoButton::Absent.has_slot());
        assert!(UndoButton::Disabled.has_slot() && UndoButton::Ready.has_slot());
        assert!(UndoButton::Disabled.opacity(1.0) < UndoButton::Ready.opacity(0.0));
        assert!(UndoButton::Ready.opacity(0.0) < UndoButton::Ready.opacity(1.0));
    }

    #[test]
    fn a_disabled_slot_is_painted_but_not_clickable() {
        let l = layout(&plain(UndoButton::Disabled), &metrics(150.0), 1.0);
        assert_eq!(l.buttons.len(), 1);
        assert!(l.targets().buttons.is_empty());
    }

    #[test]
    fn rows_stack_below_the_header_inside_the_card() {
        let (view, m) = with_rows(3, UndoButton::Ready);
        let l = layout(&view, &m, 1.0);
        let header_only = layout(&plain(UndoButton::Ready), &m, 1.0);
        assert!(l.h > header_only.h);
        assert_eq!(l.rows.len(), 3);
        // Header button plus one per row; "Undo all" is the wider one, and the rows' buttons share a size.
        assert_eq!(l.buttons.len(), 4);
        assert_eq!(l.buttons[0].label, Label::UndoAll);
        assert_eq!(l.buttons[0].area.w, (UNDO_ALL_SPAN * BUTTON) as i32);
        let mut previous_bottom = l.buttons[0].area.y + l.buttons[0].area.h;
        for (i, b) in l.buttons[1..].iter().enumerate() {
            assert_eq!(b.hit, Hit::Row(i));
            assert_eq!(b.label, Label::Undo);
            assert_eq!(b.area.w, (UNDO_BUTTON_SPAN * BUTTON) as i32);
            assert_eq!(b.area.h, BUTTON as i32);
            assert!(b.area.y >= previous_bottom, "rows don't overlap");
            assert!(b.area.y + b.area.h + INSET <= l.h, "row {i} fits the card");
            previous_bottom = b.area.y + b.area.h;
        }
        // Every button lies inside the card and clicks resolve to it.
        let t = l.targets();
        for (a, hit) in &t.buttons {
            assert_eq!(t.hit((a.x + 1, a.y + 1)), Some(*hit));
        }
        assert_eq!(t.hit((0, 0)), Some(Hit::Body));
        assert_eq!(t.hit((-1, 0)), None);
    }

    #[test]
    fn row_height_is_the_same_whatever_a_row_shows() {
        // A restoring row has a disabled button and a finished one none; the card must not resize.
        let (ready, m) = with_rows(2, UndoButton::Ready);
        let mut disabled = ready.clone();
        disabled.rows[0].undo = UndoButton::Disabled;
        assert_eq!(layout(&ready, &m, 1.0).h, layout(&disabled, &m, 1.0).h);
    }

    #[test]
    fn rows_without_buttons_are_as_tall_as_their_text() {
        let (mut view, m) = with_rows(2, UndoButton::Absent);
        view.action = UndoButton::Absent;
        let l = layout(&view, &m, 1.0);
        assert!(l.buttons.is_empty());
        assert_eq!(l.rows[0].text_right, (l.w - INSET) as f32);
    }

    #[test]
    fn five_rows_fit_a_small_screen() {
        let (view, m) = with_rows(MAX_ROWS, UndoButton::Ready);
        let l = layout(&view, &m, 1.0);
        assert!(l.h < 280, "five rows stay under 280 px at 100%: {}", l.h);
    }

    #[test]
    fn the_sweep_crosses_the_track_and_repeats() {
        let (track, segment) = (200.0, 60.0);
        assert_eq!(sweep_offset(0.0, track, segment), -segment);
        let middle = sweep_offset(SWEEP_PERIOD_S / 2.0, track, segment);
        assert!((middle - (track - segment) / 2.0).abs() < 1e-9);
        assert!(sweep_offset(SWEEP_PERIOD_S * 0.999, track, segment) > track - 2.0);
        let (later, first) = (
            sweep_offset(SWEEP_PERIOD_S * 3.25, track, segment),
            sweep_offset(SWEEP_PERIOD_S * 0.25, track, segment),
        );
        assert!((later - first).abs() < 1e-6);
    }
}
