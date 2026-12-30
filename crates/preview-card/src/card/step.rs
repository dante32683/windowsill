//! Stepping a shown card to content that can't draw a complete frame yet (a picture still decoding on its worker,
//! a video whose engine has no frame yet, `Content::ready`): the card keeps drawing what it shows, with no step motion, and swaps the new content in with
//! the usual step once it is ready (the suite's cohesion rules 1 and 4, `docs/design.md`). A further step replaces
//! the waiting content, and closing drops it.

use super::Card;
use crate::{Subject, watch};
use peep_viewer::{Content, Gfx, Size, style};
use std::time::Instant;
use windows::core::Result;

/// A step waiting for its content to be ready.
pub(super) struct Next {
    pub subject: Subject,
    pub content: Box<dyn Content>,
    /// The file's stamp, taken at the step, before its content opened (`set_content`).
    pub stamp: Option<Option<watch::Stamp>>,
    pub since: Instant,
    /// The hardware context a video's player opened on while the step waits (`open_on_hardware_early`); the card
    /// moves to it at the swap.
    pub device: Option<Gfx>,
}

impl<T> Card<T> {
    /// Whether a step to `content` waits: the card is on screen and settled into showing (not still cloaked for its
    /// first frame, not closing), and `content` can't draw a complete frame yet once its slow work has started.
    pub(crate) fn holds_step(&self, content: &mut dyn Content) -> bool {
        if !self.shown || self.cloaked_until_ready.is_some() || self.close_at.is_some() {
            return false;
        }
        content.prepare(self.room_for_next(), self.layout.scale);
        !content.ready()
    }

    /// The most room content stepped to may get, in DIPs: the monitor in full screen, else the layout's room, less
    /// the title row either way. A card resized smaller gives it less, which only makes its first decode wider than
    /// needed.
    pub(crate) fn room_for_next(&self) -> Size {
        let scale = self.layout.scale;
        let (w, h) = if self.full {
            let m = self.layout.monitor;
            ((m.right - m.left) as f32 / scale, (m.bottom - m.top) as f32 / scale)
        } else {
            (self.layout.room.w, self.layout.room.h)
        };
        Size { w: w.max(1.0), h: (h - style::HEADER_H).max(1.0) }
    }

    /// Called each turn: moves a waiting step's work on and swaps its content in once it is ready.
    pub(super) fn step_when_ready(&mut self) -> Result<()> {
        let (room, scale) = (self.room_for_next(), self.layout.scale);
        let Some(next) = self.next.as_mut() else { return Ok(()) };
        next.content.prepare(room, scale);
        if !next.content.ready() {
            return Ok(());
        }
        let Some(mut next) = self.next.take() else { return Ok(()) };
        let held = next.since.elapsed().as_millis();
        (self.log)(&format!("card {}: step held {held} ms for its next picture", next.subject.name));
        self.use_device(next.device.take(), &mut next.content, &next.subject);
        self.swap_in(next.subject, next.content, next.stamp, next.since)
    }

    /// Moves the card to the context a step's video (`content`, for `subject`) opened on, if any. A failed move leaves
    /// the card where it was, and the player, made for the other device, opens again on the card's context, where the
    /// swap's usual hardware path takes it (`hardware::reopen_video_on`).
    pub(super) fn use_device(&mut self, device: Option<Gfx>, content: &mut Box<dyn Content>, subject: &Subject) {
        let Some(gfx) = device else { return };
        if let Err(error) = self.move_to(gfx) {
            (self.log)(&format!("card {}: couldn't move to the video's device: {error}", self.subject.name));
            super::hardware::reopen_video_on(&self.gfx, content, subject.file.as_deref(), &subject.name);
        }
    }
}
