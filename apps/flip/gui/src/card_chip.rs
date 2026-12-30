//! The card's close chip: the shared `sill::close_chip` window, fed each frame from `Card::tick`. A child of
//! `card.rs` so it reads the card's private fields.

use super::*;

impl Card {
    /// Takes a click on the close chip. The caller treats it as a body click, which dismisses a finished card.
    pub fn take_chip_click(&self) -> bool {
        self.chip.as_ref().is_some_and(CloseChip::take_click)
    }

    /// Fades and places the close chip at the card's `placement` (x, y, w, h); returns true while it moves.
    /// It shows while `over`, and is gone at once once the card is leaving.
    pub(super) fn place_chip(
        &mut self,
        placement: (i32, i32, i32, i32),
        pointer: Option<POINT>,
        over: bool,
        dt: f64,
    ) -> bool {
        let Some(chip) = &mut self.chip else {
            return false;
        };
        // While work runs a click on the card does nothing (`main.rs`), so the chip stays away: a control that
        // shows but does nothing is a broken interaction.
        if self.exit.is_some() || self.busy {
            chip.hide();
            return false;
        }
        let frame = close_chip::Frame {
            card: rect(Rect {
                x: placement.0,
                y: placement.1,
                w: placement.2,
                h: placement.3,
            }),
            work: rect(self.work),
            scale: self.scale,
            pointer,
            wanted: over,
            dt,
            animate: self.animate,
        };
        chip.frame(&frame).unwrap_or_else(|e| {
            crate::app::log(&format!("card close chip: {e}"));
            false
        })
    }

    /// Where the close chip goes on the resting card while it may show (not during work or an exit), for a
    /// tooltip to keep clear of: the top row's tip above its button landed on the chip's X (ux review,
    /// 2026-11-26).
    pub(super) fn chip_spot(&self) -> Option<Rect> {
        if self.chip.is_none() || self.exit.is_some() || self.busy {
            return None;
        }
        let card = Rect {
            x: self.rest_x,
            y: self.y,
            w: self.w,
            h: self.h,
        };
        let spot = close_chip::place(rect(card), rect(self.work), self.scale);
        Some(Rect {
            x: spot.left,
            y: spot.top,
            w: spot.right - spot.left,
            h: spot.bottom - spot.top,
        })
    }
}

fn rect(r: Rect) -> RECT {
    RECT {
        left: r.x,
        top: r.y,
        right: r.x + r.w,
        bottom: r.y + r.h,
    }
}
