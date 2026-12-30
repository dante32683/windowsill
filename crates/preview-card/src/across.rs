//! Dragging a card from one monitor to another. The render window covers the whole desktop (`window::desktop`), so a
//! card in between is drawn on both and nothing but the card itself moves. The card belongs to the monitor under the
//! pointer that drags it, at that monitor's scale and inside its work area: the pointer is always on a monitor, so a
//! card never ends in the dead area beside a smaller one. (Windows decides by where most of the window is; a card
//! that changes size about the pointer could then cross back and forth in place.) Everything a crossing changes is
//! worked out from the card as it was when the button went down, so going over and back gives it back exactly.

use crate::{
    card::Card,
    frame::{self, ON_SCREEN},
    geometry::Px,
    place::Monitor,
    pointer::Grab,
    sizes::SizeSlot,
};
use peep_viewer::{Size, style};
use windows::{
    Win32::{
        Foundation::{LPARAM, RECT},
        Graphics::Gdi::{EnumDisplayMonitors, HDC, HMONITOR},
    },
    core::{BOOL, Result},
};

unsafe extern "system" fn add_monitor(monitor: HMONITOR, _: HDC, _: *mut RECT, found: LPARAM) -> BOOL {
    // SAFETY: `found` is the Vec `monitors` passes, which outlives the enumeration it is made for.
    unsafe { &mut *(found.0 as *mut Vec<Monitor>) }.push(Monitor::of(monitor));
    true.into()
}

/// Every monitor of the desktop. Empty only if Windows can't list them; a card then stays where its layout has it.
pub(crate) fn monitors() -> Vec<Monitor> {
    let mut found: Vec<Monitor> = Vec::new();
    // SAFETY: the callback runs during this call only, with a pointer to `found`.
    let _ = unsafe { EnumDisplayMonitors(None, None, Some(add_monitor), LPARAM(&raw mut found as isize)) };
    found
}

/// The one of `monitors` that `point` is on, or the nearest.
fn under(point: (i32, i32), monitors: &[Monitor]) -> Option<Monitor> {
    let away = |at: i32, low: i32, high: i32| i64::from((low - at).max(at - (high - 1)).max(0));
    let distance = |m: &Monitor| {
        let r = m.monitor;
        away(point.0, r.left, r.right).pow(2) + away(point.1, r.top, r.bottom).pow(2)
    };
    monitors.iter().copied().min_by_key(distance)
}

/// Where the title row of a card under way may be on `monitor`: its work area, out to the monitor's edge on the sides
/// another monitor touches, so a taskbar between two monitors doesn't stop the card or make it hop.
fn passable(monitor: &Monitor, monitors: &[Monitor]) -> RECT {
    let (m, mut open) = (monitor.monitor, monitor.work);
    for other in monitors.iter().map(|other| other.monitor) {
        let beside = other.top < m.bottom && other.bottom > m.top;
        let stacked = other.left < m.right && other.right > m.left;
        if beside && other.right == m.left {
            open.left = m.left;
        }
        if beside && other.left == m.right {
            open.right = m.right;
        }
        if stacked && other.bottom == m.top {
            open.top = m.top;
        }
        if stacked && other.top == m.bottom {
            open.bottom = m.bottom;
        }
    }
    open
}

/// How many of `row`'s pixel columns lie on `areas` from top to bottom. The areas don't overlap.
fn whole_columns(row: Px, areas: &[RECT]) -> i32 {
    let mut cuts: Vec<i32> = areas.iter().flat_map(|a| [a.left, a.right]).chain([row.x, row.right()]).collect();
    cuts.retain(|x| (row.x..=row.right()).contains(x));
    cuts.sort_unstable();
    cuts.windows(2)
        .filter(|span| {
            let covered = |a: &RECT| (a.bottom.min(row.bottom()) - a.top.max(row.y)).max(0);
            areas.iter().filter(|a| a.left <= span[0] && a.right >= span[1]).map(covered).sum::<i32>() >= row.h
        })
        .map(|span| span[1] - span[0])
        .sum()
}

/// `card` where it is if enough of its title row to grab (`frame::ON_SCREEN`) is on `areas` together, else moved onto
/// `home`. With one monitor this is `frame::moved_partly_off`.
fn in_reach(card: Px, scale: f32, home: RECT, areas: &[RECT]) -> Px {
    let row = Px { h: frame::pixels(style::HEADER_H, scale), ..card };
    if whole_columns(row, areas) >= frame::pixels(ON_SCREEN, scale).min(card.w) {
        return card;
    }
    frame::moved_partly_off(card, 0, 0, Px::of(home), scale)
}

/// `card` as a drag has it on `onto`, the monitor under the pointer.
fn under_way(card: Px, onto: &Monitor, monitors: &[Monitor]) -> Px {
    let areas: Vec<RECT> = monitors.iter().map(|m| passable(m, monitors)).collect();
    in_reach(card, onto.scale, passable(onto, monitors), &areas)
}

/// `card` at rest, on `home`'s work area or partly on other monitors' too.
fn at_rest(card: Px, scale: f32, home: RECT, monitors: &[Monitor]) -> Px {
    let areas: Vec<RECT> = monitors.iter().map(|m| m.work).collect();
    in_reach(card, scale, home, &areas)
}

/// The card `start`, picked up at `down`, held at `point` at the size `(w, h)`: the pointer keeps its place along the
/// title row, and its height in it for a scale `ratio` times the one the card was picked up at.
fn held(start: Px, down: (i32, i32), point: (i32, i32), (w, h): (i32, i32), ratio: f32) -> Px {
    let along = (down.0 - start.x) as f32 / start.w.max(1) as f32;
    let below = (down.1 - start.y) as f32 * ratio;
    Px { x: point.0 - (along * w as f32).round() as i32, y: point.1 - below.round() as i32, w, h }
}

/// Where a resize may take the card `start` (screen pixels): `home`'s work area, and those of the other monitors it
/// reaches onto, whose edges it can be grabbed at too.
fn resize_bounds(start: Px, home: RECT, monitors: &[Monitor]) -> Px {
    let r = start.rect();
    let touched =
        monitors.iter().map(|m| m.work).filter(|w| w.left < r.right && w.right > r.left && w.top < r.bottom && w.bottom > r.top);
    Px::of(touched.fold(home, |all, w| RECT {
        left: all.left.min(w.left),
        top: all.top.min(w.top),
        right: all.right.max(w.right),
        bottom: all.bottom.max(w.bottom),
    }))
}

impl<T> Card<T> {
    /// The monitor the card belongs to: full screen fills it, and new content fits its work area.
    pub(crate) fn home(&self) -> Monitor {
        Monitor { monitor: self.layout.monitor, work: self.layout.work, scale: self.layout.scale }
    }

    /// Follows the pointer, at `point`, with the card held by its title row, onto the monitor it is on.
    pub(crate) fn move_grabbed(&mut self, point: (i32, i32)) -> Result<()> {
        let Some(grab) = self.grab.as_mut() else { return Ok(()) };
        let (down, start, from, monitors) = (grab.down, grab.start, grab.from, grab.monitors.clone());
        let onto = under(point, &monitors).unwrap_or(from);
        let next = |size| under_way(held(start, down, point, size, onto.scale / from.scale), &onto, &monitors);
        if onto == self.home() {
            let next = next((self.rect.w, self.rect.h));
            if next == self.rect {
                return Ok(());
            }
            self.rect = next;
        } else {
            self.layout = self.layout.on(onto);
            self.rect = next(if onto == from { (start.w, start.h) } else { self.size_here(start, from.scale) });
            self.content.fit(self.content_size(), self.layout.scale);
            self.tree.resize_surface(self.rect)?;
            self.redraw()?;
        }
        if let Some(grab) = self.grab.as_mut() {
            grab.live = true;
        }
        self.place()
    }

    /// The size on the monitor the card has just come to of the card `start`, picked up on one at scale `from`: the
    /// same in DIPs, held to the work area. A card that fits its content, rather than having a size from the user,
    /// is fitted again within that, so a picture shown pixel for pixel doesn't get empty margins.
    fn size_here(&self, start: Px, from: f32) -> (i32, i32) {
        let (scale, bounds) = (self.layout.scale, self.bounds());
        let scaled = |pixels: i32| (pixels as f32 * scale / from).round() as i32;
        let (w, h) = (scaled(start.w), scaled(start.h));
        if self.fold.folded() {
            return (w.min(bounds.w), frame::pixels(style::HEADER_H, scale));
        }
        let unchanged = scale == from && w <= bounds.w && h <= bounds.h;
        let (w, h) = (w.min(bounds.w), h.min(bounds.h));
        let sized_by_user = self.sizes.get(SizeSlot::of(self.content.kind())).is_some();
        if unchanged || sized_by_user || self.trimming.is_some() {
            return (w, h);
        }
        let room = Size { w: w as f32 / scale, h: (h as f32 / scale - style::HEADER_H).max(1.0) };
        let (w, h) = frame::card_px(self.content.fit(room, scale), scale, bounds);
        (w.max(self.min_size(bounds).0), h)
    }

    /// Where a resize that began at `start` may take the card.
    pub(crate) fn resize_bounds(&self, start: Px, monitors: &[Monitor]) -> Px {
        if self.layout.is_free() { resize_bounds(start, self.layout.work, monitors) } else { self.bounds() }
    }

    /// A card `w` by `h` pixels around `center`, where the user left the last one: partly off the screen, or partly
    /// on another monitor, as that one was.
    pub(crate) fn parked(&self, w: i32, h: i32, center: (i32, i32)) -> Px {
        let card = Px { x: center.0 - w / 2, y: center.1 - h / 2, w, h };
        at_rest(card, self.layout.scale, self.layout.bounds, &monitors())
    }

    /// The card was let go after a move: off a taskbar it was passing over, and with its icon at the new scale.
    pub(crate) fn settle_drop(&mut self, grab: &Grab) -> Result<()> {
        if grab.from.scale != self.layout.scale {
            self.title.reload_icon();
            self.redraw()?;
        }
        let rest = at_rest(self.rect, self.layout.scale, self.layout.bounds, &grab.monitors);
        if rest == self.rect { Ok(()) } else { self.morph_to(rest, false, false) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const BAR: i32 = 48;

    /// A monitor at (x, y) with a taskbar along its bottom.
    fn screen(x: i32, y: i32, w: i32, h: i32, scale: f32) -> Monitor {
        let monitor = RECT { left: x, top: y, right: x + w, bottom: y + h };
        Monitor { monitor, work: RECT { bottom: y + h - BAR, ..monitor }, scale }
    }

    /// A 1440p primary, and a 1080p monitor left of it, 300 pixels lower.
    fn desk() -> [Monitor; 2] {
        [screen(0, 0, 2560, 1440, 1.0), screen(-1920, 300, 1920, 1080, 1.0)]
    }

    const CARD: Px = Px { x: 200, y: 500, w: 800, h: 600 };

    fn row() -> i32 {
        frame::pixels(style::HEADER_H, 1.0)
    }

    #[test]
    fn the_card_belongs_to_the_monitor_under_the_pointer() {
        let desk = desk();
        assert_eq!(under((0, 700), &desk), Some(desk[0]));
        assert_eq!(under((-1, 700), &desk), Some(desk[1]));
        // Above the lower monitor there is no screen: the nearest one counts.
        assert_eq!(under((-1000, 100), &desk), Some(desk[1]));
        assert_eq!(under((-10, 100), &desk), Some(desk[0]));
        assert_eq!(under((0, 0), &[]), None);
    }

    #[test]
    fn a_drag_across_the_seam_follows_the_pointer_without_a_jump() {
        let desk = desk();
        // Picked up 20 pixels from its left end, so little of it is on the new monitor at first.
        let down = (CARD.x + 20, CARD.y + 10);
        for x in (-1500..=down.0).rev() {
            let point = (x, down.1 + 40);
            let card = held(CARD, down, point, (CARD.w, CARD.h), 1.0);
            assert_eq!((card.x, card.y), (x - 20, CARD.y + 40));
            assert_eq!(under_way(card, &under(point, &desk).unwrap(), &desk), card, "pointer at {x}");
        }
    }

    #[test]
    fn a_dragged_card_keeps_its_title_row_in_reach_everywhere() {
        for desk in [
            desk().to_vec(),
            vec![screen(0, 0, 1920, 1080, 1.0), screen(0, 1080, 2560, 1440, 1.0), screen(2560, 1500, 800, 600, 1.0)],
        ] {
            for grip in [5, 400, 795] {
                let down = (CARD.x + grip, CARD.y + 10);
                for m in &desk {
                    for x in (m.monitor.left..m.monitor.right).step_by(37) {
                        for y in (m.monitor.top..m.monitor.bottom).step_by(29) {
                            let card = under_way(held(CARD, down, (x, y), (CARD.w, CARD.h), 1.0), m, &desk);
                            let rest = at_rest(card, 1.0, m.work, &desk);
                            let works: Vec<RECT> = desk.iter().map(|m| m.work).collect();
                            assert!(
                                whole_columns(Px { h: row(), ..rest }, &works) >= ON_SCREEN as i32,
                                "pointer {x},{y}: {rest:?}"
                            );
                            assert_eq!(at_rest(rest, 1.0, m.work, &desk), rest, "at rest once");
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn one_monitor_keeps_the_rules_it_had() {
        let only = [screen(0, 0, 1920, 1080, 1.0)];
        let work = Px::of(only[0].work);
        for (dx, dy) in [(0, 0), (-3000, 0), (3000, 0), (0, -3000), (0, 3000), (-700, 900), (1500, -499)] {
            let moved = Px { x: CARD.x + dx, y: CARD.y + dy, ..CARD };
            assert_eq!(under_way(moved, &only[0], &only), frame::moved_partly_off(CARD, dx, dy, work, 1.0));
        }
    }

    #[test]
    fn a_taskbar_between_stacked_monitors_is_crossed_and_never_rested_on() {
        let desk = [screen(0, 0, 1920, 1080, 1.0), screen(0, 1080, 1920, 1080, 1.0)];
        // The title row on the upper monitor's taskbar: fine on the way, moved off it when let go.
        let card = Px { x: 300, y: 1080 - BAR + 5, w: 800, h: 600 };
        assert_eq!(under_way(card, &desk[0], &desk), card);
        assert_eq!(at_rest(card, 1.0, desk[0].work, &desk), Px { y: 1080 - BAR - row(), ..card });
        // The lower monitor's own taskbar has nothing past it.
        assert_eq!(under_way(Px { y: 2140, ..card }, &desk[1], &desk).y, 2160 - BAR - row());
    }

    #[test]
    fn no_card_rests_in_the_dead_area_beside_a_lower_monitor() {
        let desk = desk();
        let above = Px { x: -1200, y: 100, ..CARD };
        assert_eq!(at_rest(above, 1.0, desk[1].work, &desk), Px { y: 300, ..above });
        // Partly on the tall monitor, with enough of its row there, it may.
        let straddling = Px { x: -600, y: 100, ..CARD };
        assert_eq!(at_rest(straddling, 1.0, desk[0].work, &desk), straddling);
    }

    #[test]
    fn the_next_card_stays_parked_where_the_last_one_was_left() {
        let only = [screen(0, 0, 1000, 848, 1.0)];
        let around =
            |center: (i32, i32)| at_rest(Px { x: center.0 - 250, y: center.1 - 150, w: 500, h: 300 }, 1.0, only[0].work, &only);
        // The last card was dragged past the right edge; the next, a different size, stays as far out.
        let next = around((1104, 250));
        assert_eq!((next.x + 250, next.y + 150), (1104, 250));
        // Past the 96-DIP rule it is pulled back only that far.
        assert_eq!(around((5000, 250)).x, 1000 - 96);
    }

    #[test]
    fn a_scale_change_keeps_the_pointers_place_on_the_title_row() {
        // A quarter along and 12 down at 100%, then the same at 150%.
        let down = (CARD.x + 200, CARD.y + 12);
        let bigger = held(CARD, down, (-100, 800), (1200, 900), 1.5);
        assert_eq!(bigger, Px { x: -400, y: 782, w: 1200, h: 900 });
        // Back where it was picked up, it is the card it was.
        assert_eq!(held(CARD, down, down, (CARD.w, CARD.h), 1.0), CARD);
    }

    #[test]
    fn a_resize_reaches_the_monitors_the_card_is_on() {
        let desk = desk();
        assert_eq!(resize_bounds(CARD, desk[0].work, &desk), Px::of(desk[0].work));
        let straddling = Px { x: -300, ..CARD };
        assert_eq!(resize_bounds(straddling, desk[0].work, &desk), Px { x: -1920, y: 0, w: 4480, h: 1440 - BAR });
    }
}
