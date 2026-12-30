//! Rotate in the edit row (`docs/canvas.md`, section 14): the picture turns a quarter turn with every mark, the crop,
//! and typed text, as one step Undo and Redo take back and forth. The layer turns the marks (`Layer::rotate`,
//! `Model::turn`); the card turns the picture on screen to match (`Content::turn`, the same instant turn the card's
//! own Rotate shows) whenever the model's turns and the picture's differ, so a Rotate, an Undo, and a Redo all go
//! through one place (`follow_turns`). Nothing is written until Save or Copy, which render the turned picture
//! (`markup::export::render`); a Save of a turn alone keeps the card's lossless Rotate (`markup_save::save_marked`).

use crate::{card::Card, turns};
use flip::rotate::Turn;
use windows::{
    Win32::Foundation::E_FAIL,
    core::{Error, Result},
};

/// Quarter turns in a whole turn.
const QUARTERS: u8 = 4;
/// The reason the row gives if the picture on screen refused to turn.
const DIDNT_TURN: &str = "the picture didn't turn";

impl<T> Card<T> {
    /// The row's Rotate: a quarter turn clockwise, or the other way with Shift held, as the card's own Rotate turns
    /// (`turns::rotate_turn`).
    pub(crate) fn rotate_edit(&mut self) -> Result<()> {
        let clockwise = turns::rotate_turn(turns::shift_held()) == Turn::Clockwise;
        let animate = self.animate;
        let Some(editing) = self.editing.as_mut() else { return Ok(()) };
        editing.set_flyout(false, animate);
        let ask = editing.layer.rotate(clockwise, &editing.painter);
        self.follow(ask)
    }

    /// Turns the picture on screen to the model's turns, after a Rotate, an Undo, or a Redo. The applied crop's window
    /// goes first (a cropped picture doesn't turn, `Content::turn`), and `follow_crop` sets the turned one after.
    pub(crate) fn follow_turns(&mut self) -> Result<()> {
        let Some(editing) = self.editing.as_ref() else { return Ok(()) };
        let full = editing.layer.model().full;
        let wanted = editing.layer.model().turns();
        let quarters = (wanted + QUARTERS - editing.turned) % QUARTERS;
        if quarters == 0 {
            return Ok(());
        }
        let _ = self.content.set_window(None);
        if !self.content.turn(quarters) {
            // Every picture an edit can open turns (it is held still first, and its window was just cleared), so this
            // is a bug; the marks would no longer sit on what they were drawn over, so the row says so.
            (self.log)(&format!("card {}: markup couldn't turn the picture {quarters} quarter turns", self.title.name()));
            if let Some(editing) = self.editing.as_mut() {
                editing.layer.report_error("rotate", &Error::new(E_FAIL, DIDNT_TURN));
            }
            return self.redraw();
        }
        if let Some(editing) = self.editing.as_mut() {
            editing.turned = wanted;
        }
        (self.log)(&format!("card {}: markup turned the picture, now {} x {}", self.title.name(), full.width(), full.height()));
        // The card keeps its size (`frame::Keep::Size`), which edit mode already widened to the edit row.
        self.keep = Some(crate::frame::Keep::Size);
        self.relayout()
    }
}
