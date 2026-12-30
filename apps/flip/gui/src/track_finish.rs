//! The card's progress track at the end of a job: it fills the rest of the way, then fades, instead of vanishing in
//! the frame that shows the result. A job that didn't do all its work fades where the track stood, since a full bar
//! would say otherwise.

use crate::paint::{TRACK_HEIGHT_DIP, TRACK_RADIUS_DIP, draw_track};
use crate::surface::{painted_brush, sprite};
use crate::view::Progress;
use sill::motion::{SYSTEM_OUT_MS, USER_OPEN_MS};
use sill::palette::Rgba;
use windows::{
    UI::Composition::{CompositionGraphicsDevice, Compositor, ContainerVisual, SpriteVisual},
    core::{Interface, Result},
};
use windows_numerics::{Vector2, Vector3};

/// The track's place on the card, in pixels.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TrackRect {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

/// The finish under way.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Motion {
    ms: f64,
    /// How full the track was when the job ended.
    from: f64,
    /// The job did all its work, so the track fills before it fades.
    fills: bool,
}

impl Motion {
    /// The finish for a card going from `before` to `after`; none unless that is a job ending.
    fn between(before: &Progress, after: &Progress) -> Option<Motion> {
        let from = match before {
            Progress::None | Progress::Complete => return None,
            // The sweeping segment measures nothing, so the fill starts empty.
            Progress::Indeterminate => 0.0,
            Progress::Measured(fraction) => fraction.clamp(0.0, 1.0),
        };
        let fills = match after {
            Progress::Complete => true,
            Progress::None => false,
            Progress::Indeterminate | Progress::Measured(_) => return None,
        };
        Some(Motion {
            ms: 0.0,
            from,
            fills,
        })
    }

    /// When the fade starts.
    fn filled_at(&self) -> f64 {
        if self.fills { USER_OPEN_MS } else { 0.0 }
    }

    /// How full the track is: an ease out to the end, or where it stood.
    fn fill(&self) -> f64 {
        if !self.fills {
            return self.from;
        }
        let left = 1.0 - (self.ms / USER_OPEN_MS).min(1.0);
        self.from + (1.0 - self.from) * (1.0 - left.powi(3))
    }

    fn opacity(&self) -> f64 {
        1.0 - ((self.ms - self.filled_at()) / SYSTEM_OUT_MS).clamp(0.0, 1.0)
    }

    fn done(&self) -> bool {
        self.ms >= self.filled_at() + SYSTEM_OUT_MS
    }
}

/// Where the fill's left edge is on a track `w` wide: the full-width fill slides in from the left, clipped to the
/// track, so its right end stays round.
fn fill_x(fill: f64, w: f32) -> f32 {
    (fill as f32 - 1.0) * w
}

/// The finishing track's visuals, over the card's own painted track, which is gone once the result shows.
pub struct TrackFinish {
    /// Clipped to the track's rounded shape; its opacity is the fade.
    visual: ContainerVisual,
    groove: SpriteVisual,
    fill: SpriteVisual,
    /// The track's width, which the fill slides across.
    width: f32,
    motion: Option<Motion>,
}

impl TrackFinish {
    /// Built hidden at the top of `root`.
    pub fn new(compositor: &Compositor, root: &ContainerVisual) -> Result<TrackFinish> {
        let visual = compositor.CreateContainerVisual()?;
        visual.SetIsVisible(false)?;
        root.Children()?.InsertAtTop(&visual)?;
        let empty = compositor.CreateColorBrush()?.cast()?;
        Ok(TrackFinish {
            groove: sprite(compositor, &visual, &empty, 0.0, 0.0)?,
            fill: sprite(compositor, &visual, &empty, 0.0, 0.0)?,
            visual,
            width: 0.0,
            motion: None,
        })
    }

    /// The card changed from `before` to `after`, with its track now at `track`: starts the finish when a job just
    /// ended, ends it when a new job starts, and otherwise keeps one under way on its track.
    pub fn follow(
        &mut self,
        (before, after): (&Progress, &Progress),
        track: TrackRect,
        (device, accent, scale): (&CompositionGraphicsDevice, Rgba, f32),
    ) -> Result<()> {
        if let Some(motion) = Motion::between(before, after) {
            self.motion = Some(motion);
        } else if matches!(after, Progress::Indeterminate | Progress::Measured(_)) {
            self.motion = None;
        }
        if self.motion.is_none() {
            return self.visual.SetIsVisible(false);
        }
        self.paint(track, device, accent, scale)?;
        self.visual.SetOffset(Vector3 {
            X: track.x,
            Y: track.y,
            Z: 0.0,
        })?;
        self.place()?;
        self.visual.SetIsVisible(true)
    }

    fn paint(
        &mut self,
        track: TrackRect,
        device: &CompositionGraphicsDevice,
        accent: Rgba,
        scale: f32,
    ) -> Result<()> {
        let compositor = self.visual.Compositor()?;
        let size = Vector2 {
            X: track.w,
            Y: track.h,
        };
        for (sprite, fraction) in [(&self.groove, None), (&self.fill, Some(1.0))] {
            let brush = painted_brush(
                &compositor,
                device,
                f64::from(track.w),
                f64::from(track.h),
                |dc| draw_track(dc, accent, scale, (0.0, track.w, 0.0), fraction),
            )?;
            sprite.SetBrush(&brush)?;
            sprite.SetSize(size)?;
        }
        self.visual.SetSize(size)?;
        let shape = compositor.CreateRoundedRectangleGeometry()?;
        shape.SetSize(size)?;
        let radius = TRACK_RADIUS_DIP * scale;
        shape.SetCornerRadius(Vector2 {
            X: radius,
            Y: radius,
        })?;
        self.visual
            .SetClip(&compositor.CreateGeometricClipWithGeometry(&shape)?)?;
        self.width = track.w;
        Ok(())
    }

    fn place(&self) -> Result<()> {
        let Some(motion) = self.motion else {
            return Ok(());
        };
        self.visual.SetOpacity(motion.opacity() as f32)?;
        self.fill.SetOffset(Vector3 {
            X: fill_x(motion.fill(), self.width),
            Y: 0.0,
            Z: 0.0,
        })
    }

    /// Whether the card must keep drawing frames for it.
    pub fn running(&self) -> bool {
        self.motion.is_some()
    }

    /// Advances one frame of `ms`.
    pub fn step(&mut self, ms: f64) -> Result<()> {
        let Some(motion) = &mut self.motion else {
            return Ok(());
        };
        motion.ms += ms;
        if motion.done() {
            self.motion = None;
            return self.visual.SetIsVisible(false);
        }
        self.place()
    }
}

/// The card's bottom track on a card `w` by `h` pixels: in the bottom padding, `inset` from each side.
pub fn bottom_track((w, h): (i32, i32), inset: f32, scale: f32) -> TrackRect {
    let height = TRACK_HEIGHT_DIP * scale;
    TrackRect {
        x: inset,
        y: h as f32 - crate::paint::TRACK_BOTTOM_DIP * scale - height,
        w: w as f32 - 2.0 * inset,
        h: height,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The frames of a 60 Hz screen, until the finish is over: (fill, opacity) of each.
    fn frames(mut motion: Motion) -> Vec<(f64, f64)> {
        let mut frames = Vec::new();
        while !motion.done() {
            frames.push((motion.fill(), motion.opacity()));
            motion.ms += 1000.0 / 60.0;
        }
        frames
    }

    #[test]
    fn a_finished_job_fills_the_track_before_it_fades() {
        let motion = Motion::between(&Progress::Measured(0.6), &Progress::Complete).unwrap();
        let frames = frames(motion);
        assert_eq!(frames[0], (0.6, 1.0), "it starts where the bar stood");
        for pair in frames.windows(2) {
            assert!(pair[1].0 >= pair[0].0 && pair[1].1 <= pair[0].1, "{pair:?}");
        }
        assert!(frames.contains(&(1.0, 1.0)), "full and solid");
        assert!(
            frames
                .iter()
                .all(|(fill, opacity)| *opacity == 1.0 || *fill == 1.0),
            "nothing fades before the track is full"
        );
        assert!(frames.last().unwrap().1 < 0.1);
    }

    #[test]
    fn a_job_that_failed_or_was_canceled_fades_where_it_stood() {
        let motion = Motion::between(&Progress::Measured(0.4), &Progress::None).unwrap();
        let frames = frames(motion);
        assert!(frames.iter().all(|(fill, _)| *fill == 0.4));
        assert!(frames[1].1 < 1.0);
    }

    #[test]
    fn an_unmeasured_job_fills_from_empty() {
        let motion = Motion::between(&Progress::Indeterminate, &Progress::Complete).unwrap();
        assert_eq!(motion.fill(), 0.0);
    }

    #[test]
    fn only_a_job_ending_starts_a_finish() {
        let running = [Progress::Indeterminate, Progress::Measured(0.5)];
        let idle = [Progress::None, Progress::Complete];
        for after in running.iter().chain(&idle) {
            assert!(idle.iter().all(|b| Motion::between(b, after).is_none()));
        }
        for after in &running {
            assert!(running.iter().all(|b| Motion::between(b, after).is_none()));
        }
    }

    #[test]
    fn the_fill_spans_the_track_from_its_left_edge() {
        const TRACK_W: f32 = 200.0;
        assert_eq!(fill_x(0.0, TRACK_W), -TRACK_W);
        assert_eq!(fill_x(0.25, TRACK_W), -150.0);
        assert_eq!(fill_x(1.0, TRACK_W), 0.0);
    }

    #[test]
    fn the_track_sits_in_the_bottom_padding() {
        let track = bottom_track((308, 60), 10.0, 1.0);
        assert_eq!((track.x, track.w, track.h), (10.0, 288.0, TRACK_HEIGHT_DIP));
        let below = 60.0 - (track.y + track.h);
        assert_eq!(below, crate::paint::TRACK_BOTTOM_DIP);
    }
}
