//! The card's frame geometry: which edge or corner a point grabs, and where a drag puts the card. Plain
//! arithmetic in screen pixels, kept apart from the window code so the rules can be tested.

use crate::geometry::Px;
use peep_viewer::style;

/// The edges a point grabs: one for a side, two for a corner, none for everywhere else. Also the set of edges a
/// card lets the pointer drag (`Layout::resize`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Edges {
    pub left: bool,
    pub top: bool,
    pub right: bool,
    pub bottom: bool,
}

impl Edges {
    /// Every edge and corner: a card that resizes freely.
    pub const ALL: Edges = Edges { left: true, top: true, right: true, bottom: true };
    /// No edge: a card that doesn't resize.
    pub const NONE: Edges = Edges { left: false, top: false, right: false, bottom: false };

    pub fn any(self) -> bool {
        self.left || self.top || self.right || self.bottom
    }

    /// These edges, less the ones `allowed` leaves out.
    pub fn only(self, allowed: Edges) -> Edges {
        Edges {
            left: self.left && allowed.left,
            top: self.top && allowed.top,
            right: self.right && allowed.right,
            bottom: self.bottom && allowed.bottom,
        }
    }

    /// `card` widened by `out` pixels on each of these edges: the input window, which holds the outer part of the
    /// grab band on the edges that resize.
    pub fn grow(self, card: Px, out: i32) -> Px {
        let (l, t, r, b) = (i32::from(self.left), i32::from(self.top), i32::from(self.right), i32::from(self.bottom));
        Px { x: card.x - l * out, y: card.y - t * out, w: card.w + (l + r) * out, h: card.h + (t + b) * out }
    }
}

/// Which of the system's resize cursors fits a grab.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ResizeCursor {
    /// Left or right side.
    Horizontal,
    /// Top or bottom side.
    Vertical,
    /// Top-left or bottom-right corner.
    NorthwestSoutheast,
    /// Top-right or bottom-left corner.
    NortheastSouthwest,
}

pub fn cursor_for(edges: Edges) -> Option<ResizeCursor> {
    let horizontal = edges.left || edges.right;
    let vertical = edges.top || edges.bottom;
    match (horizontal, vertical) {
        (false, false) => None,
        (true, false) => Some(ResizeCursor::Horizontal),
        (false, true) => Some(ResizeCursor::Vertical),
        (true, true) if edges.left == edges.top => Some(ResizeCursor::NorthwestSoutheast),
        (true, true) => Some(ResizeCursor::NortheastSouthwest),
    }
}

pub fn pixels(dips: f32, scale: f32) -> i32 {
    (dips * scale).round() as i32
}

/// The outer part of the grab band, in pixels: how far the input window reaches past a resizable edge.
pub fn grab_out(scale: f32) -> i32 {
    pixels(style::RESIZE_GRAB_OUT, scale)
}

/// The edges a point at screen pixel (x, y) grabs on `card`. The grab band straddles each edge: a few DIPs
/// outside it (the input window reaches that far, see `Edges::grow`) and a few inside. Near a corner, the band
/// of the other side counts too, so corners are easy to hit. The caller drops the edges its card doesn't resize.
pub fn edges_at(card: Px, x: i32, y: i32, scale: f32) -> Edges {
    let (out, inside, corner) = (grab_out(scale), pixels(style::RESIZE_GRAB_IN, scale), pixels(style::RESIZE_CORNER, scale));
    let (right, bottom) = (card.right(), card.bottom());
    if x < card.x - out || x >= right + out || y < card.y - out || y >= bottom + out {
        return Edges::default();
    }
    let mut edges =
        Edges { left: x < card.x + inside, top: y < card.y + inside, right: x >= right - inside, bottom: y >= bottom - inside };
    if !edges.any() {
        return edges;
    }
    // A point on a side band that is close to a corner also grabs the neighboring side.
    if edges.left || edges.right {
        edges.top |= y < card.y + corner;
        edges.bottom |= y >= bottom - corner;
    }
    if edges.top || edges.bottom {
        edges.left |= x < card.x + corner;
        edges.right |= x >= right - corner;
    }
    edges
}

/// The smallest card a resize may make: the viewers' minimum content plus the title row, never more than
/// `bounds` (a tiny work area still has to hold the card).
pub fn min_size(scale: f32, bounds: Px) -> (i32, i32) {
    let (w, h) = (pixels(style::MIN_W, scale), pixels(style::MIN_H + style::HEADER_H, scale));
    (w.min(bounds.w), h.min(bounds.h))
}

/// The card `start` after the grabbed `edges` moved by (dx, dy). The opposite edges stay put; a dragged edge
/// stops at `bounds` and at the minimum size.
pub fn resized(start: Px, edges: Edges, dx: i32, dy: i32, min: (i32, i32), bounds: Px) -> Px {
    let (mut left, mut top, mut right, mut bottom) = (start.x, start.y, start.right(), start.bottom());
    if edges.left {
        left = (start.x + dx).clamp(bounds.x, (right - min.0).max(bounds.x));
    }
    if edges.right {
        right = (right + dx).clamp((left + min.0).min(bounds.right()), bounds.right());
    }
    if edges.top {
        top = (start.y + dy).clamp(bounds.y, (bottom - min.1).max(bounds.y));
    }
    if edges.bottom {
        bottom = (bottom + dy).clamp((top + min.1).min(bounds.bottom()), bounds.bottom());
    }
    Px { x: left, y: top, w: right - left, h: bottom - top }
}

/// The card `start` moved by (dx, dy), kept inside `bounds` (the card is never larger than they are).
pub fn moved(start: Px, dx: i32, dy: i32, bounds: Px) -> Px {
    let x = (start.x + dx).clamp(bounds.x, (bounds.right() - start.w).max(bounds.x));
    let y = (start.y + dy).clamp(bounds.y, (bounds.bottom() - start.h).max(bounds.y));
    Px { x, y, ..start }
}

/// How much of a card's title row stays on the work area when it is dragged toward a side, in DIPs: room to grab
/// it and see the buttons at its left end.
pub(crate) const ON_SCREEN: f32 = 96.0;

/// `start` moved by (dx, dy): free to go past the work area's sides and bottom while `ON_SCREEN` of its title row
/// (or all of a narrower card's) stays on it, and never above its top, where the title row would be out of reach.
/// Any card the user can move may be parked partly off the screen, as Windows lets a window go past the screen's
/// edge (learn.microsoft.com, Window Features), so it waits out of the way while the user works in Explorer
/// (hand check, 2026-11-23; before, only a kept card could).
pub(crate) fn moved_partly_off(start: Px, dx: i32, dy: i32, bounds: Px, scale: f32) -> Px {
    let keep = pixels(ON_SCREEN, scale).min(start.w);
    let header = pixels(style::HEADER_H, scale);
    let x = (start.x + dx).clamp(bounds.x - (start.w - keep), (bounds.right() - keep).max(bounds.x));
    let y = (start.y + dy).clamp(bounds.y, (bounds.bottom() - header).max(bounds.y));
    Px { x, y, ..start }
}

/// A remembered card size (DIPs) in pixels, held to `bounds` and the minimum so a size saved on a bigger
/// monitor still fits this one.
pub fn sized_to(dips: (f32, f32), scale: f32, bounds: Px) -> (i32, i32) {
    let min = min_size(scale, bounds);
    (pixels(dips.0, scale).clamp(min.0, bounds.w.max(min.0)), pixels(dips.1, scale).clamp(min.1, bounds.h.max(min.1)))
}

/// The card's size in pixels for a content that wants `content` DIPs: content plus the title row, at least the
/// minimum card, never more than `bounds`.
pub fn card_px(content: peep_viewer::Size, scale: f32, bounds: Px) -> (i32, i32) {
    let w = pixels(content.w.max(style::MIN_W), scale);
    let h = pixels(content.h.max(style::MIN_H) + style::HEADER_H, scale);
    (w.min(bounds.w), h.min(bounds.h))
}

/// Where a card of (w, h) pixels sits: at `at` (its top-left), or centered on `center` when the user moved it,
/// pushed back inside `bounds` either way.
pub fn place_in(w: i32, h: i32, bounds: Px, at: (i32, i32), center: Option<(i32, i32)>) -> Px {
    let (x, y) = match center {
        Some((cx, cy)) => (cx - w / 2, cy - h / 2),
        None => at,
    };
    moved(Px { x, y, w, h }, 0, 0, bounds)
}

/// What a layout of the same card at a new size holds still on screen (`Card::keep`, `kept`), so nothing the user is
/// looking at or pointing at moves (docs/design.md, cohesion rule 2).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Keep {
    /// The top edge and the center line: Trim's strip comes or goes below the picture, which stays still (UI review 2
    /// of `trim-ui`, 2026-11-16: growing about the center slid the picture 30 px), as QuickTime's trim bar does.
    Top,
    /// The whole card: a Rotate refits the turned picture inside the card it had, with room at its sides or above and
    /// below, as macOS Quick Look and Preview do, so nothing moves under the pointer for the next press (chosen
    /// 2026-11-24, after check 27: the card reshaping around the turned picture "feels a bit odd"). Only a card
    /// pushed back inside the work area moves.
    Size,
}

/// Where the card goes for a layout at `target`'s size, holding what `keep` names in `before`, pushed back inside
/// `bounds`.
pub fn kept(keep: Keep, before: Px, target: Px, bounds: Px) -> Px {
    match keep {
        Keep::Top => place_in(target.w, target.h, bounds, (before.x + (before.w - target.w) / 2, before.y), None),
        Keep::Size => place_in(before.w, before.h, bounds, (before.x, before.y), None),
    }
}

/// The card `card` widened by `by` pixels on its left (narrowed when `by` is negative): the content's pinned side list
/// came or went (`Content::take_dock`). The right edge stays, so what lies right of the list keeps its place on
/// screen. Where `bounds` has no room on the left, the card moves right instead; a card wider than `bounds` takes
/// their width, and the content narrows. Never narrower than `min_w`.
pub fn widened_left(card: Px, by: i32, min_w: i32, bounds: Px) -> Px {
    let w = (card.w + by).max(min_w).min(bounds.w);
    let x = (card.right() - w).clamp(bounds.x, (bounds.right() - w).max(bounds.x));
    Px { x, w, ..card }
}

/// Where the card `card` goes when the content's pinned side list comes (`by` > 0 pixels, its width) or goes
/// (`by` < 0), and what the card gained for it. Coming, it widens on the left (`widened_left`) where the list then fits
/// beside the rest (`fits`, given a card width) and gains what the work area allowed; else it stays, the list lies
/// over the content, and it gains 0. Going, it narrows by what it `gained` (the list's width when unknown), keeping
/// its right edge, so a pin and an unpin give the card back its width.
pub fn redocked(card: Px, by: i32, gained: Option<i32>, min_w: i32, bounds: Px, fits: impl Fn(i32) -> bool) -> (Px, Option<i32>) {
    if by > 0 {
        let wide = widened_left(card, by, min_w, bounds);
        if fits(wide.w) { (wide, Some(wide.w - card.w)) } else { (card, Some(0)) }
    } else {
        (widened_left(card, -gained.unwrap_or(-by), min_w, bounds), None)
    }
}

/// A card `w` pixels wide (the size the user gave its kind), widened by the content's pinned side list, `list` pixels,
/// where the list fits beside the rest at the wider width (`fits`, given a card width); never wider than `bounds_w`.
pub fn with_side_list(w: i32, list: i32, bounds_w: i32, fits: impl Fn(i32) -> bool) -> i32 {
    let wide = (w + list).min(bounds_w);
    if list > 0 && fits(wide) { wide } else { w }
}

/// The middle of what lies right of a side list `list` pixels wide at the card `r`'s left: the anchor a stepped-to
/// card centers the same part of its own on, so the pages keep their place whether either file has the list.
pub fn middle_right_of(r: Px, list: i32) -> (i32, i32) {
    (r.x + (r.w + list) / 2, r.y + r.h / 2)
}

/// Whether a press that went down at `down` and is now at `up` is still within the system drag threshold.
pub fn within_drag(down: (i32, i32), up: (i32, i32), threshold: (i32, i32)) -> bool {
    down.0.abs_diff(up.0) < threshold.0.max(1) as u32 && down.1.abs_diff(up.1) < threshold.1.max(1) as u32
}

#[cfg(test)]
mod tests {
    use super::*;

    const CARD: Px = Px { x: 100, y: 100, w: 400, h: 300 };
    const BOUNDS: Px = Px { x: 0, y: 0, w: 1000, h: 800 };
    const MIN: (i32, i32) = (360, 256);

    #[test]
    fn a_card_goes_past_the_sides_but_keeps_its_title_row_in_reach() {
        let left = moved_partly_off(CARD, -2000, 0, BOUNDS, 1.0);
        assert_eq!(left.x, -(400 - 96), "96 DIPs of the row stay on the left edge");
        let right = moved_partly_off(CARD, 2000, 0, BOUNDS, 1.0);
        assert_eq!(right.x, 1000 - 96);
        let up = moved_partly_off(CARD, 0, -2000, BOUNDS, 1.0);
        assert_eq!(up.y, 0, "never above the top");
        let down = moved_partly_off(CARD, 0, 2000, BOUNDS, 1.0);
        assert_eq!(down.y, 800 - pixels(style::HEADER_H, 1.0), "the title row stays above the bottom");
    }

    fn only(left: bool, top: bool, right: bool, bottom: bool) -> Edges {
        Edges { left, top, right, bottom }
    }

    #[test]
    fn a_side_list_widens_the_card_to_the_left_keeping_the_right_edge() {
        // Room on the left: the right edge, and so the page, stays put; narrowing undoes it exactly.
        let card = Px { x: 400, y: 100, w: 400, h: 300 };
        let wide = widened_left(card, 281, MIN.0, BOUNDS);
        assert_eq!(wide, Px { x: 119, y: 100, w: 681, h: 300 });
        assert_eq!(wide.right(), card.right());
        assert_eq!(widened_left(wide, -281, MIN.0, BOUNDS), card);
    }

    #[test]
    fn without_room_on_the_left_the_card_moves_right_then_takes_the_screen_s_width() {
        // 100 pixels of room on the left: the card moves right by the rest.
        let shifted = widened_left(CARD, 281, MIN.0, BOUNDS);
        assert_eq!(shifted, Px { x: 0, y: 100, w: 681, h: 300 });
        // Wider than the screen: it takes the screen's width, and the content narrows.
        let card = Px { x: 50, y: 0, w: 900, h: 800 };
        assert_eq!(widened_left(card, 281, MIN.0, BOUNDS), Px { x: 0, y: 0, w: 1000, h: 800 });
        // Narrowing never goes under the smallest card, and keeps the right edge.
        let narrow = widened_left(Px { x: 0, y: 0, w: 500, h: 300 }, -281, MIN.0, BOUNDS);
        assert_eq!(narrow, Px { x: 140, y: 0, w: MIN.0, h: 300 });
        // A card at the screen's right edge stays inside it.
        let right = Px { x: 600, y: 0, w: 400, h: 300 };
        assert_eq!(widened_left(right, 281, MIN.0, BOUNDS), Px { x: 319, y: 0, w: 681, h: 300 });
    }

    #[test]
    fn a_side_list_that_wont_fit_leaves_the_card_and_unpinning_takes_back_what_was_gained() {
        let fits = |w: i32| w >= 601;
        // A work area too narrow for the list beside the pages: the card stays, and nothing comes off later.
        let small = Px { x: 0, y: 0, w: 560, h: 800 };
        let card = Px { x: 100, y: 0, w: 400, h: 300 };
        assert_eq!(redocked(card, 281, None, MIN.0, small, fits), (card, Some(0)));
        assert_eq!(redocked(card, -281, Some(0), MIN.0, small, fits).0, card, "an unpin there narrows nothing");
        // Clamped by the work area: the card gains 100, and unpinning takes back 100, not 281 (keeping the right
        // edge, where the pages are, as every narrowing does).
        let card = Px { x: 0, y: 0, w: 900, h: 300 };
        let (wide, gained) = redocked(card, 281, None, MIN.0, BOUNDS, fits);
        assert_eq!((wide, gained), (Px { x: 0, y: 0, w: 1000, h: 300 }, Some(100)));
        assert_eq!(redocked(wide, -281, gained, MIN.0, BOUNDS, fits), (Px { x: 100, ..card }, None));
        // Full room: 281 each way, the right edge kept.
        let card = Px { x: 400, y: 100, w: 400, h: 300 };
        let (wide, gained) = redocked(card, 281, None, MIN.0, BOUNDS, fits);
        assert_eq!(redocked(wide, -281, gained, MIN.0, BOUNDS, fits).0, card);
        // Resized by hand while pinned (gain unknown): the list's width comes off.
        let resized = Px { x: 100, w: 800, ..card };
        assert_eq!(redocked(resized, -281, None, MIN.0, BOUNDS, fits).0, Px { x: 381, w: 519, ..card });
    }

    #[test]
    fn a_remembered_size_takes_the_side_list_only_where_it_fits_beside_the_rest() {
        // `fits` stands for the PDF's rule at scale 1: 281 of list and 320 of pages.
        let fits = |w: i32| w >= 601;
        assert_eq!(with_side_list(400, 281, BOUNDS.w, fits), 681);
        assert_eq!(with_side_list(900, 281, BOUNDS.w, fits), BOUNDS.w, "never past the screen");
        // Too narrow even widened: the card keeps the user's size, and the list lies over the pages.
        assert_eq!(with_side_list(300, 281, BOUNDS.w, fits), 300);
        assert_eq!(with_side_list(400, 281, 560, fits), 400, "a screen too narrow for the list and the pages");
        assert_eq!(with_side_list(400, 0, BOUNDS.w, fits), 400, "no list");
    }

    #[test]
    fn the_anchor_is_the_middle_right_of_the_list_in_use() {
        // A pinned list lying over the pages in a narrow card takes no width (`Content::dock` is 0 there), so the
        // anchor is the card's middle, not 140 pixels right of it.
        assert_eq!(middle_right_of(CARD, 0), (300, 250));
        let wide = Px { x: 100, y: 100, w: 681, h: 300 };
        assert_eq!(middle_right_of(wide, 281), (581, 250), "the pages' middle, right of the list (381 to 781)");
    }

    #[test]
    fn sides_corners_and_the_middle_grab_different_edges() {
        assert_eq!(edges_at(CARD, 300, 250, 1.0), Edges::default());
        assert_eq!(edges_at(CARD, 102, 250, 1.0), only(true, false, false, false));
        assert_eq!(edges_at(CARD, 498, 250, 1.0), only(false, false, true, false));
        assert_eq!(edges_at(CARD, 300, 101, 1.0), only(false, true, false, false));
        assert_eq!(edges_at(CARD, 300, 399, 1.0), only(false, false, false, true));
        assert_eq!(edges_at(CARD, 101, 101, 1.0), only(true, true, false, false));
        assert_eq!(edges_at(CARD, 499, 399, 1.0), only(false, false, true, true));
        // Along a side but close to the corner counts as the corner.
        assert_eq!(edges_at(CARD, 102, 110, 1.0), only(true, true, false, false));
        assert_eq!(edges_at(CARD, 495, 388, 1.0), only(false, false, true, true));
        assert_eq!(edges_at(CARD, 495, 110, 1.0), only(false, true, true, false));
        assert_eq!(edges_at(CARD, 110, 395, 1.0), only(true, false, false, true));
        // Past the corner length, a side is just a side.
        assert_eq!(edges_at(CARD, 102, 130, 1.0), only(true, false, false, false));
    }

    #[test]
    fn the_band_reaches_a_little_outside_the_card_but_not_far() {
        let out = style::RESIZE_GRAB_OUT as i32;
        assert!(edges_at(CARD, 100 - out, 250, 1.0).left);
        assert_eq!(edges_at(CARD, 100 - out - 1, 250, 1.0), Edges::default());
        assert!(edges_at(CARD, 500 + out - 1, 250, 1.0).right);
        assert_eq!(edges_at(CARD, 500 + out, 250, 1.0), Edges::default());
    }

    #[test]
    fn the_band_scales_with_the_display() {
        // 6 DIPs inside is 12 px at 200%.
        assert!(edges_at(CARD, 111, 250, 2.0).left);
        assert!(!edges_at(CARD, 111, 250, 1.0).left);
    }

    #[test]
    fn a_card_that_keeps_one_edge_fixed_never_grabs_it() {
        // A card right of a list resizes from its right, top, and bottom; its left edge faces the list.
        let away = only(false, true, true, true);
        assert_eq!(edges_at(CARD, 102, 250, 1.0).only(away), Edges::NONE);
        // The top-left corner is just the top.
        assert_eq!(edges_at(CARD, 101, 101, 1.0).only(away), only(false, true, false, false));
        // The input window reaches out only on the edges that resize.
        let out = 4;
        assert_eq!(away.grow(CARD, out), Px { x: 100, y: 96, w: 404, h: 308 });
        assert_eq!(Edges::NONE.grow(CARD, out), CARD);
    }

    #[test]
    fn each_grab_has_its_cursor() {
        assert_eq!(cursor_for(Edges::default()), None);
        assert_eq!(cursor_for(only(true, false, false, false)), Some(ResizeCursor::Horizontal));
        assert_eq!(cursor_for(only(false, true, false, false)), Some(ResizeCursor::Vertical));
        assert_eq!(cursor_for(only(true, true, false, false)), Some(ResizeCursor::NorthwestSoutheast));
        assert_eq!(cursor_for(only(false, false, true, true)), Some(ResizeCursor::NorthwestSoutheast));
        assert_eq!(cursor_for(only(false, true, true, false)), Some(ResizeCursor::NortheastSouthwest));
        assert_eq!(cursor_for(only(true, false, false, true)), Some(ResizeCursor::NortheastSouthwest));
    }

    #[test]
    fn dragging_a_side_moves_only_that_side() {
        let r = resized(CARD, only(false, false, true, false), 50, 999, MIN, BOUNDS);
        assert_eq!(r, Px { x: 100, y: 100, w: 450, h: 300 });
        let l = resized(CARD, only(true, false, false, false), -30, 0, MIN, BOUNDS);
        assert_eq!(l, Px { x: 70, y: 100, w: 430, h: 300 });
        let c = resized(CARD, only(true, true, false, false), 20, 10, MIN, BOUNDS);
        assert_eq!(c, Px { x: 120, y: 110, w: 380, h: 290 });
    }

    #[test]
    fn a_resize_stops_at_the_minimum_size_without_moving_the_far_edge() {
        let l = resized(CARD, only(true, false, false, false), 300, 0, MIN, BOUNDS);
        assert_eq!((l.x + l.w, l.w), (500, MIN.0));
        let b = resized(CARD, only(false, false, false, true), 0, -300, MIN, BOUNDS);
        assert_eq!((b.y, b.h), (100, MIN.1));
    }

    #[test]
    fn a_resize_stops_at_the_work_area() {
        let r = resized(CARD, only(false, false, true, true), 5000, 5000, MIN, BOUNDS);
        assert_eq!((r.x + r.w, r.y + r.h), (1000, 800));
        let l = resized(CARD, only(true, true, false, false), -5000, -5000, MIN, BOUNDS);
        assert_eq!((l.x, l.y), (0, 0));
        assert_eq!((l.x + l.w, l.y + l.h), (500, 400));
    }

    #[test]
    fn moving_keeps_the_card_inside_the_work_area() {
        assert_eq!(moved(CARD, 50, -20, BOUNDS), Px { x: 150, y: 80, ..CARD });
        assert_eq!(moved(CARD, -500, -500, BOUNDS), Px { x: 0, y: 0, ..CARD });
        assert_eq!(moved(CARD, 5000, 5000, BOUNDS), Px { x: 600, y: 500, ..CARD });
    }

    #[test]
    fn a_card_as_big_as_the_work_area_stays_put() {
        let full = Px { x: 0, y: 0, w: 1000, h: 800 };
        assert_eq!(moved(full, 40, 40, BOUNDS), full);
        assert_eq!(place_in(1000, 800, BOUNDS, (0, 0), Some((900, 700))), full);
    }

    #[test]
    fn the_minimum_never_exceeds_a_tiny_work_area() {
        let tiny = Px { x: 0, y: 0, w: 200, h: 150 };
        assert_eq!(min_size(1.0, tiny), (200, 150));
        assert_eq!(min_size(1.0, BOUNDS), (360, 256));
        assert_eq!(resized(Px { x: 0, y: 0, w: 200, h: 150 }, only(true, true, false, false), 500, 500, (200, 150), tiny).w, 200);
    }

    #[test]
    fn a_saved_size_is_held_to_this_monitor() {
        assert_eq!(sized_to((800.0, 600.0), 1.0, BOUNDS), (800, 600));
        assert_eq!(sized_to((800.0, 600.0), 1.5, BOUNDS), (1000, 800));
        assert_eq!(sized_to((5000.0, 5000.0), 1.0, BOUNDS), (1000, 800));
        assert_eq!(sized_to((10.0, 10.0), 1.0, BOUNDS), (360, 256));
    }

    #[test]
    fn content_gets_room_for_the_title_row_and_at_least_the_minimum_card() {
        let (w, h) = card_px(peep_viewer::Size { w: 800.0, h: 600.0 }, 1.0, BOUNDS);
        assert_eq!((w, h), (800, 600 + style::HEADER_H as i32));
        let (w, _) = card_px(peep_viewer::Size { w: 50.0, h: 20.0 }, 1.5, BOUNDS);
        assert_eq!(w, (style::MIN_W * 1.5).round() as i32);
        assert_eq!(card_px(peep_viewer::Size { w: 5000.0, h: 5000.0 }, 1.0, BOUNDS), (1000, 800));
    }

    #[test]
    fn placement_takes_the_hosts_spot_or_follows_a_center_and_stays_inside() {
        assert_eq!(place_in(400, 300, BOUNDS, (300, 250), None), Px { x: 300, y: 250, w: 400, h: 300 });
        assert_eq!(place_in(400, 300, BOUNDS, (300, 250), Some((200, 150))), Px { x: 0, y: 0, w: 400, h: 300 });
        assert_eq!(place_in(400, 300, BOUNDS, (300, 250), Some((990, 790))), Px { x: 600, y: 500, w: 400, h: 300 });
        assert_eq!(place_in(400, 300, BOUNDS, (900, -50), None), Px { x: 600, y: 0, w: 400, h: 300 });
    }

    #[test]
    fn a_media_click_is_cancelled_after_crossing_the_system_drag_threshold() {
        assert!(within_drag((-100, 200), (-97, 197), (4, 4)));
        assert!(!within_drag((-100, 200), (-96, 200), (4, 4)));
        assert!(!within_drag((-100, 200), (-100, 204), (4, 4)));
        assert!(!within_drag((i32::MIN, 0), (i32::MAX, 0), (4, 4)));
    }
}
