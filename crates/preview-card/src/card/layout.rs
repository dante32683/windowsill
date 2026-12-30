//! Where the card goes and how it gets there: its windowed place (the remembered or fitted size where the user left
//! it), the morph to a new place when the content or its size changes, and the widening or narrowing on its left for a
//! content's pinned side list (`Content::take_dock`).
use super::Card;
use crate::{
    frame,
    geometry::{Outline, Px},
    motion,
    sizes::SizeSlot,
};
use peep_viewer::{Size, style};
use std::time::Instant;
use windows::core::Result;

impl<T> Card<T> {
    /// The card's place when it isn't full screen: the size remembered for this kind of content, else the one the
    /// content asks for, where the host puts a card that size (or centered where the user left it). Also how many
    /// pixels a pinned side list added to the remembered size (`Card::list_gain`; None for a fitted size, which has
    /// no width without the list to go back to).
    pub(super) fn windowed_rect(&self) -> (Px, Option<i32>) {
        let scale = self.layout.scale;
        let bounds = self.bounds();
        let (w, h, gain) = match self.sizes.get(SizeSlot::of(self.content.kind())) {
            Some(remembered) => {
                let (user_w, h) = frame::sized_to(remembered, scale, bounds);
                // A pinned side list comes on top of the size the user gave this kind (`remember_size` leaves it
                // out), where it fits beside the rest. Its width is what the content would take at the widest card.
                let list = self.list_px(bounds.w, h);
                let w = frame::with_side_list(user_w, list, bounds.w, |wide| self.list_px(wide, h) > 0);
                // The content lays itself out for the room it will have (Markdown does it lazily, from `fit`).
                self.content.fit(Size { w: w as f32 / scale, h: h as f32 / scale - style::HEADER_H }, scale);
                (w, h, Some(w - user_w))
            }
            None => {
                let room = self.layout.room;
                let room = Size { w: room.w.max(1.0), h: (room.h - style::HEADER_H).max(1.0) };
                let (w, h) = frame::card_px(self.content.fit(room, scale), scale, bounds);
                (w, h, None)
            }
        };
        let (w, h) = self.trim_room((w, h), bounds);
        // The anchor is the middle of what lies right of a pinned side list (`anchor_of`), so stepping between a file
        // with the list and one without keeps the pages where they were and adds or takes the list at their left.
        let dock = self.list_px(w, h);
        let anchor = if self.layout.movable { self.anchor.map(|(x, y)| (x - dock / 2, y)) } else { None };
        let placed = match anchor {
            Some(center) => self.parked(w, h, center),
            None => frame::place_in(w, h, bounds, (self.layout.origin)(w, h), None),
        };
        (placed, gain)
    }

    /// The pixels a pinned side list takes at the content's left in a card `w` by `h` pixels (`Content::dock`): 0
    /// where it doesn't fit beside the rest and lies over it.
    fn list_px(&self, w: i32, h: i32) -> i32 {
        frame::pixels(self.content.dock(self.content_size_of(w, h)), self.layout.scale)
    }

    /// Where the user left the card `r`, as the anchor `windowed_rect` centers the next card on: its middle, less a
    /// pinned side list at its left (`Content::dock`).
    pub(crate) fn anchor_of(&self, r: Px) -> (i32, i32) {
        frame::middle_right_of(r, self.list_px(r.w, r.h))
    }

    /// The content's pinned side list came or went (`Content::take_dock`, `by` DIPs, positive when it came): the card
    /// widens on its left by that much where the list then fits beside the rest, or narrows by what it gained for the
    /// list, with the usual morph, holding the content right of the list still (`frame::redocked`). Full screen,
    /// folded, editing, and trimming cards keep their size and only redraw: the content fits the list in or not at
    /// the size it has, and the next layout includes it.
    pub(crate) fn redock(&mut self, by: f32) -> Result<()> {
        if self.full || self.fold.folded() || self.editing.is_some() || self.trimming.is_some() {
            return self.redraw();
        }
        let bounds = self.bounds();
        let min_w = self.min_size(bounds).0;
        let h = self.rect.h;
        let by = frame::pixels(by, self.layout.scale);
        let (target, gain) = frame::redocked(self.rect, by, self.list_gain, min_w, bounds, |w| self.list_px(w, h) > 0);
        self.list_gain = gain;
        if target == self.rect {
            // The list didn't fit even widened, so it lies over the pages and the card stays as it is.
            return self.redraw();
        }
        // The card stays where the list put it, as a move by hand does.
        self.anchor = Some(self.anchor_of(target));
        self.morph_to(target, false, false)
    }

    /// Lays the card out again for the content it already shows (full screen, a size that arrived late, a file
    /// reloaded in place) and morphs to it.
    pub(crate) fn relayout(&mut self) -> Result<()> {
        self.relayout_for(false)
    }

    /// Lays the card out again and morphs to it: the frame goes from where it is drawn to its new rectangle, and
    /// when the picture is another one (`new_content`) the old picture fades out over the new. The same content
    /// at a new size (full screen, Trim's strip, a crop, a reload) only swaps: a faded snapshot would blend the
    /// title row's old and new text and the old and new picture (`motion::Change`).
    pub(super) fn relayout_for(&mut self, new_content: bool) -> Result<()> {
        let before = self.rect;
        let folding = if self.full { None } else { self.fold.target(before, self.layout.scale) };
        let target = match folding {
            Some(target) => target,
            None if self.full => Px::of(self.layout.monitor),
            None => {
                let (target, gain) = self.windowed_rect();
                self.list_gain = gain;
                target
            }
        };
        let target = match self.keep.take() {
            Some(keep) if !self.full => self.keeping(keep, before, target),
            _ => target,
        };
        self.morph_to(target, folding.is_some(), new_content)
    }

    /// `target`'s size placed so what `keep` names stays where it is in `before` (`frame::kept`), pushed back inside
    /// the bounds; a center the user left the card at follows it.
    pub(crate) fn keeping(&mut self, keep: frame::Keep, before: Px, target: Px) -> Px {
        let placed = frame::kept(keep, before, target, self.bounds());
        if self.anchor.is_some() {
            self.anchor = Some((placed.x + placed.w / 2, placed.y + placed.h / 2));
        }
        placed
    }

    /// Moves the card to `target` and morphs to it (`relayout_for`); `folding` when the target is a fold's.
    pub(crate) fn morph_to(&mut self, target: Px, folding: bool, new_content: bool) -> Result<()> {
        self.pending_click = None;
        self.pressed = None;
        self.content.cancel_pointer();
        let before = self.rect;
        // Taken before the card moves on: where the old card is drawn, which the morph starts from.
        let from = self.outline_now();
        // A collapse cut short left the surface at the card it folded from.
        let surface = self.fold.set_collapsing(None).unwrap_or(before);
        // Fold's collapse keeps the full card drawn, surface and all, while the frame closes over it
        // (`fold::Fold::collapsing_from`); without motion it has nothing to show and shrinks at once.
        let collapsing = folding && self.fold.collapses(before, target) && self.animate && self.shown && self.close_at.is_none();
        if collapsing {
            self.fold.set_collapsing(Some(before));
        }
        let resized = !collapsing && (target.w != surface.w || target.h != surface.h);
        let kind = self.content.kind();
        let change = motion::Change::between(self.drawn_kind.unwrap_or(kind), kind);
        self.drawn_kind = Some(kind);
        // One fade at a time: stepping faster than a fade lasts redraws the newest picture under the one already
        // fading, so the card never shows a file it has already left.
        let fading = self.animate
            && self.shown
            && self.close_at.is_none()
            && self.fading_until.is_none()
            && new_content
            && change.needs_old()
            && self.tree.begin_crossfade()?;
        // The same content is laid out for the end of the morph and held still on screen inside the moving frame,
        // never scaled with it (UI review 3 of `trim-ui`: the stretched Trim row and title read as zoomed text).
        self.tree.pin_front((!new_content).then(|| motion::still_point(from, Outline::of(target))))?;
        self.rect = target;
        if let Err(error) = self.apply_rect(fading || resized) {
            // The new rectangle never took hold, so the card is still where it was. Putting the surface and the
            // windows back is best effort: the error below is the one reported.
            self.rect = before;
            self.fold.set_collapsing(None);
            if fading {
                self.tree.cancel_crossfade();
            } else if resized {
                let _ = self.tree.resize_surface(before);
            }
            let _ = self.place();
            return Err(error);
        }
        if fading {
            motion::fade_out(&self.tree, change)?;
            self.fading_until = Some(Instant::now() + change.ends_after());
        }
        if self.shown && self.close_at.is_none() {
            // A motion still running carries on from where it has the card; a settled card morphs from its old place.
            if let Some(running) = motion::morph(&self.tree, self.rect, self.desktop, from, self.animate)? {
                self.settling(Some(running));
            }
        }
        Ok(())
    }

    /// Draws the card at the new `self.rect` and places the windows there. `resize` when the drawing surface isn't
    /// that size yet.
    fn apply_rect(&mut self, resize: bool) -> Result<()> {
        if resize {
            self.tree.resize_surface(self.rect)?;
        }
        self.redraw()?;
        self.place()
    }
}
