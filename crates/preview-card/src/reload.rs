//! Opening the card's file again in place (a save landed, an Undo took one back, or the file changed on disk),
//! without the card blinking: the content swaps rather than fades (`Card::relayout`), a picture that is still
//! decoding waits while the card keeps drawing the old one, and a video keeps its old picture until the reopened clip
//! has a frame, so a reload never flashes the card black or empty.
//!
//! The wait for a picture is the one a step to another file already has (`card/step.rs`, cohesion rules 1 and 4 of
//! `docs/design.md`). Without it the reopened picture was drawn at once, before its decode landed on its worker, and
//! the card showed an empty content area for a frame or more (seen 2026-11-16: Undo after Markup + Save "went
//! black for a split sec then undid").

use crate::card::Card;
use peep_viewer::{Content, Kind, Size};
use std::time::{Duration, Instant};
use windows::{Win32::Graphics::Direct2D::ID2D1DeviceContext, core::Result};

/// How long a reload's old picture may stand in for the new clip at most, should the new one never show a frame
/// (a file that now fails to play): long enough for Media Foundation to open a clip, short enough not to mislead.
const HOLD_AT_MOST: Duration = Duration::from_secs(2);

/// What the card keeps across a reload (`Card::reloaded`).
#[derive(Default)]
pub(crate) struct Reloaded {
    /// The video the reload replaced, released, drawn over the new one until it shows a frame or `HOLD_AT_MOST`
    /// passes.
    held: Option<(Box<dyn Content>, Instant)>,
    /// The reopened file while it can't draw a complete frame yet (a picture decoding on its worker), and when it
    /// opened. The card keeps showing what it shows until it is ready (`Content::ready`, which the image viewer
    /// bounds with its own `HOLD_AT_MOST`), then swaps it in (`Card::reload_when_ready`).
    waiting: Option<(Box<dyn Content>, Instant)>,
    /// The content now loading is the same file reopened: when it arrives it swaps in, without the fade a new file
    /// gets (`Card::tick`).
    pub(crate) loading: bool,
}

impl<T> Card<T> {
    /// The file changed on disk: open it again in place. A scrolling view keeps its place, and a text view that was
    /// at its end follows the new end (a log being written). A picture that can't draw yet waits for its decode
    /// with the old one still on screen.
    pub(crate) fn reload(&mut self) -> Result<()> {
        let Some(file) = self.subject.file.clone() else { return Ok(()) };
        self.trimming = None; // The file changed (trim's own Save, or an outside write): its handles are stale.
        self.missing = false;
        self.pending_click = None;
        self.pressed = None;
        self.using_draw_fallback = false;
        self.recovery_refit = false;
        let opening = Instant::now();
        let mut fresh = peep_viewer::open(&self.gfx, &file);
        fresh.set_name(&self.subject.name);
        // The host's enlargement (Stash's 2x for small pictures) carries over: the reopened content starts at 1.
        fresh.set_max_zoom(self.content.max_zoom());
        if let Some(view) = self.content.view_state()
            && fresh.kind() == self.content.kind()
        {
            fresh.restore_view(view);
        }
        // A file read that has to be waited for (cloud, network) has its own waiting body, which `tick` swaps.
        if !fresh.pending() && self.holds_step(fresh.as_mut()) {
            // A reload already waiting is older than this one: it goes.
            self.reloaded.waiting = Some((fresh, opening));
            return Ok(());
        }
        self.reloaded.waiting = None;
        self.put_reloaded(fresh, opening)
    }

    /// Called each turn: moves a waiting reload's work on and swaps it in once it can draw (`Reloaded::waiting`).
    pub(crate) fn reload_when_ready(&mut self) -> Result<()> {
        let (room, scale) = (self.room_for_next(), self.layout.scale);
        let Some((fresh, _)) = self.reloaded.waiting.as_mut() else { return Ok(()) };
        fresh.prepare(room, scale);
        if !fresh.ready() {
            return Ok(());
        }
        self.settle_reload()
    }

    /// Swaps a waiting reload in now, ready or not: something is about to act on the content (a save, Markup), and
    /// it must act on the file as it is, not on the picture it replaced.
    pub(crate) fn settle_reload(&mut self) -> Result<()> {
        let Some((fresh, opening)) = self.reloaded.waiting.take() else { return Ok(()) };
        self.put_reloaded(fresh, opening)
    }

    /// When a waiting reload next needs a turn (its decode's wake), for `Card::tick`.
    pub(crate) fn reload_due(&self) -> Option<Instant> {
        self.reloaded.waiting.as_ref().and_then(|(fresh, _)| fresh.due())
    }

    /// Puts the reopened content `fresh` in the card and lays it out, keeping a video's old picture up until the new
    /// clip shows a frame.
    fn put_reloaded(&mut self, fresh: Box<dyn Content>, opening: Instant) -> Result<()> {
        let kind = self.content.kind();
        let mut old = std::mem::replace(&mut self.content, fresh);
        self.use_hardware_if_needed();
        self.start_loading();
        self.reloaded.loading = self.content.pending();
        if kind == Kind::Media
            && let Some(transport) = old.transport()
        {
            // Released, so the old preview stops playing and lets go of the file; its last frame stays.
            transport.release();
            self.reloaded.held = Some((old, Instant::now() + HOLD_AT_MOST));
        }
        (self.log)(&format!(
            "content {}: changed, reopened in {:.0} ms",
            self.title.name(),
            opening.elapsed().as_secs_f64() * 1000.0
        ));
        let relaid = self.relayout();
        self.log_content_notes();
        relaid
    }

    /// Draws the old picture over the content area while the reopened clip has none of its own yet (`Reloaded`),
    /// and lets it go once the new one shows or `HOLD_AT_MOST` has passed. Called after the content drew, so the
    /// new clip's frames keep arriving under it.
    pub(crate) fn paint_held(&mut self, dc: &ID2D1DeviceContext, area: Size) -> Result<()> {
        if self.held_done() {
            self.reloaded.held = None;
        }
        match self.reloaded.held.as_mut() {
            Some((old, _)) => old.draw(&self.gfx, dc, area),
            None => Ok(()),
        }
    }

    /// When the held picture must go at the latest, for the card's next turn (`Card::tick`).
    pub(crate) fn held_due(&self) -> Option<Instant> {
        self.reloaded.held.as_ref().map(|(_, until)| *until)
    }

    /// Whether the held picture should give way: the new clip shows a frame, or it has stood in long enough.
    pub(crate) fn held_done(&mut self) -> bool {
        let Some((_, until)) = self.reloaded.held.as_ref() else { return false };
        let expired = Instant::now() >= *until;
        expired || self.content.transport().is_none_or(|transport| transport.showing())
    }
}
