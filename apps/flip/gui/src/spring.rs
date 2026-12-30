//! Flip's card motion tokens, copied from Glimpse; the spring, the tiers, and the shared exit curve are
//! `sill::motion`. The user starts a conversion from a menu, so the card arrives in the user tier; it leaves in the
//! user tier when clicked away and in the system tier when it times out on its own.

use sill::motion::{SpringSpec, Tier, exit_opacity, exit_position};

/// The card sliding in.
pub const FRAME: SpringSpec = sill::motion::USER_SLIDE;
/// Hover and press overlay opacity.
pub const HOVER: SpringSpec = SpringSpec {
    stiffness: 3800.0,
    zeta: 1.0,
};

/// The window opens solid and only slides in. A fade-in would show an empty box on its first frame: Windows draws the
/// window's shadow and backdrop outside the app's content, at full strength, so they can't fade with it (60 Hz
/// journey recordings, 2026-11-14; `docs/design.md`, One motion vocabulary).
pub const ENTRY_SLIDE_DIP: f64 = 24.0;
/// The card's hover and press overlays (`sill::button::ROW`, Banners' card values).
pub const HOVER_OVERLAY: f64 = sill::button::ROW.hover;
pub const PRESS_OVERLAY: f64 = sill::button::ROW.pressed;

/// The card's exit under way: how far in, and how long it lasts (the tier of what ended the card).
#[derive(Clone, Copy, Debug)]
pub struct Exit {
    pub ms: f64,
    total_ms: f64,
}

impl Exit {
    pub fn new(tier: Tier) -> Exit {
        Exit {
            ms: 0.0,
            total_ms: tier.out_ms(),
        }
    }

    pub fn done(&self) -> bool {
        self.ms >= self.total_ms
    }

    /// How far along the slide out is, from 0 to 1.
    pub fn position(&self) -> f64 {
        exit_position(self.ms, self.total_ms)
    }

    pub fn opacity(&self) -> f64 {
        exit_opacity(self.ms, self.total_ms)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sill::motion::Spring;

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
    fn a_click_leaves_in_100_ms_and_a_timeout_in_200() {
        for (tier, total) in [(Tier::User, 100.0), (Tier::System, 200.0)] {
            let mut exit = Exit::new(tier);
            exit.ms = total * 0.7;
            assert_eq!(exit.opacity(), 0.0);
            assert!(!exit.done());
            exit.ms = total;
            assert!(exit.done() && exit.position() == 1.0);
        }
    }
}
