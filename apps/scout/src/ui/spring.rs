//! The spring comes from `sill::motion`; this file holds Scout's motion tokens.

use sill::motion::SpringSpec;

// Existing 60 Hz seed/scroll sampling frame; actual animation uses elapsed time.
pub const NOMINAL_FRAME_SECONDS: f64 = 1.0 / 60.0;
// Every motion here is the user's (the hotkey, typing, keys, the wheel): the user tier of `sill::motion`.

/// The popup sliding in.
pub const FRAME: SpringSpec = sill::motion::USER_SLIDE;
/// Critically damped, for motion that must not overshoot: the list scrolling and the selection following it. The
/// suite's shared scroll spring, which the preview card's wheel scrolling uses too.
pub const SNAP_Y: SpringSpec = sill::scroll::SPRING;

/// The popup moving aside for the preview card and back: critically damped, since a window that overshoots
/// sideways reads as a wobble. It settles in the card's open time (`USER_OPEN_MS`), so the two move together.
pub const MAKE_ROOM: SpringSpec = sill::motion::USER_GLIDE;

/// The window opens solid and only slides in. A fade-in would show an empty box on its first frame: Windows draws the
/// window's shadow and backdrop outside the app's content, at full strength, so they can't fade with it (60 Hz
/// journey recordings, 2026-11-14; `docs/design.md`, One motion vocabulary).
pub const ENTRY_SLIDE_DIP: f64 = 24.0;
/// A row's and the More button's hover and press overlays (`sill::button::ROW`).
pub const HOVER_OVERLAY: f64 = sill::button::ROW.hover;
pub const PRESS_OVERLAY: f64 = sill::button::ROW.pressed;

/// The popup fades out in the user tier's close, gone at `EXIT_FADE_END` of it (70 ms).
pub fn exit_opacity(ms: f64) -> f64 {
    sill::motion::exit_opacity(ms, sill::motion::USER_CLOSE_MS)
}

/// Whether the close has run its full length and the window may hide. Not at the fade's end: an opacity set in a
/// frame reaches the screen a frame or two after it (the composition commit waits for the message loop), while
/// `SW_HIDE` takes effect at the next composition, so hiding as the opacity reached 0 cut the fade off at about 40%
/// (120 fps recording on a desktop PC, 2026-11-15). The transparent rest of the close lets the last fade frames show.
pub fn exit_done(ms: f64) -> bool {
    ms >= sill::motion::USER_CLOSE_MS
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
    fn exit_fade_ends_transparent() {
        assert_eq!(
            exit_opacity(sill::motion::USER_CLOSE_MS * sill::motion::EXIT_FADE_END),
            0.0
        );
        assert!(exit_opacity(35.0) > 0.4);
    }

    #[test]
    fn the_window_hides_after_the_fade_has_had_frames_to_show() {
        let fade_end = sill::motion::USER_CLOSE_MS * sill::motion::EXIT_FADE_END;
        assert!(
            !exit_done(fade_end),
            "hiding at the fade's end cuts its last frames off"
        );
        assert!(exit_done(sill::motion::USER_CLOSE_MS));
    }
}
