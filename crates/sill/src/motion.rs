//! The suite's motion vocabulary: two speed tiers, the springs tuned to them, the exit curve, and the damped
//! spring itself (ported from Notify Banners' `Motion/Spring.cs`, shared by the windowsill apps).
//! The spring integrates in fixed 4 ms substeps and caps a frame at 50 ms so the apps move the same way.
//! A host with animations off calls `snap` on every property instead of stepping.
//!
//! Every motion belongs to one of two tiers, by what started it (chosen 2026-11-15): the user's input gets the
//! user tier, quick because the user asked for it; motion that starts on its own (a notification arriving,
//! growing, or timing out) gets the slower system tier, so the eye catches it. Exits are shorter than entrances in
//! both. The durations sit on Microsoft Fluent 2's duration tokens (50, 100, 150, 200, 250, 300, 400, 500 ms), inside
//! Nielsen Norman Group's 100 to 400 ms range for UI animation (0.1 s reads as instant).

// From Notify Banners' `Motion/Spring.cs`.
const SUBSTEP_SECONDS: f64 = 0.004;
// From Notify Banners' `Motion/Spring.cs`.
/// Hosts cap their frame time to the same 50 ms.
pub const MAX_FRAME_SECONDS: f64 = 0.05;
/// User tier: something the user opened (a preview card, a popup, a menu, a result card) arrives in this many ms.
/// Fluent 2 `durationFast`.
pub const USER_OPEN_MS: f64 = 150.0;
/// User tier: something the user closed is gone in this many ms. Fluent 2 `durationFaster`; NN/g's 0.1 s, which
/// reads as instant.
pub const USER_CLOSE_MS: f64 = 100.0;
/// User tier: a card stepping to the user's next file morphs to its new size in this many ms. Fluent 2
/// `durationFast`, the same as an open: it is the same card arriving at a new size.
pub const USER_STEP_MS: f64 = 150.0;
/// System tier: something the system shows on its own (a notification arriving or growing) settles in this many
/// ms. Fluent 2 `durationSlower`; Android 16 SystemUI's heads-up notification appears over 400 ms
/// (`StackStateAnimator.java`, cited in Banners' `docs/motion-spec.md`).
pub const SYSTEM_IN_MS: f64 = 400.0;
/// System tier: something leaving on its own (a notification timing out) is gone in this many ms. Fluent 2
/// `durationNormal`; Android SystemUI's default notification dismiss takes 200 ms (`SwipeHelper.java`).
pub const SYSTEM_OUT_MS: f64 = 200.0;
/// An exit's content is fully faded at this share of the exit, so the last of the slide is invisible and the exit
/// reads quicker than its length. The old 70 ms fade of Banners' 90 ms exit (`Motion/MotionTokens.cs`), which
/// keeps the popups' 70 ms fade-out at `USER_CLOSE_MS`.
pub const EXIT_FADE_END: f64 = 0.7;
/// The springs below are each tuned so a unit step stays within 2% of its target after its tier's duration
/// (`settle_ms`, checked by `springs_settle_in_their_tiers`). Keeping each spring's damping and changing only its
/// stiffness keeps its character (bounce or none) and changes only its speed.
///
/// User tier, with Material 3 Expressive fast spatial's damping (`FRAME`, 800 / 0.6, which settled in 208 ms): a
/// slide that overshoots a little, for windows and cards sliding in.
pub const USER_SLIDE: SpringSpec = SpringSpec {
    stiffness: 1500.0,
    zeta: 0.6,
};
/// System tier, with the same damping as `USER_SLIDE`: a notification sliding in.
pub const SYSTEM_SLIDE: SpringSpec = SpringSpec {
    stiffness: 220.0,
    zeta: 0.6,
};
/// User tier, critically damped (no overshoot): scrolling, a selection following it, zoom, and a window making room.
/// Scout's list spring was 600 / 1.0, which settled in 240 ms.
pub const USER_GLIDE: SpringSpec = SpringSpec {
    stiffness: 1550.0,
    zeta: 1.0,
};
/// System tier, critically damped: a notification's height growing on its own.
pub const SYSTEM_GLIDE: SpringSpec = SpringSpec {
    stiffness: 215.0,
    zeta: 1.0,
};
/// Peep's card cubic-bezier control points; decelerates through the grow and shrink.
pub const CARD_EASE: (f32, f32, f32, f32) = (0.2, 0.0, 0.0, 1.0);
/// Peep's centered entry/exit scale when there is no source icon.
pub const CARD_UNANCHORED_SCALE: f32 = 0.94;
/// Peep's entry reaches full opacity at this fraction of its duration.
pub const CARD_OPEN_FADE_END: f32 = 0.4;
/// Peep's exit starts fading at this fraction of its duration.
pub const CARD_CLOSE_FADE_START: f32 = 0.5;
/// What started a motion, which sets how fast it runs (see the module doc).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tier {
    /// The user's input started it.
    User,
    /// It started on its own, with no input.
    System,
}

impl Tier {
    /// `User` when the user's input started the motion, else `System`.
    pub fn of(user: bool) -> Tier {
        if user { Tier::User } else { Tier::System }
    }

    /// How long an arrival takes, in ms.
    pub fn in_ms(self) -> f64 {
        match self {
            Tier::User => USER_OPEN_MS,
            Tier::System => SYSTEM_IN_MS,
        }
    }

    /// How long an exit takes, in ms.
    pub fn out_ms(self) -> f64 {
        match self {
            Tier::User => USER_CLOSE_MS,
            Tier::System => SYSTEM_OUT_MS,
        }
    }

    /// The slide spring (a little overshoot) for this tier.
    pub fn slide(self) -> SpringSpec {
        match self {
            Tier::User => USER_SLIDE,
            Tier::System => SYSTEM_SLIDE,
        }
    }

    /// The critically damped spring for this tier.
    pub fn glide(self) -> SpringSpec {
        match self {
            Tier::User => USER_GLIDE,
            Tier::System => SYSTEM_GLIDE,
        }
    }
}

/// How far along an exit lasting `total_ms` is after `ms`, from 0 to 1: ease-in cubic, accelerating away (Notify
/// Banners' `MotionTokens.cs` exit).
pub fn exit_position(ms: f64, total_ms: f64) -> f64 {
    (ms / total_ms).clamp(0.0, 1.0).powi(3)
}

/// The content's opacity `ms` into an exit lasting `total_ms`: a steady fade that ends at `EXIT_FADE_END` of it.
pub fn exit_opacity(ms: f64, total_ms: f64) -> f64 {
    1.0 - (ms / (total_ms * EXIT_FADE_END)).clamp(0.0, 1.0)
}

/// The band `settle_ms` measures against, as a share of the travel: control theory's usual 2% settling band, and
/// the band Banners' `docs/motion-spec.md` quotes its springs' times in.
const SETTLE_BAND: f64 = 0.02;
/// `settle_ms` samples the motion every millisecond.
const SETTLE_SAMPLE_SECONDS: f64 = 0.001;
/// `settle_ms` stops looking after this long; every spring here settles well inside it.
const SETTLE_HORIZON_SECONDS: f64 = 2.0;

/// How long a spring takes to settle, in ms: the last moment a step from 0 to 1 is more than 2% away from 1. It
/// doesn't depend on the travel, so it is the number a tier's duration is compared with.
pub fn settle_ms(spec: SpringSpec) -> f64 {
    // Tolerances far below the band, so the spring doesn't snap to its target before the band is measured.
    let mut s = Spring::with_tolerance(spec, 0.0, 1e-9, 1e-9);
    s.target = 1.0;
    let mut last_outside = 0.0;
    let samples = (SETTLE_HORIZON_SECONDS / SETTLE_SAMPLE_SECONDS) as u32;
    for i in 1..=samples {
        s.step(SETTLE_SAMPLE_SECONDS);
        if (s.value - 1.0).abs() > SETTLE_BAND {
            last_outside = f64::from(i) * SETTLE_SAMPLE_SECONDS;
        }
    }
    last_outside * 1000.0
}

// From Notify Banners' `Motion/Spring.cs`.
const REMAINDER_EPSILON: f64 = 1e-9;
// From Notify Banners' `Motion/Spring.cs`.
const POSITION_TOLERANCE: f64 = 0.5;
// From Notify Banners' `Motion/Spring.cs`.
const VELOCITY_TOLERANCE: f64 = 50.0;
// Fraction tolerances from Notify Banners' `Motion/Spring.cs`.
const FRACTION_POSITION_TOLERANCE: f64 = 0.005;
// Fraction tolerances from Notify Banners' `Motion/Spring.cs`.
const FRACTION_VELOCITY_TOLERANCE: f64 = 0.5;

/// Stiffness and damping ratio of a spring.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SpringSpec {
    /// Spring stiffness.
    pub stiffness: f64,
    /// Damping ratio.
    pub zeta: f64,
}

/// A damped spring with position and velocity settling tolerances.
#[derive(Clone, Debug)]
pub struct Spring {
    spec: SpringSpec,
    /// Current position.
    pub value: f64,
    /// Current velocity in units per second.
    pub velocity: f64,
    /// Position to approach.
    pub target: f64,
    tolerance: f64,
    velocity_tolerance: f64,
}

impl Spring {
    /// Creates a spring for DIP and pixel travel.
    pub fn new(spec: SpringSpec, value: f64) -> Self {
        Self::with_tolerance(spec, value, POSITION_TOLERANCE, VELOCITY_TOLERANCE)
    }

    /// Creates a spring for opacity and other 0-to-1 values.
    pub fn fraction(spec: SpringSpec, value: f64) -> Self {
        Self::with_tolerance(
            spec,
            value,
            FRACTION_POSITION_TOLERANCE,
            FRACTION_VELOCITY_TOLERANCE,
        )
    }

    /// Creates a spring with explicit position and velocity tolerances.
    pub fn with_tolerance(
        spec: SpringSpec,
        value: f64,
        position_tol: f64,
        velocity_tol: f64,
    ) -> Self {
        Self {
            spec,
            value,
            velocity: 0.0,
            target: value,
            tolerance: position_tol,
            velocity_tolerance: velocity_tol,
        }
    }

    /// Replaces settings for a hand-off mid-motion, such as a card switching from FRAME to SNAP.
    pub fn set_spec(&mut self, spec: SpringSpec) {
        self.spec = spec;
    }

    /// Advances by `dt_seconds`, returning true while still moving.
    pub fn step(&mut self, dt_seconds: f64) -> bool {
        if !self.is_settled() {
            let k = self.spec.stiffness;
            let c = 2.0 * self.spec.zeta * k.sqrt();
            let mut remaining = dt_seconds.min(MAX_FRAME_SECONDS);
            while remaining > REMAINDER_EPSILON {
                let h = SUBSTEP_SECONDS.min(remaining);
                self.velocity += (-k * (self.value - self.target) - c * self.velocity) * h;
                self.value += self.velocity * h;
                remaining -= h;
            }
            if !self.is_settled() {
                return true;
            }
        }
        self.snap(self.target);
        false
    }

    /// Sets the value and target immediately and clears velocity.
    pub fn snap(&mut self, value: f64) {
        self.value = value;
        self.target = value;
        self.velocity = 0.0;
    }

    /// Reports whether position and velocity are within their tolerances.
    pub fn is_settled(&self) -> bool {
        (self.value - self.target).abs() < self.tolerance
            && self.velocity.abs() < self.velocity_tolerance
    }
}

/// A host's animation clock. Call `rest` once a frame leaves nothing moving; the next
/// `seconds` then returns zero, so motion that starts from rest draws its start pose
/// first. Stepping the idle gap instead (even capped at `MAX_FRAME_SECONDS`) skipped up
/// to 50 ms of a ~200 ms spring before the first visible frame, which read as a choppy start.
#[derive(Debug)]
pub struct FrameClock {
    last: std::time::Instant,
    resting: bool,
}

impl Default for FrameClock {
    fn default() -> Self {
        Self {
            last: std::time::Instant::now(),
            resting: true,
        }
    }
}

impl FrameClock {
    /// Seconds to step this frame, capped at `MAX_FRAME_SECONDS`; zero after `rest`.
    pub fn seconds(&mut self) -> f64 {
        let now = std::time::Instant::now();
        let elapsed = now.duration_since(self.last).as_secs_f64();
        self.last = now;
        if std::mem::take(&mut self.resting) {
            0.0
        } else {
            elapsed.min(MAX_FRAME_SECONDS)
        }
    }

    /// Marks the motion settled: the next frame starts new motion at its start pose.
    pub fn rest(&mut self) {
        self.resting = true;
    }

    /// The motion's start pose went on screen just now, drawn before the clock ran (a popup's first frame, drawn
    /// hidden and then shown): the next frame steps by the time since this call instead of drawing that pose again,
    /// which would hold it still for a refresh.
    pub fn start_from_now(&mut self) {
        self.last = std::time::Instant::now();
        self.resting = false;
    }
}

/// Waits for the display's next vertical blank, pacing an app-thread motion to it, on DWM's clock
/// (`DwmGetCompositionTimingInfo`) and a high-resolution sleep. Not `DwmFlush`: it returns when the compositor next
/// presents, so when nothing is outstanding (a motion's first frame, started by a key) it waits until something
/// else on screen changes. On a desktop PC's unattended desktop that held Scout's exit still for 3.5 s on main and up to
/// 9.5 s while testing (`exit_motion_ms first_tick=3465.9 ... slowest=DwmFlush:3459.9`, perf-harness host run,
/// 2026-11-17).
pub fn wait_for_refresh() {
    std::thread::sleep(crate::latency::until_next_vblank());
}

/// `ms` milliseconds as a composition animation's duration (`TimeSpan` counts 100 ns ticks).
pub(crate) fn time_span(ms: f64) -> windows::Foundation::TimeSpan {
    const TICKS_PER_MS: f64 = 10_000.0;
    windows::Foundation::TimeSpan {
        Duration: (ms * TICKS_PER_MS) as i64,
    }
}

/// Windows' "Animation effects" setting (`SPI_GETCLIENTAREAANIMATION`). On when the query fails.
pub fn animations_enabled() -> bool {
    use windows::Win32::UI::WindowsAndMessaging::{
        SPI_GETCLIENTAREAANIMATION, SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS, SystemParametersInfoW,
    };
    let mut on = windows::core::BOOL(1);
    // SAFETY: SPI_GETCLIENTAREAANIMATION writes one BOOL to this stack variable.
    let read = unsafe {
        SystemParametersInfoW(
            SPI_GETCLIENTAREAANIMATION,
            0,
            Some((&raw mut on).cast()),
            SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
        )
    };
    read.is_err() || on.as_bool()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A tier's springs may settle this far from its duration (a sixtieth-of-a-second frame is 11% of 150 ms).
    const TIER_TOLERANCE: f64 = 0.05;

    #[test]
    fn springs_settle_in_their_tiers() {
        for (spec, ms) in [
            (USER_SLIDE, USER_OPEN_MS),
            (USER_GLIDE, USER_OPEN_MS),
            (SYSTEM_SLIDE, SYSTEM_IN_MS),
            (SYSTEM_GLIDE, SYSTEM_IN_MS),
        ] {
            let settle = settle_ms(spec);
            assert!(
                (settle - ms).abs() <= ms * TIER_TOLERANCE,
                "{spec:?} settles in {settle} ms, not {ms}"
            );
        }
        // The old tokens, for scale: the same measure gives the times Banners' motion spec quotes.
        assert!((settle_ms(FRAME) - 208.0).abs() < 2.0);
        assert!((settle_ms(SNAP_Y) - 240.0).abs() < 2.0);
    }

    #[test]
    fn exits_are_shorter_than_entrances_and_the_tiers_pick_their_values() {
        for tier in [Tier::User, Tier::System] {
            assert!(tier.out_ms() < tier.in_ms());
            assert!(settle_ms(tier.slide()) > tier.out_ms());
        }
        const { assert!(USER_CLOSE_MS < USER_OPEN_MS && USER_STEP_MS <= USER_OPEN_MS) };
        const { assert!(SYSTEM_IN_MS > USER_OPEN_MS && SYSTEM_OUT_MS > USER_CLOSE_MS) };
        assert_eq!(Tier::of(true), Tier::User);
        assert_eq!(Tier::of(false).glide(), SYSTEM_GLIDE);
    }

    #[test]
    fn the_exit_curve_accelerates_and_fades_before_it_ends() {
        for total in [USER_CLOSE_MS, SYSTEM_OUT_MS] {
            assert_eq!(exit_position(0.0, total), 0.0);
            assert_eq!(exit_position(total, total), 1.0);
            assert!(exit_position(total / 2.0, total) < 0.2);
            assert_eq!(exit_opacity(0.0, total), 1.0);
            assert_eq!(exit_opacity(total * EXIT_FADE_END, total), 0.0);
            assert!(exit_opacity(total * EXIT_FADE_END / 2.0, total) > 0.4);
        }
        // The popups' fade-out keeps its old 70 ms at the user tier.
        assert!((USER_CLOSE_MS * EXIT_FADE_END - 70.0).abs() < 1e-9);
    }

    #[test]
    fn frame_clock_steps_zero_after_rest_and_caps_running_frames() {
        let mut clock = FrameClock::default();
        assert_eq!(clock.seconds(), 0.0);
        std::thread::sleep(std::time::Duration::from_millis(60));
        assert_eq!(clock.seconds(), MAX_FRAME_SECONDS);
        clock.rest();
        std::thread::sleep(std::time::Duration::from_millis(20));
        assert_eq!(clock.seconds(), 0.0);
        let running = clock.seconds();
        assert!(running > 0.0 && running < MAX_FRAME_SECONDS);
    }

    #[test]
    fn the_refresh_wait_returns() {
        // Only a hang fails here; how close the wait comes to one refresh is frame pacing, which `scripts/perf/`
        // measures.
        let started = std::time::Instant::now();
        wait_for_refresh();
        assert!(started.elapsed() < crate::UNHURRIED);
    }

    #[test]
    fn a_clock_started_from_now_steps_by_the_time_since() {
        let mut clock = FrameClock::default();
        clock.rest();
        std::thread::sleep(std::time::Duration::from_millis(60));
        clock.start_from_now();
        std::thread::sleep(std::time::Duration::from_millis(10));
        let step = clock.seconds();
        assert!((0.010..MAX_FRAME_SECONDS).contains(&step), "{step}");
    }

    // Flip gui/src/spring.rs `FRAME`.
    const FRAME: SpringSpec = SpringSpec {
        stiffness: 800.0,
        zeta: 0.6,
    };
    // Flip gui/src/spring.rs `HOVER`.
    const HOVER: SpringSpec = SpringSpec {
        stiffness: 3800.0,
        zeta: 1.0,
    };
    // Scout src/ui/spring.rs and Stash src/spring.rs `SNAP_Y`.
    const SNAP_Y: SpringSpec = SpringSpec {
        stiffness: 600.0,
        zeta: 1.0,
    };
    // Banners src/motion.rs `SNAP`.
    const SNAP: SpringSpec = SpringSpec {
        stiffness: 380.0,
        zeta: 0.8,
    };
    // Banners src/motion.rs `SWIPE_BACK`.
    const SWIPE_BACK: SpringSpec = SpringSpec {
        stiffness: 550.0,
        zeta: 0.52,
    };
    // Banners src/motion.rs `STRETCH`.
    const STRETCH: SpringSpec = SpringSpec {
        stiffness: 600.0,
        zeta: 0.98,
    };

    // Golden position/velocity samples from the pre-cleanup sill kernel at frames 1 and 5.
    // Inputs exercise the apps' spatial, opacity, scroll, and Banners spring tokens above.
    // Use a numeric tolerance so compiler rounding differences do not hide actual curve changes.
    fn assert_state(s: &Spring, expected: (f64, f64)) {
        const SAMPLE_EPSILON: f64 = 1e-9; // Absolute error budget for these frozen f64 samples.
        assert!(
            (s.value - expected.0).abs() < SAMPLE_EPSILON,
            "value: {s:?}"
        );
        assert!(
            (s.velocity - expected.1).abs() < SAMPLE_EPSILON,
            "velocity: {s:?}"
        );
    }

    #[test]
    fn golden_trajectories() {
        for (spec, start, target, fraction, dt, samples, settle_frame) in [
            (
                FRAME,
                24.0,
                0.0,
                false,
                1.0 / 60.0,
                [
                    (21.204948366746, -247.5597815464812),
                    (1.7970134982536206, -185.49635293314932),
                ],
                13,
            ),
            (
                HOVER,
                0.0,
                1.0,
                true,
                1.0 / 60.0,
                [
                    (0.3553645574329689, 23.406508175254455),
                    (0.9554802165351589, 1.985539378706351),
                ],
                9,
            ),
            (
                SNAP_Y,
                0.0,
                -480.0,
                false,
                1.0 / 144.0,
                [
                    (-9.983630457779345, -1825.6858158495893),
                    (-113.35270032610207, -4375.817254399662),
                ],
                59,
            ),
            (
                SNAP,
                0.0,
                300.0,
                false,
                1.0 / 60.0,
                [
                    (16.970938875396282, 1526.9263392762302),
                    (171.12995746424545, 2174.061334290417),
                ],
                25,
            ),
            (
                SWIPE_BACK,
                0.0,
                300.0,
                false,
                1.0 / 60.0,
                [
                    (25.15436386654564, 2291.0300385460355),
                    (254.04859987442507, 2908.619394428633),
                ],
                24,
            ),
            (
                STRETCH,
                0.0,
                300.0,
                false,
                1.0 / 60.0,
                [
                    (24.853428934403645, 2138.815899059489),
                    (189.99277301607137, 1903.910614818092),
                ],
                22,
            ),
        ] {
            let mut s = if fraction {
                Spring::fraction(spec, start)
            } else {
                Spring::new(spec, start)
            };
            s.target = target;
            for frame in 1..=settle_frame {
                assert_eq!(s.step(dt), frame < settle_frame, "frame {frame}: {s:?}");
                if let Some(index) = [1, 5].iter().position(|sample| *sample == frame) {
                    assert_state(&s, samples[index]);
                }
            }
            assert_state(&s, (target, 0.0));
            assert!(s.is_settled());
        }
    }

    #[test]
    fn frame_cap_and_partial_substeps() {
        let mut s = Spring::new(FRAME, 24.0);
        s.target = 0.0;
        for (dt, expected) in [
            (0.0, (24.0, 0.0)),
            (0.001, (23.9808, -19.2)),
            (0.0041, (23.59798210370774, -94.90370044923843)),
            (
                0.016666666666666666,
                (19.786776802687015, -289.56918465869757),
            ),
            (0.05, (4.1702184254879935, -243.05543959331416)),
            (0.2, (-1.8276332615525976, -33.24659522446866)),
            (1.0, (-1.2772208712579651, 28.375831259850113)),
        ] {
            s.step(dt);
            assert_state(&s, expected);
        }
    }

    #[test]
    fn retarget_and_spec_switch_preserve_momentum() {
        let mut s = Spring::new(FRAME, 24.0);
        s.target = 0.0;
        for _ in 0..5 {
            assert!(s.step(1.0 / 60.0));
        }
        let before = (s.value, s.velocity);
        s.target = -12.0;
        s.set_spec(SNAP);
        assert_state(&s, before);
        assert_eq!(s.target, -12.0);
        assert!(s.step(1.0 / 60.0));
        assert_state(&s, (-1.167053404877457, -171.4255349605692));
    }

    #[test]
    fn settled_step_snaps_and_snap_clears_motion() {
        let mut s = Spring::new(FRAME, 5.0);
        s.target = 5.2;
        assert!(!s.step(1.0 / 60.0));
        assert_state(&s, (5.2, 0.0));
        s.target = 24.0;
        assert!(s.step(1.0 / 60.0));
        s.snap(3.0);
        assert_state(&s, (3.0, 0.0));
        assert_eq!(s.target, 3.0);
        assert!(!s.step(1.0 / 60.0));
    }

    #[test]
    fn explicit_tolerances_control_settling() {
        let mut s = Spring::with_tolerance(FRAME, 0.0, 0.1, 2.0);
        s.target = 0.09;
        s.velocity = 2.0;
        assert!(!s.is_settled());
        s.velocity = 1.99;
        assert!(s.is_settled());
        s.target = 0.1;
        assert!(!s.is_settled());
        s.target = 0.09;
        assert!(!s.step(0.0));
        assert_state(&s, (0.09, 0.0));
    }
}
