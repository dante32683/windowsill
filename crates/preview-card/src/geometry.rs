//! The card's pure geometry in screen pixels: its rectangle (`Px`), where its root visual rests in the render
//! window, and the poses the open and close motions start and end in.

use windows::Win32::Foundation::RECT;

/// The smallest scale a card starts from, so a tiny icon never collapses it to nothing.
const MIN_OPEN_SCALE: f32 = peep_viewer::style::MIN_OPEN_SCALE;

/// A rectangle in screen pixels, as left, top, width, and height.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Px {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}

impl Px {
    pub fn of(r: RECT) -> Px {
        Px { x: r.left, y: r.top, w: r.right - r.left, h: r.bottom - r.top }
    }

    pub fn rect(self) -> RECT {
        RECT { left: self.x, top: self.y, right: self.x + self.w, bottom: self.y + self.h }
    }

    pub fn right(self) -> i32 {
        self.x + self.w
    }

    pub fn bottom(self) -> i32 {
        self.y + self.h
    }

    pub fn contains(self, x: i32, y: i32) -> bool {
        (self.x..self.right()).contains(&x) && (self.y..self.bottom()).contains(&y)
    }

    fn center(self) -> (f32, f32) {
        (self.x as f32 + self.w as f32 / 2.0, self.y as f32 + self.h as f32 / 2.0)
    }
}

/// A card drawn away from where it rests: scaled by `sx` across and `sy` down around its center, then moved by
/// (`dx`, `dy`) pixels. The open and close motions animate between poses.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Pose {
    pub dx: f32,
    pub dy: f32,
    pub sx: f32,
    pub sy: f32,
}

/// The card's outline as it is drawn on screen, in screen pixels: where it rests, or where a motion has it (scaled
/// and moved, so fractional).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Outline {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

impl Outline {
    /// A card at rest on `card`.
    pub fn of(card: Px) -> Outline {
        Outline { x: card.x as f32, y: card.y as f32, w: card.w as f32, h: card.h as f32 }
    }

    /// A card resting on `card`, drawn in `pose`.
    pub fn posed(card: Px, pose: Pose) -> Outline {
        let (cx, cy) = card.center();
        let (w, h) = (card.w as f32 * pose.sx, card.h as f32 * pose.sy);
        Outline { x: cx + pose.dx - w / 2.0, y: cy + pose.dy - h / 2.0, w, h }
    }

    /// The outline the fraction `t` of the way from `self` to `to`.
    pub fn toward(self, to: Outline, t: f32) -> Outline {
        let mix = |a: f32, b: f32| a + (b - a) * t;
        Outline { x: mix(self.x, to.x), y: mix(self.y, to.y), w: mix(self.w, to.w), h: mix(self.h, to.h) }
    }

    fn center(self) -> (f32, f32) {
        (self.x + self.w / 2.0, self.y + self.h / 2.0)
    }
}

/// Top-left of a `w` by `h` card centered in `work`.
pub fn centered(work: RECT, w: i32, h: i32) -> (i32, i32) {
    (work.left + ((work.right - work.left) - w) / 2, work.top + ((work.bottom - work.top) - h) / 2)
}

/// The root visual's resting offset: the card's position relative to the corner of the render window, which covers
/// `desktop` (`window::desktop`).
pub fn rest_offset(card: Px, desktop: RECT) -> (f32, f32) {
    ((card.x - desktop.left) as f32, (card.y - desktop.top) as f32)
}

/// Where a card at rest on `card` starts when it grows out of `icon`: scaled down evenly around its center until it
/// covers the icon, then moved so that center sits on the icon's. The same pose is the close motion's end.
pub fn start_from(icon: RECT, card: Px) -> Pose {
    let icon = Px::of(icon);
    let s = (icon.w as f32 / card.w as f32).max(icon.h as f32 / card.h as f32).clamp(MIN_OPEN_SCALE, 1.0);
    let ((ix, iy), (cx, cy)) = (icon.center(), card.center());
    Pose { dx: ix - cx, dy: iy - cy, sx: s, sy: s }
}

/// The pose that draws a card resting on `card` exactly on `outline`: a close that cuts a morph short starts from
/// the outline the morph had reached, whose width and height are each partway to the card's.
pub fn pose_of(outline: Outline, card: Px) -> Pose {
    let ((ox, oy), (cx, cy)) = (outline.center(), card.center());
    Pose { dx: ox - cx, dy: oy - cy, sx: outline.w / card.w as f32, sy: outline.h / card.h as f32 }
}

#[cfg(test)]
mod tests {
    use super::*;

    const fn rect(left: i32, top: i32, right: i32, bottom: i32) -> RECT {
        RECT { left, top, right, bottom }
    }

    #[test]
    fn growth_covers_the_icon_and_centers_on_it() {
        let card = Px::of(rect(100, 100, 900, 500));
        let Pose { dx, dy, sx, sy } = start_from(rect(10, 20, 50, 60), card);
        assert!((sx - 0.1).abs() < 1e-6, "40 px icon over a 400 px tall card, got {sx}");
        assert_eq!(sx, sy, "the card grows without stretching");
        assert_eq!((dx, dy), (30.0 - 500.0, 40.0 - 300.0));
    }

    #[test]
    fn tiny_icons_stop_at_the_minimum_scale_and_huge_ones_at_full_size() {
        let card = Px::of(rect(0, 0, 1000, 1000));
        assert_eq!(start_from(rect(0, 0, 1, 1), card).sx, MIN_OPEN_SCALE);
        assert_eq!(start_from(rect(0, 0, 5000, 5000), card).sx, 1.0);
    }

    #[test]
    fn the_root_rests_at_the_cards_position_on_its_monitor() {
        let monitor = rect(-1920, 0, 0, 1200);
        assert_eq!(rest_offset(Px::of(rect(-1500, 200, -300, 900)), monitor), (420.0, 200.0));
    }

    #[test]
    fn a_card_is_centered_in_the_work_area() {
        assert_eq!(centered(rect(0, 40, 1000, 840), 400, 200), (300, 340));
    }

    #[test]
    fn an_outlines_pose_has_its_own_width_and_height_scales() {
        let before = Px { x: 100, y: 100, w: 400, h: 300 };
        let after = Px { x: 50, y: 0, w: 800, h: 300 };
        // The old card was half as wide and just as tall: the two scales differ, so the outline is the old card's
        // exactly, not a card of the new shape fitted inside it.
        let pose = pose_of(Outline::of(before), after);
        assert_eq!(pose, Pose { dx: 300.0 - 450.0, dy: 250.0 - 150.0, sx: 0.5, sy: 1.0 });
        assert_eq!(Outline::posed(after, pose), Outline::of(before));
        // A card that keeps its size and place doesn't move at all.
        assert_eq!(pose_of(Outline::of(after), after), Pose { dx: 0.0, dy: 0.0, sx: 1.0, sy: 1.0 });
    }

    #[test]
    fn a_pose_draws_the_outline_it_describes() {
        let card = Px { x: 100, y: 200, w: 400, h: 300 };
        assert_eq!(Outline::posed(card, Pose { dx: 0.0, dy: 0.0, sx: 1.0, sy: 1.0 }), Outline::of(card));
        // Half size around the center (300, 350), then 10 px right.
        let half = Pose { dx: 10.0, dy: 0.0, sx: 0.5, sy: 0.5 };
        assert_eq!(Outline::posed(card, half), Outline { x: 210.0, y: 275.0, w: 200.0, h: 150.0 });
        // A grow or shrink of one side only: wider, no taller.
        let wide = Pose { dx: 0.0, dy: 0.0, sx: 1.5, sy: 1.0 };
        assert_eq!(Outline::posed(card, wide), Outline { x: 0.0, y: 200.0, w: 600.0, h: 300.0 });
        // The pose of a pose's outline is that pose.
        let pose = Pose { dx: -40.0, dy: 25.0, sx: 0.8, sy: 0.6 };
        let back = pose_of(Outline::posed(card, pose), card);
        let near = |a: f32, b: f32| (a - b).abs() < 1e-3;
        assert!(near(back.dx, pose.dx) && near(back.dy, pose.dy) && near(back.sx, pose.sx) && near(back.sy, pose.sy));
    }

    #[test]
    fn an_outline_moves_linearly_toward_another() {
        let (a, b) = (Outline { x: 0.0, y: 0.0, w: 100.0, h: 50.0 }, Outline { x: 100.0, y: 40.0, w: 300.0, h: 150.0 });
        assert_eq!(a.toward(b, 0.0), a);
        assert_eq!(a.toward(b, 1.0), b);
        assert_eq!(a.toward(b, 0.5), Outline { x: 50.0, y: 20.0, w: 200.0, h: 100.0 });
    }

    #[test]
    fn rectangles_convert_both_ways() {
        let r = rect(-10, 20, 30, 70);
        assert_eq!(Px::of(r), Px { x: -10, y: 20, w: 40, h: 50 });
        assert_eq!(Px::of(r).rect(), r);
        assert!(Px::of(r).contains(-10, 20));
        assert!(!Px::of(r).contains(30, 20));
    }
}
