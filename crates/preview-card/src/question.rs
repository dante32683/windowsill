//! The discard question both rows ask: "Discard changes?" with Discard, then Keep editing, in the tool group's place
//! (the edit row, `edit_row.rs`) or the trim row's (`trim_mode.rs`). One layout, drawing, and hit test, so Markup
//! and Trim look and answer alike; the keys are `markup::question` (the layer needs them too).
//!
//! Keep editing is the default answer, drawn as an accent button as a WinUI dialog's default button is
//! (`AccentButtonStyle`): the accent fill with `TextOnAccentFillColorPrimary`, black in the dark theme. Discard is a
//! standard button. Both take WinUI's hover and pressed looks from `sill::button` (`Pointer` tracks them), and a
//! press answers on its release, as the rows' buttons act. The keyboard's answer carries the suite's focus ring once
//! Tab or an arrow has moved between the answers: WinUI draws focus visuals only for keyboard navigation, and AppKit
//! marks an alert's default button by its fill, not a ring (seen 2026-11-24: a ring from the start read as too
//! explicit). Until then Keep editing's accent fill alone says Enter gives it.

use crate::actions::ACTION_SIZE;
use markup::model::{Point, Rect};
use peep_viewer::{Gfx, brush, draw_text, rect, style};
use sill::button::{Kind, State};
use windows::{
    Win32::Graphics::{
        Direct2D::{Common::D2D_RECT_F, D2D1_ROUNDED_RECT, ID2D1DeviceContext},
        DirectWrite::{
            DWRITE_FONT_WEIGHT_NORMAL, DWRITE_PARAGRAPH_ALIGNMENT_CENTER, DWRITE_TEXT_ALIGNMENT_CENTER, IDWriteTextFormat,
        },
    },
    core::Result,
};

pub(crate) use markup::question::{Step, key};

const QUESTION: &str = "Discard changes?";
/// The question's room before the first button, and the two buttons' widths and the gap between them, in DIPs.
const QUESTION_W: f32 = 118.0;
const DISCARD_W: f32 = 70.0;
const KEEP_W: f32 = 100.0;
const ANSWER_GAP: f32 = 6.0;

/// The row's small text formats, made on the first draw and again after a device change: the question's words
/// (which a notice in the same place shares) and its answers, centered in their buttons.
#[derive(Clone)]
pub(crate) struct Formats {
    pub(crate) words: IDWriteTextFormat,
    answer: IDWriteTextFormat,
}

impl Formats {
    pub(crate) fn new(gfx: &Gfx) -> Result<Formats> {
        let words = gfx.format(style::UI_FONT, style::SMALL_SIZE, DWRITE_FONT_WEIGHT_NORMAL)?;
        let answer = gfx.format(style::UI_FONT, style::SMALL_SIZE, DWRITE_FONT_WEIGHT_NORMAL)?;
        // SAFETY: plain configuration of formats this function just made.
        unsafe {
            answer.SetTextAlignment(DWRITE_TEXT_ALIGNMENT_CENTER)?;
            answer.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_CENTER)?;
            words.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_CENTER)?;
        }
        Ok(Formats { words, answer })
    }
}

/// The two answer buttons for a question whose text starts at `left`: (box, true for Discard).
pub(crate) fn answers(left: f32) -> [(Rect, bool); 2] {
    let top = (style::HEADER_H - ACTION_SIZE) / 2.0;
    let left = left + QUESTION_W;
    let discard = Rect { left, top, right: left + DISCARD_W, bottom: top + ACTION_SIZE };
    let keep = Rect { left: discard.right + ANSWER_GAP, right: discard.right + ANSWER_GAP + KEEP_W, ..discard };
    [(discard, true), (keep, false)]
}

/// The answer under the point `at` (DIPs from the card's top left), true for Discard.
pub(crate) fn hit(left: f32, at: Point) -> Option<bool> {
    answers(left).into_iter().find(|(r, _)| r.contains(at)).map(|(_, discard)| discard)
}

/// The pointer on the answers of a question whose text starts at `left`: the answer it is over and the one a press
/// began on, true for Discard. Each row keeps one and calls it only while its question is up.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Pointer {
    hover: Option<bool>,
    pressed: Option<bool>,
}

impl Pointer {
    /// The pointer moved to `at` (None: off the question, or no question up). True when the look changed.
    pub(crate) fn hover(&mut self, left: f32, at: Option<Point>) -> bool {
        let hover = at.and_then(|at| hit(left, at));
        std::mem::replace(&mut self.hover, hover) != hover
    }

    /// A press at `at`: true when it landed on an answer, which shows pressed until the release.
    pub(crate) fn press(&mut self, left: f32, at: Point) -> bool {
        self.pressed = hit(left, at);
        self.pressed.is_some()
    }

    /// Whether a press on an answer is held.
    pub(crate) fn pressing(&self) -> bool {
        self.pressed.is_some()
    }

    /// The press ended at `at`: the answer, when it was released on the one it began on.
    pub(crate) fn release(&mut self, left: f32, at: Point) -> Option<bool> {
        let pressed = self.pressed.take()?;
        (hit(left, at) == Some(pressed)).then_some(pressed)
    }

    /// The press was lost: nothing shows pressed.
    pub(crate) fn cancel(&mut self) {
        self.pressed = None;
    }

    fn state(&self, discard: bool) -> State {
        State::of(self.hover == Some(discard), self.pressed == Some(discard), true)
    }
}

fn d2d(r: Rect) -> D2D_RECT_F {
    rect(r.left, r.top, r.right, r.bottom)
}

/// Draws the question from `left` to `right` and its buttons as `pointer` has them, with the keyboard's ring on
/// the answer `ringed` names (true for Discard), or on none.
pub(crate) fn draw(
    dc: &ID2D1DeviceContext,
    formats: &Formats,
    (left, right): (f32, f32),
    ringed: Option<bool>,
    pointer: Pointer,
) -> Result<()> {
    draw_text(dc, QUESTION, &formats.words, rect(left, 0.0, right, style::HEADER_H), style::TEXT)?;
    let radius = sill::shape::CONTROL_RADIUS;
    for (r, discard) in answers(left) {
        let kind = if discard { Kind::Standard } else { Kind::Accent };
        let (fill, ink) = style::button_look(kind, pointer.state(discard));
        // On whole pixels: Keep editing's accent fill and its accent ring are told apart only by the gap.
        let area = peep_viewer::snapped(dc, d2d(r));
        let tile = D2D1_ROUNDED_RECT { rect: area, radiusX: radius, radiusY: radius };
        // SAFETY: plain drawing on the open drawing session's context.
        unsafe { dc.FillRoundedRectangle(&tile, &brush(dc, fill)?) };
        draw_text(dc, if discard { "Discard" } else { "Keep editing" }, &formats.answer, d2d(r), ink)?;
        if ringed == Some(discard) {
            // Outside the answer, so it reads on Keep editing's accent fill too.
            crate::actions::draw_focus_ring(dc, area, sill::shape::RingPlace::Outside)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn discard_comes_first_and_the_buttons_end_where_the_width_says() {
        let [(discard, first), (keep, second)] = answers(10.0);
        assert!(first && !second);
        assert!(discard.right < keep.left);
        assert_eq!(keep.left, discard.right + ANSWER_GAP);
    }

    #[test]
    fn a_press_lands_on_the_button_under_it_and_nowhere_else() {
        let [(discard, _), (keep, _)] = answers(10.0);
        let middle = |r: Rect| Point { x: (r.left + r.right) / 2.0, y: (r.top + r.bottom) / 2.0 };
        assert_eq!(hit(10.0, middle(discard)), Some(true));
        assert_eq!(hit(10.0, middle(keep)), Some(false));
        assert_eq!(hit(10.0, Point { x: 10.0, y: middle(keep).y }), None, "the question's words take no press");
    }

    #[test]
    fn a_press_answers_only_when_released_on_the_answer_it_began_on() {
        let [(discard, _), (keep, _)] = answers(10.0);
        let middle = |r: Rect| Point { x: (r.left + r.right) / 2.0, y: (r.top + r.bottom) / 2.0 };
        let mut pointer = Pointer::default();
        assert!(pointer.hover(10.0, Some(middle(discard))));
        assert_eq!(pointer.state(true), State::Hover);
        assert!(!pointer.hover(10.0, Some(middle(discard))), "no change, no redraw");
        assert!(pointer.press(10.0, middle(discard)));
        assert_eq!(pointer.state(true), State::Pressed);
        assert_eq!(pointer.state(false), State::Rest);
        assert_eq!(pointer.release(10.0, middle(keep)), None, "released on the other answer: nothing");
        assert!(!pointer.pressing());
        assert!(pointer.press(10.0, middle(keep)));
        assert_eq!(pointer.release(10.0, middle(keep)), Some(false));
        assert!(!pointer.press(10.0, Point { x: 10.0, y: middle(keep).y }), "the words aren't an answer");
        assert!(pointer.hover(10.0, None));
        assert_eq!(pointer.state(true), State::Rest);
    }
}
