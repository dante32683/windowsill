//! Showing a card, and holding its first appearance until the content can draw a complete frame (the suite's
//! cohesion rule 1, `docs/design.md`): a picture still decoding on its worker (`Content::ready`) leaves the shown card
//! cloaked, so the host can still give it the keyboard (Space and Esc close it, a step replaces its content), and
//! `reveal_when_ready` draws it, uncloaks it, and starts the open motion once the content is ready.

use super::{Card, motion, window};
use std::time::Instant;
use windows::core::Result;

impl<T> Card<T> {
    /// Shows the card, growing out of the rectangle given to `grow_from`. It doesn't take the foreground; a host whose
    /// card takes the keyboard brings `hwnd()` to the front itself.
    pub fn show(&mut self) -> Result<()> {
        self.shown = true;
        let hold = !self.content.ready();
        if hold {
            window::cloak(self.render, self.hwnd, true);
            self.cloaked_until_ready = Some(Instant::now());
        }
        if let Err(error) = window::show(self.render, self.hwnd) {
            (self.log)(&format!("card {}: couldn't raise its windows: {error}", self.title.name()));
        }
        if hold { Ok(()) } else { self.open_motion() }
    }

    /// True while a shown card is still cloaked, waiting for its first complete frame. A host whose launcher waits
    /// for it with `WaitForInputIdle` (Glimpse's `edit`) ticks without waiting for messages until this turns false,
    /// so the launcher's own window doesn't go before this one is on screen.
    pub fn is_held(&self) -> bool {
        self.cloaked_until_ready.is_some()
    }

    /// Called each turn after any redraw: uncloaks a held card once its content is ready.
    pub(super) fn reveal_when_ready(&mut self) -> Result<()> {
        let Some(since) = self.cloaked_until_ready else { return Ok(()) };
        if self.close_at.is_some() || !self.content.ready() {
            return Ok(());
        }
        self.cloaked_until_ready = None;
        // Ready can turn true between draws (a decode landing on its worker): draw it before it shows.
        self.redraw()?;
        let held = since.elapsed().as_millis();
        (self.log)(&format!("card {}: held {held} ms for its first complete frame", self.title.name()));
        window::cloak(self.render, self.hwnd, false);
        self.open_motion()
    }

    /// Starts the open motion once the shown card has been composed.
    fn open_motion(&mut self) -> Result<()> {
        // Wait for the refresh that composes the shown window: a motion that starts before then is already mostly over
        // when the window first appears. On DWM's clock (`sill::motion::wait_for_refresh`), not `DwmFlush`, which can
        // wait seconds for something else on screen to change and holds the host's whole thread meanwhile.
        sill::motion::wait_for_refresh();
        // Composed once: the first visible frame of the host's open (`timed::OPEN`); the motion after it runs in DWM.
        sill::latency::finish(crate::timed::OPEN);
        let running = motion::open(&self.tree, self.rect, self.desktop, self.grow_from, self.animate)?;
        self.settling(running);
        Ok(())
    }
}
