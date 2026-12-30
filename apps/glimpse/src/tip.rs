//! A hover tooltip for the pill and the preview card, whose buttons are glyphs only: the suite's glass tooltip
//! (`sill::tip`), kept out of screen captures like the windows it labels, so it stays out of recordings. Its owner
//! creates it with its own window and drops it with that window.

use crate::capture::Rect;
use sill::tip::Area;
pub use sill::tip::Side;
use windows::{
    UI::Composition::{CompositionGraphicsDevice, Compositor},
    Win32::UI::WindowsAndMessaging::{SetWindowDisplayAffinity, WDA_EXCLUDEFROMCAPTURE},
    core::{Result, w},
};

pub struct Tip(sill::tip::Tip);

fn area(rect: Rect) -> Area {
    Area { x: rect.x, y: rect.y, w: rect.w, h: rect.h }
}

impl Tip {
    /// A hidden tooltip drawn at `scale` (the owner's DPI scale).
    pub fn new(scale: f64, compositor: &Compositor, device: &CompositionGraphicsDevice) -> Result<Self> {
        let tip = sill::tip::Tip::new(w!("GlimpseTip"), scale, compositor, device)?;
        // GLIMPSE_TEST_VISIBLE lets screen captures see it, as it does the card and the pill.
        if std::env::var_os("GLIMPSE_TEST_VISIBLE").is_none() {
            // SAFETY: a plain setter on the tooltip's own live window.
            unsafe { SetWindowDisplayAffinity(tip.hwnd(), WDA_EXCLUDEFROMCAPTURE) }?;
        }
        Ok(Tip(tip))
    }

    pub fn hide(&self) {
        self.0.hide();
    }

    /// Shows `words` centered on `side` of `anchor` (screen pixels), or on the other side when there's no room,
    /// inside `work`.
    pub fn show(&self, words: &str, anchor: Rect, work: Rect, side: Side) {
        if let Err(e) = self.0.show(words, area(anchor), area(work), side) {
            crate::app::log(&format!("tooltip: {e}"));
        }
    }

    /// Moves the tooltip `show` last drew without drawing it again.
    pub fn move_to(&self, anchor: Rect, work: Rect, side: Side) {
        if let Err(e) = self.0.move_to(area(anchor), area(work), side) {
            crate::app::log(&format!("tooltip: {e}"));
        }
    }
}
