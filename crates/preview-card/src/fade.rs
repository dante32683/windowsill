//! The in-card flyouts' fade: File info's facts (`info.rs`) and markup's Style flyout (`edit_row.rs`) are drawn in the
//! card's own surface, so they can't take `sill::dropdown`'s composition fade; the card draws them through a layer
//! at the fade's opacity on each frame instead (`Card::fade_turn`). The curve is the dropdown's, on `sill::motion`'s
//! user tier: opacity climbs to 1 over the first `CARD_OPEN_FADE_END` of `USER_OPEN_MS` as one opens, and falls to 0
//! over `USER_CLOSE_MS` as one closes. With animations off a flyout shows and goes at once.

use crate::card::Card;
use sill::motion::{CARD_OPEN_FADE_END, USER_CLOSE_MS, USER_OPEN_MS};
use std::time::Instant;
use windows::{
    Win32::Graphics::Direct2D::{D2D1_LAYER_PARAMETERS1, ID2D1DeviceContext},
    core::Result,
};
use windows_numerics::Matrix3x2;

/// A flyout's fade in or out, from when it opened or closed.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Fade {
    opening: bool,
    since: Instant,
}

impl Fade {
    /// A fade in (`opening`) or out starting now; None with animations off, where the flyout shows or goes at once.
    pub(crate) fn start(opening: bool, animate: bool) -> Option<Fade> {
        animate.then(|| Fade { opening, since: Instant::now() })
    }

    pub(crate) fn opening(self) -> bool {
        self.opening
    }

    fn ms(self, now: Instant) -> f64 {
        now.saturating_duration_since(self.since).as_secs_f64() * 1000.0
    }

    /// Whether the fade has frames left to draw at `now`.
    pub(crate) fn running(self, now: Instant) -> bool {
        self.ms(now) < lasts_ms(self.opening)
    }
}

/// How long a fade's opacity moves, in ms.
fn lasts_ms(opening: bool) -> f64 {
    if opening { USER_OPEN_MS * f64::from(CARD_OPEN_FADE_END) } else { USER_CLOSE_MS }
}

/// The opacity `ms` into a fade in (`opening`) or out: linear, as the dropdown's key frames are.
fn opacity_at(opening: bool, ms: f64) -> f32 {
    let t = (ms / lasts_ms(opening)).clamp(0.0, 1.0) as f32;
    if opening { t } else { 1.0 - t }
}

/// How opaque a flyout is at `now`: `open` says whether it is open, and `fade` is the fade its last change started.
/// None when it isn't drawn at all (closed, and its fade out is over).
pub(crate) fn opacity(open: bool, fade: Option<Fade>, now: Instant) -> Option<f32> {
    match fade.filter(|fade| fade.opening == open && fade.running(now)) {
        Some(fade) => Some(opacity_at(fade.opening, fade.ms(now))),
        None => open.then_some(1.0),
    }
}

/// Runs `draw` at `opacity`: inside a layer while a fade runs, straight onto the context once it is whole.
pub(crate) fn draw_at(dc: &ID2D1DeviceContext, opacity: f32, draw: impl FnOnce() -> Result<()>) -> Result<()> {
    if opacity >= 1.0 {
        return draw();
    }
    let layer = D2D1_LAYER_PARAMETERS1 {
        contentBounds: peep_viewer::rect(f32::MIN, f32::MIN, f32::MAX, f32::MAX),
        maskTransform: Matrix3x2::identity(),
        opacity,
        ..Default::default()
    };
    // SAFETY: a layer pushed and popped around the drawing on the open drawing session's context.
    unsafe { dc.PushLayer(&layer, None) };
    let drawn = draw();
    // SAFETY: pops the layer pushed above.
    unsafe { dc.PopLayer() };
    drawn
}

impl<T> Card<T> {
    /// A turn of the flyouts' fades (`tick`): draws the next frame while one runs, and one last frame as it ends (a
    /// closed File info flyout's leftover goes then). `now` when it needs the next frame, else None.
    pub(crate) fn fade_turn(&mut self, now: Instant) -> Result<Option<Instant>> {
        let mut running = false;
        let mut ended = false;
        let mut step = |fade: &mut Option<Fade>| match *fade {
            Some(f) if f.running(now) => running = true,
            Some(_) => {
                *fade = None;
                ended = true;
            }
            None => {}
        };
        if let Some(info) = self.info.as_mut() {
            step(&mut info.fade);
        }
        if let Some(closing) = self.info_closing.as_mut() {
            step(&mut closing.fade);
        }
        if let Some(editing) = self.editing.as_mut() {
            step(&mut editing.flyout_fade);
        }
        if self.info_closing.as_ref().is_some_and(|closing| closing.fade.is_none()) {
            self.info_closing = None;
        }
        if running || ended {
            self.redraw()?;
        }
        Ok(running.then_some(now))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn a_flyout_fades_in_and_out_on_the_user_tier_and_at_once_without_animations() {
        assert_eq!(opacity_at(true, 0.0), 0.0);
        assert_eq!(opacity_at(true, USER_OPEN_MS * f64::from(CARD_OPEN_FADE_END)), 1.0);
        assert_eq!(opacity_at(false, 0.0), 1.0);
        assert_eq!(opacity_at(false, USER_CLOSE_MS), 0.0);
        let now = Instant::now();
        let opening = Fade { opening: true, since: now };
        assert!(opacity(true, Some(opening), now).is_some_and(|alpha| alpha < 0.1));
        let later = now + Duration::from_millis(USER_OPEN_MS as u64);
        assert_eq!(opacity(true, Some(opening), later), Some(1.0), "whole once the fade is over");
        let closing = Fade { opening: false, since: now };
        assert!(opacity(false, Some(closing), now).is_some_and(|alpha| alpha > 0.9));
        assert_eq!(opacity(false, Some(closing), now + Duration::from_millis(USER_CLOSE_MS as u64)), None);
        // With animations off there is no fade: open is whole, closed is gone.
        assert!(Fade::start(true, false).is_none());
        assert_eq!(opacity(true, None, now), Some(1.0));
        assert_eq!(opacity(false, None, now), None);
        // A fade the other way (closed again mid-open) never draws a closed flyout.
        assert_eq!(opacity(false, Some(opening), now), None);
    }
}
