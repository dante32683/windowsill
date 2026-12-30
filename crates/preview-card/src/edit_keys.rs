//! Keys while the card edits (split from `edit.rs`): the edit row's keyboard walk, the edit's shortcuts and the
//! layer's keys, and typed characters for open text.

use crate::card::Card;
use markup::Ask;
use markup::tool_row::Action;
use windows::{
    Win32::UI::Input::KeyboardAndMouse::{
        VK_CONTROL, VK_ESCAPE, VK_LEFT, VK_MENU, VK_RETURN, VK_RIGHT, VK_SHIFT, VK_SPACE, VK_TAB,
    },
    core::Result,
};

impl<T> Card<T> {
    /// A key before the host's meaning (`strip_key`): Tab walks the row, the arrows walk it once it has the focus,
    /// and Enter, Space, and Esc act on the focused button. None when it isn't the row's.
    pub(crate) fn edit_row_key(&mut self, vk: u16, shift: bool) -> Result<Option<()>> {
        let w = self.rect.w as f32 / self.layout.scale;
        let row = self.row_at(w);
        let (notice, animate) = (!self.title.notice.is_empty(), self.animate);
        let Some(editing) = self.editing.as_mut() else { return Ok(None) };
        if editing.layer.discard_question().is_some() {
            return Ok(None);
        }
        // Tab walks the row; the arrows walk it too once it has the focus, as they did in Glimpse's own editor's
        // toolbar.
        let walk = match vk {
            vk if vk == VK_TAB.0 => Some(shift),
            vk if (vk == VK_LEFT.0 || vk == VK_RIGHT.0) && editing.focus.is_some() => Some(vk == VK_LEFT.0),
            _ => None,
        };
        if let Some(back) = walk {
            let order = editing.tab_order(&row, notice || !editing.layer.error().is_empty());
            editing.focus = crate::actions::next_in(&order, editing.focus, back, false);
            self.redraw()?;
            return Ok(Some(()));
        }
        let Some(focus) = editing.focus else { return Ok(None) };
        if vk == VK_ESCAPE.0 {
            // An open Style flyout closes first, the innermost layer, as Esc closes a menu: the ring stays, or goes
            // back to Style from inside the flyout (`set_flyout`). Else Esc takes the ring off the row.
            if editing.flyout {
                editing.set_flyout(false, animate);
            } else {
                editing.focus = None;
            }
            self.redraw()?;
            return Ok(Some(()));
        }
        if vk == VK_RETURN.0 || vk == VK_SPACE.0 {
            // A grayed button (Undo once nothing is left to undo) takes no press, as Trim's don't.
            if editing.enabled(focus) {
                self.clear_edit_notice();
                self.press_row(focus)?;
            }
            return Ok(Some(()));
        }
        Ok(None)
    }

    /// Every other key while editing (`handle_key`): Esc closes the flyout first; the discard question takes the rest
    /// while it is up; else Ctrl+C copies, Ctrl+S saves, the
    /// zoom keys zoom; the rest are the layer's (tools, Undo and Redo, text, Esc and Enter). The host's own meanings
    /// (Esc closing the card, Enter opening the file, F for full screen) wait while the card edits.
    pub(crate) fn edit_key(&mut self, key: peep_viewer::Key) -> Result<bool> {
        let (hwnd, animate) = (self.hwnd, self.animate);
        let Some(editing) = self.editing.as_mut() else { return Ok(false) };
        let modifier = [VK_SHIFT.0, VK_CONTROL.0, VK_MENU.0].contains(&key.vk);
        if modifier {
            return Ok(true);
        }
        if key.vk == VK_ESCAPE.0 && editing.flyout {
            editing.set_flyout(false, animate);
            return self.redraw().map(|()| true);
        }
        self.clear_edit_notice();
        let Some(editing) = self.editing.as_mut() else { return Ok(false) };
        // The discard question takes every key first, as Trim's does (`trim_key`): Ctrl+R, Ctrl+C, and the zoom keys
        // wait, so nothing behind it changes while it asks.
        if editing.layer.discard_question().is_some() {
            let ask = editing.layer.key(key.vk, key.ctrl, key.shift, &|| None);
            return self.follow(ask).map(|()| true);
        }
        // Ctrl+R is the row's Rotate, as on the card (`strip::ROTATE_KEY`); a PDF's edit has no Rotate, and its
        // `Layer::rotate` refuses.
        if key.ctrl && key.vk == crate::strip::ROTATE_KEY.0 && !editing.layer.is_dragging() {
            return self.rotate_edit().map(|()| true);
        }
        let Some(editing) = self.editing.as_mut() else { return Ok(false) };
        match crate::clipboard::edit_shortcut(key, editing.layer.is_dragging()) {
            Some(Action::Copy) => return self.copy_edit_soon().map(|()| true),
            Some(action) => {
                let ask = editing.layer.action(action);
                return self.follow(ask).map(|()| true);
            }
            None => {}
        }
        if key.ctrl
            && let Some(nav) = crate::zoom_key(key.vk)
        {
            self.key(nav)?;
            return Ok(true);
        }
        let ask = editing.layer.key(key.vk, key.ctrl, key.shift, &|| markup::output::clipboard_text(hwnd));
        self.follow(ask).map(|()| true)
    }

    /// A typed character while editing goes to the open text. True when editing.
    pub(crate) fn edit_char(&mut self, ch: char) -> Result<bool> {
        let Some(editing) = self.editing.as_mut() else { return Ok(false) };
        sill::latency::expect(crate::timed::MARKUP_TYPE);
        let ask = editing.layer.character(ch);
        if ask == Ask::Redraw {
            // Drawn once on the card's next turn however many characters arrived meanwhile, as a stroke's moves are:
            // a frame per character fell behind fast typing on a busy machine.
            editing.dirty = true;
            return Ok(true);
        }
        self.follow(ask).map(|()| true)
    }
}
