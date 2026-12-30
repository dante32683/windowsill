//! The tool row's data, with no window: the tools, swatches, and weights, the remembered `Preferences`, the
//! tooltips, and the preview card's edit row layout (`card_row`), hit test, and Tab order. The card draws the row in
//! its own surface (`crates/preview-card/src/edit_row.rs`).

use super::model::{Point, Rect, Tool};
use std::path::PathBuf;

/// The tools with a remembered color and weight, in the order `Preferences` stores them. Select has neither, so it
/// is not here; adding it would shift every saved preference.
pub const TOOLS: [Tool; 9] =
    [Tool::Pen, Tool::Highlighter, Tool::Crop, Tool::Arrow, Tool::Rect, Tool::Oval, Tool::Text, Tool::Blackout, Tool::Dropper];
/// The fixed color swatches, as 0xRRGGBB; the swatch after them (`CUSTOM_SWATCH`) holds the dropper's last pick.
pub const SWATCHES: [u32; 5] = [0xee3333, 0xffdf00, 0x37b66a, 0x3399ff, 0xffffff];
pub const CUSTOM_SWATCH: usize = SWATCHES.len();
/// The largest 0xRRGGBB value, for rejecting bad colors in the saved preferences.
const MAX_RGB: u64 = 0xffffff;
/// Stroke widths in image pixels for the three thickness buttons. Text and the highlighter need larger steps
/// than lines to read at the same weight.
const TEXT_SIZES: [f32; 3] = [18., 28., 42.];
const HIGHLIGHTER_WIDTHS: [f32; 3] = [14., 24., 38.];
const LINE_WIDTHS: [f32; 3] = [2., 4., 8.];
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Action {
    Tool(Tool),
    Color(usize),
    Thickness(usize),
    Undo,
    Redo,
    Copy,
    Save,
}

/// Each tool's color and weight, remembered between runs in `%APPDATA%\Glimpse\markup.json`.
pub struct Preferences {
    pub colors: [u32; 9],
    pub sizes: [usize; 9],
    pub custom: Option<u32>,
}
impl Default for Preferences {
    fn default() -> Self {
        // Red for every tool, except yellow for the highlighter; every tool starts at the middle thickness.
        let mut colors = [SWATCHES[0]; TOOLS.len()];
        colors[Self::index(Tool::Highlighter)] = SWATCHES[1];
        Self { colors, sizes: [1; TOOLS.len()], custom: None }
    }
}
impl Preferences {
    fn path() -> Option<PathBuf> {
        Some(PathBuf::from(std::env::var_os("APPDATA")?).join("Glimpse").join("markup.json"))
    }
    pub fn load() -> Self {
        let mut p = Self::default();
        let value = Self::path()
            .and_then(|path| std::fs::read(path).ok())
            .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok());
        if let Some(v) = value {
            for i in 0..TOOLS.len() {
                if let Some(n) = v["colors"][i].as_u64().filter(|n| *n <= MAX_RGB) {
                    p.colors[i] = n as u32;
                }
                if let Some(n) = v["sizes"][i].as_u64().filter(|n| *n < LINE_WIDTHS.len() as u64) {
                    p.sizes[i] = n as usize;
                }
            }
            p.custom = v["custom"].as_u64().filter(|n| *n <= MAX_RGB).map(|n| n as u32);
        }
        p
    }
    pub fn save(&self) -> std::io::Result<()> {
        if let Some(path) = Self::path() {
            std::fs::create_dir_all(path.parent().unwrap())?;
            std::fs::write(path, serde_json::json!({"colors":self.colors,"sizes":self.sizes,"custom":self.custom}).to_string())?;
        }
        Ok(())
    }
    pub fn index(tool: Tool) -> usize {
        TOOLS.iter().position(|t| *t == tool).unwrap_or(0)
    }
    pub fn color(&self, tool: Tool) -> u32 {
        self.colors[Self::index(tool)]
    }
    /// The color of swatch `n`: a fixed swatch, or the custom one once the dropper has picked a color.
    pub fn swatch(&self, n: usize) -> Option<u32> {
        SWATCHES.get(n).copied().or(self.custom.filter(|_| n == CUSTOM_SWATCH))
    }
    pub fn thickness(&self, tool: Tool) -> f32 {
        let n = self.sizes[Self::index(tool)];
        match tool {
            Tool::Text => TEXT_SIZES[n],
            Tool::Highlighter => HIGHLIGHTER_WIDTHS[n],
            _ => LINE_WIDTHS[n],
        }
    }
}

/// What a button does, shown after a short hover.
pub fn tooltip(action: Action) -> &'static str {
    match action {
        Action::Tool(Tool::Select) => "Select (V)",
        Action::Tool(Tool::Pen) => "Pen (P)",
        Action::Tool(Tool::Highlighter) => "Highlighter (H)",
        Action::Tool(Tool::Crop) => "Crop (C)",
        Action::Tool(Tool::Arrow) => "Arrow (A)",
        Action::Tool(Tool::Rect) => "Rectangle (R)",
        Action::Tool(Tool::Oval) => "Oval (O)",
        Action::Tool(Tool::Text) => "Text (T)",
        Action::Tool(Tool::Blackout) => "Black out (B)",
        Action::Tool(Tool::Dropper) => "Pick a color from the image (I)",
        Action::Color(0) => "Red",
        Action::Color(1) => "Yellow",
        Action::Color(2) => "Green",
        Action::Color(3) => "Blue",
        Action::Color(4) => "White",
        Action::Color(_) => "Picked color",
        Action::Thickness(0) => "Thin",
        Action::Thickness(1) => "Medium",
        Action::Thickness(_) => "Thick",
        Action::Undo => "Undo (Ctrl+Z)",
        Action::Redo => "Redo (Ctrl+Y)",
        Action::Copy => "Copy (Ctrl+C)",
        Action::Save => "Save (Ctrl+S)",
    }
}

/// A button of the preview card's edit row: a row action the layer takes (`Layer::action`), the Style button that
/// opens the color and weight flyout on a narrow card, Rotate (`Layer::rotate`, which needs the card's painter and
/// Shift's state), Save's arrow, which opens its menu (Save as copy), or Close, which ends edit mode. Copy and Save
/// are the layer's `Action::Copy` and `Action::Save`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum RowButton {
    Act(Action),
    Style,
    Rotate,
    SaveMenu,
    Close,
}

/// Save's arrow is this share of a button wide and touches Save, so the two read as one split button.
const SAVE_ARROW_SHARE: f32 = 0.6;

/// The card's row metrics in DIPs, passed in so the edit row matches the card's action strip without this crate
/// depending on the card: the square button, the space between buttons, the inset at both ends, the row's height,
/// and the room on each side of a divider.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct RowMetrics {
    pub button: f32,
    pub gap: f32,
    pub inset: f32,
    pub height: f32,
    pub divider_gap: f32,
}

/// The edit row on a card of some width: its buttons left to right with their boxes (DIPs from the row's top left),
/// the x of each divider, whether the swatches and weights are folded into the Style button, and the x range of the
/// tool group (from the first tool to Redo), where a notice or the discard question goes instead.
#[derive(Clone, Debug, PartialEq)]
pub struct CardRow {
    pub buttons: Vec<(Rect, RowButton)>,
    pub dividers: Vec<f32>,
    pub folded: bool,
    pub tools: (f32, f32),
}

/// The drawing tools of the card's row, Select first; the Dropper sits with the swatches.
const ROW_TOOLS: [Tool; 9] =
    [Tool::Select, Tool::Pen, Tool::Highlighter, Tool::Crop, Tool::Arrow, Tool::Rect, Tool::Oval, Tool::Text, Tool::Blackout];

/// The style group in its inline form: the swatches (the custom one last) and the Dropper, then the three weights.
fn style_group() -> (Vec<Action>, Vec<Action>) {
    let mut colors: Vec<Action> = (0..=CUSTOM_SWATCH).map(Action::Color).collect();
    colors.push(Action::Tool(Tool::Dropper));
    (colors, (0..LINE_WIDTHS.len()).map(Action::Thickness).collect())
}

/// Lays the card's edit row out for a card `width` DIPs wide: the full form when it fits, else the folded one. The
/// card never gets narrower than `card_min_width` while it edits, unless the screen itself is; then the buttons of the
/// tool group that would run into the commands are left out (their letter keys still work), so no button is ever
/// drawn over another.
pub fn card_row(width: f32, m: RowMetrics) -> CardRow {
    card_row_of(width, m, false)
}

/// `card_row` for a picture, or for a PDF (`pdf`), whose row leaves out Crop, Rotate, and Copy: a PDF crop would only
/// hide content, turning a page is another feature, and there's no one picture to copy
/// (`crates/preview-card/docs/canvas.md`, sections 13.3 and 14). The widths a row needs (`card_min_width`,
/// `card_inline_width`) are the picture's, which are the larger.
pub fn card_row_of(width: f32, m: RowMetrics, pdf: bool) -> CardRow {
    let mut row = layout_row(width, m, width < card_inline_width(m), pdf);
    let commands_left = row.buttons.iter().find(|(_, b)| is_command(*b)).map_or(f32::MAX, |(r, _)| r.left);
    let room = commands_left - m.divider_gap;
    if row.tools.1 > room {
        row.buttons.retain(|(r, b)| is_command(*b) || r.right <= room);
        row.dividers.retain(|x| *x < room);
        let tools_right = row.buttons.iter().filter(|(_, b)| !is_command(*b)).map(|(r, _)| r.right).fold(m.inset, f32::max);
        row.tools = (m.inset, tools_right);
    }
    row
}

/// The narrowest card the folded row fits on, in DIPs: the card widens to it when edit mode starts.
pub fn card_min_width(m: RowMetrics) -> f32 {
    row_extent(m, true)
}

/// The narrowest card that shows the swatches and weights inline, in DIPs.
pub fn card_inline_width(m: RowMetrics) -> f32 {
    row_extent(m, false)
}

/// The width a row needs: both insets, the tool group, a divider's room, and the commands.
fn row_extent(m: RowMetrics, folded: bool) -> f32 {
    let row = layout_row(0., m, folded, false);
    let commands = row.buttons.iter().filter(|(_, b)| is_command(*b));
    let (left, right) = commands.fold((f32::MAX, f32::MIN), |(l, r), (b, _)| (l.min(b.left), r.max(b.right)));
    m.inset + (row.tools.1 - row.tools.0) + m.divider_gap * 2. + 1. + (right - left) + m.inset
}

/// The right group, Rotate, Copy, Save and its arrow, and Close: laid out from the right end, and kept when a notice
/// or the discard question takes the tool group's place, or when a screen too narrow for the row leaves tools out.
pub fn is_command(b: RowButton) -> bool {
    matches!(b, RowButton::Close | RowButton::SaveMenu | RowButton::Rotate | RowButton::Act(Action::Copy | Action::Save))
}

#[cfg(test)]
fn first_command_left(row: &CardRow) -> f32 {
    row.buttons.iter().find(|(_, b)| is_command(*b)).map_or(f32::MAX, |(r, _)| r.left)
}

fn layout_row(width: f32, m: RowMetrics, folded: bool, pdf: bool) -> CardRow {
    let top = (m.height - m.button) / 2.;
    let square = |x: f32| Rect { left: x, top, right: x + m.button, bottom: top + m.button };
    let (mut buttons, mut dividers) = (Vec::new(), Vec::new());
    let mut x = m.inset;
    let group = |items: &[RowButton], x: &mut f32, buttons: &mut Vec<(Rect, RowButton)>| {
        for (i, &b) in items.iter().enumerate() {
            if i > 0 {
                *x += m.gap;
            }
            buttons.push((square(*x), b));
            *x += m.button;
        }
    };
    let divide = |x: &mut f32, dividers: &mut Vec<f32>| {
        *x += m.divider_gap;
        dividers.push(*x);
        *x += 1. + m.divider_gap;
    };
    let tools: Vec<RowButton> =
        ROW_TOOLS.iter().filter(|t| !(pdf && **t == Tool::Crop)).map(|t| RowButton::Act(Action::Tool(*t))).collect();
    group(&tools, &mut x, &mut buttons);
    divide(&mut x, &mut dividers);
    if folded {
        group(&[RowButton::Style], &mut x, &mut buttons);
    } else {
        let (colors, weights) = style_group();
        group(&colors.into_iter().map(RowButton::Act).collect::<Vec<_>>(), &mut x, &mut buttons);
        divide(&mut x, &mut dividers);
        group(&weights.into_iter().map(RowButton::Act).collect::<Vec<_>>(), &mut x, &mut buttons);
    }
    divide(&mut x, &mut dividers);
    group(&[RowButton::Act(Action::Undo), RowButton::Act(Action::Redo)], &mut x, &mut buttons);
    let tools = (m.inset, x);
    // The commands sit at the right end, ending at the inset; Save's arrow touches Save. Rotate leads them, as the
    // card's own Rotate leads its action strip; it changes the picture rather than the marks, so it sits apart from
    // the drawing tools, and Undo takes it back like any edit.
    let all =
        [RowButton::Rotate, RowButton::Act(Action::Copy), RowButton::Act(Action::Save), RowButton::SaveMenu, RowButton::Close];
    let picture_only = [RowButton::Rotate, RowButton::Act(Action::Copy)];
    let commands: Vec<RowButton> = all.into_iter().filter(|b| !(pdf && picture_only.contains(b))).collect();
    let mut right = width - m.inset;
    for &b in commands.iter().rev() {
        let w = if b == RowButton::SaveMenu { m.button * SAVE_ARROW_SHARE } else { m.button };
        buttons.push((Rect { left: right - w, right, ..square(0.) }, b));
        right -= w + if b == RowButton::SaveMenu { 0. } else { m.gap };
    }
    // Left to right, with the commands in their own order.
    let n = buttons.len();
    buttons[n - commands.len()..].reverse();
    CardRow { buttons, dividers, folded, tools }
}

/// The flyout the Style button opens on a folded row: the swatches and the Dropper, then the three weights, in one
/// line whose first button's top left is `at`, in DIPs.
pub fn style_flyout(at: (f32, f32), m: RowMetrics) -> Vec<(Rect, Action)> {
    let (colors, weights) = style_group();
    let mut x = at.0;
    let mut out = Vec::new();
    for (i, a) in colors.into_iter().chain(weights).enumerate() {
        if i == CUSTOM_SWATCH + 2 {
            // Set the weights off from the colors, as the inline row's divider does.
            x += m.divider_gap * 2.;
        }
        out.push((Rect { left: x, top: at.1, right: x + m.button, bottom: at.1 + m.button }, a));
        x += m.button + m.gap;
    }
    out
}

impl CardRow {
    /// The button at (`x`, `y`), DIPs from the row's top left.
    pub fn hit(&self, x: f32, y: f32) -> Option<RowButton> {
        self.buttons.iter().find(|(r, _)| r.contains(Point { x, y })).map(|(_, b)| *b)
    }

    /// A button's box.
    pub fn bounds(&self, button: RowButton) -> Option<Rect> {
        self.buttons.iter().find(|(_, b)| *b == button).map(|(r, _)| *r)
    }

    /// The row's Tab stops, left to right, with the Style flyout's buttons right after Style while it is open
    /// (`flyout_open`), as File info's Path row follows the button its flyout drops from. The card leaves out the
    /// ones it grays or hides and walks the rest (`preview-card`'s `Editing::tab_order`).
    pub fn tab_order(&self, flyout_open: bool) -> Vec<RowButton> {
        let mut order = Vec::with_capacity(self.buttons.len());
        for &(_, b) in &self.buttons {
            order.push(b);
            if flyout_open && b == RowButton::Style {
                let (colors, weights) = style_group();
                order.extend(colors.into_iter().chain(weights).map(RowButton::Act));
            }
        }
        order
    }
}

/// What a card row button does, for its tooltip. `styled` is the tool the row's color and weight belong to: with the
/// Text tool the weights are text sizes, and say so.
pub fn card_tooltip(button: RowButton, styled: Tool) -> &'static str {
    match button {
        RowButton::Act(Action::Thickness(n)) if styled == Tool::Text => match n {
            0 => "Small text",
            1 => "Medium text",
            _ => "Large text",
        },
        RowButton::Style if styled == Tool::Text => "Color and text size",
        RowButton::Style => "Color and weight",
        // The card's own Rotate's words (`preview_card::Action::Rotate`), with the same direction rule; a
        // preview-card test checks the two agree.
        RowButton::Rotate => "Rotate (Ctrl+R, Shift for the other way)",
        RowButton::Close => "Close markup (Esc)",
        RowButton::SaveMenu => "More save options",
        RowButton::Act(action) => tooltip(action),
    }
}

/// A tool's glyph in Segoe Fluent Icons (Microsoft Learn, "Segoe Fluent Icons font").
pub fn tool_glyph(tool: Tool) -> &'static str {
    match tool {
        Tool::Select => "\u{E8B0}",
        Tool::Pen => "\u{E70F}",
        Tool::Highlighter => "\u{E7E6}",
        Tool::Crop => "\u{E7A8}",
        Tool::Arrow => "\u{E72A}",
        Tool::Rect => "\u{E739}",
        Tool::Oval => "\u{EA3A}",
        Tool::Text => "\u{E8D2}",
        Tool::Blackout => "\u{E747}",
        Tool::Dropper => "\u{EF3C}",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The preview card's metrics (`peep_viewer::style::HEADER_H` and `HEADER_INSET`, the strip's 24-DIP buttons 4
    /// apart, `preview-card/src/actions.rs`).
    const CARD: RowMetrics = RowMetrics { button: 24., gap: 4., inset: 14., height: 36., divider_gap: 6. };

    #[test]
    fn the_card_row_folds_below_its_inline_width_and_fits_its_minimum() {
        let min = card_min_width(CARD);
        let inline = card_inline_width(CARD);
        assert!((440. ..=560.).contains(&min), "min {min}");
        assert!((700. ..=800.).contains(&inline), "inline {inline}");
        for (width, folded) in [(min, true), (inline - 1., true), (inline, false), (1400., false)] {
            let row = card_row(width, CARD);
            assert_eq!(row.folded, folded, "at {width}");
            let last = row.buttons.last().unwrap();
            assert_eq!(last.1, RowButton::Close);
            assert!((last.0.right - (width - CARD.inset)).abs() < 0.01, "Close ends at the inset");
            // No button overlaps the next, and the tools end before the commands begin.
            assert!(row.buttons.windows(2).all(|w| w[0].0.right <= w[1].0.left + 0.01), "at {width}");
            assert!(row.tools.1 < first_command_left(&row));
            assert!(row.buttons.iter().all(|(r, _)| r.top >= 0. && r.bottom <= CARD.height));
        }
        assert!(card_row(min, CARD).buttons.iter().any(|(_, b)| *b == RowButton::Style));
        assert!(!card_row(inline, CARD).buttons.iter().any(|(_, b)| *b == RowButton::Style));
    }

    #[test]
    fn a_row_narrower_than_its_minimum_leaves_tools_out_instead_of_overlapping() {
        let min = card_min_width(CARD);
        for width in [min - 1., min - 100., 300., 200.] {
            let row = card_row(width, CARD);
            assert!(row.buttons.windows(2).all(|w| w[0].0.right <= w[1].0.left + 0.01), "overlap at {width}");
            assert!(row.tools.1 < first_command_left(&row), "at {width}");
            assert_eq!(row.buttons.iter().filter(|(_, b)| is_command(*b)).count(), 5, "the commands stay at {width}");
        }
        assert_eq!(
            card_row(min, CARD).buttons.len(),
            layout_row(min, CARD, true, false).buttons.len(),
            "nothing left out at min"
        );
    }

    #[test]
    fn a_pdfs_row_leaves_out_crop_and_copy_and_keeps_the_rest_in_place() {
        for width in [card_min_width(CARD), card_inline_width(CARD)] {
            let row = card_row_of(width, CARD, true);
            let has = |b: RowButton| row.buttons.iter().any(|(_, x)| *x == b);
            assert!(!has(RowButton::Act(Action::Tool(Tool::Crop))) && !has(RowButton::Act(Action::Copy)));
            assert!(!has(RowButton::Rotate), "a PDF's row has no Rotate");
            assert!(has(RowButton::Act(Action::Tool(Tool::Blackout))) && has(RowButton::Act(Action::Save)));
            assert!(row.buttons.windows(2).all(|w| w[0].0.right <= w[1].0.left + 0.01), "overlap at {width}");
            assert_eq!(row.bounds(RowButton::Close), card_row(width, CARD).bounds(RowButton::Close));
        }
    }

    #[test]
    fn rotate_leads_the_commands_on_every_picture_row() {
        for width in [card_min_width(CARD), card_inline_width(CARD) - 1., card_inline_width(CARD), 1400.] {
            let row = card_row(width, CARD);
            let rotate = row.bounds(RowButton::Rotate).expect("a picture's row has Rotate");
            let copy = row.bounds(RowButton::Act(Action::Copy)).unwrap();
            assert!((copy.left - rotate.right - CARD.gap).abs() < 0.01, "a strip gap before Copy at {width}");
            assert_eq!(first_command_left(&row), rotate.left);
            assert!(row.tools.1 + CARD.divider_gap <= rotate.left, "apart from the tools at {width}");
        }
        assert_eq!(card_tooltip(RowButton::Rotate, Tool::Pen), "Rotate (Ctrl+R, Shift for the other way)");
    }

    #[test]
    fn the_card_row_hits_every_button_and_tabs_through_them() {
        let row = card_row(card_inline_width(CARD), CARD);
        for (r, b) in &row.buttons {
            assert_eq!(row.hit((r.left + r.right) / 2., (r.top + r.bottom) / 2.), Some(*b));
        }
        let order = row.tab_order(false);
        assert_eq!(order.first(), Some(&RowButton::Act(Action::Tool(Tool::Select))));
        assert_eq!(order.last(), Some(&RowButton::Close));
        // A folded row's open Style flyout walks right after Style, in the flyout's own order.
        let folded = card_row(card_min_width(CARD), CARD);
        let closed = folded.tab_order(false);
        let open = folded.tab_order(true);
        let style = open.iter().position(|b| *b == RowButton::Style).unwrap();
        let flyout: Vec<RowButton> = style_flyout((0., 0.), CARD).into_iter().map(|(_, a)| RowButton::Act(a)).collect();
        assert_eq!(open[style + 1..style + 1 + flyout.len()], flyout[..]);
        assert_eq!(open.len(), closed.len() + flyout.len());
        assert!(!closed.contains(&RowButton::Act(Action::Color(0))));
        // Save's arrow is narrower than a button and touches Save: one split button.
        let (save, arrow) = (row.bounds(RowButton::Act(Action::Save)).unwrap(), row.bounds(RowButton::SaveMenu).unwrap());
        assert!((arrow.left - save.right).abs() < 0.01);
        assert!(arrow.right - arrow.left < CARD.button);
        let flyout = style_flyout((100., 40.), CARD);
        assert_eq!(flyout.len(), CUSTOM_SWATCH + 2 + LINE_WIDTHS.len());
        assert!(flyout.windows(2).all(|w| w[0].0.right < w[1].0.left));
    }

    #[test]
    fn the_weights_read_as_text_sizes_for_the_text_tool() {
        let thick = |n| RowButton::Act(Action::Thickness(n));
        assert_eq!(card_tooltip(thick(0), Tool::Pen), "Thin");
        assert_eq!(card_tooltip(thick(0), Tool::Text), "Small text");
        assert_eq!(card_tooltip(thick(2), Tool::Text), "Large text");
        assert_eq!(card_tooltip(RowButton::Style, Tool::Text), "Color and text size");
    }

    #[test]
    fn swatches_include_the_custom_color_only_once_picked() {
        let mut prefs = Preferences::default();
        assert_eq!(prefs.swatch(0), Some(SWATCHES[0]));
        assert_eq!(prefs.swatch(CUSTOM_SWATCH), None);
        prefs.custom = Some(0x123456);
        assert_eq!(prefs.swatch(CUSTOM_SWATCH), Some(0x123456));
        assert_eq!(prefs.swatch(CUSTOM_SWATCH + 1), None);
        assert_eq!(Preferences::default().color(Tool::Highlighter), SWATCHES[1]);
        assert_eq!(Preferences::default().color(Tool::Pen), SWATCHES[0]);
    }
}
