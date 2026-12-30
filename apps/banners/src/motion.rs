//! Banners' motion tokens; the spring, the two speed tiers, and the exit curve come from `sill::motion`.
//!
//! Each spring keeps the damping ported from the C# `NotifyBanners.Core/Motion/MotionTokens.cs` (its Android
//! source's character) and takes its stiffness from its tier: a card the system shows on its own (arriving,
//! growing, reflowing after a timeout) moves in the system tier, and anything the user did (expand, swipe, dismiss,
//! a click, a tray command) in the user tier. docs/motion-spec.md gives each spring's role and source.

pub use sill::motion::{Spring, SpringSpec, Tier, exit_opacity, exit_position};

/// Stack reflow, fan-out and fold position, and layout X: Material 3 Expressive default spatial's damping (0.8,
/// was 380 / 0.8). Stiffness tuned so it settles in the tier's time (`sill::motion::settle_ms`).
pub fn snap(tier: Tier) -> SpringSpec {
    match tier {
        Tier::User => SpringSpec {
            stiffness: 630.,
            zeta: 0.8,
        },
        Tier::System => SpringSpec {
            stiffness: 90.,
            zeta: 0.8,
        },
    }
}
/// The height clip, critically damped: the tier's glide (was 600 / 1.0).
pub fn snap_y(tier: Tier) -> SpringSpec {
    tier.glide()
}
/// Entry, sheets appearing, hiding, and lifting: Expressive fast spatial's damping (0.6, was 800 / 0.6), the
/// tier's slide.
pub fn frame(tier: Tier) -> SpringSpec {
    tier.slide()
}
/// Rightward swipe cancellation, SystemUI's magnetic snap-back damping (0.52, was 550 / 0.52); the user's release
/// starts it, so it settles in the user tier's time.
pub const SWIPE_BACK: SpringSpec = SpringSpec {
    stiffness: 2500.,
    zeta: 0.52,
};
/// Resisted leftward drag return, Android's stretch damping (0.98, was 600 / 0.98); user tier.
pub const STRETCH: SpringSpec = SpringSpec {
    stiffness: 1450.,
    zeta: 0.98,
};
/// Hover and press overlays: Expressive fast effects. Feedback, not a tier: it is already quicker than both.
pub const HOVER: SpringSpec = SpringSpec {
    stiffness: 3800.,
    zeta: 1.,
};
/// The window opens solid and only slides in. A fade-in would show an empty box on its first frame: Windows draws the
/// window's shadow and backdrop outside the app's content, at full strength, so they can't fade with it (60 Hz
/// journey recordings, 2026-11-14; `docs/design.md`, One motion vocabulary).
pub const ENTRY_SLIDE_DIP: f64 = 24.;
/// The card's hover and press overlays, and the close chip's (`sill::button`, which holds these C# values).
pub const HOVER_OVERLAY: f64 = sill::button::ROW.hover;
pub const PRESS_OVERLAY: f64 = sill::button::ROW.pressed;
pub const SWIPE_FADE_SHARE: f64 = 0.8;
pub const CHIP_FADE_SECONDS: f64 = 0.12;
pub const CHIP_HIDE_DELAY_SECONDS: f64 = 0.15;
pub const CHIP_HOVER_OVERLAY: f64 = sill::button::CHIP.hover;
pub const CHIP_PRESS_OVERLAY: f64 = sill::button::CHIP.pressed;
pub const RUBBER_BAND_DIP: f64 = 16.;
// Rubber-band coefficient from docs/motion-spec.md, Swipe section.
pub const RUBBER_BAND_COEFFICIENT: f64 = 0.55;
pub const SWIPE_COMPLETE_SHARE: f64 = 0.35;
// Pixels per millisecond, as MotionTokens.SwipeCompletes takes it.
pub const SWIPE_COMPLETE_VELOCITY: f64 = 0.6;
pub const SWIPE_VELOCITY_SMOOTHING_SECONDS: f64 = 0.05;
const MS_PER_SECOND: f64 = 1000.;
/// An exit's X `ms` into an exit lasting `total_ms` (its tier's `out_ms`): the shared ease-in cubic, starting at
/// least as fast as `velocity`.
pub fn exit_x(ms: f64, total_ms: f64, from: f64, to: f64, velocity: f64) -> f64 {
    let t = (ms / total_ms).clamp(0., 1.);
    // `velocity` is pixels per second; `total_ms` is milliseconds.
    let initial = velocity.max(0.) * total_ms / MS_PER_SECOND;
    from + initial * t + (to - from - initial) * t * t * t
}
pub fn rubber_band(distance: f64, radius: f64) -> f64 {
    distance.signum()
        * radius
        * (1. - 1. / (1. + RUBBER_BAND_COEFFICIENT * distance.abs() / radius))
}
pub fn swipe_completes(offset: f64, width: f64, velocity: f64) -> bool {
    offset >= width * SWIPE_COMPLETE_SHARE || velocity >= SWIPE_COMPLETE_VELOCITY
}
