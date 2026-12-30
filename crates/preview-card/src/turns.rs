//! Rotate presses: which way a press turns, and the presses queued behind a running save, combined into one turn.

use flip::rotate::Turn;
use windows::Win32::UI::Input::KeyboardAndMouse::{GetAsyncKeyState, VK_SHIFT};

/// Which way Rotate turns: clockwise, or the other way with Shift held (as Option does in macOS Quick Look).
pub(crate) fn rotate_turn(shift: bool) -> Turn {
    if shift { Turn::CounterClockwise } else { Turn::Clockwise }
}

/// Pending clockwise quarter turns, reduced modulo one full turn so opposite presses cancel.
#[derive(Default)]
pub(crate) struct Rotations(u8);

impl Rotations {
    const FULL_TURN: u8 = 4;

    pub(crate) fn push(&mut self, turn: Turn) {
        self.0 = (self.0 + quarters(turn)) % Self::FULL_TURN;
    }

    pub(crate) fn take(&mut self) -> Option<Turn> {
        match std::mem::take(&mut self.0) {
            1 => Some(Turn::Clockwise),
            2 => Some(Turn::Half),
            3 => Some(Turn::CounterClockwise),
            _ => None,
        }
    }
}

/// Whether Shift is down now, read when the button is activated (a click, or Enter or Space on the focused button).
/// The physical state, not the thread's: Peep's keys reach the card through its keyboard hook, and Scout's and
/// Stash's cards never take the keyboard, so the card thread's own key state (`GetKeyState`) never sees Shift.
pub(crate) fn shift_held() -> bool {
    // SAFETY: GetAsyncKeyState only reads the keyboard's current state.
    unsafe { GetAsyncKeyState(i32::from(VK_SHIFT.0)) < 0 }
}

/// Clockwise quarter turns in `turn`.
pub(crate) fn quarters(turn: Turn) -> u8 {
    match turn {
        Turn::Clockwise => 1,
        Turn::Half => 2,
        Turn::CounterClockwise => 3,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shift_turns_rotate_the_other_way() {
        assert_eq!(rotate_turn(false), Turn::Clockwise);
        assert_eq!(rotate_turn(true), Turn::CounterClockwise);
    }

    #[test]
    fn queued_rotations_combine_into_one_remaining_save() {
        let mut pending = Rotations::default();
        // The first of three clicks is already saving; the other two make one half-turn save.
        pending.push(rotate_turn(false));
        pending.push(rotate_turn(false));
        assert_eq!(pending.take(), Some(Turn::Half));
        assert_eq!(pending.take(), None);
        // Three pending clockwise presses become one counterclockwise save.
        for _ in 0..3 {
            pending.push(rotate_turn(false));
        }
        assert_eq!(pending.take(), Some(Turn::CounterClockwise));
    }

    #[test]
    fn queued_opposite_and_full_turns_need_no_save() {
        let mut pending = Rotations::default();
        pending.push(rotate_turn(false));
        pending.push(rotate_turn(true));
        assert_eq!(pending.take(), None);
        for _ in 0..4 {
            pending.push(rotate_turn(false));
        }
        assert_eq!(pending.take(), None);
        // Long bursts remain bounded, and Shift is sampled separately for every press.
        for _ in 0..1001 {
            pending.push(rotate_turn(true));
        }
        assert_eq!(pending.take(), Some(Turn::CounterClockwise));
    }
}
