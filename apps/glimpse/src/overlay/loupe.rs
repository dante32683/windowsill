//! Geometry and motion continuity when the color loupe changes sides.

use super::*;

/// Geometry on the requested sides, without deciding whether they still fit. During a swap this gives the
/// previous side at the current pointer, so the first slide frame stays where the loupe would otherwise be.
pub(super) fn loupe_on_sides(cursor: (i32, i32), monitor: Rect, size: LoupeSize, sides: LoupeSides) -> Loupe {
    let side = LOUPE_CELLS * size.cell;
    let (w, h) = (side + 2 * size.border, side + size.label + 2 * size.border);
    let place = |after: bool, at: i32, start: i32, extent: i32, length: i32| {
        let spot = if after { at + size.offset } else { at - size.offset - length };
        spot.clamp(start, (start + extent - length).max(start))
    };
    let x = place(sides.right, cursor.0, monitor.x, monitor.w, w);
    let y = place(sides.below, cursor.1, monitor.y, monitor.h, h);
    let grid = Rect { x: x + size.border, y: y + size.border, w: side, h: side };
    Loupe { bounds: Rect { x, y, w, h }, grid, label: Rect { x: grid.x, y: grid.y + side, w: side, h: size.label } }
}

pub(super) fn position_loupe(
    cursor: (i32, i32),
    monitor: Rect,
    size: LoupeSize,
    previous_sides: &mut LoupeSides,
    slide: &mut [Spring; 2],
    animate: bool,
) -> Loupe {
    let (resting, sides) = loupe_at(cursor, monitor, size, *previous_sides);
    if !animate {
        for axis in slide.iter_mut() {
            axis.snap(0.0);
        }
    } else if sides != *previous_sides {
        let old = loupe_on_sides(cursor, monitor, size, *previous_sides);
        slide[0].value += f64::from(old.bounds.x - resting.bounds.x);
        slide[1].value += f64::from(old.bounds.y - resting.bounds.y);
    }
    *previous_sides = sides;
    resting.shifted(slide[0].value.round() as i32, slide[1].value.round() as i32)
}

#[cfg(test)]
mod tests {
    use super::*;
    const SIZE: LoupeSize = LoupeSize { cell: 2, border: 1, offset: 5, label: 4, swap_back: 10 };
    const AFTER: LoupeSides = LoupeSides { right: true, below: true };

    #[test]
    fn a_loupe_swap_starts_on_the_previous_side_then_slides_to_rest() {
        let monitor = Rect { x: 0, y: 0, w: 200, h: 150 };
        for cursor in [(172, 40), (50, 118), (172, 118)] {
            let mut sides = AFTER;
            let mut slide = [Spring::new(spring::FRAME, 0.0), Spring::new(spring::FRAME, 0.0)];
            let old = loupe_on_sides(cursor, monitor, SIZE, AFTER);
            let resting = loupe_at(cursor, monitor, SIZE, AFTER).0;
            assert_ne!(old, resting);
            assert_eq!(position_loupe(cursor, monitor, SIZE, &mut sides, &mut slide, true), old);
            for axis in &mut slide {
                axis.step(1.0 / 60.0);
            }
            let moving = position_loupe(cursor, monitor, SIZE, &mut sides, &mut slide, true);
            assert_ne!(moving, old);
            assert_ne!(moving, resting);
            for _ in 0..120 {
                for axis in &mut slide {
                    axis.step(1.0 / 60.0);
                }
            }
            assert_eq!(position_loupe(cursor, monitor, SIZE, &mut sides, &mut slide, true), resting);
        }
    }

    #[test]
    fn disabling_animation_during_a_loupe_swap_settles_it_at_once() {
        let monitor = Rect { x: 0, y: 0, w: 200, h: 150 };
        let cursor = (172, 118);
        let mut sides = AFTER;
        let mut slide = [Spring::new(spring::FRAME, 0.0), Spring::new(spring::FRAME, 0.0)];
        position_loupe(cursor, monitor, SIZE, &mut sides, &mut slide, true);
        assert_eq!(
            position_loupe(cursor, monitor, SIZE, &mut sides, &mut slide, false),
            loupe_at(cursor, monitor, SIZE, AFTER).0
        );
        assert!(slide.iter().all(Spring::is_settled));
    }
}
