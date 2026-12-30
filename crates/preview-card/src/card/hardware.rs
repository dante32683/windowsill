//! Moving a card's drawing to a hardware device when its content needs the GPU (a video, a large image being
//! zoomed).

use super::Card;
use crate::spare::{self, Hardware};
use peep_viewer::{Content, Gfx, Kind, Renderer};
use std::{
    path::Path,
    time::{Duration, Instant},
};
use windows::core::Result;

/// Whether `content` draws in software while a worker makes the GPU device it asks for (`spare::start_warming`),
/// starting that worker if needed: a still picture can (it draws the same either way, only slower to redraw), when
/// no device is kept yet. A video can't: Media Foundation decodes on the GPU device itself. False when a device is
/// kept, or when the last worker failed (the caller then makes the device on its own thread, which reports why).
pub(super) fn warms_first(content: &dyn Content, keep: Duration) -> bool {
    if content.kind() != Kind::Image {
        return false;
    }
    let state = spare::warm_state().unwrap_or_else(|| spare::start_warming(keep));
    state == Hardware::Warming
}

impl<T> Card<T> {
    /// Called each turn: once the GPU device a picture waited for has landed (`warms_first`), moves the card there and
    /// redraws. If the worker couldn't make one, the card makes it on its own thread as it would with no worker
    /// (`use_hardware_if_needed`), once, rather than starting another worker each turn. Starts no worker.
    pub(super) fn move_when_device_lands(&mut self) -> Result<()> {
        let waiting = self.keep_device.is_some()
            && self.gfx.renderer != Renderer::Hardware
            && !self.no_hardware
            && self.content.kind() == Kind::Image
            && self.content.needs_hardware();
        if !waiting {
            return Ok(());
        }
        match spare::warm_state() {
            Some(Hardware::Ready) => self.redraw(),
            Some(Hardware::Failed) => {
                if let Err(error) = self.move_to_hardware() {
                    self.no_hardware = true;
                    (self.log)(&format!("card {}: no GPU device: {error}", self.subject.name));
                }
                self.redraw()
            }
            Some(Hardware::Warming) | None => Ok(()),
        }
    }

    /// Content that needs the GPU (`Content::needs_hardware`: a video opened on the software renderer, or a large
    /// image being zoomed) gets a hardware device, and the card moves its drawing there. The card stays on that
    /// device for whatever it shows next. Without a GPU device a video becomes the viewer's "can't play" card and
    /// an image stays on the software renderer. Called before a draw, so the new surface is never shown empty.
    pub(crate) fn use_hardware_if_needed(&mut self) {
        if !self.content.needs_hardware() {
            return;
        }
        if self.gfx.renderer != Renderer::Hardware
            && !self.no_hardware
            && !self.keep_device.is_some_and(|keep| warms_first(self.content.as_ref(), keep))
            && let Err(error) = self.move_to_hardware()
        {
            self.no_hardware = true;
            (self.log)(&format!("card {}: no GPU device: {error}", self.subject.name));
        }
        if let Some(loaded) = self.content.take_loaded(&self.gfx) {
            self.content = loaded;
            self.content.set_name(&self.subject.name);
        }
    }

    /// Replaces the card's software graphics context with a hardware one. On an error the card keeps the old one.
    fn move_to_hardware(&mut self) -> Result<()> {
        self.move_to(spare::take_gfx(Renderer::Hardware)?)
    }

    /// A hardware context for a video stand-in a step is about to show (`Content::opens_on_hardware`): its player
    /// opens on it now, so the step can wait for the first frame, and the card moves to it when the step swaps in
    /// (`move_to`). None when the card is already on the GPU (the player opens on the card's own context), the
    /// content isn't such a stand-in, or no GPU device can be had (the old path then runs at the swap).
    pub(super) fn open_on_hardware_early(&mut self, content: &mut Box<dyn Content>) -> Option<Gfx> {
        if !content.opens_on_hardware() || self.no_hardware {
            return None;
        }
        let device = if self.gfx.renderer == Renderer::Hardware {
            None
        } else {
            match spare::take_gfx(Renderer::Hardware) {
                Ok(gfx) => Some(gfx),
                Err(error) => {
                    (self.log)(&format!("card: no GPU device for the next video yet: {error}"));
                    return None;
                }
            }
        };
        if let Some(loaded) = content.take_loaded(device.as_ref().unwrap_or(&self.gfx)) {
            *content = loaded;
        }
        device
    }

    /// Moves the card's drawing to `gfx`. On an error the card keeps its context. The old context stays kept until
    /// the next draw shows the move works (`settle_move`).
    pub(super) fn move_to(&mut self, gfx: Gfx) -> Result<()> {
        let started = Instant::now();
        let old = self.switch_device(gfx)?;
        // Two moves before a draw go back to where the card was drawn last.
        self.moved_from.get_or_insert(old);
        self.reusable_gfx = true;
        (self.log)(&format!(
            "card {}: moved to the GPU in {:.0} ms",
            self.subject.name,
            started.elapsed().as_secs_f64() * 1000.0
        ));
        Ok(())
    }

    /// Puts the tree, the title row, and the card's context on `gfx` together and returns the context left. On an
    /// error all three stay on the context the card has: `Tree::use_device` changes nothing when it fails, and a
    /// failed title row puts the tree back (best effort; its surfaces are then new and drawn by the caller's next
    /// draw, or the error closes the card).
    fn switch_device(&mut self, gfx: Gfx) -> Result<Gfx> {
        self.tree.use_device(&gfx, self.rect)?;
        if let Err(error) = self.title.use_device(&gfx) {
            let _ = self.tree.use_device(&self.gfx, self.rect);
            return Err(error);
        }
        let old = std::mem::replace(&mut self.gfx, gfx);
        // What the strip, Markup, and Trim made belonged to the context left.
        self.strip.forget_device();
        self.edit_forget_device();
        self.trim_forget_device();
        Ok(old)
    }

    /// Called with the result of every draw: the first frame on a context the card just moved to (`move_to`) commits
    /// the move. If that frame failed (a bitmap the new device couldn't make, `BeginDraw`, `EndDraw`), the card moves
    /// back to the context it left, stays there (`no_hardware`), and draws again, so the move never costs the card its
    /// content or the host the preview. A video, whose player belongs to the device it left, becomes the viewer's
    /// "can't play" card there, as with no GPU device at all. Returns that redraw's result.
    pub(super) fn settle_move(&mut self, drawn: Result<()>) -> Result<()> {
        let Some(old) = self.moved_from.take() else { return drawn };
        let Err(error) = drawn else { return Ok(()) };
        (self.log)(&format!(
            "card {}: first frame on the {:?} renderer failed: {error}; moving back",
            self.subject.name, self.gfx.renderer
        ));
        self.no_hardware = true;
        // If even going back fails, the card stays whole on the new context and the error is the host's to report.
        self.switch_device(old)?;
        reopen_video_on(&self.gfx, &mut self.content, self.subject.file.as_deref(), &self.subject.name);
        self.redraw()
    }
}

/// Opens `content` again on `gfx` when it is a video, whose player belongs to the device it was made on, after the
/// card couldn't move to that device or moved back from it. On a software context this gives the video's stand-in,
/// which the card's usual hardware path (`use_hardware_if_needed`) turns into a player on a new GPU device, or into
/// the viewer's "can't play" card. Other content draws on any device and stays.
pub(super) fn reopen_video_on(gfx: &Gfx, content: &mut Box<dyn Content>, file: Option<&Path>, name: &str) {
    if content.kind() == Kind::Media
        && let Some(file) = file
    {
        *content = peep_viewer::open(gfx, file);
        content.set_name(name);
    }
}
