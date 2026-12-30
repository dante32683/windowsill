//! The mouse wheel in a scrolling view: how far a notch goes (the system's lines-per-notch or page setting, keeping
//! high-resolution input), and the glide that takes the view there.
use sill::motion::{FrameClock, Spring};
use std::time::Instant;
use windows::Win32::UI::WindowsAndMessaging::{
    SPI_GETWHEELSCROLLLINES, SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS, SystemParametersInfoW,
};
// Winuser.h WHEEL_PAGESCROLL uses UINT_MAX instead of a line count.
const PAGE_SCROLL: u32 = u32::MAX;
// Three lines is the Windows default when the system setting cannot be read.
const DEFAULT_LINES: u32 = 3;
/// A view further than this from where the glide last put it (in DIPs) was moved by something else: a key, find,
/// a reload. Half a DIP is past any rounding between the glide's `f64` and a viewer's `f32` offset, and under the
/// smallest real move (a row).
const MOVED_ELSEWHERE: f64 = 0.5;

pub(crate) fn distance(notches: f32, line: f32, page: f32) -> f32 {
    let mut lines = DEFAULT_LINES;
    let result = unsafe {
        SystemParametersInfoW(
            SPI_GETWHEELSCROLLLINES,
            0,
            Some((&mut lines as *mut u32).cast()),
            SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
        )
    };
    if result.is_err() {
        lines = DEFAULT_LINES;
    }
    distance_for(lines, notches, line, page)
}
fn distance_for(lines: u32, notches: f32, line: f32, page: f32) -> f32 {
    if !notches.is_finite() {
        return 0.0;
    }
    notches * if lines == PAGE_SCROLL { page } else { lines as f32 * line }
}
pub(crate) fn rows(remainder: &mut f32, distance: f32) -> isize {
    *remainder += distance;
    let rows = remainder.trunc() as isize;
    *remainder -= rows as f32;
    rows
}

/// What a wheel turn asks of the view that was scrolled.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum Turn {
    /// Nothing to do: the view is already where the wheel sent it (an end of the content).
    Still,
    /// Windows' animations are off: put the view at this offset now.
    Jump(f64),
    /// The view glides there: draw again, and `Glide::step` gives each frame's offset.
    Glide,
}

/// A glide the host can show by sliding one drawing of the page instead of drawing the view again every frame
/// (`Content::slide`). Offsets are DIPs from the top of the content, as the view scrolls.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Slide {
    /// Where the view is now.
    pub at: f64,
    /// Where it will rest.
    pub target: f64,
    /// Strips this tall at the top and bottom of the view stay as the overlay draws them, and the page slides
    /// under them: a header row that doesn't scroll, or what is still closed of padding that rows cross only while
    /// they move (`Glide::closed`). They can change every frame.
    pub top_inset: f32,
    pub bottom_inset: f32,
    /// Changes when the page itself changed under the glide (a PDF page finished rendering), so the host draws it
    /// again. Zero for a page that only scrolls.
    pub revision: u64,
}

/// The stretch of a scrolling view's page a host asks `Content::draw_page` for: `height` DIPs of it, starting `top`
/// DIPs from the top of the content. It can reach past either end of the content, where there is nothing to draw.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Span {
    pub top: f64,
    pub height: f32,
}

impl Span {
    /// Where content `y` DIPs from the content's top falls in the drawing.
    pub fn y_of(&self, y: f64) -> f32 {
        (y - self.top) as f32
    }
}

/// A wheel-scrolled view's glide to where the notches sent it, on the suite's scroll spring (`sill::scroll::SPRING`,
/// the one Scout's and Stash's lists use; cohesion rule 14). Offsets are DIPs from the top of the content. Each
/// notch moves the target, so fast notches add up while the view is still on its way.
///
/// A viewer keeps one beside its scroll offset and calls `turn` in `Content::wheel`, `step` at the top of
/// `Content::draw`, and `due` in `Content::due`. Anything else that moves the view (a key, find, a reload) needs
/// no call: `step` sees that the view is no longer where the glide left it and stops.
pub(crate) struct Glide {
    spring: Spring,
    clock: FrameClock,
    /// Where the last `step` (or the `turn` that started the glide) put the view, while a glide is under way.
    shown: Option<f64>,
    /// Where the view rested when the glide under way started.
    from: f64,
}

impl Default for Glide {
    fn default() -> Glide {
        Glide { spring: Spring::new(sill::scroll::SPRING, 0.0), clock: FrameClock::default(), shown: None, from: 0.0 }
    }
}

impl Glide {
    /// Whether a glide is carrying a view that is now at `at`.
    fn carries(&self, at: f64) -> bool {
        self.shown.is_some_and(|shown| (shown - at).abs() <= MOVED_ELSEWHERE)
    }

    /// Where a view now at `at` will rest: the glide's target while one carries it, else where it is. A notch adds
    /// its distance to this, not to `at`, which is how fast notches add up.
    pub fn target(&self, at: f64) -> f64 {
        if self.carries(at) { self.spring.target } else { at }
    }

    /// The glide carrying a view now at `at`, for a host that slides the page (`Content::slide`), with the top
    /// `top_inset` and bottom `bottom_inset` DIPs of the view held still. None when the view is at rest.
    pub fn slide(&self, at: f64, top_inset: f32, bottom_inset: f32) -> Option<Slide> {
        let target = self.spring.target;
        self.carries(at).then_some(Slide { at, target, top_inset, bottom_inset, revision: 0 })
    }

    /// How much of `pad` DIPs of padding at an edge of the view is closed to rows, for a view now at `at`: all of
    /// it at rest, so resting rows keep their margin, and none in the middle of a glide, so moving rows run to the
    /// view's edge instead of being cut off short of it. It opens as far as the view has left where it rested and
    /// closes as far as it has still to go, so no row jumps into or out of the padding.
    pub fn closed(&self, at: f64, pad: f32) -> f32 {
        if !self.carries(at) {
            return pad;
        }
        let moved = (at - self.from).abs().min((self.spring.target - at).abs());
        (f64::from(pad) - moved).max(0.0) as f32
    }

    /// The wheel moved the resting place of a view now at `at` to `to` (already held to the content's ends).
    pub fn turn(&mut self, at: f64, to: f64) -> Turn {
        self.turn_with(at, to, sill::motion::animations_enabled())
    }

    fn turn_with(&mut self, at: f64, to: f64, animate: bool) -> Turn {
        if !animate {
            self.shown = None;
            return if to == at { Turn::Still } else { Turn::Jump(to) };
        }
        if !self.carries(at) {
            if to == at {
                self.shown = None;
                return Turn::Still;
            }
            // From rest: the first frame draws the start pose, which `FrameClock::rest` arranges.
            self.spring.snap(at);
            self.clock.rest();
            self.shown = Some(at);
            self.from = at;
        }
        self.spring.target = to;
        Turn::Glide
    }

    /// Advances one frame for a view now at `at`. Returns the offset to show, or None when no glide carries the
    /// view (none started, it has arrived, or something else moved the view since the last frame).
    pub fn step(&mut self, at: f64) -> Option<f64> {
        if !self.carries(at) {
            self.shown = None;
            return None;
        }
        let seconds = self.clock.seconds();
        self.advance(seconds)
    }

    fn advance(&mut self, seconds: f64) -> Option<f64> {
        if self.spring.step(seconds) {
            self.shown = Some(self.spring.value);
        } else {
            self.shown = None;
            self.clock.rest();
        }
        Some(self.spring.value)
    }

    /// The content above the view grew by `by`, and the view moved with it: a glide goes on from the new place to
    /// the same spot in the content.
    pub fn shift(&mut self, by: f64) {
        self.spring.value += by;
        self.spring.target += by;
        self.from += by;
        if let Some(shown) = &mut self.shown {
            *shown += by;
        }
    }

    /// When the next frame is due: at once while the view glides.
    pub fn due(&self) -> Option<Instant> {
        self.shown.is_some().then(Instant::now)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// One 60 Hz frame, in seconds.
    const FRAME: f64 = 1.0 / 60.0;

    #[test]
    fn wheel_settings_include_disabled_page_and_fractional_input() {
        assert_eq!(distance_for(0, 1.0, 20.0, 300.0), 0.0);
        assert_eq!(distance_for(5, 0.25, 20.0, 300.0), 25.0);
        assert_eq!(distance_for(PAGE_SCROLL, -0.5, 20.0, 300.0), -150.0);
        let mut fraction = 0.0;
        for _ in 0..3 {
            assert_eq!(rows(&mut fraction, 0.25), 0);
        }
        assert_eq!(rows(&mut fraction, 0.25), 1);
        assert_eq!(rows(&mut fraction, -0.5), 0);
        assert_eq!(rows(&mut fraction, -0.5), -1);
    }

    #[test]
    fn a_glide_goes_on_when_the_content_above_it_grows() {
        let mut glide = Glide::default();
        assert_eq!(glide.turn_with(100.0, 300.0, true), Turn::Glide);
        let at = glide.advance(FRAME).unwrap();
        glide.shift(50.0);
        assert!(glide.carries(at + 50.0));
        assert_eq!(glide.target(at + 50.0), 350.0);
    }

    /// Runs the glide to rest at 60 Hz, as a viewer's draws would, and returns every offset shown.
    fn run(glide: &mut Glide, mut at: f64) -> Vec<f64> {
        let mut shown = Vec::new();
        while glide.carries(at) {
            at = glide.advance(FRAME).unwrap();
            shown.push(at);
            assert!(shown.len() < 120, "still gliding after two seconds");
        }
        shown
    }

    #[test]
    fn a_notch_glides_to_its_target_without_overshoot() {
        let mut glide = Glide::default();
        assert_eq!(glide.turn_with(100.0, 160.0, true), Turn::Glide);
        assert!(glide.due().is_some());
        let shown = run(&mut glide, 100.0);
        assert!(shown.len() > 5, "a glide takes several frames, not {}", shown.len());
        assert!(shown.windows(2).all(|pair| pair[1] >= pair[0]), "it only moves toward the target");
        assert!(shown.iter().all(|y| (100.0..=160.0).contains(y)), "critically damped: no overshoot");
        assert_eq!(*shown.last().unwrap(), 160.0);
        assert_eq!(glide.due(), None);
    }

    #[test]
    fn fast_notches_add_up_from_the_target_not_from_where_the_view_is() {
        let mut glide = Glide::default();
        glide.turn_with(0.0, 60.0, true);
        let at = glide.advance(FRAME).unwrap();
        assert!(at > 0.0 && at < 60.0);
        // The next notch lands on top of the first one's target.
        assert_eq!(glide.target(at), 60.0);
        assert_eq!(glide.turn_with(at, 120.0, true), Turn::Glide);
        assert_eq!(*run(&mut glide, at).last().unwrap(), 120.0);
    }

    #[test]
    fn padding_opens_as_the_view_leaves_and_closes_as_it_arrives() {
        let mut glide = Glide::default();
        assert_eq!(glide.closed(100.0, 8.0), 8.0, "at rest the padding is closed");
        glide.turn_with(100.0, 160.0, true);
        assert_eq!(glide.closed(100.0, 8.0), 8.0, "and still closed in the glide's first frame");
        let closed: Vec<f32> = run(&mut glide, 100.0).iter().map(|&at| glide_closed_at(at)).collect();
        assert!(closed.contains(&0.0), "open in the middle");
        assert_eq!(*closed.last().unwrap(), 8.0, "closed again on arrival");

        /// What `closed` gives a glide from 100 to 160 that is at `at`.
        fn glide_closed_at(at: f64) -> f32 {
            let mut glide = Glide::default();
            glide.turn_with(100.0, 160.0, true);
            glide.shown = Some(at);
            glide.closed(at, 8.0)
        }
    }

    #[test]
    fn a_view_moved_by_something_else_drops_the_glide() {
        let mut glide = Glide::default();
        glide.turn_with(0.0, 300.0, true);
        let at = glide.advance(FRAME).unwrap();
        // Page Down put the view somewhere else: the glide must not pull it back.
        let elsewhere = at + 400.0;
        assert_eq!(glide.target(elsewhere), elsewhere);
        assert_eq!(glide.step(elsewhere), None);
        assert_eq!(glide.due(), None);
    }

    #[test]
    fn at_an_end_or_with_animations_off_nothing_glides() {
        let mut glide = Glide::default();
        assert_eq!(glide.turn_with(0.0, 0.0, true), Turn::Still);
        assert_eq!(glide.due(), None);
        assert_eq!(glide.turn_with(0.0, 60.0, false), Turn::Jump(60.0));
        assert_eq!(glide.turn_with(60.0, 60.0, false), Turn::Still);
        assert_eq!(glide.due(), None);
    }
}
