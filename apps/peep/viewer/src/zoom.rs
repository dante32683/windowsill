//! Zoom and pan shared by the image and PDF viewers: the eased zoom factor, the drag that pans, and the math that
//! keeps the spot under the pointer still while the zoom changes.
//!
//! The viewers keep their zoom relative to "fit" (1.0 is the whole image, or a PDF page as wide as the card), so a
//! card that changes size keeps its zoom.

use crate::style;
use sill::motion::{FrameClock, Spring};
use windows::Win32::UI::WindowsAndMessaging::{
    GetSystemMetrics, SM_CXDRAG, SM_CYDRAG, SPI_GETCLIENTAREAANIMATION, SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS,
    SystemParametersInfoW,
};

/// The offset of a zoomed view's center, after the zoom goes from `from` to `to` around `anchor`. `pan` and `anchor`
/// are measured from the center of the area on one axis, in DIPs. The spot of the content under the anchor before
/// the change is under it after.
pub(crate) fn pan_about(pan: f32, anchor: f32, from: f32, to: f32) -> f32 {
    anchor - (anchor - pan) * (to / from)
}

/// Keeps content `shown` DIPs long inside an `area` DIPs long: centered when it is shorter, and never panned
/// far enough to show empty space past an edge when it is longer.
pub(crate) fn clamp_pan(pan: f32, shown: f32, area: f32) -> f32 {
    let limit = ((shown - area) / 2.0).max(0.0);
    pan.clamp(-limit, limit)
}

/// The zoom after `notches` wheel notches (or key presses) from `zoom`, within `min..=max`. Anything that is not a
/// finite count changes nothing.
pub(crate) fn zoomed(zoom: f32, notches: f32, min: f32, max: f32) -> f32 {
    if !notches.is_finite() {
        return zoom;
    }
    (zoom * style::ZOOM_STEP.powf(notches)).clamp(min, max)
}

/// Windows' "Animation effects" setting. Defaults to on if the query fails.
pub(crate) fn animations_enabled() -> bool {
    let mut on = windows::core::BOOL(1);
    // SAFETY: SPI_GETCLIENTAREAANIMATION writes one BOOL through the pointer, which outlives the call.
    let read = unsafe {
        SystemParametersInfoW(SPI_GETCLIENTAREAANIMATION, 0, Some(&raw mut on as *mut _), SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0))
    };
    read.is_err() || on.as_bool()
}

fn ln(zoom: f32) -> f64 {
    f64::from(zoom.max(f32::MIN_POSITIVE)).ln()
}

/// An eased zoom factor starting at 1.0 (fit).
pub(crate) struct Zoom {
    /// The natural log of the zoom.
    spring: Spring,
    clock: FrameClock,
}

impl Zoom {
    pub fn new() -> Zoom {
        let spring =
            Spring::with_tolerance(style::ZOOM_SPRING, 0.0, style::ZOOM_POSITION_TOLERANCE, style::ZOOM_VELOCITY_TOLERANCE);
        Zoom { spring, clock: FrameClock::default() }
    }

    /// The zoom to draw with now.
    pub fn value(&self) -> f32 {
        self.spring.value.exp() as f32
    }

    /// Where the zoom is heading.
    pub fn target(&self) -> f32 {
        self.spring.target.exp() as f32
    }

    pub fn moving(&self) -> bool {
        !self.spring.is_settled()
    }

    /// Eases toward `target` (a positive zoom), or jumps there when Windows' animations are off.
    pub fn aim(&mut self, target: f32) {
        if animations_enabled() {
            self.spring.target = ln(target);
        } else {
            self.snap(target);
        }
    }

    /// Jumps to `zoom` (a positive zoom) with no easing.
    pub fn snap(&mut self, zoom: f32) {
        self.spring.snap(ln(zoom));
    }

    /// Advances one frame. Returns the zoom before and after, so the caller can move the pan by the same step.
    pub fn step(&mut self) -> (f32, f32) {
        let before = self.value();
        if self.moving() && !self.spring.step(self.clock.seconds()) {
            self.clock.rest();
        }
        (before, self.value())
    }
}

/// A press that becomes a drag once it moves past the system's drag threshold, so a plain click stays a click.
#[derive(Default)]
pub(crate) struct Panner {
    press: Option<Press>,
}

struct Press {
    start: (f32, f32),
    active: bool,
}

/// How far a drag has gone from where it started.
pub(crate) struct Drag {
    pub delta: (f32, f32),
}

/// Windows' drag threshold in DIPs at `scale` pixels per DIP.
fn drag_threshold(scale: f32) -> (f32, f32) {
    // SAFETY: GetSystemMetrics reads a system setting and has no preconditions.
    let (x, y) = unsafe { (GetSystemMetrics(SM_CXDRAG), GetSystemMetrics(SM_CYDRAG)) };
    (x.max(1) as f32 / scale, y.max(1) as f32 / scale)
}

fn past_threshold(delta: (f32, f32), threshold: (f32, f32)) -> bool {
    delta.0.abs() >= threshold.0 || delta.1.abs() >= threshold.1
}

impl Panner {
    pub fn press(&mut self, at: (f32, f32)) {
        self.press = Some(Press { start: at, active: false });
    }

    /// The pointer moved to `at`. Returns the drag once the press has become one.
    pub fn moved(&mut self, at: (f32, f32), scale: f32) -> Option<Drag> {
        let press = self.press.as_mut()?;
        let delta = (at.0 - press.start.0, at.1 - press.start.1);
        press.active = press.active || past_threshold(delta, drag_threshold(scale));
        press.active.then_some(Drag { delta })
    }

    /// True while a press is being dragged.
    pub fn dragging(&self) -> bool {
        self.press.as_ref().is_some_and(|p| p.active)
    }

    /// The press ended. Returns true if it had become a drag, so the host does not also treat it as a click.
    pub fn release(&mut self) -> bool {
        self.press.take().is_some_and(|p| p.active)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_spot_under_the_anchor_stays_put_while_zooming() {
        // An image centered at the area's center (pan 0); the pointer is 100 DIPs right of center.
        let (zoom, to, anchor) = (1.0, 2.0, 100.0);
        let pan = pan_about(0.0, anchor, zoom, to);
        // The image point under the anchor sits at (anchor - pan) / zoom from its center, before and after.
        assert_eq!((anchor - 0.0) / zoom, (anchor - pan) / to);
        // Zooming around the center never pans, and zooming back undoes the pan.
        assert_eq!(pan_about(0.0, 0.0, 1.0, 4.0), 0.0);
        let back = pan_about(pan, anchor, to, zoom);
        assert!(back.abs() < 1e-4);
        // A panned view keeps its spot too.
        let pan = pan_about(30.0, -50.0, 2.0, 3.0);
        assert!(((-50.0 - 30.0) / 2.0 - (-50.0 - pan) / 3.0).abs() < 1e-4);
    }

    #[test]
    fn panning_cannot_show_empty_space_past_an_edge() {
        // 300 of content in a 100 area: the center may sit up to 100 from the area's center.
        assert_eq!(clamp_pan(500.0, 300.0, 100.0), 100.0);
        assert_eq!(clamp_pan(-500.0, 300.0, 100.0), -100.0);
        assert_eq!(clamp_pan(40.0, 300.0, 100.0), 40.0);
        // Content that fits stays centered.
        assert_eq!(clamp_pan(40.0, 80.0, 100.0), 0.0);
        assert_eq!(clamp_pan(40.0, 100.0, 100.0), 0.0);
    }

    #[test]
    fn zoom_steps_by_notches_within_its_limits() {
        assert_eq!(zoomed(1.0, 1.0, 1.0, 8.0), style::ZOOM_STEP);
        assert_eq!(zoomed(1.0, -1.0, 1.0, 8.0), 1.0);
        assert_eq!(zoomed(4.0, 10.0, 1.0, 8.0), 8.0);
        assert_eq!(zoomed(1.0, -100.0, 0.5, 4.0), 0.5);
        // Half a notch from a trackpad is half a step.
        assert!((zoomed(1.0, 0.5, 0.5, 4.0) - style::ZOOM_STEP.sqrt()).abs() < 1e-6);
        for bad in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
            assert_eq!(zoomed(2.0, bad, 0.5, 4.0), 2.0);
        }
    }

    #[test]
    fn the_zoom_eases_to_its_target_and_stops() {
        let mut zoom = Zoom::new();
        assert!(!zoom.moving());
        assert_eq!(zoom.value(), 1.0);
        zoom.spring.target = 2.0_f64.ln();
        assert!(zoom.moving());
        assert!((zoom.target() - 2.0).abs() < 1e-5);
        // Step a fixed 60 Hz by hand: Zoom::step reads the wall clock.
        let mut frames = 0;
        while zoom.spring.step(1.0 / 60.0) {
            frames += 1;
            assert!(frames < 120, "never settled");
            assert!(zoom.value() <= 2.0 + 1e-3, "critically damped: no overshoot");
        }
        assert_eq!(zoom.value(), 2.0);
        assert!(!zoom.moving());
    }

    #[test]
    fn a_press_becomes_a_drag_only_past_the_threshold() {
        let mut panner = Panner::default();
        assert!(panner.moved((5.0, 5.0), 1.0).is_none());
        panner.press((10.0, 10.0));
        assert!(panner.moved((10.5, 10.0), 1.0).is_none());
        assert!(!panner.dragging());
        assert!(!panner.release(), "a click that never moved is still a click");
        panner.press((10.0, 10.0));
        let drag = panner.moved((60.0, 30.0), 1.0).unwrap();
        assert_eq!(drag.delta, (50.0, 20.0));
        assert!(panner.dragging());
        // Once dragging, coming back near the start keeps dragging.
        assert!(panner.moved((10.0, 10.0), 1.0).is_some());
        assert!(panner.release());
        assert!(!panner.dragging());
        assert!(past_threshold((0.0, -4.0), (4.0, 4.0)));
        assert!(!past_threshold((3.9, -3.9), (4.0, 4.0)));
    }
}
