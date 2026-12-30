//! Passing messages: a success whose result the card can't show ("Copied", a Save as copy's new name, a Black
//! out's original kept for Undo) shows as the suite's glass tip (`sill::tip::Tip::flash`) centered under the title
//! row's name. It fades in, stays a moment, and fades out by itself, leaving nothing in the title row (chosen
//! 2026-11-16). Failures stay in the notice slot until the next action (`Card::set_notice`), so none is missed.

use crate::card::Card;
use std::time::{Duration, Instant};

/// How long a short message ("Copied", "Path copied") stays, between its fade in and fade out.
const HOLD_SHORT: Duration = Duration::from_millis(1500);
/// How long a longer one ("Original kept a day for Undo", "Saved as photo (markup).png") stays: time to read it.
const HOLD_SENTENCE: Duration = Duration::from_millis(3000);
/// A message of at most this many words is short.
const SHORT_WORDS: usize = 2;

/// How long `words` stay.
fn hold_for(words: &str) -> Duration {
    if words.split_whitespace().count() <= SHORT_WORDS { HOLD_SHORT } else { HOLD_SENTENCE }
}

/// The flash showing now, and when it is gone.
pub(crate) struct Flash {
    tip: sill::tip::Tip,
    until: Instant,
}

impl<T> Card<T> {
    /// Shows `words` under the name for a moment (`hold_for`). It replaces a flash still showing, and ends the
    /// notice slot's progress or an older failure ("Copying" once the copy is done), since the action finished. A
    /// tip that can't be made is logged; the action itself succeeded, so nothing more is said.
    pub fn flash(&mut self, words: &str) {
        if !self.title.notice.is_empty() {
            self.title.notice.clear();
            if let Err(error) = self.redraw() {
                (self.log)(&format!("card {}: redraw after a finished notice: {error}", self.title.name()));
            }
        }
        let scale = f64::from(self.layout.scale);
        let made = sill::tip::Tip::new(crate::card::TIP_CLASS, scale, &self.tree.compositor, &self.tree.device);
        let shown = made.and_then(|tip| {
            let (anchor, below) = (self.name_area(), sill::tip::Side::Below);
            // The anchor's own monitor: a card may lie across two.
            let work = sill::tip::work_area(anchor);
            let lasts = tip.flash(words, anchor, work, below, hold_for(words), self.animate)?;
            Ok(Flash { tip, until: Instant::now() + lasts })
        });
        match shown {
            Ok(flash) => self.flash = Some(flash),
            Err(error) => (self.log)(&format!("card {}: no tip for \"{words}\": {error}", self.title.name())),
        }
    }

    /// The card is closing: a flash still showing fades out now, with it.
    pub(crate) fn fade_flash(&mut self) {
        let Some(flash) = self.flash.as_mut() else { return };
        match flash.tip.fade_now(self.animate) {
            Ok(lasts) => flash.until = flash.until.min(Instant::now() + lasts),
            Err(_) => self.flash = None,
        }
    }

    /// When the flash is gone and its window can go: a turn for `tick`.
    pub(crate) fn flash_due(&self) -> Option<Instant> {
        self.flash.as_ref().map(|flash| flash.until)
    }

    /// Drops a flash that has faded out.
    pub(crate) fn drop_faded_flash(&mut self, now: Instant) {
        if self.flash.as_ref().is_some_and(|flash| flash.until <= now) {
            self.flash = None;
        }
    }

    /// The name's stretch of the title row (with its icon), in screen pixels: what a flash centers under.
    fn name_area(&self) -> sill::tip::Area {
        let s = self.layout.scale;
        let header = self.title.layout(self.rect.w as f32 / s);
        let left = header.icon_x.unwrap_or(header.name.0).min(header.name.0);
        let px = |dips: f32| (dips * s).round() as i32;
        let h = px(peep_viewer::style::HEADER_H);
        sill::tip::Area { x: self.rect.x + px(left), y: self.rect.y, w: px(header.name.1) - px(left), h }
    }
}
