//! The edit row: what the title row becomes while the card is the markup editor (`edit.rs`, `docs/canvas.md`
//! section 3). The tools, the color and weight (inline on a wide card, in the Style flyout on a narrow one), Undo
//! and Redo on the left; Rotate (not on a PDF), Copy, Save with its arrow (Save as copy), and Close on the right. A
//! notice ("Saving", a
//! failure) or the discard question
//! takes the tool group's place. The layout is `markup::tool_row::card_row`; this file draws it in
//! the card's surface with the action strip's metrics and looks.

use crate::{actions::ACTION_SIZE, edit::Editing, fade, question};
use markup::{
    model::{Point, Rect, Tool},
    tool_row::{self, Action, CardRow, RowButton, RowMetrics},
};
use peep_viewer::{Gfx, brush, draw_text, rect, style};
use windows::{
    Win32::Graphics::{
        Direct2D::{
            Common::D2D1_COLOR_F, D2D1_CAP_STYLE_ROUND, D2D1_ELLIPSE, D2D1_ROUNDED_RECT, D2D1_STROKE_STYLE_PROPERTIES1,
            ID2D1DeviceContext, ID2D1StrokeStyle1,
        },
        DirectWrite::{
            DWRITE_FONT_WEIGHT_NORMAL, DWRITE_OVERHANG_METRICS, DWRITE_PARAGRAPH_ALIGNMENT_CENTER, DWRITE_TEXT_ALIGNMENT_CENTER,
            IDWriteTextFormat,
        },
    },
    core::Result,
};
use windows_numerics::Vector2;

/// The row's metrics: the action strip's 24-DIP buttons 4 apart (`actions.rs`), the title row's height and inset,
/// and the strip's 6 DIPs on each side of a divider.
pub(crate) const METRICS: RowMetrics =
    RowMetrics { button: ACTION_SIZE, gap: 4.0, inset: style::HEADER_INSET, height: style::HEADER_H, divider_gap: 6.0 };
/// The glyph size: the icon font's native 16-DIP grid, as the strip draws.
const GLYPH_SIZE: f32 = 16.0;
/// A swatch's dot inside its button, and the ring around the chosen one.
const SWATCH_RADIUS: f32 = 7.0;
const SWATCH_RING: f32 = 1.5;
/// The three weights' sample lines, in DIPs: 1:2:3 with round ends, the heavier ones shorter so every sample looks
/// the same length once its round ends are on. Excalidraw's stroke-width picker draws them so (1.25, 2.5, 3.75 with
/// `strokeLinecap="round"`, `packages/excalidraw/components/icons.tsx`); dots, first asked back for
/// after finding flat-ended lines blocky (2026-11-17), are the unusual choice among markup pickers.
const WEIGHT_LINES: [f32; 3] = [1.5, 3.0, 4.5];
/// A weight's sample, round ends included, runs this much of the button's width.
const WEIGHT_LINE_SHARE: f32 = 0.55;
/// With the Text tool, the three weights are text sizes and show an "A" at these sizes in DIPs, as font pickers do.
/// Each step is about 1.5 times the last, as the text sizes themselves are (`tool_row::TEXT_SIZES`, 18, 28, 42) and
/// as Fluent's own `text_font_size` icon draws its two A's: the old 12, 16, 21 stepped by 1.3 and the small one read
/// as barely smaller than the middle one (seen 2026-11-17). The three sit on one baseline, as in that icon.
const TEXT_SIZE_GLYPHS: [f32; 3] = [10.0, 15.0, 22.0];
const TEXT_SIZE_LETTER: &str = "A";
/// A thin light edge around each swatch's dot keeps dark colors visible on the dark row (the old editor's edge).
const SWATCH_EDGE_ALPHA: f32 = 0.4;
/// White over the backdrop for hover and press (the strip's fills, `sill::button::ICON`), and for the chosen tool.
const HOVER_FILL: f32 = style::ACTION_HOVER_FILL;
const PRESSED_FILL: f32 = style::ACTION_PRESSED_FILL;
const CHOSEN_FILL: f32 = 0.20;
/// The Style flyout: its padding around the buttons and its gap below the row.
const FLYOUT_PAD: f32 = 8.0;
const FLYOUT_GAP: f32 = 4.0;
/// The Segoe Fluent Icons glyphs of the row's commands (Microsoft Learn, "Segoe Fluent Icons font"): Undo E7A7, Redo
/// E7A6, Copy E8C8, Save E74E, ChevronDownSmall E96E (Save's arrow), ChromeClose E8BB.
const UNDO: &str = "\u{E7A7}";
const REDO: &str = "\u{E7A6}";
const COPY: &str = "\u{E8C8}";
const SAVE: &str = "\u{E74E}";
const SAVE_ARROW: &str = "\u{E96E}";
const CLOSE: &str = "\u{E8BB}";

/// The right group (`tool_row::is_command`): the buttons that stay when a notice or the question takes the tool
/// group's place.
pub(crate) use tool_row::is_command;

/// The row laid out for a card `w` DIPs wide, for a picture or a PDF (`pdf`: no Crop or Copy,
/// `tool_row::card_row_of`).
pub(crate) fn row(w: f32, pdf: bool) -> CardRow {
    tool_row::card_row_of(w, METRICS, pdf)
}

/// The Style flyout's panel and its buttons, under the Style button, or None on a row with no Style button. It is
/// wider than the room right of the Style button on the narrowest editing card (about 290 DIPs against 200), so it
/// moves left as far as it must to end inside the card, which ends where Close does plus the inset.
pub(crate) fn flyout(row: &CardRow) -> Option<(Rect, Vec<(Rect, Action)>)> {
    let style_button = row.bounds(RowButton::Style)?;
    let card_right = row.bounds(RowButton::Close).map_or(f32::MAX, |close| close.right + METRICS.inset);
    let top = style::HEADER_H + FLYOUT_GAP + FLYOUT_PAD;
    let span = tool_row::style_flyout((0.0, top), METRICS).last().map_or(0.0, |(r, _)| r.right);
    let left = style_button.left.min(card_right - METRICS.inset - FLYOUT_PAD - span).max(METRICS.inset + FLYOUT_PAD);
    let at = (left, top);
    let buttons = tool_row::style_flyout(at, METRICS);
    let right = buttons.last().map_or(at.0, |(r, _)| r.right);
    let panel = Rect {
        left: at.0 - FLYOUT_PAD,
        top: style::HEADER_H + FLYOUT_GAP,
        right: right + FLYOUT_PAD,
        bottom: at.1 + METRICS.button + FLYOUT_PAD,
    };
    Some((panel, buttons))
}

/// What a point lands on in the open Style flyout.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum FlyoutHit {
    /// One of its buttons, with its box.
    Button(Rect, Action),
    /// Its panel, between or around the buttons.
    Panel,
    /// Off it, or the flyout is closed.
    Outside,
}

/// Whether a button lives in the Style flyout on a folded row: the swatches, the Dropper, and the weights.
fn in_flyout(button: RowButton) -> bool {
    matches!(button, RowButton::Act(Action::Color(_) | Action::Thickness(_) | Action::Tool(Tool::Dropper)))
}

/// The box of the Style flyout's button `action` on `row`, for its tooltip.
pub(crate) fn flyout_bounds(row: &CardRow, action: Action) -> Option<Rect> {
    flyout(row)?.1.into_iter().find(|(_, a)| *a == action).map(|(r, _)| r)
}

/// The text formats the row draws with, made on the first draw and again after a device change.
pub(crate) struct Formats {
    glyphs: IDWriteTextFormat,
    /// The small words (the question's, and a notice's) and the question's answers.
    question: question::Formats,
    /// The "A" of each text size (`TEXT_SIZE_GLYPHS`), centered in its button.
    text_sizes: [IDWriteTextFormat; 3],
    /// How far down each size's "A" moves so all three stand on one baseline, with the largest one's ink centered in
    /// its button: DirectWrite centers each line box (ascent plus descent), which leaves the capitals at different
    /// heights.
    text_size_drop: [f32; 3],
    /// Round ends for the weights' sample lines.
    round: ID2D1StrokeStyle1,
}

impl Formats {
    pub(crate) fn new(gfx: &Gfx) -> Result<Formats> {
        let glyphs = gfx.format(style::ICON_FONT, GLYPH_SIZE, DWRITE_FONT_WEIGHT_NORMAL)?;
        let question = question::Formats::new(gfx)?;
        let letter = |size: f32| gfx.format(style::UI_FONT, size, DWRITE_FONT_WEIGHT_NORMAL);
        let text_sizes = [letter(TEXT_SIZE_GLYPHS[0])?, letter(TEXT_SIZE_GLYPHS[1])?, letter(TEXT_SIZE_GLYPHS[2])?];
        // SAFETY: plain configuration of formats this function just made.
        unsafe {
            for centered in text_sizes.iter().chain([&glyphs]) {
                centered.SetTextAlignment(DWRITE_TEXT_ALIGNMENT_CENTER)?;
                centered.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_CENTER)?;
            }
        }
        let inks = [ink_of(gfx, &text_sizes[0])?, ink_of(gfx, &text_sizes[1])?, ink_of(gfx, &text_sizes[2])?];
        // The largest letter's ink is centered; its baseline (the bottom of a capital A's ink) is everyone's.
        let baseline = inks.iter().map(|(top, bottom)| (bottom - top) / 2.0).fold(0.0, f32::max);
        let text_size_drop = inks.map(|(_, bottom)| baseline - bottom);
        // SAFETY: plain creation of a stroke style on the factory the card draws with.
        let round = unsafe {
            gfx.d2d_factory.CreateStrokeStyle(
                &D2D1_STROKE_STYLE_PROPERTIES1 {
                    startCap: D2D1_CAP_STYLE_ROUND,
                    endCap: D2D1_CAP_STYLE_ROUND,
                    ..Default::default()
                },
                None,
            )?
        };
        Ok(Formats { glyphs, question, text_sizes, text_size_drop, round })
    }
}

/// Where the letter's ink starts and ends, from the center of a box `format` centers it in (negative: above it).
/// The overhang metrics say how far the ink reaches past the layout box on each side (negative when inside it).
fn ink_of(gfx: &Gfx, format: &IDWriteTextFormat) -> Result<(f32, f32)> {
    const BOX: f32 = 64.0;
    let layout = gfx.layout(TEXT_SIZE_LETTER, format, BOX, BOX)?;
    // SAFETY: a plain query of the layout this function just made.
    let overhang: DWRITE_OVERHANG_METRICS = unsafe { layout.GetOverhangMetrics()? };
    let half = BOX / 2.0;
    Ok((-overhang.top - half, half + overhang.bottom))
}

fn d2d(r: Rect) -> windows::Win32::Graphics::Direct2D::Common::D2D_RECT_F {
    rect(r.left, r.top, r.right, r.bottom)
}

/// 0xRRGGBB as an opaque Direct2D color.
fn opaque(rgb: u32) -> D2D1_COLOR_F {
    style::rgba(rgb, 1.0)
}

/// What a button shows, given the layer's state.
struct Look {
    chosen: bool,
    hovered: bool,
    pressed: bool,
    focused: bool,
    enabled: bool,
}

impl Editing {
    /// The row on a card `w` DIPs wide, for what this edit is on.
    pub(crate) fn row(&self, w: f32) -> CardRow {
        row(w, self.pdf.is_some())
    }

    /// Draws the row on a card `w` DIPs wide, at the context's current transform (the card's top left). `notice` is
    /// what takes the tool group's place, if anything does.
    pub(crate) fn draw_row(&mut self, gfx: &Gfx, dc: &ID2D1DeviceContext, w: f32, notice: Option<&str>) -> Result<()> {
        if self.formats.is_none() {
            self.formats = Some(Formats::new(gfx)?);
        }
        let row = self.row(w);
        let question = self.layer.discard_question();
        let words_only = question.is_some() || notice.is_some();
        for &(r, button) in &row.buttons {
            if words_only && !is_command(button) {
                continue;
            }
            let look = self.look_of(button);
            self.draw_button(dc, r, button, &look)?;
        }
        let Some(formats) = &self.formats else { return Ok(()) };
        if words_only {
            let slot = rect(row.tools.0, 0.0, row.tools.1, METRICS.height);
            if let Some(discard_selected) = question {
                let ringed = self.layer.discard_keyed().then_some(discard_selected);
                question::draw(dc, &formats.question, (row.tools.0, row.tools.1), ringed, self.answers)?;
            } else if let Some(text) = notice {
                draw_text(dc, text, &formats.question.words, slot, style::TEXT)?;
            }
        } else {
            for x in &row.dividers {
                let top = (METRICS.height - DIVIDER_H) / 2.0;
                // SAFETY: a plain fill on the open drawing session's context.
                unsafe { dc.FillRectangle(&rect(*x, top, x + 1.0, top + DIVIDER_H), &brush(dc, style::HAIRLINE)?) };
            }
        }
        Ok(())
    }

    /// Opens or closes the Style flyout, fading it in or out on the user tier when `animate` (`fade.rs`).
    pub(crate) fn set_flyout(&mut self, open: bool, animate: bool) {
        if self.flyout == open {
            return;
        }
        self.flyout = open;
        self.flyout_fade = fade::Fade::start(open, animate);
        if !open {
            self.flyout_hover = None;
            // A press begun in it goes with it, and the focus ring goes back to Style, as a menu gives it back to
            // the button it dropped from.
            if self.pressed.is_some_and(in_flyout) {
                self.pressed = None;
            }
            if self.focus.is_some_and(in_flyout) {
                self.focus = Some(RowButton::Style);
            }
        }
    }

    /// Draws the Style flyout over the picture while it is open, or fading out, on a card `w` DIPs wide.
    pub(crate) fn draw_flyout(&self, dc: &ID2D1DeviceContext, w: f32) -> Result<()> {
        let Some(opacity) = fade::opacity(self.flyout, self.flyout_fade, std::time::Instant::now()) else { return Ok(()) };
        let Some((panel, buttons)) = flyout(&self.row(w)) else { return Ok(()) };
        // A flyout's corners (`docs/design.md`, Corners).
        let radius = sill::shape::WINDOW_RADIUS;
        let tile = D2D1_ROUNDED_RECT { rect: d2d(panel), radiusX: radius, radiusY: radius };
        fade::draw_at(dc, opacity, || {
            // SAFETY: plain drawing on the open drawing session's context.
            unsafe {
                dc.FillRoundedRectangle(&tile, &brush(dc, style::HEADER)?);
                dc.DrawRoundedRectangle(&tile, &brush(dc, style::RIM)?, 1.0, None);
            }
            for (r, action) in buttons {
                let button = RowButton::Act(action);
                // The row's own hover never lands here; the flyout's does. Press, focus, and grayed come from the
                // row's state as for an inline button.
                let mut look = self.look_of(button);
                look.hovered = self.flyout_hover == Some(action) && look.enabled;
                self.draw_button(dc, r, button, &look)?;
            }
            Ok(())
        })
    }

    /// The Tab stops of `row` that can take the focus: the buttons drawn now (the commands alone while a notice
    /// takes the tool group's place) that aren't grayed, as Trim's walk skips its grayed buttons (WinUI's tab order
    /// holds enabled controls only). The focused button stays in even once it grays (Undo after the last step), so
    /// the walk goes on from it.
    pub(crate) fn tab_order(&self, row: &CardRow, notice: bool) -> Vec<RowButton> {
        let shown = |b: &RowButton| !notice || is_command(*b);
        let flyout_open = self.flyout && row.folded;
        row.tab_order(flyout_open).into_iter().filter(shown).filter(|b| self.enabled(*b) || self.focus == Some(*b)).collect()
    }

    /// What `at` (DIPs from the card's top left) lands on in the Style flyout of `row` while it is open.
    pub(crate) fn flyout_hit(&self, row: &CardRow, at: Point) -> FlyoutHit {
        let Some((panel, buttons)) = flyout(row).filter(|_| self.flyout) else { return FlyoutHit::Outside };
        match buttons.into_iter().find(|(r, _)| r.contains(at)) {
            Some((r, action)) => FlyoutHit::Button(r, action),
            None if panel.contains(at) => FlyoutHit::Panel,
            None => FlyoutHit::Outside,
        }
    }

    /// Whether a button takes presses now: not while the layer is busy, and not when it has nothing to do.
    pub(crate) fn enabled(&self, button: RowButton) -> bool {
        let prefs = self.layer.prefs();
        let styled = self.layer.styled_tool();
        !self.layer.is_busy()
            && match button {
                RowButton::Act(Action::Undo) => self.layer.can_undo(),
                RowButton::Act(Action::Redo) => self.layer.can_redo(),
                // A PDF form's field values would survive a page picture (`docs/canvas.md`, section 13.4); the layer
                // refuses it too.
                RowButton::Act(Action::Tool(Tool::Blackout)) => !self.pdf.as_ref().is_some_and(|pdf| pdf.form_fields()),
                RowButton::Act(Action::Color(n)) => styled != Tool::Blackout && prefs.swatch(n).is_some(),
                // The discard question is about the picture as it is; the layer won't turn it meanwhile.
                RowButton::Rotate => self.layer.discard_question().is_none(),
                _ => true,
            }
    }

    fn look_of(&self, button: RowButton) -> Look {
        let prefs = self.layer.prefs();
        let styled = self.layer.styled_tool();
        let chosen = match button {
            RowButton::Act(Action::Tool(t)) => self.layer.tool() == t,
            RowButton::Act(Action::Color(n)) => {
                styled != Tool::Blackout && prefs.swatch(n).is_some_and(|c| c == prefs.color(styled))
            }
            RowButton::Act(Action::Thickness(n)) => prefs.sizes[tool_row::Preferences::index(styled)] == n,
            RowButton::Style => self.flyout,
            _ => false,
        };
        let enabled = self.enabled(button);
        Look {
            chosen,
            hovered: self.hover == Some(button) && enabled,
            pressed: self.pressed == Some(button) && enabled,
            // The question's answers hold the only ring while it is up (`Card::yield_to_question`), and a grayed
            // button shows none, as Trim's don't.
            focused: self.focus == Some(button) && enabled && self.layer.discard_question().is_none(),
            enabled,
        }
    }

    fn draw_button(&self, dc: &ID2D1DeviceContext, r: Rect, button: RowButton, look: &Look) -> Result<()> {
        let Some(formats) = &self.formats else { return Ok(()) };
        let radius = sill::shape::CONTROL_RADIUS;
        // The fill and the focus ring share this rect on whole pixels, so the gap between them is even.
        let area = peep_viewer::snapped(dc, d2d(r));
        let tile = D2D1_ROUNDED_RECT { rect: area, radiusX: radius, radiusY: radius };
        let fill = if look.pressed {
            Some(PRESSED_FILL)
        } else if look.chosen && !matches!(button, RowButton::Act(Action::Color(_))) {
            Some(CHOSEN_FILL)
        } else if look.hovered {
            Some(HOVER_FILL)
        } else {
            None
        };
        // SAFETY: plain drawing on the open drawing session's context.
        unsafe {
            if let Some(alpha) = fill {
                dc.FillRoundedRectangle(&tile, &brush(dc, style::rgba(0xFFFFFF, alpha))?);
            }
        }
        // A disabled glyph (busy, or nothing to undo) takes the suite's disabled ink.
        let ink = if !look.enabled {
            style::TEXT_DISABLED
        } else if look.hovered || look.pressed || look.focused || look.chosen {
            style::TEXT
        } else {
            style::TEXT_DIM
        };
        let center = Vector2 { X: (r.left + r.right) / 2.0, Y: (r.top + r.bottom) / 2.0 };
        let prefs = self.layer.prefs();
        let glyph = match button {
            RowButton::Act(Action::Tool(t)) => Some(tool_row::tool_glyph(t)),
            RowButton::Act(Action::Undo) => Some(UNDO),
            RowButton::Act(Action::Redo) => Some(REDO),
            RowButton::Act(Action::Copy) => Some(COPY),
            RowButton::Act(Action::Save) => Some(SAVE),
            RowButton::Rotate => Some(crate::Action::Rotate.glyph()),
            RowButton::SaveMenu => Some(SAVE_ARROW),
            RowButton::Close => Some(CLOSE),
            _ => None,
        };
        if let Some(glyph) = glyph {
            draw_text(dc, glyph, &formats.glyphs, d2d(r), ink)?;
        }
        // SAFETY: plain drawing on the open drawing session's context.
        unsafe {
            match button {
                RowButton::Act(Action::Color(n)) => {
                    let dot = D2D1_ELLIPSE { point: center, radiusX: SWATCH_RADIUS, radiusY: SWATCH_RADIUS };
                    match prefs.swatch(n) {
                        Some(c) => {
                            dc.FillEllipse(&dot, &brush(dc, opaque(c))?);
                            dc.DrawEllipse(&dot, &brush(dc, style::rgba(0xFFFFFF, SWATCH_EDGE_ALPHA))?, 1.0, None);
                        }
                        // The custom swatch before the Dropper has picked: an empty ring.
                        None => dc.DrawEllipse(&dot, &brush(dc, ink)?, 1.0, None),
                    }
                    if look.chosen {
                        let ring = D2D1_ELLIPSE { point: center, radiusX: SWATCH_RADIUS + 2.5, radiusY: SWATCH_RADIUS + 2.5 };
                        dc.DrawEllipse(&ring, &brush(dc, style::TEXT)?, SWATCH_RING, None);
                    }
                }
                RowButton::Act(Action::Thickness(n)) if self.layer.styled_tool() == Tool::Text => {
                    let n = n.min(TEXT_SIZE_GLYPHS.len() - 1);
                    let shift = formats.text_size_drop[n];
                    let at = rect(r.left, r.top + shift, r.right, r.bottom + shift);
                    draw_text(dc, TEXT_SIZE_LETTER, &formats.text_sizes[n], at, ink)?;
                }
                RowButton::Act(Action::Thickness(n)) => {
                    let width = WEIGHT_LINES[n.min(WEIGHT_LINES.len() - 1)];
                    // The round ends add half the width at each end, so the line itself is that much shorter.
                    let half = (r.right - r.left) * WEIGHT_LINE_SHARE / 2.0 - width / 2.0;
                    let from = Vector2 { X: center.X - half, Y: center.Y };
                    let to = Vector2 { X: center.X + half, Y: center.Y };
                    dc.DrawLine(from, to, &brush(dc, ink)?, width, &formats.round);
                }
                RowButton::Style => {
                    // The chosen tool's color as a dot (black for a Black out), so the folded row still says it.
                    let styled = self.layer.styled_tool();
                    let c = if styled == Tool::Blackout { 0x000000 } else { prefs.color(styled) };
                    let dot = D2D1_ELLIPSE { point: center, radiusX: SWATCH_RADIUS, radiusY: SWATCH_RADIUS };
                    dc.FillEllipse(&dot, &brush(dc, opaque(c))?);
                    dc.DrawEllipse(&dot, &brush(dc, style::TEXT_DIM)?, 1.0, None);
                }
                _ => {}
            }
        }
        if look.focused {
            crate::actions::draw_focus_ring(dc, area, sill::shape::RingPlace::Outside)?;
        }
        Ok(())
    }
}

/// A divider's height, centered on the row (the strip's).
const DIVIDER_H: f32 = 16.0;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_style_flyout_stays_inside_the_narrowest_editing_card() {
        let min = tool_row::card_min_width(METRICS);
        for w in [min, min + 60.0, tool_row::card_inline_width(METRICS) - 1.0] {
            let (panel, buttons) = flyout(&row(w, false)).expect("a folded row has a Style button");
            assert!(panel.left >= 0.0 && panel.right <= w - METRICS.inset + 0.01, "panel {panel:?} on a card {w} wide");
            assert!(buttons.iter().all(|(r, _)| r.left >= panel.left && r.right <= panel.right));
        }
        // On a roomy folded card it still opens right under the Style button.
        let roomy = row(tool_row::card_inline_width(METRICS) - 1.0, false);
        let style_left = roomy.bounds(RowButton::Style).unwrap().left;
        assert!((flyout(&roomy).unwrap().1[0].0.left - style_left).abs() < 0.01);
    }

    #[test]
    fn the_rows_rotate_says_and_shows_what_the_cards_rotate_does() {
        assert_eq!(tool_row::card_tooltip(RowButton::Rotate, Tool::Pen), crate::Action::Rotate.tooltip(true));
        assert!(row(tool_row::card_min_width(METRICS), false).bounds(RowButton::Rotate).is_some());
        assert!(row(tool_row::card_inline_width(METRICS), true).bounds(RowButton::Rotate).is_none(), "not on a PDF");
    }
}
