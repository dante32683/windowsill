//! Trim mode's keys (split from `trim_mode.rs`, as `edit_keys.rs` is from `edit.rs`): every key while trimming, the
//! trim row's keyboard walk, and the discard question's keys.

use super::{End, RowButton, question, trim_view};
use crate::card::Card;
use peep_viewer::Key;
use windows::{
    Win32::UI::Input::KeyboardAndMouse::{
        VK_CONTROL, VK_ESCAPE, VK_F, VK_I, VK_LEFT, VK_MENU, VK_O, VK_OEM_COMMA, VK_OEM_PERIOD, VK_RETURN, VK_RIGHT, VK_S,
        VK_SHIFT, VK_SPACE, VK_TAB,
    },
    core::Result,
};

impl<T> Card<T> {
    /// Every key while trimming (`handle_key`): trim mode's own, the picture's zoom with Ctrl, and F for the host's
    /// full screen. The rest are swallowed, so Enter, the arrows, and the media keys don't act behind the handles.
    pub(crate) fn trim_key(&mut self, key: Key) -> Result<bool> {
        if [VK_SHIFT.0, VK_CONTROL.0, VK_MENU.0].contains(&key.vk) {
            return Ok(true);
        }
        if let Some(trim) = self.trimming.as_mut()
            && trim.question.is_some()
        {
            let toggles = question::key(key.vk, false, false) == question::Step::Toggle;
            match question_key(&mut trim.question, trim.question_keyed, key.vk) {
                Some(discard) => self.answer_question(discard)?,
                None => {
                    trim.question_keyed |= toggles;
                    self.redraw()?
                }
            }
            return Ok(true);
        }
        if self.activates && self.trim_row_key(key)? {
            return Ok(true);
        }
        if key.vk == VK_ESCAPE.0 {
            self.request_close()?;
            return Ok(true);
        }
        if self.work.is_some() {
            return Ok(true);
        }
        self.title.notice.clear();
        match key.vk {
            vk if vk == VK_SPACE.0 => self.toggle_kept_play()?,
            vk if vk == VK_OEM_COMMA.0 || vk == VK_OEM_PERIOD.0 => {
                let forward = vk == VK_OEM_PERIOD.0;
                if key.shift { self.nudge_selected(forward)? } else { self.step_frame(forward)? }
            }
            vk if (vk == VK_I.0 || vk == VK_O.0) && !key.ctrl => {
                self.set_end_at_playhead(if vk == VK_I.0 { End::Start } else { End::End })?
            }
            vk if vk == VK_S.0 && key.ctrl => self.save_trim()?,
            vk if vk == VK_F.0 && !key.ctrl => return Ok(false),
            vk if key.ctrl && crate::zoom_key(vk).is_some() => {
                if let Some(nav) = crate::zoom_key(vk) {
                    self.key(nav)?;
                }
            }
            _ => {}
        }
        Ok(true)
    }

    /// The trim row's keyboard walk, as the edit row's (`edit_row_key`): Tab and Shift+Tab move the focus ring over
    /// the enabled buttons, left to right and wrapping; once a button has it, Left and Right walk too, Enter or Space
    /// presses it, and Esc takes the ring off before Esc leaves Trim. True when the key was the walk's.
    fn trim_row_key(&mut self, key: Key) -> Result<bool> {
        let w = self.width_and_height().0;
        let busy = self.work.is_some();
        let Some(trim) = self.trimming.as_mut() else { return Ok(false) };
        if key.ctrl {
            return Ok(false);
        }
        let order: Vec<RowButton> =
            trim_view::row_layout(w).tab_order().into_iter().filter(|button| !trim.disabled(*button, busy)).collect();
        let walk = match key.vk {
            vk if vk == VK_TAB.0 => Some(key.shift),
            vk if (vk == VK_LEFT.0 || vk == VK_RIGHT.0) && trim.focus.is_some() => Some(vk == VK_LEFT.0),
            _ => None,
        };
        if let Some(back) = walk {
            trim.focus = crate::actions::next_in(&order, trim.focus, back, false);
            // One line per step, so a journey reaches a button by name (as the strip's `strip focus` line).
            let focus = trim.focus.map_or_else(|| "none".to_owned(), |button| format!("{button:?}"));
            (self.log)(&format!("card {}: trim focus {focus}", self.title.name()));
            self.redraw()?;
            return Ok(true);
        }
        let Some(focus) = trim.focus else { return Ok(false) };
        if key.vk == VK_ESCAPE.0 {
            trim.focus = None;
            self.redraw()?;
            return Ok(true);
        }
        if key.vk == VK_RETURN.0 || key.vk == VK_SPACE.0 {
            if !trim.disabled(focus, busy) {
                self.title.notice.clear();
                self.press_trim_button(focus)?;
            }
            return Ok(true);
        }
        Ok(false)
    }
}

/// A key while the question is up: moves the keyboard's answer in `question`, and returns the answer when one is
/// given (true for Discard), which takes the question down. `keyed`: Tab or an arrow has moved the keyboard to an
/// answer, so Space gives it too.
fn question_key(question: &mut Option<bool>, keyed: bool, vk: u16) -> Option<bool> {
    match question::key(vk, (*question)?, keyed) {
        question::Step::Toggle => *question = question.map(|discard| !discard),
        question::Step::Answer(discard) => {
            *question = None;
            return Some(discard);
        }
        question::Step::Ignored => {}
    }
    None
}

#[cfg(test)]
mod tests {
    use super::question_key;
    use windows::Win32::UI::Input::KeyboardAndMouse::{VK_ESCAPE, VK_RETURN, VK_SPACE, VK_TAB};

    #[test]
    fn discard_ends_trim_and_keep_editing_stays() {
        // Enter on the default (Keep editing) stays; Tab then Enter is Discard; Esc is Keep editing.
        let mut question = Some(false);
        assert_eq!(question_key(&mut question, false, VK_RETURN.0), Some(false));
        assert_eq!(question, None, "an answer takes the question down");
        let mut question = Some(false);
        assert_eq!(question_key(&mut question, false, VK_TAB.0), None);
        assert_eq!(question, Some(true), "Tab moved the keyboard to Discard");
        assert_eq!(question_key(&mut question, true, VK_RETURN.0), Some(true));
        let mut question = Some(true);
        assert_eq!(question_key(&mut question, false, VK_ESCAPE.0), Some(false));
        let mut question = Some(false);
        assert_eq!(question_key(&mut question, false, b'S' as u16), None, "other keys leave it up");
        assert_eq!(question, Some(false));
        // Space answers only once Tab or an arrow has moved the keyboard there.
        let mut question = Some(false);
        assert_eq!(question_key(&mut question, false, VK_SPACE.0), None);
        assert_eq!(question_key(&mut question, false, VK_TAB.0), None);
        assert_eq!(question_key(&mut question, true, VK_SPACE.0), Some(true));
    }
}
