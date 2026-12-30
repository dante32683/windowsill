use super::*;
use windows::Win32::UI::Input::KeyboardAndMouse::{VK_A, VK_APPS, VK_F10, VK_P, VK_V};

impl Panel {
    /// Selects the row under a moving pointer. Unlike `select`, it doesn't scroll: a row the pointer is on is
    /// already in view, and scrolling it under the pointer would move the list the user is aiming at.
    /// Moves the highlight to the selected row without scrolling: the pointer picks rows it can already see, and
    /// scrolling under it would pick the next one.
    pub(super) fn move_highlight(&mut self, animate: bool) {
        let Some(row) = self.rows.get(self.selected) else { return };
        self.highlight.target = f64::from(row.y);
        self.highlight_h = row.h;
        if !animate || !self.animate {
            self.highlight.value = self.highlight.target;
            self.highlight.velocity = 0.0;
        }
    }

    fn select_pointed(&mut self, index: usize) {
        if index >= self.rows.len() || index == self.selected {
            return;
        }
        let previous = self.selected_id();
        self.selected = index;
        self.note_selection(previous);
        // The highlight bar is the selection's only mark (a selected row gets no hover fill), so it moves too.
        self.move_highlight(true);
        self.dirty = true;
    }

    fn row_at(&self, x: f32, y: f32) -> Option<usize> {
        if !(PAD..PANEL_W - PAD).contains(&x) || !(LIST_TOP..LIST_BOTTOM).contains(&y) {
            return None;
        }
        let at = y - LIST_TOP + self.scroll.value as f32;
        hit_row(&self.rows, at, self.rows_moving)
    }

    pub(super) fn more_rect(&self) -> D2D_RECT_F {
        native::more_rect()
    }

    fn in_more(&self, x: f32, y: f32) -> bool {
        let r = self.more_rect();
        x >= r.left && x < r.right && y >= r.top && y < r.bottom
    }

    fn screen_point(&self, x: f32, y: f32) -> (i32, i32) {
        let at = self.rect();
        (at.left + (x * self.scale).round() as i32, at.top + (y * self.scale).round() as i32)
    }

    fn target_at(&self, x: f32, y: f32) -> Option<PressTarget> {
        if self.in_more(x, y) {
            Some(PressTarget::More)
        } else {
            self.row_at(x, y).map(|index| PressTarget::Row(self.rows[index].id))
        }
    }

    /// Shows More's tooltip below the button, over the panel.
    fn show_more_tip(&mut self) {
        let Some(graphics) = &self.graphics else { return };
        let r = self.more_rect();
        let (x, y) = self.screen_point(r.left, r.top);
        let (right, bottom) = self.screen_point(r.right, r.bottom);
        let place = sill::tip::Place {
            anchor: sill::tip::Area { x, y, w: right - x, h: bottom - y },
            side: sill::tip::Side::Below,
            scale: f64::from(self.scale),
            compositor: &graphics.compositor,
            device: &graphics.device,
        };
        if let Err(error) = self.more_tip.rest(native::MORE_TOOLTIP, place) {
            crate::app::log(&format!("More tooltip: {error}"));
        }
    }

    fn more_action(&self) -> Action {
        let r = self.more_rect();
        let (x, y) = self.screen_point(r.left, r.bottom);
        Action::More(x, y)
    }

    /// The selected row's id and the screen point its menus open at: its left edge, kept inside the list.
    fn selected_row_point(&self) -> Option<(u64, i32, i32)> {
        let row = self.rows.get(self.selected)?;
        let visible_y = (LIST_TOP + row.motion.value as f32 - self.scroll.value as f32).clamp(LIST_TOP, LIST_BOTTOM);
        let (x, y) = self.screen_point(PAD + ROW_PAD_X, visible_y);
        Some((row.id, x, y))
    }

    fn row_menu_action(&self) -> Action {
        self.selected_row_point().map_or(Action::None, |(id, x, y)| Action::RowMenu(id, x, y))
    }

    fn paste_as_action(&self) -> Action {
        self.selected_row_point().map_or(Action::None, |(id, x, y)| Action::PasteAs(id, x, y))
    }

    fn place_caret(&mut self, x: f32, y: f32) {
        let hit = (|| -> Result<usize> {
            let layout = self.query_layout()?;
            let origin = self.query_origin()?;
            let shift = self.query_shift(&layout, origin)?;
            let area = native::query_rect();
            let (mut trailing, mut inside) = (windows::core::BOOL(0), windows::core::BOOL(0));
            let mut metrics = DWRITE_HIT_TEST_METRICS::default();
            // SAFETY: DirectWrite writes into these stack outputs; the layout is live for the call.
            // A click on the chip lands left of the text, so DirectWrite clamps it to the caret position 0.
            unsafe {
                layout.HitTestPoint(x - area.left + shift - origin, y - area.top, &mut trailing, &mut inside, &mut metrics)?
            };
            let position = metrics.textPosition + if trailing.as_bool() { metrics.length } else { 0 };
            Ok(byte_at_utf16(&self.field.text, position))
        })();
        match hit {
            Ok(caret) => {
                self.field.caret = caret;
                self.field.all = false;
                self.dirty = true;
            }
            Err(error) => crate::app::log(&format!("couldn't position the search caret: {error}")),
        }
    }

    pub fn input(&mut self, input: Input, history: &History, preview_open: bool) -> Action {
        match input {
            Input::Key { vk, ctrl, shift } => {
                sill::latency::expect(super::timed::KEY);
                self.key(vk, ctrl, shift, history, preview_open)
            }
            Input::Char(c) => {
                sill::latency::expect(super::timed::TYPE);
                // Space expands the selected entry while the search box is empty; otherwise it types.
                if c == ' ' && self.field.is_empty() {
                    return self.selected_id().map_or(Action::None, Action::Expand);
                }
                let mut buf = [0u8; 4];
                self.edit(history, |f| f.insert(c.encode_utf8(&mut buf)));
                Action::None
            }
            Input::Move(x, y, moved) => {
                // Hover follows a moving pointer only (chosen 2026-11-14 and 2026-11-15). A synthesized move, the
                // panel sliding open or the list scrolling under a still pointer, clears the hover instead of
                // lighting the row that happens to sit under it.
                let hover = if moved { self.row_at(x, y) } else { None };
                // More keeps its hover through a synthesized move while the pointer is still on it, as Scout's
                // does: the move Windows sends when More's own tooltip appears cleared the hover and took the
                // tooltip down 3 ms after it showed (2026-11-24 outlier journey, Stash's log).
                let more = (moved || self.hover_more) && self.in_more(x, y);
                if moved && y >= LIST_TOP && self.bar.poke() {
                    self.dirty = true;
                }
                // Every move off More is a leave for its tooltip, even with `hover_more` already clear, so a press
                // the menu's leave kept goes once the pointer has gone elsewhere (`sill::tip::Hover::moved`).
                self.more_tip.moved(more);
                if hover != self.hover || more != self.hover_more {
                    self.hover = hover;
                    self.hover_more = more;
                    self.dirty = true;
                    sill::latency::expect(super::timed::HOVER);
                }
                // The highlight follows the pointer, so Space and Enter act on the row it points at.
                if moved && let Some(index) = hover {
                    self.select_pointed(index);
                }
                Action::None
            }
            Input::Leave => {
                self.more_tip.leave();
                if self.hover.is_some() || self.hover_more {
                    self.hover = None;
                    self.hover_more = false;
                    self.dirty = true;
                }
                Action::None
            }
            Input::MoreRest => {
                if self.hover_more {
                    self.show_more_tip();
                }
                Action::None
            }
            // Shift is read on release, matching native button activation.
            Input::Click { x, y } => {
                self.pressed = self.target_at(x, y);
                if self.pressed == Some(PressTarget::More) {
                    self.more_tip.press();
                }
                if self.pressed.is_some() {
                    sill::latency::expect(super::timed::PRESS);
                }
                self.hover = self.row_at(x, y);
                self.hover_more = self.in_more(x, y);
                if let Some(PressTarget::Row(id)) = self.pressed
                    && let Some(index) = self.rows.iter().position(|row| row.id == id)
                {
                    self.select(index);
                }
                if native::in_query(x, y) {
                    self.place_caret(x, y);
                }
                self.dirty = true;
                Action::None
            }
            Input::Release { x, y, shift } => {
                let pressed = self.pressed.take();
                self.dirty = true;
                if pressed != self.target_at(x, y) {
                    return Action::None;
                }
                match pressed {
                    Some(PressTarget::More) => self.more_action(),
                    Some(PressTarget::Row(id)) if shift => {
                        let (sx, sy) = self.screen_point(x, y);
                        Action::PasteAs(id, sx, sy)
                    }
                    Some(PressTarget::Row(id)) => Action::Paste { id, plain: false },
                    None => Action::None,
                }
            }
            Input::CancelPress => {
                if self.pressed.take().is_some() {
                    self.dirty = true;
                }
                Action::None
            }
            Input::RightClick(x, y) => match self.row_at(x, y) {
                Some(i) => {
                    self.select(i);
                    let (sx, sy) = self.screen_point(x, y);
                    Action::RowMenu(self.rows[i].id, sx, sy)
                }
                None => Action::None,
            },
            Input::Wheel(notches) => {
                let mut lines = WINDOWS_DEFAULT_WHEEL_LINES;
                // SAFETY: SPI_GETWHEELSCROLLLINES writes one UINT to this stack variable.
                let read = unsafe {
                    SystemParametersInfoW(
                        SPI_GETWHEELSCROLLLINES,
                        0,
                        Some((&raw mut lines).cast()),
                        SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
                    )
                };
                if read.is_err() {
                    lines = WINDOWS_DEFAULT_WHEEL_LINES;
                }
                // The floating target accumulates sub-notch wheel deltas without rounding each event away.
                self.scroll_to(self.scroll.target - wheel_distance(notches, lines));
                if !self.animate {
                    self.scroll.value = self.scroll.target;
                }
                self.dirty = true;
                Action::None
            }
            Input::Deactivated => Action::Hide,
        }
    }

    fn edit(&mut self, history: &History, change: impl FnOnce(&mut Field)) {
        if edit_field(&mut self.field, change) {
            let previous = self.selected_id();
            self.selected = 0;
            self.scroll.target = 0.0;
            self.scroll.value = 0.0;
            self.scroll_speed = 0.0;
            // A new search starts at the top rather than keeping a row that moved.
            self.rows.clear();
            self.exiting.clear();
            self.refresh(history);
            self.note_selection(previous);
        }
        self.dirty = true;
    }

    fn key(&mut self, vk: u16, ctrl: bool, shift: bool, history: &History, preview_open: bool) -> Action {
        let page = ((list_height() / text_row(1)) as usize).max(1);
        let empty = self.field.is_empty();
        match vk {
            key if key == native::MORE_KEY && ctrl => {
                // The menu covers what a tooltip over a resting pointer names.
                self.more_tip.hide();
                return self.more_action();
            }
            key if key == VK_APPS.0 || (key == VK_F10.0 && shift) => return self.row_menu_action(),
            v if v == VK_RETURN.0 && shift => return self.paste_as_action(),
            v if v == VK_RETURN.0 => return self.selected_id().map_or(Action::None, |id| Action::Paste { id, plain: ctrl }),
            // Ctrl+1 to Ctrl+9 paste the first nine rows as shown; plain digits type into the search, and Ctrl+0 is
            // left alone (zoom elsewhere).
            key if ctrl
                && !shift
                && let Some(row) = number_row(key) =>
            {
                return self.rows.get(row).map_or(Action::None, |r| Action::Paste { id: r.id, plain: false });
            }
            v if v == VK_ESCAPE.0 => {
                let action = escape_key(preview_open, empty);
                if action != Action::None {
                    return action;
                }
                self.edit(history, Field::clear);
            }
            v if v == VK_TAB.0 => return self.selected_id().map_or(Action::None, Action::Expand),
            v if v == VK_DOWN.0 => self.select(self.selected + 1),
            v if v == VK_UP.0 => self.select(self.selected.saturating_sub(1)),
            v if v == VK_NEXT.0 => self.select(self.selected + page),
            v if v == VK_PRIOR.0 => self.select(self.selected.saturating_sub(page)),
            v if v == VK_HOME.0 && (empty || ctrl) => self.select(0),
            v if v == VK_END.0 && (empty || ctrl) => self.select(usize::MAX),
            v if v == VK_HOME.0 => self.edit(history, Field::home),
            v if v == VK_END.0 => self.edit(history, Field::end),
            v if v == VK_LEFT.0 => self.edit(history, |f| f.left(ctrl)),
            v if v == VK_RIGHT.0 => self.edit(history, |f| f.right(ctrl)),
            v if v == VK_BACK.0 => self.edit(history, |f| f.backspace(ctrl)),
            v if v == VK_DELETE.0 => {
                let selected = self.selected_id();
                let mut action = Action::None;
                self.edit(history, |field| action = delete_key(field, ctrl, selected));
                return action;
            }
            key if key == VK_A.0 && ctrl => self.edit(history, Field::select_all),
            key if key == VK_P.0 && ctrl => return self.selected_id().map_or(Action::None, Action::TogglePin),
            key if key == VK_V.0 && ctrl => return Action::PasteIntoSearch,
            _ => {}
        }
        Action::None
    }

    pub fn paste_into_search(&mut self, text: &str, history: &History) {
        self.edit(history, |f| f.insert(text));
    }
}

/// The row Ctrl plus a digit key pastes: the main row's 1 to 9 (their virtual-key codes are the digits' ASCII codes)
/// name the first nine rows. Ctrl+0 names none.
fn number_row(vk: u16) -> Option<usize> {
    let digit = vk.checked_sub(u16::from(b'1'))?;
    (digit < 9).then_some(usize::from(digit))
}

/// Shared Scout/Stash order (chosen 2026-11-12): preview, search, then panel.
/// Shared Scout and Stash order for Esc: the preview closes first, then the search clears, then the panel hides. An
/// open find box in the card takes Esc before any of these (`App::preview_takes`).
fn escape_key(preview_open: bool, search_empty: bool) -> Action {
    if preview_open {
        Action::ClosePreview
    } else if search_empty {
        Action::Hide
    } else {
        Action::None // The caller clears the search through the normal edit path.
    }
}

impl Panel {
    /// The suite's menu (`sill::dropdown::show`) over the panel. The menu runs its own modal loop, in which the panel
    /// gets no frames, so a glide still moving (a right-click selects its row) would sit half way until the menu
    /// closed: each spring jumps to its end and the panel redraws first, as Scout's popup does before its menus.
    pub fn menu(
        &mut self,
        history: &History,
        at: (i32, i32),
        rows: &[sill::dropdown::Row],
    ) -> windows::core::Result<Option<usize>> {
        if self.phase == Phase::Shown {
            for spring in [&mut self.slide, &mut self.shift, &mut self.scroll, &mut self.highlight] {
                spring.snap(spring.target);
            }
            if let Err(error) = self.move_window() {
                crate::app::log(&format!("menu: couldn't place the settled panel: {error}"));
            }
            self.dirty = true;
            if let Err(error) = self.draw(history) {
                crate::app::log(&format!("menu: couldn't draw the settled panel: {error}"));
            }
        }
        sill::dropdown::show(self.hwnd, at, rows)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn escape_dismisses_preview_before_search_before_panel() {
        assert_eq!(escape_key(true, false), Action::ClosePreview);
        assert_eq!(escape_key(true, true), Action::ClosePreview);
        assert_eq!(escape_key(false, false), Action::None);
        assert_eq!(escape_key(false, true), Action::Hide);
    }

    #[test]
    fn ctrl_digits_name_the_first_nine_rows() {
        assert_eq!(number_row(u16::from(b'1')), Some(0));
        assert_eq!(number_row(u16::from(b'9')), Some(8));
        assert_eq!(number_row(u16::from(b'0')), None);
        assert_eq!(number_row(u16::from(b'A')), None);
    }
}
