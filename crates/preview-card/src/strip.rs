//! The card's side of the title row's action strip (`actions.rs` lays it out and draws it): which buttons the
//! subject gets, hover and press, the keyboard focus ring on a card that takes the keyboard, the "⋯" menu, and
//! Keep on top's switch to a kept card. The design is `docs/actions.md`.

use crate::{
    InputSink, Pick, Reaction,
    actions::{self, Action, StripLayout},
    card::Card,
    geometry::Px,
    window,
};
use windows::{
    Win32::UI::Input::KeyboardAndMouse::{
        VIRTUAL_KEY, VK_DOWN, VK_END, VK_ESCAPE, VK_G, VK_HOME, VK_LEFT, VK_NEXT, VK_PRIOR, VK_R, VK_RETURN, VK_RIGHT, VK_SPACE,
        VK_TAB, VK_UP, VK_Z,
    },
    core::Result,
};

impl<T> Card<T> {
    /// Works out the strip for the subject: the host's actions, narrowed to what the file allows. Called when the
    /// subject changes; the title row then lays out around the strip. Which encoders are here comes from the
    /// process's one search (`encoders.rs`); while it runs, the strip is built without the tools and
    /// `follow_encoders` rebuilds it once the search wakes the card.
    pub(crate) fn refresh_actions(&mut self) {
        // Only Convert and Trim (on compressed audio) depend on the encoders, so only a card offering one waits.
        let asks = self.actions.has(Action::Convert) || self.actions.has(Action::Trim);
        self.strip.provisional = asks && !crate::encoders::settled();
        if self.strip.provisional {
            crate::encoders::search(self.hwnd.0 as isize);
        }
        self.strip.set = self.subject_actions();
        self.strip.hover = None;
        self.strip.pressed = None;
        self.strip.undo = self.can_undo();
        self.refresh_index();
        self.set_focus(None);
    }

    /// Offers the index sheet button for the current subject, or takes it away (a kept card keeps it when its host
    /// kept the selection with it, as Peep does). Then the title row keeps clear of the strip's two ends.
    pub(crate) fn refresh_index(&mut self) {
        self.strip.index = self.subject.index.as_ref().map(|button| button.showing);
        self.refresh_strip_ends();
    }

    /// Moves the keyboard focus ring to `focus`, or off the buttons (None: onto the content, or File info's Path row
    /// when `Info::path_focused` says so), and tells the index sheet whether its grid holds the focus now
    /// (`IndexButton::grid_focus`).
    pub(crate) fn set_focus(&mut self, focus: Option<Action>) {
        self.strip.focus = focus;
        if focus.is_some()
            && let Some(info) = self.info.as_mut()
        {
            info.path_focused = false;
        }
        self.sync_grid_focus();
    }

    /// Tells the index sheet whether its grid shows the focus ring: it holds the focus (no title-row button or Path row
    /// does) and the keyboard has been used on the card since its last press (`keyed`), so a sheet opened by a click
    /// shows its highlight's fill alone, and one opened with G, or reached by Tab or an arrow, shows the ring too.
    fn sync_grid_focus(&self) {
        let grid = self.strip.focus.is_none() && !self.info_path_focused() && self.keyed;
        if let Some(button) = &self.subject.index {
            button.grid_focus.set(grid);
        }
    }

    /// A key reached the card: a key that moves the focus or the sheet's highlight (`moves_focus`) puts the keyboard
    /// in use until the next press, so the index sheet's grid shows its ring when it holds the focus. Any other key
    /// (Ctrl+C, Ctrl+R, a lone modifier) leaves the ring as it was, as Windows shows focus rectangles only once the
    /// keyboard navigates. The card notes the keys it is handed itself (`strip_key`, which the deck calls before the
    /// host's own keys, `DeckHost::key`); a host that takes a key before the card calls this first. The card draws
    /// again when the ring comes on: an arrow that can't move the highlight (Left on the first tile) draws nothing
    /// else, and showed no ring.
    pub fn note_keyboard(&mut self, vk: u16) -> Result<()> {
        if !moves_focus(vk) {
            return Ok(());
        }
        let ringed = self.subject.index.as_ref().is_some_and(|button| button.grid_focus.get());
        self.keyed = true;
        self.sync_grid_focus();
        if !ringed && self.subject.index.as_ref().is_some_and(|button| button.grid_focus.get()) {
            self.redraw()?;
        }
        Ok(())
    }

    /// A press on the card: the keyboard's focus ring on the index sheet's grid goes until the keyboard is used again.
    /// True when the grid was showing its ring, so the card draws again without it.
    pub(crate) fn note_pointer(&mut self) -> bool {
        let ringed = self.subject.index.as_ref().is_some_and(|button| button.grid_focus.get());
        self.keyed = false;
        self.sync_grid_focus();
        ringed
    }

    /// Moves the keyboard focus ring to the Tab stop `stop` (None: the content).
    fn focus_stop(&mut self, stop: Option<Stop>) {
        match stop {
            Some(Stop::Button(action)) => self.set_focus(Some(action)),
            Some(Stop::Path) => {
                if let Some(info) = self.info.as_mut() {
                    info.path_focused = true;
                }
                self.set_focus(None);
            }
            None => {
                if let Some(info) = self.info.as_mut() {
                    info.path_focused = false;
                }
                self.set_focus(None);
            }
        }
    }

    /// The Tab stop the keyboard focus ring is on (None: the content).
    fn focused_stop(&self) -> Option<Stop> {
        if self.info_path_focused() { Some(Stop::Path) } else { self.strip.focus.map(Stop::Button) }
    }

    /// The title row learns where the strip's left group ends and how much of the right end it takes.
    pub(crate) fn refresh_strip_ends(&mut self) {
        self.title.strip = self.strip.shape();
    }

    /// The host's actions the subject allows, with the encoders known so far.
    fn subject_actions(&self) -> actions::ActionSet {
        let encoders = crate::encoders::known();
        actions::for_subject(&self.subject, self.content.kind(), self.actions, |target| encoders.can_encode(target))
    }

    /// Once the encoder search has answered, rebuilds a strip built before it (`tick`), only if the answer changes
    /// what it shows, so the hover and focus aren't reset for nothing.
    pub(crate) fn follow_encoders(&mut self) -> Result<()> {
        if !self.strip.provisional || !crate::encoders::settled() {
            return Ok(());
        }
        self.strip.provisional = false;
        if self.subject_actions() == self.strip.set {
            return Ok(());
        }
        self.refresh_actions();
        self.redraw()
    }

    /// The card's width in DIPs, which the strip's layout depends on.
    fn width_dips(&self) -> f32 {
        self.rect.w as f32 / self.layout.scale
    }

    pub(crate) fn strip_layout(&self) -> StripLayout {
        self.strip.layout(self.width_dips())
    }

    /// The screen pixel (x, y) as DIPs from the card's top-left corner.
    pub(crate) fn dips_at(&self, x: i32, y: i32) -> (f32, f32) {
        let s = self.layout.scale;
        ((x - self.rect.x) as f32 / s, (y - self.rect.y) as f32 / s)
    }

    /// The button under the screen pixel (x, y), if any.
    pub(crate) fn strip_hit(&self, x: i32, y: i32) -> Option<Action> {
        // While editing or trimming, that mode's row stands where the strip was.
        if self.strip.set.is_empty() || self.editing.is_some() || self.trimming.is_some() {
            return None;
        }
        let (cx, cy) = self.dips_at(x, y);
        self.strip_layout().hit(cx, cy)
    }

    /// A button's rectangle in screen pixels.
    fn button_px(&self, action: Action) -> Option<Px> {
        let (left, top, right, bottom) = self.strip_layout().bounds(action)?;
        let s = self.layout.scale;
        let px = |dips: f32| (dips * s).round() as i32;
        Some(Px { x: self.rect.x + px(left), y: self.rect.y + px(top), w: px(right) - px(left), h: px(bottom) - px(top) })
    }

    /// The hovered button's rectangle (screen pixels) and name, for its tooltip. None while a job runs: the
    /// buttons are dimmed (Rotate can still queue a press).
    pub(crate) fn strip_hover_px(&self) -> Option<(Px, &'static str)> {
        let action = self.strip.hover.filter(|_| !self.strip.busy)?;
        Some((self.button_px(action)?, action.tooltip(self.activates)))
    }

    /// Notes the pointer over a button (screen pixel `at`, None off the card), redrawing when the hovered button
    /// changed.
    pub(crate) fn strip_hover(&mut self, at: Option<(i32, i32)>) -> Result<()> {
        let hover = at.and_then(|(x, y)| self.strip_hit(x, y));
        if hover == self.strip.hover {
            return Ok(());
        }
        self.strip.hover = hover;
        self.redraw()
    }

    /// A press landing on a button takes it (true) so nothing else on the row (a move, the drag-out icon) does. The
    /// button shows pressed until the release; the keyboard focus ring goes, as on any press.
    pub(crate) fn strip_pointer_down(&mut self, x: i32, y: i32) -> Result<bool> {
        let Some(action) = self.strip_hit(x, y) else { return Ok(false) };
        // A save can start a refit motion between consecutive clicks; Rotate must still count.
        if !self.accepts_action(action) || (self.settle_at.is_some() && action != Action::Rotate) {
            return Ok(true);
        }
        self.strip.pressed = Some(action);
        self.set_focus(None);
        self.redraw()?;
        Ok(true)
    }

    /// Ends a press on a button: the action when the pointer is still on it, nothing when it was dragged off. None
    /// when no button was pressed.
    pub(crate) fn strip_pointer_up(&mut self, x: i32, y: i32) -> Result<Option<Reaction>> {
        let Some(pressed) = self.strip.pressed.take() else { return Ok(None) };
        self.redraw()?;
        if self.strip_hit(x, y) == Some(pressed) {
            return self.react_in_card(pressed).map(Some);
        }
        Ok(Some(Reaction::None))
    }

    /// The press was lost (the capture went away): the button goes back to rest.
    pub(crate) fn strip_cancel(&mut self) -> Result<()> {
        if self.strip.pressed.take().is_some() {
            self.redraw()?;
        }
        Ok(())
    }

    /// A key on a card that takes the keyboard, before the host's own meaning: Tab (and Shift+Tab) moves the focus
    /// ring along the buttons, Enter or Space presses the focused one, Esc closes an open File info flyout and then
    /// leaves the strip before the host's Esc, Ctrl+Z takes
    /// back the card's last save, as the "⋯" menu's "Undo <what>" does, and Ctrl+R presses Rotate (`ROTATE_KEY`).
    /// Some when the key was the strip's: the reaction to pass on (`Reaction::None` when there is nothing to do).
    pub fn strip_key(&mut self, vk: u16, ctrl: bool, shift: bool) -> Result<Option<Reaction>> {
        self.note_keyboard(vk)?;
        if self.editing.is_some() {
            // Ctrl+Z is the marks' own undo while editing (`edit_key`), never the journal's.
            let used = if ctrl { None } else { self.edit_row_key(vk, shift)? };
            return Ok(used.map(|()| Reaction::None));
        }
        if self.trimming.is_some() {
            // Trim mode takes its keys in `handle_key`.
            return Ok(None);
        }
        if !self.activates || self.strip.set.is_empty() {
            return Ok(None);
        }
        if ctrl && vk == VK_Z.0 {
            if !self.can_undo() {
                return Ok(None);
            }
            self.start_undo()?;
            return Ok(Some(Reaction::None));
        }
        // Rotate's key works whether the button is on the row or in "⋯"; Shift held turns the other way, as on the
        // button (`turns::rotate_turn` reads it when the job starts).
        if ctrl && vk == ROTATE_KEY.0 && self.strip.set.has(Action::Rotate) {
            if !self.accepts_action(Action::Rotate) {
                return Ok(Some(Reaction::None));
            }
            return Ok(Some(reaction_for(Action::Rotate)));
        }
        let layout = self.strip_layout();
        if vk == VK_TAB.0 {
            let grid = self.strip.index == Some(true);
            let path = self.info.as_ref().is_some_and(crate::info::Info::has_path);
            let order = tab_order(&layout, path);
            self.focus_stop(actions::next_in(&order, self.focused_stop(), shift, grid));
            // One line per Tab, so a journey reaches a button by name rather than a count the layout can change
            // (scripts/journeys canvas.ps1 `Tab-To`); None is the content's stop (the index sheet's grid).
            let focus = match self.focused_stop() {
                Some(Stop::Button(action)) => format!("{action:?}"),
                Some(Stop::Path) => "Path".to_owned(),
                None => "none".to_owned(),
            };
            (self.log)(&format!("card {}: strip focus {focus}", self.title.name()));
            self.redraw()?;
            return Ok(Some(Reaction::None));
        }
        // Esc closes the open File info flyout before anything else, the innermost layer, as Esc closes a menu: the
        // ring stays where it is, or goes back to File info from the flyout's Path row, as a menu gives it back to
        // the button it dropped from. With no ring the host's Esc closes the flyout (`toggle_info`).
        if vk == VK_ESCAPE.0 && self.info.is_some() && self.focused_stop().is_some() {
            if self.info_path_focused() {
                self.set_focus(Some(Action::Info));
            }
            self.close_info()?;
            return Ok(Some(Reaction::None));
        }
        if self.info_path_focused() {
            // File info's Path row: Enter or Space copies, as a click does.
            if vk == VK_RETURN.0 || vk == VK_SPACE.0 {
                self.copy_info_path()?;
                return Ok(Some(Reaction::None));
            }
            return Ok(None);
        }
        let Some(focus) = self.strip.focus else { return Ok(None) };
        if vk == VK_ESCAPE.0 {
            self.set_focus(None);
            self.redraw()?;
            return Ok(Some(Reaction::None));
        }
        if vk == VK_RETURN.0 || vk == VK_SPACE.0 {
            if !self.accepts_action(focus) {
                return Ok(Some(Reaction::None));
            }
            return self.react_in_card(focus).map(Some);
        }
        Ok(None)
    }

    /// The card stays on top until closed: Close takes Keep on top's place in the strip. The host moves the card to
    /// its kept list and gives it its own input sink (`set_input`). Logged, so a journey can tell a kept card from a
    /// current one that is still up (Peep's DeckPeepTwoKept).
    pub fn keep_on_top(&mut self) -> Result<()> {
        if self.strip.kept {
            return Ok(());
        }
        self.strip.kept = true;
        (self.log)(&format!("card {}: kept on top", self.title.name()));
        self.strip.hover = None;
        self.refresh_index();
        self.redraw()
    }

    /// A title-row button holds the keyboard focus ring (Tab put it there); Esc takes it back to the content first.
    pub fn strip_focused(&self) -> bool {
        self.strip.focus.is_some()
    }

    pub fn is_kept(&self) -> bool {
        self.strip.kept
    }

    /// Replaces where the card's windows report input: a kept card gets a sink of its own, so the host can tell its
    /// input from the current card's. The windows read the sink through a pointer to its box, which stays put.
    pub fn set_input(&mut self, sink: InputSink) {
        self.receiver.sink = sink;
    }

    /// Shows the "⋯" menu (`more_items`) under its button on the card's own window and waits for it; the item
    /// picked, if one was, for `pick`. For a card that takes the foreground (`Config::activates`); a host whose
    /// card never does shows `more_items` in a menu of its own (`crate::menu`).
    pub fn more_menu(&mut self) -> Result<Option<Pick>> {
        let items = self.more_items();
        let Some(button) = self.button_px(Action::More) else { return Ok(None) };
        let labels: Vec<String> = items.iter().map(|pick| pick.menu_text(self.activates)).collect();
        let rows: Vec<(&str, bool)> = labels.iter().map(|label| (label.as_str(), true)).collect();
        let at = (button.x + button.w, button.y + button.h);
        let picked = window::popup_menu(self.hwnd, at, sill::dropdown::Align::Right, &rows);
        // The menu took the pointer: the button is no longer hovered until it moves again.
        self.strip.hover = None;
        self.redraw()?;
        Ok(picked.and_then(|index| items.get(index).copied()))
    }

    /// Where the "⋯" menu drops from when the host shows it itself (`crate::menu`): the button's bottom-right corner
    /// in screen pixels, which the menu's top-right corner meets, so it opens over the card rather than past its
    /// right edge (WinUI's CommandBar overflow, `BottomEdgeAlignedRight`).
    pub fn more_anchor(&self) -> Option<(i32, i32)> {
        self.button_px(Action::More).map(|button| (button.x + button.w, button.y + button.h))
    }
}

impl<T> Card<T> {
    /// What a press on `action` asks of the host, after the card has done what is its own: File info opens and
    /// closes the facts flyout without the host, the index sheet button tells the host through its cell, and a kept
    /// card's pin only says it is kept.
    pub(crate) fn react_in_card(&mut self, action: Action) -> Result<Reaction> {
        match action {
            Action::Info => self.toggle_info()?,
            Action::Index => {
                if let Some(button) = &self.subject.index {
                    button.pressed.set(true);
                }
            }
            Action::Kept => {}
            Action::Fold | Action::Unfold => self.toggle_fold()?,
            other => return Ok(reaction_for(other)),
        }
        Ok(Reaction::None)
    }
}

/// A stop of the title row's Tab walk: a button, or the open File info flyout's Path row (`info.rs`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Stop {
    Button(Action),
    Path,
}

/// The Tab stops in order: the buttons left to right, and with `path` the flyout's Path row right after the button
/// it dropped from, File info (which never goes into "⋯", `OVERFLOW_ORDER`), so the walk reaches the row next to
/// what opened it.
fn tab_order(layout: &StripLayout, path: bool) -> Vec<Stop> {
    let mut order: Vec<Stop> = layout.slots.iter().map(|slot| Stop::Button(slot.action)).collect();
    if path {
        let opener = order.iter().position(|s| *s == Stop::Button(Action::Info));
        order.insert(opener.map_or(order.len(), |i| i + 1), Stop::Path);
    }
    order
}

/// The keys that walk the focus or the index sheet's highlight, so the sheet's focus ring shows after them
/// (`Card::note_keyboard`): Tab along the buttons, the sheet's arrows, Home, End, Page Up, and Page Down
/// (`peep_viewer::sheet`), and G, which opens the sheet from the keyboard.
fn moves_focus(vk: u16) -> bool {
    [VK_TAB, VK_LEFT, VK_RIGHT, VK_UP, VK_DOWN, VK_HOME, VK_END, VK_PRIOR, VK_NEXT, VK_G].iter().any(|key| key.0 == vk)
}

/// Rotate's key with Ctrl, on the card and in the edit row alike (`edit_key`), Shift for the other way: Windows 11
/// Photos' viewer rotates with Ctrl+R (chosen 2026-11-19; `docs/canvas.md`, section 14). Plain R stays the
/// editor's Rectangle tool.
pub(crate) const ROTATE_KEY: VIRTUAL_KEY = VK_R;

/// What a press on `action` asks of the host.
fn reaction_for(action: Action) -> Reaction {
    match action {
        Action::Open => Reaction::Open,
        other => Reaction::Action(other),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::actions::{ActionSet, Shape, next_in, strip_layout};

    #[test]
    fn file_infos_path_row_is_the_tab_stop_after_its_button() {
        let layout = strip_layout(800.0, Shape { set: ActionSet::FILE, ..Shape::default() });
        assert!(layout.bounds(Action::Info).is_some(), "a wide card shows File info on the row");
        let order = tab_order(&layout, true);
        let at = order.iter().position(|s| *s == Stop::Button(Action::Info)).unwrap();
        assert_eq!(order[at + 1], Stop::Path);
        assert_eq!(next_in(&order, Some(Stop::Button(Action::Info)), false, false), Some(Stop::Path));
        assert_eq!(next_in(&order, Some(Stop::Path), true, false), Some(Stop::Button(Action::Info)));
        // Without the flyout the walk is the buttons' own.
        let buttons: Vec<Stop> = layout.slots.iter().map(|slot| Stop::Button(slot.action)).collect();
        assert_eq!(tab_order(&layout, false), buttons);
    }

    #[test]
    fn only_navigation_keys_bring_back_the_sheets_ring() {
        for key in [VK_TAB, VK_LEFT, VK_DOWN, VK_HOME, VK_NEXT, VK_G] {
            assert!(moves_focus(key.0), "{key:?}");
        }
        for key in [VK_R, VK_Z, VK_RETURN, VK_SPACE, VK_ESCAPE] {
            assert!(!moves_focus(key.0), "{key:?}");
        }
        // Ctrl+C reaches the card as C with Ctrl held, and a lone modifier as itself.
        use windows::Win32::UI::Input::KeyboardAndMouse::{VK_C, VK_CONTROL, VK_SHIFT};
        assert!(!moves_focus(VK_C.0) && !moves_focus(VK_CONTROL.0) && !moves_focus(VK_SHIFT.0));
    }
}
