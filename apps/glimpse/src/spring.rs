//! Glimpse's card motion tokens and exit curve, from Notify Banners' `MotionTokens.cs`; the spring, the tiers, and
//! the shared exit curve are `sill::motion`. The user takes the capture, so the card arrives in the user tier; it
//! leaves in the user tier when clicked or dragged away and in the system tier when it times out on its own.

use sill::motion::SpringSpec;
pub use sill::motion::{exit_opacity, exit_position};

/// The card sliding in.
pub const FRAME: SpringSpec = sill::motion::USER_SLIDE;
/// Hover overlay opacity; press feedback is immediate.
pub const HOVER: SpringSpec = SpringSpec { stiffness: 3800.0, zeta: 1.0 };

/// The window opens solid and only slides in. A fade-in would show an empty box on its first frame: Windows draws the
/// window's shadow and backdrop outside the app's content, at full strength, so they can't fade with it (60 Hz
/// journey recordings, 2026-11-14; `docs/design.md`, One motion vocabulary).
pub const ENTRY_SLIDE_DIP: f64 = 24.0;
/// The card's hover and press overlays (`sill::button::ROW`, Banners' card values).
pub const HOVER_OVERLAY: f64 = sill::button::ROW.hover;
pub const PRESS_OVERLAY: f64 = sill::button::ROW.pressed;

/// Exit curve from the spring over `total_ms`, preserving the entry spring's current position and velocity.
pub fn exit_offset(ms: f64, total_ms: f64, start: f64, velocity: f64, end: f64) -> f64 {
    let t = (ms / total_ms).clamp(0.0, 1.0);
    let tangent = velocity * total_ms / 1000.0;
    start + (end - start) * exit_position(ms, total_ms) + tangent * t * (1.0 - t).powi(2)
}

#[cfg(test)]
mod tests {
    use super::*;
    use sill::motion::{SYSTEM_OUT_MS, Spring, USER_CLOSE_MS};

    #[test]
    fn entry_settles_on_target_within_half_a_second() {
        let mut s = Spring::new(FRAME, 24.0);
        s.target = 0.0;
        let mut t = 0.0;
        while s.step(1.0 / 60.0) {
            t += 1.0 / 60.0;
            assert!(t < 0.5, "still moving after {t}s");
        }
        assert_eq!(s.value, 0.0);
    }

    #[test]
    fn early_exit_preserves_position_and_velocity() {
        for total in [USER_CLOSE_MS, SYSTEM_OUT_MS] {
            assert_eq!(exit_offset(0.0, total, 12.0, -40.0, 24.0), 12.0);
            assert_eq!(exit_offset(total, total, 12.0, -40.0, 24.0), 24.0);
            let initial_velocity = (exit_offset(0.001, total, 12.0, -40.0, 24.0) - 12.0) / 0.000001;
            assert!((initial_velocity + 40.0).abs() < 0.1);
        }
    }
}
