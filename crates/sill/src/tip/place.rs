//! Where a tooltip goes: beside its control, inside the monitor's work area less `EDGE_GAP`, and clear of a card's
//! close chip when it can be (`origin`). Pure, so it is tested here; `Tip` puts its window where this says.

/// A rectangle in screen pixels.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Area {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}

/// Which side of its control a tooltip prefers; it takes the other side when the preferred one has no room.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Side {
    Above,
    Below,
}

impl Area {
    fn overlaps(self, other: Area) -> bool {
        self.x < other.x + other.w
            && other.x < self.x + self.w
            && self.y < other.y + other.h
            && other.y < self.y + self.h
    }

    /// This area shrunk by `by` pixels on every side, or left whole when it's too small for that.
    pub(super) fn inset(self, by: i32) -> Area {
        if self.w <= 2 * by || self.h <= 2 * by {
            return self;
        }
        Area {
            x: self.x + by,
            y: self.y + by,
            w: self.w - 2 * by,
            h: self.h - 2 * by,
        }
    }
}

/// Where a tooltip `w` by `h` pixels goes: centered on `side` of `anchor`, `gap` pixels away, and always inside
/// `work`. It takes the other side when only that one has room. It keeps clear of `clear_of` (a card's close chip,
/// which overhangs the card's top-right corner, so a top-row button's tip above it landed on the X) by taking the
/// other side when that has room and is clear, or else by moving left until it ends where the chip starts (a
/// one-row card at the screen's bottom has no room below); when nothing is clear it covers the chip.
pub(super) fn origin(
    anchor: Area,
    work: Area,
    (w, h): (i32, i32),
    gap: i32,
    side: Side,
    clear_of: Option<Area>,
) -> (i32, i32) {
    let x = (anchor.x + anchor.w / 2 - w / 2).clamp(work.x, (work.x + work.w - w).max(work.x));
    let above = anchor.y - gap - h;
    let below = anchor.y + anchor.h + gap;
    let sides = match side {
        Side::Above => [above, below],
        Side::Below => [below, above],
    };
    let fits = |y: i32| y >= work.y && y + h <= work.y + work.h;
    let clear = |x: i32, y: i32| clear_of.is_none_or(|c| !Area { x, y, w, h }.overlaps(c));
    let left_of_chip = clear_of.map(|c| (c.x - w).max(work.x));
    let clear_spot = sides
        .into_iter()
        .map(|y| (x, y))
        .chain(left_of_chip.into_iter().flat_map(|x| sides.map(|y| (x, y))))
        .find(|&(x, y)| fits(y) && clear(x, y));
    let (x, y) = clear_spot.unwrap_or_else(|| {
        let y = sides.into_iter().find(|&y| fits(y)).unwrap_or(sides[0]);
        (x, y)
    });
    (x, y.clamp(work.y, (work.y + work.h - h).max(work.y)))
}

#[cfg(test)]
mod tests {
    use super::*;

    const WORK: Area = Area {
        x: 0,
        y: 0,
        w: 1000,
        h: 800,
    };

    #[test]
    fn a_tooltip_takes_its_side_and_the_other_one_only_when_its_own_has_no_room() {
        let anchor = Area {
            x: 480,
            y: 400,
            w: 40,
            h: 20,
        };
        assert_eq!(
            origin(anchor, WORK, (100, 30), 8, Side::Above, None),
            (450, 362)
        );
        assert_eq!(
            origin(anchor, WORK, (100, 30), 8, Side::Below, None),
            (450, 428)
        );
        let at_top = Area { y: 10, ..anchor };
        assert_eq!(
            origin(at_top, WORK, (100, 30), 8, Side::Above, None).1,
            38,
            "no room above: below"
        );
        let at_bottom = Area { y: 770, ..anchor };
        assert_eq!(
            origin(at_bottom, WORK, (100, 30), 8, Side::Below, None).1,
            732,
            "no room below: above"
        );
    }

    #[test]
    fn a_monitor_left_of_the_primary_one_places_the_same_way() {
        let work = Area {
            x: -1920,
            y: 0,
            w: 1920,
            h: 1080,
        };
        let anchor = Area {
            x: -160,
            y: 1000,
            w: 60,
            h: 30,
        };
        assert_eq!(
            origin(anchor, work, (200, 30), 8, Side::Above, None),
            (-230, 962)
        );
        assert_eq!(
            origin(
                Area { y: 0, ..anchor },
                work,
                (200, 30),
                8,
                Side::Above,
                None
            ),
            (-230, 38)
        );
    }

    #[test]
    fn a_tooltip_stays_inside_the_work_area() {
        let at_left = Area {
            x: 0,
            y: 400,
            w: 20,
            h: 20,
        };
        assert_eq!(origin(at_left, WORK, (100, 30), 8, Side::Above, None).0, 0);
        let at_right = Area {
            x: 990,
            y: 400,
            w: 20,
            h: 20,
        };
        assert_eq!(
            origin(at_right, WORK, (100, 30), 8, Side::Above, None).0,
            900
        );
        // A work area too short for either side still keeps the tooltip on screen.
        let short = Area { h: 40, ..WORK };
        let (_, y) = origin(
            Area {
                x: 480,
                y: 10,
                w: 40,
                h: 20,
            },
            short,
            (100, 30),
            8,
            Side::Above,
            None,
        );
        assert!((0..=10).contains(&y));
    }

    /// Flip's About card at 100% (ux review 2026-11-26, flip-settings-about-edit-tip.png): Edit, the top row's
    /// button, sits under the close chip's overhang, so its tip above landed on the chip's X.
    #[test]
    fn a_tooltip_that_would_cover_the_close_chip_takes_the_other_side() {
        let edit = Area {
            x: 244,
            y: 78,
            w: 58,
            h: 26,
        };
        let chip = Area {
            x: 297,
            y: 18,
            w: 24,
            h: 24,
        };
        let size = (104, 30);
        assert_eq!(origin(edit, WORK, size, 12, Side::Above, None).1, 36);
        assert_eq!(
            origin(edit, WORK, size, 12, Side::Above, Some(chip)).1,
            116,
            "below, clear of the chip"
        );
        // A tip that clears the chip keeps its side, and so does one with no room on the other side.
        let far = Area { x: 0, ..chip };
        assert_eq!(origin(edit, WORK, size, 12, Side::Above, Some(far)).1, 36);
        // A one-row card at the screen's bottom has no room below: the tip stays above, left of the chip.
        let short = Area { h: 130, ..WORK };
        assert_eq!(
            origin(edit, short, size, 12, Side::Above, Some(chip)),
            (193, 36)
        );
        // With no clear spot at all it keeps its usual place and covers the chip.
        let wide = Area {
            x: 0,
            w: 321,
            ..chip
        };
        assert_eq!(
            origin(edit, short, size, 12, Side::Above, Some(wide)),
            (221, 36)
        );
    }

    #[test]
    fn the_edge_gap_insets_the_work_area_unless_it_is_too_small() {
        let work = Area {
            x: 1920,
            y: 0,
            w: 1920,
            h: 1032,
        };
        assert_eq!(
            work.inset(9),
            Area {
                x: 1929,
                y: 9,
                w: 1902,
                h: 1014
            }
        );
        let tiny = Area {
            w: 10,
            h: 10,
            ..work
        };
        assert_eq!(tiny.inset(9), tiny);
    }
}
