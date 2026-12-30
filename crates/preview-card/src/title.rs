//! The card's title row: the file's icon and name centered on the card with its facts after them, a notice slot on
//! the left ("Copying", "Couldn't drag"), and a slot on the right for the counter ("2 of 5"). A success the card
//! can't show ("Copied") passes as a tip under the name (`flash.rs`). A long name is cut in the middle to the room
//! the strip and any showing notice or counter leave it. A file that can be dragged out has grip dots beside its
//! icon. The action strip's buttons stand at both ends (Keep
//! on top and Open at the left, the edits, File info, and Close at the right, `actions.rs`), and the row keeps clear
//! of them. A save says nothing here: its result shows on the card, and its Undo is the first item of the "⋯" menu
//! (`docs/actions.md`, Undo). `header` is the pure layout; `TitleRow` holds the text and draws it.

use peep_viewer::{Gfx, rect, style};
use std::path::{Path, PathBuf};
use windows::{
    Win32::Graphics::{
        Direct2D::{D2D1_ELLIPSE, D2D1_INTERPOLATION_MODE_HIGH_QUALITY_CUBIC, ID2D1Bitmap1, ID2D1DeviceContext},
        DirectWrite::{
            DWRITE_FONT_WEIGHT_NORMAL, DWRITE_FONT_WEIGHT_SEMI_BOLD, DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
            DWRITE_TEXT_ALIGNMENT_TRAILING, DWRITE_TEXT_METRICS, DWRITE_TRIMMING, DWRITE_TRIMMING_GRANULARITY_CHARACTER,
            DWRITE_WORD_WRAPPING_NO_WRAP, IDWriteTextFormat,
        },
    },
    core::Result,
};
use windows_numerics::Vector2;

/// Room to lay a name out on one line without trimming it, in DIPs.
const MEASURE_W: f32 = 10_000.0;
/// Slack added to a measured name so rounding can't trim its last letter.
const NAME_SLACK: f32 = 1.0;
/// The grip beside a draggable file's icon, the usual sign that a thing can be dragged: `GRIP_COLUMNS` by
/// `GRIP_ROWS` dots, each `GRIP_DOT` DIPs across and `GRIP_PITCH` from the next, ending `GRIP_GAP` left of the icon.
/// Small and faint (`GRIP_ALPHA` of the dim text color) so the row still reads as icon and name.
const GRIP_COLUMNS: u8 = 2;
const GRIP_ROWS: u8 = 3;
const GRIP_DOT: f32 = 2.0;
const GRIP_PITCH: f32 = 4.0;
const GRIP_GAP: f32 = 4.0;
const GRIP_ALPHA: f32 = 0.6;
/// The grip's width, and how far its left edge is from the icon's.
const GRIP_W: f32 = (GRIP_COLUMNS - 1) as f32 * GRIP_PITCH + GRIP_DOT;
const GRIP_REACH: f32 = GRIP_W + GRIP_GAP;
/// The width of each side slot of the title row: the counter's on the right, the notice's on the left. The name
/// sits between them.
pub fn header_side(card_w: f32) -> f32 {
    style::HEADER_SIDE.max(style::HEADER_NOTICE_W).min(card_w / style::HEADER_REGION_COUNT)
}

/// The notice slot's width on a card with an action strip: the strip takes the right end, so the left slot shrinks
/// to the counter's old width and the notice runs on to the icon when it needs to (`TitleRow::draw`).
fn notice_side(card_w: f32) -> f32 {
    style::HEADER_SIDE.min(card_w / style::HEADER_REGION_COUNT)
}

/// What else the title row shows right now, which decides where a name may reach: it keeps clear of a notice or a
/// counter that is showing and of the strip's two groups.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Slots {
    /// A notice is showing in the left slot.
    pub notice: bool,
    /// The counter is showing in the right slot.
    pub counter: bool,
    /// The icon has grip dots to its left (the file can be dragged out), which the name must leave room for.
    pub grip: bool,
    /// Where the strip's left group ends, its `GROUP_GAP` included (`actions::StripLayout::lead_end`); zero without
    /// one.
    pub lead_end: f32,
}

/// Where the title row puts the icon, the name, and the facts after it, as x ranges in DIPs from the card's left
/// edge. The icon and name are centered on the card as a pair, as Windows and macOS center a window's title, and
/// move off center only as far as they must to keep clear of the strip and a showing notice or counter. They depend
/// only on the name and on what the row shows, so facts that arrive late change nothing; the facts take what is
/// left to the right of the name.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Header {
    /// None when the row shows no icon (a text clip).
    pub icon_x: Option<f32>,
    pub name: (f32, f32),
    /// None when too little room is left for the facts to be worth drawing.
    pub facts: Option<(f32, f32)>,
    /// The icon has grip dots to its left (the file can be dragged out), which are part of what the pointer grabs.
    pub grip: bool,
    /// The right slot, for the counter, when it shows one and the name keeps `actions::NAME_MIN_W` beside it; else
    /// None (the counter goes before the name is squeezed).
    pub counter: Option<(f32, f32)>,
}

/// `name_w` is the name's measured width; `icon` says whether an icon leads it; `strip_w` is what the action strip
/// takes at the right end (`actions::StripLayout::width`), zero without one; `slots` says what else the row shows.
/// A name too long for its room is cut to it (and the facts go).
pub fn header(card_w: f32, name_w: f32, icon: bool, strip_w: f32, slots: Slots) -> Header {
    let has_strip = strip_w > 0.0;
    let row_start = if slots.lead_end > 0.0 { slots.lead_end } else { style::HEADER_INSET };
    let left =
        if slots.notice { row_start.max(if has_strip { notice_side(card_w) } else { header_side(card_w) }) } else { row_start };
    let right_end = if has_strip { card_w - strip_w - crate::actions::GROUP_GAP } else { card_w - style::HEADER_INSET };
    // The counter's slot sits against the strip: the notice slot's width while the name keeps its room, else
    // narrower, else it goes.
    let counter = if slots.counter {
        let fits = |slot_w: f32| right_end - slot_w - left >= crate::actions::NAME_MIN_W;
        [style::HEADER_NOTICE_W, style::HEADER_SIDE]
            .into_iter()
            .find(|&slot_w| fits(slot_w))
            .map(|slot_w| (right_end - slot_w, right_end))
    } else {
        None
    };
    let right = counter.map_or(right_end, |(start, _)| start).max(left);
    let icon_and_gap = if icon { style::TITLE_ICON + style::TITLE_ICON_GAP } else { 0.0 };
    let grip_reach = if icon && slots.grip { GRIP_REACH } else { 0.0 };
    let lowest = (left + grip_reach).min(right);
    let pair_w = (icon_and_gap + name_w + NAME_SLACK).min((right - lowest).max(icon_and_gap));
    let start = ((card_w - pair_w) / 2.0).min(right - pair_w).max(lowest);
    let name_x = start + icon_and_gap;
    let name_end = start + pair_w;
    let facts_x = name_end + style::FACTS_GAP;
    Header {
        icon_x: icon.then_some(start),
        name: (name_x, name_end),
        facts: (right - facts_x >= style::FACTS_MIN_W).then_some((facts_x, right)),
        grip: slots.grip,
        counter,
    }
}

impl Header {
    /// What the pointer grabs to drag the file out: the icon, its grip dots, and a small margin, as (left, top,
    /// right, bottom) in DIPs from the card's top-left corner. None when the row shows no icon.
    pub fn icon_target(&self) -> Option<(f32, f32, f32, f32)> {
        let icon_x = self.icon_x?;
        let pad = style::TITLE_ICON_GRAB_PAD;
        let top = (style::HEADER_H - style::TITLE_ICON) / 2.0;
        let left = icon_x - if self.grip { GRIP_REACH } else { 0.0 };
        Some((left - pad, top - pad, icon_x + style::TITLE_ICON + pad, top + style::TITLE_ICON + pad))
    }

    /// Whether the point (x, y), in DIPs from the card's top-left corner, is on the icon or just around it.
    pub fn on_icon(&self, x: f32, y: f32) -> bool {
        self.icon_target().is_some_and(|(left, top, right, bottom)| x >= left && x < right && y >= top && y < bottom)
    }
}

/// The file name shown for `path`: its last component, or the whole path for a drive root.
pub fn name_of(path: &Path) -> String {
    path.file_name().map_or_else(|| path.display().to_string(), |n| n.to_string_lossy().into_owned())
}

/// The text formats of the title row.
struct Formats {
    name: IDWriteTextFormat,
    counter: IDWriteTextFormat,
    notice: IDWriteTextFormat,
    facts: IDWriteTextFormat,
}

fn formats(gfx: &Gfx) -> Result<Formats> {
    // SAFETY: plain DirectWrite configuration calls on formats this function just made.
    unsafe {
        let trimming = DWRITE_TRIMMING { granularity: DWRITE_TRIMMING_GRANULARITY_CHARACTER, delimiter: 0, delimiterCount: 0 };
        let one_line = |format: &IDWriteTextFormat, trimmed: bool| -> Result<()> {
            format.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_CENTER)?;
            format.SetWordWrapping(DWRITE_WORD_WRAPPING_NO_WRAP)?;
            if trimmed {
                let ellipsis = gfx.dwrite.CreateEllipsisTrimmingSign(format)?;
                format.SetTrimming(&trimming, &ellipsis)?;
            }
            Ok(())
        };
        // The name is left-aligned in a box `header` sizes to it, which centers it with its icon.
        let name = gfx.format(style::UI_FONT_SEMIBOLD, style::TITLE_SIZE, DWRITE_FONT_WEIGHT_SEMI_BOLD)?;
        one_line(&name, true)?;
        let counter = gfx.format(style::UI_FONT, style::SMALL_SIZE, DWRITE_FONT_WEIGHT_NORMAL)?;
        counter.SetTextAlignment(DWRITE_TEXT_ALIGNMENT_TRAILING)?;
        one_line(&counter, false)?;
        let notice = gfx.format(style::UI_FONT, style::SMALL_SIZE, DWRITE_FONT_WEIGHT_NORMAL)?;
        one_line(&notice, true)?;
        let facts = gfx.format(style::UI_FONT, style::SMALL_SIZE, DWRITE_FONT_WEIGHT_NORMAL)?;
        one_line(&facts, true)?;
        Ok(Formats { name, counter, notice, facts })
    }
}

/// The width of `text` set in `format` on one line, in DIPs. Infinite when DirectWrite can't measure it, which
/// gives the name the whole row.
fn text_width(gfx: &Gfx, text: &str, format: &IDWriteTextFormat) -> f32 {
    let measure = || -> Result<f32> {
        let layout = gfx.layout(text, format, MEASURE_W, style::HEADER_H)?;
        let mut metrics = DWRITE_TEXT_METRICS::default();
        // SAFETY: `metrics` is a live output the call fills in.
        unsafe { layout.GetMetrics(&mut metrics)? };
        Ok(metrics.widthIncludingTrailingWhitespace)
    };
    measure().unwrap_or(f32::INFINITY)
}

/// The title row's text and icon, drawn at the top of the card.
pub struct TitleRow {
    formats: Formats,
    name: String,
    /// The name's width in DIPs, measured once per subject; the row's layout depends on it.
    name_w: f32,
    /// The name as last drawn into a room of a width (its bits): cut in the middle when it doesn't fit, so its end
    /// and extension stay, as the icon card's big name does (`peep_viewer::fit_middle`).
    shown_name: Option<(u32, String)>,
    /// The file whose shell icon leads the name, if any.
    icon_file: Option<PathBuf>,
    icon: Option<ID2D1Bitmap1>,
    icon_tried: bool,
    pub counter: String,
    pub notice: String,
    /// The action strip's shape, which with the card's width says where its groups sit (`actions::strip_layout`).
    pub strip: crate::actions::Shape,
    /// The subject can be dragged out by its icon, so the icon gets grip dots.
    pub grip: bool,
    /// The facts last drawn (or the missing-file message), kept to see when they change.
    pub facts: Option<String>,
    /// The facts' measured width, with the text it was measured for.
    facts_w: Option<(String, f32)>,
}

impl TitleRow {
    pub fn new(gfx: &Gfx) -> Result<TitleRow> {
        Ok(TitleRow {
            formats: formats(gfx)?,
            name: String::new(),
            name_w: 0.0,
            shown_name: None,
            icon_file: None,
            icon: None,
            icon_tried: false,
            counter: String::new(),
            notice: String::new(),
            strip: crate::actions::Shape::default(),
            grip: false,
            facts: None,
            facts_w: None,
        })
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    /// The card moved to another graphics device: the icon bitmap belonged to the old one, so it is read again.
    pub fn use_device(&mut self, gfx: &Gfx) -> Result<()> {
        self.formats = formats(gfx)?;
        self.icon = None;
        self.icon_tried = false;
        Ok(())
    }

    /// Shows a new subject: its name, the file its icon comes from, its counter, and whether it drags out (`grip`).
    /// The notice and what was done to the last subject clear.
    pub fn set(&mut self, gfx: &Gfx, name: &str, icon_file: Option<&Path>, counter: &str, grip: bool) {
        self.grip = grip;
        self.name = name.to_owned();
        self.name_w = text_width(gfx, name, &self.formats.name);
        self.shown_name = None;
        self.icon_file = icon_file.map(Path::to_path_buf);
        self.icon = None;
        self.icon_tried = false;
        self.counter = counter.to_owned();
        self.notice.clear();
    }

    /// The row's layout on a card `card_w` DIPs wide, given what its side slots show now.
    pub fn layout(&self, card_w: f32) -> Header {
        let strip = crate::actions::strip_layout(card_w, self.strip);
        let slots = Slots {
            notice: !self.notice.is_empty(),
            counter: !self.counter.is_empty(),
            grip: self.grip,
            lead_end: strip.lead_end,
        };
        header(card_w, self.name_w, self.icon_file.is_some(), strip.width, slots)
    }

    /// Draws the row's text and icon on a card `w` DIPs wide, at the context's current transform. `log` hears about
    /// an icon that couldn't load (the slot then stays empty; the layout doesn't depend on it).
    pub fn draw(&mut self, gfx: &Gfx, dc: &ID2D1DeviceContext, w: f32, scale: f32, log: fn(&str)) -> Result<()> {
        let at = self.layout(w);
        if let Some(x) = at.icon_x {
            self.draw_icon(gfx, dc, x, scale, log);
            if at.grip {
                draw_grip(dc, x)?;
            }
        }
        let (name_left, name_right) = at.name;
        let room = name_right - name_left;
        if self.shown_name.as_ref().is_none_or(|(w, _)| *w != room.to_bits()) {
            let format = &self.formats.name;
            let shown = peep_viewer::fit_middle(&self.name, |text| Ok(text_width(gfx, text, format) <= room))?;
            self.shown_name = Some((room.to_bits(), shown));
        }
        let shown = self.shown_name.as_ref().map_or(self.name.as_str(), |(_, text)| text.as_str());
        peep_viewer::draw_text(dc, shown, &self.formats.name, rect(name_left, 0.0, name_right, style::HEADER_H), style::TEXT)?;
        // The facts show whole or not at all: cut with an ellipsis they lost half a number ("600 × 9…", batch-1 UI
        // review), which reads as a wrong fact.
        if let (Some(facts), Some((left, right))) = (&self.facts, at.facts) {
            if self.facts_w.as_ref().is_none_or(|(measured, _)| measured != facts) {
                self.facts_w = Some((facts.clone(), text_width(gfx, facts, &self.formats.facts)));
            }
            let fits = self.facts_w.as_ref().is_some_and(|(_, w)| *w <= right - left);
            if fits {
                peep_viewer::draw_text(dc, facts, &self.formats.facts, rect(left, 0.0, right, style::HEADER_H), style::TEXT_DIM)?;
            }
        }
        self.draw_right_slot(dc, at)?;
        if !self.notice.is_empty() {
            // The notice runs to the icon (the grip dots reach into its slot when the name is long enough to start
            // there), which also gives it room on a card whose strip has narrowed the slot. It starts after the
            // strip's left group.
            let lead_end = crate::actions::strip_layout(w, self.strip).lead_end;
            let start = if lead_end > 0.0 { lead_end } else { style::HEADER_INSET };
            let reach = if at.grip { GRIP_REACH } else { 0.0 };
            let notice_right = at.icon_x.map_or(name_left, |x| x - reach);
            let notice_box = rect(start, 0.0, notice_right.max(start), style::HEADER_H);
            peep_viewer::draw_text(dc, &self.notice, &self.formats.notice, notice_box, style::TEXT)?;
        }
        Ok(())
    }

    /// The right slot: the counter at its edge.
    fn draw_right_slot(&self, dc: &ID2D1DeviceContext, at: Header) -> Result<()> {
        let Some((slot_left, slot_right)) = at.counter else { return Ok(()) };
        if self.counter.is_empty() {
            return Ok(());
        }
        let counter_box = rect(slot_left, 0.0, slot_right, style::HEADER_H);
        peep_viewer::draw_text(dc, &self.counter, &self.formats.counter, counter_box, style::TEXT_DIM)
    }

    /// Loads the icon again at the next draw: the card moved to a monitor with another scale.
    pub fn reload_icon(&mut self) {
        self.icon = None;
        self.icon_tried = false;
    }

    /// Draws the file's icon at `x`. The shell icon loads on the first draw of each subject.
    fn draw_icon(&mut self, gfx: &Gfx, dc: &ID2D1DeviceContext, x: f32, scale: f32, log: fn(&str)) {
        if let Some(file) = &self.icon_file
            && self.icon.is_none()
            && !self.icon_tried
        {
            self.icon_tried = true;
            let pixels = (style::TITLE_ICON * scale).ceil() as i32;
            match peep_viewer::shell_icon_bitmap(gfx, dc, file, pixels) {
                Ok(icon) => self.icon = Some(icon),
                Err(error) => log(&format!("title icon {}: {error}", file.display())),
            }
        }
        if let Some(icon) = &self.icon {
            let y = (style::HEADER_H - style::TITLE_ICON) / 2.0;
            let target = rect(x, y, x + style::TITLE_ICON, y + style::TITLE_ICON);
            // SAFETY: `icon` belongs to the device `dc` draws on, and `target` is a live rectangle.
            unsafe { dc.DrawBitmap(icon, Some(&target), 1.0, D2D1_INTERPOLATION_MODE_HIGH_QUALITY_CUBIC, None, None) };
        }
    }
}

/// Draws the grip dots left of an icon at `icon_x`, centered on the row.
fn draw_grip(dc: &ID2D1DeviceContext, icon_x: f32) -> Result<()> {
    let mut color = style::TEXT_DIM;
    color.a = GRIP_ALPHA;
    let ink = peep_viewer::brush(dc, color)?;
    let radius = GRIP_DOT / 2.0;
    let left = icon_x - GRIP_REACH + radius;
    let top = (style::HEADER_H - f32::from(GRIP_ROWS - 1) * GRIP_PITCH) / 2.0;
    for column in 0..GRIP_COLUMNS {
        for row in 0..GRIP_ROWS {
            let center = Vector2 { X: left + f32::from(column) * GRIP_PITCH, Y: top + f32::from(row) * GRIP_PITCH };
            // SAFETY: a plain fill on the open drawing session's context.
            unsafe { dc.FillEllipse(&D2D1_ELLIPSE { point: center, radiusX: radius, radiusY: radius }, &ink) };
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A notice and a counter both showing.
    const IN_USE: Slots = Slots { notice: true, counter: true, grip: false, lead_end: 0.0 };
    /// Nothing beside the name.
    const EMPTY: Slots = Slots { notice: false, counter: false, grip: false, lead_end: 0.0 };

    /// A row without an action strip, with a notice and a counter showing.
    fn header(card_w: f32, name_w: f32, icon: bool) -> Header {
        super::header(card_w, name_w, icon, 0.0, IN_USE)
    }

    /// Peep's card on a photo: the right group (Rotate, Markup, ⋯, the divider, ⓘ, X).
    const STRIP_W: f32 = 178.0;
    /// The left group: the pin and Open, and the gap after them.
    const LEAD_END: f32 = 14.0 + 24.0 + 4.0 + 24.0 + crate::actions::GROUP_GAP;
    const GAP: f32 = crate::actions::GROUP_GAP;

    fn middle(h: Header) -> f32 {
        (h.icon_x.unwrap_or(h.name.0) + h.name.1) / 2.0
    }

    #[test]
    fn a_name_that_fits_is_centered_on_the_card_not_between_the_groups() {
        // The groups differ in width (two buttons left, five right), and the name still sits on the card's middle,
        // as a window's title does (review of card-fixes, 2026-11-16: "4 files" sat 45 px left of center).
        let slots = Slots { lead_end: LEAD_END, ..EMPTY };
        let h = super::header(800.0, 100.0, true, STRIP_W, slots);
        assert!((middle(h) - 400.0).abs() < 1e-3, "middle {}", middle(h));
        // A notice or a counter that doesn't collide with it doesn't move it.
        let busy = super::header(800.0, 100.0, true, STRIP_W, Slots { notice: true, counter: true, ..slots });
        assert_eq!((busy.icon_x, busy.name), (h.icon_x, h.name));
    }

    #[test]
    fn a_name_moves_off_center_only_as_far_as_a_collision_needs() {
        // A wide right group on a narrow card: centered, the name would run under it.
        let (card_w, strip_w) = (500.0, 260.0);
        let h = super::header(card_w, 100.0, true, strip_w, Slots { lead_end: LEAD_END, ..EMPTY });
        assert!((h.name.1 - (card_w - strip_w - GAP)).abs() < 1e-3);
        assert!(icon_x(h) >= LEAD_END);
    }

    #[test]
    fn a_long_name_is_cut_between_the_groups_and_takes_the_facts_with_it() {
        let card_w = 550.0;
        let h = super::header(card_w, 2_000.0, true, STRIP_W, Slots { lead_end: LEAD_END, ..EMPTY });
        assert_eq!(icon_x(h), LEAD_END);
        assert_eq!(h.name.1, card_w - STRIP_W - GAP);
        assert_eq!(h.facts, None);
    }

    #[test]
    fn a_long_name_keeps_out_of_a_showing_notice_or_counter() {
        let (card_w, name_w) = (550.0, 2_000.0);
        let notice = super::header(card_w, name_w, true, STRIP_W, Slots { notice: true, ..EMPTY });
        assert_eq!(icon_x(notice), notice_side(card_w));
        assert_eq!(notice.name.1, card_w - STRIP_W - GAP);
        let counter = super::header(card_w, name_w, true, STRIP_W, Slots { counter: true, ..EMPTY });
        assert_eq!(icon_x(counter), style::HEADER_INSET);
        assert_eq!(counter.name.1, counter.counter.unwrap().0);
    }

    #[test]
    fn a_long_name_leaves_room_for_the_grip() {
        let h = super::header(550.0, 2_000.0, true, STRIP_W, Slots { grip: true, lead_end: LEAD_END, ..EMPTY });
        assert!(h.grip);
        assert_eq!(icon_x(h), LEAD_END + GRIP_REACH);
    }

    #[test]
    fn the_facts_run_to_the_counter_or_the_strip() {
        let strip_end = 800.0 - STRIP_W - GAP;
        let free = super::header(800.0, 100.0, true, STRIP_W, EMPTY);
        assert_eq!(free.facts.map(|(_, end)| end), Some(strip_end));
        let busy = super::header(1000.0, 100.0, true, STRIP_W, IN_USE);
        assert!(busy.facts.is_some());
        assert_eq!(busy.facts.map(|(_, end)| end), busy.counter.map(|(start, _)| start));
        let plain = super::header(800.0, 100.0, true, 0.0, EMPTY);
        assert_eq!(plain.facts.map(|(_, end)| end), Some(800.0 - style::HEADER_INSET));
    }

    #[test]
    fn the_counter_sits_against_the_strip_and_goes_before_the_name_is_squeezed() {
        let h = super::header(800.0, 100.0, true, STRIP_W, IN_USE);
        let (slot_left, slot_right) = h.counter.unwrap();
        assert_eq!(slot_right, 800.0 - STRIP_W - GAP);
        assert_eq!(slot_right - slot_left, style::HEADER_NOTICE_W);
        let narrow = super::header(style::MIN_W, 60.0, true, 160.0, IN_USE);
        assert_eq!(narrow.counter, None);
        assert!(narrow.name.1 - narrow.name.0 >= 60.0);
    }

    #[test]
    fn the_counter_gap_is_the_same_on_every_strip() {
        // The kept row and the normal row end in the same right group, so the counter keeps the same gap to it.
        for strip_w in [STRIP_W, STRIP_W - 56.0] {
            let h = super::header(800.0, 100.0, true, strip_w, IN_USE);
            assert_eq!(800.0 - strip_w - h.counter.unwrap().1, GAP);
        }
    }

    #[test]
    fn a_draggable_files_grip_is_part_of_what_the_pointer_grabs() {
        let plain = header(800.0, 100.0, true);
        let gripped = Header { grip: true, ..plain };
        let (x, mid) = (icon_x(plain), style::HEADER_H / 2.0);
        let on_grip = x - GRIP_REACH + 1.0;
        assert!(gripped.on_icon(on_grip, mid) && !plain.on_icon(on_grip, mid));
        assert!(!gripped.on_icon(x - GRIP_REACH - style::TITLE_ICON_GRAB_PAD - 0.5, mid));
        // The grip never changes where the icon and the name are.
        assert_eq!((gripped.icon_x, gripped.name), (plain.icon_x, plain.name));
    }

    fn icon_x(h: Header) -> f32 {
        h.icon_x.expect("this row has an icon")
    }

    #[test]
    fn the_name_is_placed_by_its_own_width_alone() {
        // `header` takes no facts, so facts arriving late can't move the icon or the name; a wider name
        // starts further left because the pair stays centered.
        assert!(header(600.0, 120.0, true).name.0 < header(600.0, 60.0, true).name.0);
    }

    #[test]
    fn the_icon_target_is_the_icon_and_a_small_margin() {
        let h = header(800.0, 100.0, true);
        let (x, mid) = (icon_x(h), style::HEADER_H / 2.0);
        assert!(h.on_icon(x + 1.0, mid));
        assert!(h.on_icon(x - style::TITLE_ICON_GRAB_PAD + 0.5, mid));
        assert!(!h.on_icon(x - style::TITLE_ICON_GRAB_PAD - 0.5, mid));
        assert!(!h.on_icon(h.name.0 + 20.0, mid));
        assert!(!h.on_icon(x + 1.0, style::HEADER_H + 1.0));
    }

    #[test]
    fn a_row_without_an_icon_centers_the_name_alone() {
        let h = super::header(800.0, 100.0, false, 0.0, EMPTY);
        assert!((middle(h) - 400.0).abs() < 1e-3);
        assert!(!h.on_icon(h.name.0, style::HEADER_H / 2.0));
    }

    #[test]
    fn names_are_the_last_path_component() {
        assert_eq!(name_of(Path::new(r"C:\files\report.pdf")), "report.pdf");
        assert_eq!(name_of(Path::new(r"C:\")), r"C:\");
    }
}
