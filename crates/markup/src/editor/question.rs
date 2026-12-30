//! The discard question's keys, shared by every row that asks it (the edit row here, the trim row in
//! `preview-card`): Tab and the arrows move between the two answers, Enter gives the one selected, and Esc keeps
//! editing, as a dialog's Esc takes its cancel button. Keep editing is selected when the question comes up, so a
//! stray Enter never discards (WinUI dialog guidance: the safe choice is the default). Once Tab or an arrow has moved
//! the keyboard to an answer (its focus ring shows), Space gives that answer too, as Space presses the focused
//! button on the title row and the edit row; before that Space does nothing, so a Space meant for the picture
//! never answers.

use windows::Win32::UI::Input::KeyboardAndMouse::{VIRTUAL_KEY, VK_ESCAPE, VK_LEFT, VK_RETURN, VK_RIGHT, VK_SPACE, VK_TAB};

/// What a key did to the question.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Step {
    /// The selection moved to the other answer.
    Toggle,
    /// An answer was given: true for Discard, false for Keep editing.
    Answer(bool),
    /// The key means nothing to the question (it still stays up).
    Ignored,
}

/// A key while the question is up, with `discard_selected` saying which answer the keyboard is on and `keyed`
/// whether Tab or an arrow has moved it there (the answer shows its focus ring).
pub fn key(vk: u16, discard_selected: bool, keyed: bool) -> Step {
    match VIRTUAL_KEY(vk) {
        VK_ESCAPE => Step::Answer(false),
        VK_TAB | VK_LEFT | VK_RIGHT => Step::Toggle,
        VK_RETURN => Step::Answer(discard_selected),
        VK_SPACE if keyed => Step::Answer(discard_selected),
        _ => Step::Ignored,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn esc_keeps_editing_and_enter_gives_the_selected_answer() {
        assert_eq!(key(VK_ESCAPE.0, true, false), Step::Answer(false));
        assert_eq!(key(VK_RETURN.0, false, false), Step::Answer(false));
        assert_eq!(key(VK_RETURN.0, true, false), Step::Answer(true));
    }

    #[test]
    fn tab_and_the_arrows_move_between_the_answers() {
        for vk in [VK_TAB.0, VK_LEFT.0, VK_RIGHT.0] {
            assert_eq!(key(vk, false, false), Step::Toggle);
        }
        assert_eq!(key(b'A' as u16, false, true), Step::Ignored);
    }

    #[test]
    fn space_answers_only_once_the_keyboard_has_moved_to_an_answer() {
        assert_eq!(key(VK_SPACE.0, true, false), Step::Ignored, "no ring yet: Space does nothing");
        assert_eq!(key(VK_SPACE.0, true, true), Step::Answer(true));
        assert_eq!(key(VK_SPACE.0, false, true), Step::Answer(false));
    }
}
