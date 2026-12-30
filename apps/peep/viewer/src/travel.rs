//! How fast a view scrolls, estimated from its recent scroll steps, for loading ahead (cohesion rule 14): a held key
//! or a flicked wheel reads as fast, and a single step after a pause as slow.

use std::time::Instant;

// Sample between one nominal 60 Hz frame and one second, and retain 40% of the previous speed during a continuous
// gesture.
const MIN_SAMPLE_S: f32 = 1.0 / 60.0;
const MAX_SAMPLE_S: f32 = 1.0;
const NEW_WEIGHT: f32 = 0.6;
const GESTURE_PAUSE_S: f32 = 0.3;

pub(crate) struct Travel {
    /// In the caller's units (pages, DIPs) per second; negative is up.
    speed: f32,
    stepped_at: Instant,
}

impl Travel {
    pub fn new() -> Travel {
        Travel { speed: 0.0, stepped_at: Instant::now() }
    }

    /// The view moved `by` units (negative is up).
    pub fn step(&mut self, by: f32) {
        let dt = self.stepped_at.elapsed().as_secs_f32();
        self.stepped_at = Instant::now();
        self.sample(by, dt);
    }

    fn sample(&mut self, by: f32, dt: f32) {
        let speed = by / dt.clamp(MIN_SAMPLE_S, MAX_SAMPLE_S);
        self.speed = if dt < GESTURE_PAUSE_S && speed.signum() == self.speed.signum() {
            NEW_WEIGHT * speed + (1.0 - NEW_WEIGHT) * self.speed
        } else {
            speed
        };
    }

    /// The speed now: zero once the view has rested longer than a gesture's pause.
    pub fn speed(&self) -> f32 {
        if self.stepped_at.elapsed().as_secs_f32() < GESTURE_PAUSE_S { self.speed } else { 0.0 }
    }

    /// Whether the last step went up. It outlives the speed, so a view at rest still loads the way it was going.
    pub fn up(&self) -> bool {
        self.speed < 0.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_view_at_rest_has_no_speed_but_keeps_its_direction() {
        let rested = Instant::now().checked_sub(std::time::Duration::from_secs(1)).expect("a second of uptime");
        let travel = Travel { speed: -5000.0, stepped_at: rested };
        assert_eq!(travel.speed(), 0.0);
        assert!(travel.up());
    }

    #[test]
    fn steps_in_one_gesture_blend_and_a_pause_or_a_turn_starts_over() {
        let mut travel = Travel::new();
        travel.sample(10.0, 5.0);
        assert_eq!(travel.speed(), 10.0, "a step after a pause reads as slow: one second's worth");
        travel.sample(10.0, 0.1);
        assert!((travel.speed() - (NEW_WEIGHT * 100.0 + (1.0 - NEW_WEIGHT) * 10.0)).abs() < 1e-3);
        travel.sample(-10.0, 0.1);
        assert!((travel.speed() + 100.0).abs() < 1e-3 && travel.up());
        travel.sample(0.5, 0.0);
        assert!((travel.speed() - 30.0).abs() < 1e-3, "no frame is shorter than 60 Hz's");
    }
}
