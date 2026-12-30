//! Folding a kept card to its title row (chosen 2026-11-16: "like a minimize but stays pinned"). The Fold button
//! beside a kept card's pin shrinks the card to its title row with the shared morph, the content held still and
//! clipped as the frame closes over it (`Card::relayout`); Unfold grows it back to the height it had, from the same
//! top edge. A double-click on the title row keeps its meaning (full screen), so folding has its own button: classic
//! Mac OS's WindowShade moved from a title double-click to a collapse box (Mac OS 8 Human Interface Guidelines,
//! "Collapsing a Window"), and a visible button is the discoverable form. The chevron points where the card's edge
//! goes: up (E70E) to fold, down (E70D) to unfold.

use crate::{Action, card::Card, frame, geometry::Px};
use peep_viewer::style;
use windows::core::Result;

/// A card's fold: the height (DIPs) to unfold to while it is folded, the rectangle the next layout goes to, and the full
/// card a collapse still draws until its morph ends.
#[derive(Debug, Default)]
pub(crate) struct Fold {
    unfold_h: Option<f32>,
    next: Option<Px>,
    /// While Fold's collapse morphs: the card it folded from, which the drawing surface stays the size of and every
    /// redraw lays out, so the content holds still and is clipped as the frame closes over it rather than vanishing
    /// at the start (`Card::relayout_for`). Taken when the morph ends (`Card::finish_collapse`).
    collapsing_from: Option<Px>,
}

impl Fold {
    pub(crate) fn folded(&self) -> bool {
        self.unfold_h.is_some()
    }

    /// Where the next layout puts the card, once: the folded or unfolded rectangle a toggle asked for, or a folded
    /// card's title row wherever it is now (a reload while folded keeps it folded).
    pub(crate) fn target(&mut self, now: Px, scale: f32) -> Option<Px> {
        if let Some(next) = self.next.take() {
            return Some(next);
        }
        self.folded().then(|| Px { h: frame::pixels(style::HEADER_H, scale), ..now })
    }

    /// Whether going from `before` to `target` is Fold's collapse, which draws the full card through its morph.
    pub(crate) fn collapses(&self, before: Px, target: Px) -> bool {
        self.folded() && target.h < before.h
    }

    /// Starts or ends a collapse's full-size drawing (`collapsing_from`); returns the one that was running.
    pub(crate) fn set_collapsing(&mut self, from: Option<Px>) -> Option<Px> {
        std::mem::replace(&mut self.collapsing_from, from)
    }

    /// The rectangle a redraw lays the card out in while a collapse runs, for a card resting on `rect`.
    pub(crate) fn drawn_rect(&self, rect: Px) -> Option<Px> {
        self.collapsing_from.map(|from| Px { h: from.h, ..rect })
    }
}

impl<T> Card<T> {
    /// Fold or Unfold on a kept card. Not in full screen, Markup, or Trim, which need the content.
    pub fn toggle_fold(&mut self) -> Result<()> {
        if !self.strip.kept || self.full || self.is_editing() || self.is_trimming() {
            return Ok(());
        }
        self.finish_grab();
        let rect = self.rect;
        let next = match self.fold.unfold_h.take() {
            Some(h) => {
                let bounds = self.bounds();
                let h = frame::pixels(h, self.layout.scale).min(bounds.h);
                Px { y: rect.y.min(bounds.bottom() - h), h, ..rect }
            }
            None => {
                self.fold.unfold_h = Some(rect.h as f32 / self.layout.scale);
                // The facts flyout hangs below the title row, where a folded card has nothing.
                self.drop_info();
                Px { h: frame::pixels(style::HEADER_H, self.layout.scale), ..rect }
            }
        };
        self.fold.next = Some(next);
        self.strip.folded = self.fold.folded();
        self.set_focus(self.strip.focus.map(|focus| match focus {
            Action::Fold | Action::Unfold if self.strip.folded => Action::Unfold,
            Action::Fold | Action::Unfold => Action::Fold,
            other => other,
        }));
        self.refresh_strip_ends();
        self.relayout()
    }

    pub fn is_folded(&self) -> bool {
        self.fold.folded()
    }

    /// Ends a collapse once its morph has: the surface shrinks to the title row it now rests as, and draws it.
    pub(crate) fn finish_collapse(&mut self) -> Result<()> {
        if self.fold.set_collapsing(None).is_none() {
            return Ok(());
        }
        self.tree.resize_surface(self.rect)?;
        self.redraw()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_folded_card_stays_a_title_row_through_a_relayout() {
        let mut fold = Fold { unfold_h: Some(300.0), ..Fold::default() };
        let now = Px { x: 10, y: 20, w: 400, h: 300 };
        assert_eq!(fold.target(now, 1.0), Some(Px { h: frame::pixels(style::HEADER_H, 1.0), ..now }));
        let unfolded = Px { h: 300, ..now };
        fold = Fold { next: Some(unfolded), ..Fold::default() };
        assert_eq!(fold.target(now, 1.0), Some(unfolded));
        assert_eq!(fold.target(now, 1.0), None, "only once");
    }

    #[test]
    fn a_collapse_draws_the_full_card_until_its_morph_ends() {
        let full = Px { x: 10, y: 20, w: 400, h: 300 };
        let row = Px { h: frame::pixels(style::HEADER_H, 1.0), ..full };
        let mut fold = Fold { unfold_h: Some(300.0), ..Fold::default() };
        assert!(fold.collapses(full, row));
        assert!(!fold.collapses(row, row), "a relayout of a folded card is no collapse");
        fold.set_collapsing(Some(full));
        assert_eq!(fold.drawn_rect(row), Some(full), "laid out at the full height, from the same top");
        assert_eq!(fold.set_collapsing(None), Some(full));
        assert_eq!(fold.drawn_rect(row), None);
        assert!(!Fold::default().collapses(full, row), "an unfolded card shrinking is no collapse");
    }
}
