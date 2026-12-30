use banners::motion::*;
const DT: f64 = 1. / 240.;
fn run(spec: SpringSpec, travel: f64, band: f64) -> (f64, f64) {
    let mut s = Spring::new(spec, 0.);
    s.target = travel;
    let (mut t, mut peak, mut last): (f64, f64, f64) = (0., 0., 0.);
    while s.step(DT) {
        t += DT;
        peak = peak.max(s.value - travel);
        if (s.value - travel).abs() > band * travel {
            last = t;
        }
        assert!(t < 2., "did not settle");
    }
    (last, peak / travel)
}
#[test]
fn every_spring_settles_in_its_tier() {
    use sill::motion::{SYSTEM_IN_MS, USER_OPEN_MS, settle_ms};
    let user = [
        snap(Tier::User),
        snap_y(Tier::User),
        frame(Tier::User),
        SWIPE_BACK,
        STRETCH,
    ];
    let system = [
        snap(Tier::System),
        snap_y(Tier::System),
        frame(Tier::System),
    ];
    for (specs, ms) in [(&user[..], USER_OPEN_MS), (&system[..], SYSTEM_IN_MS)] {
        for &spec in specs {
            let t = settle_ms(spec);
            assert!((ms * 0.95..=ms * 1.05).contains(&t), "{spec:?}: {t} ms");
        }
    }
    // Feedback is quicker than either tier.
    assert!(settle_ms(HOVER) < USER_OPEN_MS);
}
#[test]
fn token_overshoot_stays_within_behavioral_limits() {
    for tier in [Tier::User, Tier::System] {
        for (spec, min, max) in [
            (snap(tier), 0., 0.05),
            (snap_y(tier), 0., 0.05),
            (frame(tier), 0.03, 0.12),
        ] {
            assert!((min..=max).contains(&run(spec, 100., 0.02).1), "{spec:?}");
        }
    }
    for (spec, min, max) in [
        (STRETCH, 0., 0.05),
        (HOVER, 0., 0.05),
        (SWIPE_BACK, 0.03, 0.17),
    ] {
        assert!((min..=max).contains(&run(spec, 100., 0.02).1), "{spec:?}");
    }
}
#[test]
fn retarget_keeps_value_and_velocity() {
    let mut s = Spring::new(snap_y(Tier::System), 0.);
    s.target = 100.;
    for _ in 0..20 {
        s.step(DT);
    }
    let (x, v) = (s.value, s.velocity);
    s.target = 40.;
    assert_eq!(x, s.value);
    assert_eq!(v, s.velocity);
    assert!(v > 0.);
}
#[test]
fn release_velocity_is_carried_and_the_spring_settles_on_target() {
    let mut s = Spring::new(SWIPE_BACK, 80.);
    s.target = 0.;
    s.velocity = 2000.;
    s.step(DT);
    assert!(s.value > 80.);
    while s.step(DT) {}
    assert_eq!((s.value, s.velocity), (0., 0.));
}
#[test]
fn large_frame_gaps_are_clamped() {
    let mut s = Spring::new(snap(Tier::System), 0.);
    s.target = 24.;
    s.step(5.);
    assert!((-50. ..=50.).contains(&s.value));
}
#[test]
fn rubber_band_never_exceeds_the_radius() {
    for d in [1., 40., 1000., 1e9] {
        assert!((0. ..=16.).contains(&rubber_band(d, 16.)));
        assert!((-16. ..=0.).contains(&rubber_band(-d, 16.)));
    }
}
#[test]
fn a_dismissal_is_gone_in_100_ms_and_a_timeout_in_200() {
    assert_eq!(Tier::User.out_ms(), 100.);
    assert_eq!(Tier::System.out_ms(), 200.);
    for total in [Tier::User.out_ms(), Tier::System.out_ms()] {
        assert_eq!(0., exit_position(0., total));
        assert_eq!(1., exit_position(total, total));
        assert!(exit_position(total / 2., total) < 0.2);
        assert_eq!(0., exit_opacity(total * 0.7, total));
    }
}
#[test]
fn swipe_completes_on_distance_or_speed() {
    for (o, w, v, expected) in [
        (35., 100., 0., true),
        (34., 100., 0., false),
        (5., 100., 0.6, true),
        (5., 100., -2., false),
    ] {
        assert_eq!(expected, swipe_completes(o, w, v));
    }
}
#[test]
fn completed_swipe_keeps_release_speed_and_meets_exit_deadline() {
    // A swipe is the user's, so it leaves in the user tier's close.
    let total = Tier::User.out_ms();
    for velocity in [0_f64, 1200., 12000.] {
        let from = 80.;
        let to = 420_f64.max(from + velocity * total / 1000.);
        let mut previous = from;
        for ms in 1..=total as u32 {
            let current = exit_x(ms as f64, total, from, to, velocity);
            assert!(current >= previous);
            assert!(current - previous >= velocity / 1000. - 1e-8);
            previous = current;
        }
        assert!((to - exit_x(total, total, from, to, velocity)).abs() < 0.5e-8);
        assert!((to - exit_x(1000., total, from, to, velocity)).abs() < 0.5e-8);
        let initial = (exit_x(0.001, total, from, to, velocity) - from) / 0.000001;
        assert!((velocity..=velocity + 0.01).contains(&initial));
    }
}
