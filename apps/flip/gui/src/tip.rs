//! Flip's hover tooltip: the suite's glass tooltip (`sill::tip`), sharing the card's compositor and graphics
//! device. It never takes focus or pointer input, and its owner drops it with the card.

use crate::capture::Rect;
use sill::tip::{Area, Side};
use windows::{
    UI::Composition::{CompositionGraphicsDevice, Compositor},
    core::{Result, w},
};

pub struct Tip(sill::tip::Tip);

fn area(rect: Rect) -> Area {
    Area {
        x: rect.x,
        y: rect.y,
        w: rect.w,
        h: rect.h,
    }
}

impl Tip {
    /// A hidden tooltip drawn at `scale` (the owner's DPI scale).
    pub fn new(
        scale: f64,
        compositor: &Compositor,
        device: &CompositionGraphicsDevice,
    ) -> Result<Self> {
        sill::tip::Tip::new(w!("FlipTip"), scale, compositor, device).map(Tip)
    }

    pub fn hide(&self) {
        self.0.hide();
    }

    /// Shows `words` centered above `anchor` (screen pixels), or below it when there's no room or when above would
    /// cover the card's close chip at `chip`, inside `work`.
    pub fn show(&self, words: &str, anchor: Rect, work: Rect, chip: Option<Rect>) {
        let (anchor, work) = (area(anchor), area(work));
        let shown = match chip {
            Some(chip) => self
                .0
                .show_clear_of(words, anchor, work, Side::Above, area(chip)),
            None => self.0.show(words, anchor, work, Side::Above),
        };
        if let Err(e) = shown {
            crate::app::log(&format!("tooltip: {e}"));
        }
    }
}
