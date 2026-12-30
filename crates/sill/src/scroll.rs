//! Windows' panning indicator (cohesion rule 14, WinUI 3 `ScrollBar` values), shared by the windowsill apps.
//! Always shows on a view that scrolls, so a long list never looks complete: at rest it is a dim thumb
//! (`REST_OPACITY`), and it brightens while the view scrolls or the pointer moves over it, dimming again after a
//! pause. WinUI's own indicator hides entirely at rest; that hid a 515-file archive's length in Peep, so the suite
//! keeps a resting thumb, as Windows does with Settings > Accessibility > Visual effects > Always show scrollbars.
//! The caller passes `now` and draws the thumb fully round (radius = `WIDTH / 2`).

use crate::motion::SpringSpec;
use std::time::{Duration, Instant};

/// The spring every scrolling view glides on, in the lists and in the preview card's wheel scrolling (cohesion
/// rule 14). Critically damped, so a view never overshoots where the wheel or a key sent it. The user drives every
/// scroll, so it is the user tier's glide (`motion::USER_GLIDE`, settling in `USER_OPEN_MS`); it was Scout's list
/// spring, 600 / 1.0, which settled in a quarter of a second.
pub const SPRING: SpringSpec = crate::motion::USER_GLIDE;

// WinUI 3 panning indicator values, moved from Peep's `viewer/src/style.rs`.

/// Thumb width in DIPs.
pub const WIDTH: f32 = 3.0;
/// From the view's right edge to the thumb's right edge, in DIPs.
pub const INSET_X: f32 = 3.0;
/// From the view's top and bottom to the track, in DIPs.
pub const INSET_Y: f32 = 6.0;
/// Shortest thumb in DIPs, unless the track itself is shorter.
pub const MIN_LENGTH: f32 = 30.0;
/// Thumb alpha: white at `#8B` (`ControlStrongFillColorDefault`).
pub const THUMB_ALPHA: f32 = 139.0 / 255.0;
/// How long the thumb stays bright after the last scroll or pointer move.
pub const HOLD_MS: u64 = 2000;
/// How long the thumb takes to dim to its resting opacity.
pub const FADE_MS: u64 = 83;
/// The thumb's opacity at rest, as a fraction of `THUMB_ALPHA`: about 27% white, enough to read on the suite's
/// dark surfaces without competing with the content. Chosen by eye on Peep's card (docs/design.md rule 14).
pub const REST_OPACITY: f32 = 0.5;

/// The thumb's vertical geometry in DIPs and its fade opacity.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Thumb {
    /// Top of the thumb in DIPs.
    pub top: f32,
    /// Length of the thumb in DIPs.
    pub length: f32,
    /// Opacity from `REST_OPACITY` to 1, multiplied by `THUMB_ALPHA` when drawing.
    pub opacity: f32,
}

/// Tracks whether the view scrolls, the bright-to-rest timing, and the last drawn opacity of a panning indicator.
#[derive(Default)]
pub struct PanningIndicator {
    last: Option<Instant>,
    scrollable: bool,
    drawn: f32,
}

impl PanningIndicator {
    /// Records scrolling or the pointer over the view, returning whether a redraw is needed.
    pub fn poke(&mut self, now: Instant) -> bool {
        let redraw = self.scrollable && self.opacity(now) < 1.0;
        self.last = Some(now);
        redraw
    }

    /// Opacity of a scrollable view's thumb: 1 until `HOLD_MS` after the last poke, then down to `REST_OPACITY`
    /// over `FADE_MS`; `REST_OPACITY` before any poke.
    fn opacity(&self, now: Instant) -> f32 {
        let Some(last) = self.last else {
            return REST_OPACITY;
        };
        let idle = now
            .saturating_duration_since(last)
            .saturating_sub(Duration::from_millis(HOLD_MS));
        let bright = (1.0 - idle.as_secs_f32() * 1000.0 / FADE_MS as f32).clamp(0.0, 1.0);
        REST_OPACITY + (1.0 - REST_OPACITY) * bright
    }

    /// Returns when dimming needs another frame, including the frame that lands on the resting opacity.
    pub fn due(&self, now: Instant) -> Option<Instant> {
        let last = self.last.filter(|_| self.scrollable)?;
        let fade = last + Duration::from_millis(HOLD_MS);
        if now < fade {
            Some(fade)
        } else {
            (self.opacity(now) > REST_OPACITY || self.drawn > REST_OPACITY).then_some(now)
        }
    }

    /// Computes a thumb inside the DIP area; viewport, total, and offset share any unit. Returns `None` only when
    /// the view doesn't scroll. Records whether the view is scrollable and the returned opacity as drawn, so call
    /// this every time the view paints, before asking `due` again.
    pub fn thumb(
        &mut self,
        now: Instant,
        area_top: f32,
        area_height: f32,
        viewport: f32,
        total: f32,
        offset: f32,
    ) -> Option<Thumb> {
        self.scrollable = total > viewport;
        let opacity = if self.scrollable {
            self.opacity(now)
        } else {
            0.0
        };
        self.drawn = opacity;
        if !self.scrollable {
            return None;
        }
        let track = area_height - 2.0 * INSET_Y;
        let length = (track * viewport / total).clamp(MIN_LENGTH.min(track), track);
        let pos = (offset / (total - viewport)).clamp(0.0, 1.0);
        let top = area_top + INSET_Y + (track - length) * pos;
        Some(Thumb {
            top,
            length,
            opacity,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Peep viewer/src/scrollbar.rs:29-33, clock passed as elapsed.
    // Style constants are literals from viewer/src/style.rs:111-119.
    #[allow(clippy::unnecessary_cast)] // Preserve the original u64 style constant cast for parity.
    fn old_alpha(elapsed: Duration) -> f32 {
        let idle = elapsed.saturating_sub(Duration::from_millis(2000));
        (1.0 - idle.as_secs_f32() * 1000.0 / 83_u64 as f32).clamp(0.0, 1.0)
    }

    // Peep viewer/src/scrollbar.rs:51-54, returning the old geometry.
    // Style constants are literals from viewer/src/style.rs:111-119.
    fn old_geometry(
        area_top: f32,
        area_bottom: f32,
        view: f32,
        total: f32,
        scroll: f32,
    ) -> (f32, f32) {
        let track = area_bottom - area_top - 2.0 * 6.0;
        let len = (track * view / total).clamp(30.0_f32.min(track), track);
        let pos = (scroll / (total - view)).clamp(0.0, 1.0);
        let top = area_top + 6.0 + (track - len) * pos;
        (top, len)
    }

    #[test]
    fn fade_parity() {
        let t0 = Instant::now();
        let mut indicator = PanningIndicator::default();
        indicator.poke(t0);
        for elapsed in [
            Duration::ZERO,
            Duration::from_millis(1),
            Duration::from_millis(1999),
            Duration::from_millis(2000),
            Duration::from_millis(2001),
            Duration::from_millis(2041),
            Duration::from_micros(2_041_500),
            Duration::from_millis(2082),
            Duration::from_millis(2083),
            Duration::from_millis(2084),
            Duration::from_secs(5),
        ] {
            let thumb = indicator.thumb(t0 + elapsed, 0.0, 400.0, 100.0, 1000.0, 0.0);
            // The old fade went to nothing; it now lands on the resting opacity.
            let expected = REST_OPACITY + (1.0 - REST_OPACITY) * old_alpha(elapsed);
            assert_eq!(
                thumb.unwrap().opacity.to_bits(),
                expected.to_bits(),
                "{elapsed:?}"
            );
        }
    }

    #[test]
    fn rests_visible_before_any_poke() {
        let t0 = Instant::now();
        let mut indicator = PanningIndicator::default();
        let thumb = indicator
            .thumb(t0, 0.0, 400.0, 100.0, 1000.0, 0.0)
            .expect("a scrollable view shows its thumb from the first frame");
        assert_eq!(thumb.opacity, REST_OPACITY);
        assert_eq!(indicator.due(t0), None);
        assert!(indicator.poke(t0));
    }

    #[test]
    fn geometry_parity() {
        let t0 = Instant::now();
        for (area_top, area_bottom) in [(0.0, 400.0), (48.5, 348.5), (0.0, 20.0), (0.0, 10.0)] {
            for (view, total, scroll) in [
                (9.0, 500.0, 0.0),
                (9.0, 500.0, 250.0),
                (9.0, 500.0, 491.0),
                (9.0, 500.0, 600.0),
                (9.0, 500.0, -5.0),
                (400.0, 410.0, 7.0),
                (400.0, 40000.0, 1234.5),
            ] {
                let mut indicator = PanningIndicator::default();
                indicator.poke(t0);
                let thumb = indicator
                    .thumb(t0, area_top, area_bottom - area_top, view, total, scroll)
                    .unwrap();
                let (top, len) = old_geometry(area_top, area_bottom, view, total, scroll);
                assert_eq!(thumb.top.to_bits(), top.to_bits());
                assert_eq!(thumb.length.to_bits(), len.to_bits());
            }
        }
    }

    #[test]
    fn not_scrollable() {
        let t0 = Instant::now();
        for total in [100.0, 50.0] {
            let mut indicator = PanningIndicator::default();
            indicator.poke(t0);
            assert_eq!(indicator.thumb(t0, 0.0, 400.0, 100.0, total, 0.0), None);
            assert_eq!(indicator.due(t0), None);
            assert!(!indicator.poke(t0));
        }
    }

    #[test]
    fn due_sequence() {
        let t0 = Instant::now();
        let mut indicator = PanningIndicator::default();
        assert_eq!(indicator.due(t0), None);
        indicator.poke(t0);
        assert!(
            indicator
                .thumb(t0, 0.0, 400.0, 100.0, 1000.0, 0.0)
                .is_some()
        );
        assert_eq!(
            indicator.due(t0 + Duration::from_secs(1)),
            Some(t0 + Duration::from_secs(2))
        );
        let fading = t0 + Duration::from_millis(2010);
        assert_eq!(indicator.due(fading), Some(fading));
        let t3 = t0 + Duration::from_secs(3);
        assert_eq!(indicator.due(t3), Some(t3));
        let resting = indicator.thumb(t3, 0.0, 400.0, 100.0, 1000.0, 0.0).unwrap();
        assert_eq!(resting.opacity, REST_OPACITY);
        assert_eq!(indicator.due(t3), None);
    }

    #[test]
    fn poke_redraw() {
        let t0 = Instant::now();
        let mut indicator = PanningIndicator::default();
        indicator.poke(t0);
        indicator.thumb(t0, 0.0, 400.0, 100.0, 1000.0, 0.0);
        let faded = t0 + Duration::from_secs(3);
        assert!(indicator.poke(faded));
        assert!(!indicator.poke(faded));
    }
}
