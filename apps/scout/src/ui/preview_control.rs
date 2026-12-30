//! The popup's side of the preview card: opening it, keeping it on the selected row, handing it the keys and pointer
//! input it takes, and closing it. The card itself (windows, drawing, motion) is the shared `preview-card` crate;
//! `preview.rs` is Scout's side of it.
use super::*;
use preview::Preview;
use preview_card::{Pick, place::Beside};

/// Shared Scout and Stash order for Esc (chosen 2026-11-12): the preview closes first, then Scout leaves its folder, then the search clears,
/// then the popup hides. An open find box in the card takes Esc before any of these (`Card::handle_key`).
#[derive(Debug, PartialEq, Eq)]
pub(super) enum EscapeStep {
    ClosePreview,
    LeaveFolder,
    ClearSearch,
    HidePopup,
}

pub(super) fn escape_step(preview_open: bool, search_empty: bool, in_folder: bool) -> EscapeStep {
    if preview_open {
        EscapeStep::ClosePreview
    } else if in_folder {
        EscapeStep::LeaveFolder
    } else if !search_empty {
        EscapeStep::ClearSearch
    } else {
        EscapeStep::HidePopup
    }
}

impl Popup {
    /// A card is open, or its file check is out and it is about to be (Esc and Space then cancel it).
    pub(super) fn preview_open(&self) -> bool {
        self.deck.has_current() || self.exists_check.pending()
    }

    /// Tab and Space: closes an open card, or opens one on the selected row.
    pub(super) fn toggle_preview(&mut self) {
        if self.preview_open() {
            self.close_preview();
        } else {
            self.preview_selected();
        }
    }

    /// Opens the card on the selected row, which is nothing while the reply for the current query is pending.
    pub(super) fn preview_selected(&mut self) {
        if let Some(path) = self.selected_path() {
            self.show_preview(PathBuf::from(names::to_os(&path)));
        }
    }

    /// Where the popup is heading, so a card opens at its final place while the popup is still moving.
    fn placement(&self) -> preview_card::place::Beside {
        self.placement_at(self.shift.target.round() as i32)
    }

    /// The popup moved `shift` pixels sideways from where it was shown.
    fn placement_at(&self, shift: i32) -> Beside {
        let (left, top) = self.show_origin;
        let popup = RECT {
            left,
            top,
            right: left + (WIDTH * self.scale).round() as i32,
            bottom: top + (BOTTOM * self.scale).round() as i32,
        };
        let mut beside = preview::beside(self.monitor, self.work, popup, self.scale);
        beside.chosen = self.preview_choice;
        beside.shifted(shift)
    }

    /// Screen rectangle of the icon on the result row for `path`, where the popup and its list are heading: the
    /// popup's resting place at the `shift` spring's target (as `placement` reads it) and the scroll spring's
    /// target, so a sliding popup or scrolling list still gives the final spot. None when no row has that path or
    /// its icon isn't fully inside the list view: the card then falls back to its unanchored motion.
    fn row_icon_rect(&self, path: &Path) -> Option<RECT> {
        let index = self
            .rows
            .iter()
            .position(|row| names::to_os(&row.file.path) == path.as_os_str())?;
        let (left, top, right, bottom) = render::row_icon(index, self.scroll.target as f32)?;
        let popup = self.placement().host;
        let px = |dips: f32| (dips * self.scale).round() as i32;
        Some(RECT {
            left: popup.left + px(left),
            top: popup.top + px(top),
            right: popup.left + px(right),
            bottom: popup.top + px(bottom),
        })
    }

    /// Moves the popup to `shift` pixels from where it was shown: springs there, or jumps with animations off.
    fn move_popup(&mut self, shift: i32) {
        self.shift.target = f64::from(shift);
        if self.animation {
            self.shift_trace = Some(sill::latency::Motion::start("shift", Instant::now()));
        } else {
            self.shift.value = self.shift.target;
            self.shift.velocity = 0.0;
            if let Err(error) = self.size() {
                log(&format!("preview: couldn't move the popup: {error:#}"));
            }
        }
        self.wake();
    }

    pub(super) fn fail_preview(&mut self, notice: &str) {
        self.deck.drop_current();
        self.move_popup(0);
        self.notice = notice.into();
        self.error = true;
        self.dirty = true;
        log(notice);
    }

    /// Wants `path` (a real path, not result text) in the card: refuses a name Win32 would shorten, then asks
    /// the file check whether it exists. `finish_exists_check` opens the card when the answer comes.
    fn show_preview(&mut self, path: PathBuf) {
        // The card would open the sibling file that Win32 resolves this name to.
        if actions::win32_unsafe_name(&path) {
            self.fail_preview(sill::launch::UNSAFE_NAME_REFUSED);
            return;
        }
        self.exists_check.request(path);
    }

    /// The file check's answer: opens the card, or fails it, when the selected row is still the file asked about.
    /// An answer for a row the selection has since left is dropped; stepping asked about the new row already.
    pub(super) fn finish_exists_check(&mut self) {
        let Some((path, found)) = self.exists_check.take() else {
            return;
        };
        let still_selected = self.visible
            && self
                .selected_path()
                .is_some_and(|selected| names::to_os(&selected) == path.as_os_str());
        if !still_selected {
            return;
        }
        if found {
            self.open_preview(path);
        } else {
            self.fail_preview("Couldn't find this file. It may have moved");
        }
    }

    /// Shows `path` in the card: opens one that grows out of the row, or changes the open card's content in place,
    /// so stepping the selection morphs one card instead of swapping cards. The card is laid out against the most
    /// room the screen can give it, then the popup slides only as far as the card's laid-out width needs
    /// (`slide_to_card`), so a skinny card leaves no wide empty gap.
    fn open_preview(&mut self, path: PathBuf) {
        // The popup's shift now, if a card is already open: stepping to a narrower card never slides it back.
        let already = if self.deck.has_current() {
            self.shift.target.round() as i32
        } else {
            0
        };
        if !self.deck.has_current() {
            self.preview_choice = None;
            self.preview_choice = Some(
                self.placement_at(0)
                    .avoiding(self.deck.last_kept_rect())
                    .choice(),
            );
        }
        let rest = self.placement_at(0);
        let Some(layout) = rest.widest_layout() else {
            self.fail_preview(
                "Couldn't preview this file. There's no room beside Scout on this screen",
            );
            return;
        };
        let fresh = !self.deck.has_current();
        let shown = match self.deck.current_mut() {
            Some(card) => preview::step(card, &path, layout),
            None => preview::open(
                &self.host,
                self.hwnd,
                WM_PREVIEW_REVEAL,
                &path,
                &self.palette,
                layout,
            )
            .map(|card| {
                self.deck.set_current(card);
            }),
        };
        match shown.and_then(|()| self.slide_to_card(&rest, already, &path, fresh)) {
            Ok(()) => {
                self.card_find = self.content_phrase();
                self.fill_card_find();
                self.arm_preview();
            }
            Err(error) => {
                log(&format!("preview failed: {error:#}"));
                self.fail_preview("Couldn't preview this file");
            }
        }
    }

    /// Slides the popup to where it and the card just laid out sit centered together (`Beside::slide`, never back
    /// from `already`), and moves the card there with it, keeping the widest room it was laid out against so its
    /// size doesn't change with the move. `rest` is the popup's resting placement.
    fn slide_to_card(
        &mut self,
        rest: &Beside,
        already: i32,
        path: &Path,
        fresh: bool,
    ) -> windows::core::Result<()> {
        let Some(width) = self.deck.current().map(|card| card.width_px()) else {
            return Ok(());
        };
        let Some(slide) = rest.slide(width, already) else {
            return Ok(());
        };
        self.move_popup(slide.shift);
        // The card was laid out at the furthest shift; only a smaller one moves it.
        if slide.shift != rest.room_shift()
            && let Some(card) = self.deck.current_mut()
        {
            card.set_layout(slide.layout)?;
        }
        if fresh {
            // The row's icon is where the popup is heading, which is only known now.
            let grow_from = self.row_icon_rect(path);
            if let Some(card) = self.deck.current_mut() {
                card.grow_from(grow_from);
            }
        }
        Ok(())
    }

    /// Runs the card's turn (a grab following the pointer, a changed file, content that changes by itself) and
    /// schedules the next one, and the end of a closing card.
    pub(super) fn arm_preview(&mut self) {
        // The deck runs the shown card's turn with the kept cards', and drops closing cards whose motion ended.
        let card_was_on_screen = self.deck.current_on_screen();
        let tick = self.deck.tick();
        // The popup's moves skip raising it while a card is on screen (`size`); once the last one has gone, raise
        // it once, since with animation off nothing else moves it again until the next card.
        if card_was_on_screen
            && self.visible
            && !self.deck.current_on_screen()
            && let Err(error) = self.size()
        {
            log(&format!("preview: couldn't raise the popup: {error:#}"));
        }
        if tick.current_failed {
            self.fail_preview("Couldn't draw this preview");
        }
        // Only a clip's edit is handed off (`Edits::Handoff`, Stash); Scout's files save in place.
        for png in self.deck.take_edited() {
            log(&format!(
                "card: an edit Scout doesn't take: {}",
                png.display()
            ));
        }
        let next = tick.next;
        // Moving content draws once per display refresh, paced by the message loop like the popup's own frames
        // (each of those turns comes back here, which also sees a closing card end).
        self.follow_card_width();
        // Wakes for whichever comes first: a card's next turn or a closing card's end. `PREVIEW_TIMER` is one-shot:
        // the timer procedure kills it.
        self.pacer.arm(next);
    }

    /// Slides the popup further when the open card is now wider than the current shift centers: content that loaded
    /// late, "Reset size", or a resize from the far edge (checked once the grab ends). Never slides back; every
    /// path that changes the card's width ends in `arm_preview`, which calls this.
    fn follow_card_width(&mut self) {
        let Some(width) = self
            .deck
            .current()
            .filter(|card| !card.grabbing())
            .map(|card| card.width_px())
        else {
            return;
        };
        let already = self.shift.target.round() as i32;
        let Some(slide) = self.placement_at(0).slide(width, already) else {
            return;
        };
        if slide.shift == already {
            return;
        }
        self.move_popup(slide.shift);
        if let Some(card) = self.deck.current_mut()
            && let Err(error) = card.set_layout(slide.layout)
        {
            log(&format!("preview: couldn't follow the popup: {error:#}"));
        }
    }

    /// Starts the close motion of the card.
    pub(super) fn close_preview(&mut self) {
        self.close_preview_into(true);
    }

    /// Closes the card; `to_row` shrinks it into its row's icon, otherwise it scales around its center (the popup
    /// is hiding, so there is no icon to shrink into). A card that never appeared just goes.
    pub(super) fn close_preview_into(&mut self, to_row: bool) {
        self.exists_check.cancel();
        let tag = self
            .deck
            .current()
            .filter(|card| card.shown && to_row)
            .map(|card| card.tag.clone());
        self.move_popup(0);
        // Shrink into the row's icon at the popup's resting place, which it is sliding back to.
        let icon = tag.and_then(|tag| self.row_icon_rect(&tag));
        self.deck.retire_current(icon);
        self.arm_preview();
    }

    /// Drops the shown card and a closing one at once, so the viewer's graphics go with them; kept cards stay.
    pub(super) fn drop_previews(&mut self) {
        self.exists_check.cancel();
        self.deck.drop_current();
        self.deck.drop_closing_current();
    }

    /// Keeps the card on the selected row. Waits while a query is out, so typing doesn't flash the old row's card
    /// away; closes when the list has nothing to show.
    pub(super) fn sync_preview(&mut self) {
        let Some(open) = self.deck.current().map(|card| card.tag.clone()) else {
            return;
        };
        if self.devices.active || self.rows.is_empty() {
            self.close_preview();
        } else if self.painted_generation == self.generation && self.pending.is_none() {
            let selected = self
                .rows
                .get(self.selected)
                .map(|row| PathBuf::from(names::to_os(&row.file.path)));
            let shown = self
                .deck
                .current()
                .and_then(|card| card.file())
                .map(Path::to_path_buf);
            match selected {
                Some(path) if path == open => {}
                // The results caught up with a Convert's new name: the card already shows that file.
                Some(path) if Some(&path) == shown.as_ref() => {
                    if let Some(card) = self.deck.current_mut() {
                        card.tag = path;
                    }
                }
                Some(path) => self.show_preview(path),
                None => self.close_preview(),
            }
        }
    }

    /// A card call that failed closes the card with the same notice a timer-driven one gets.
    fn preview_redrawn(&mut self, drawn: Result<()>) {
        match drawn {
            Ok(()) => self.arm_preview(),
            Err(error) => {
                log(&format!("preview draw failed: {error:#}"));
                self.fail_preview("Couldn't draw this preview");
            }
        }
    }

    pub(super) fn preview_reveal(&mut self, token: u64) {
        let shown = match self.deck.reveal(token) {
            Ok(false) => return,
            revealed => revealed.map(|_| ()).map_err(Into::into),
        };
        self.preview_redrawn(shown);
        self.fill_card_find();
    }

    /// A content row's card opens with its find box holding the search's phrase, so the card scrolls to and marks
    /// the first match (the card's own find, Ctrl+F). Waits until the card is shown; a card whose content has no
    /// find box (an image, say) ignores it.
    fn fill_card_find(&mut self) {
        let Some(card) = self.deck.current_mut().filter(|card| card.shown) else {
            return;
        };
        let Some(phrase) = self.card_find.take() else {
            return;
        };
        let filled = card.open_find_with(&phrase).map(|_| ());
        self.preview_redrawn(filled.map_err(Into::into));
    }

    /// A right-click on the card: the card's menu ("Open with…", "Reset size"; `Card::menu_items`), owned by the
    /// popup, which has the foreground (the card never takes it). Open with is the selected row's own action (the
    /// card shows that row's file): it waits on the action worker for Explorer to take the request, then hides the
    /// popup, card and all, so the dialog comes up uncovered, or says why not in the popup (`finish_action`).
    pub(super) fn preview_menu(&mut self, x: i32, y: i32) {
        let Some(items) = self
            .deck
            .current()
            .filter(|card| card.shown)
            .map(|card| card.menu_items())
        else {
            return;
        };
        // As for the popup's own menus: the popup must not read losing the foreground to the menu as leaving.
        let picked = self.owned_menu(|hwnd| preview_card::context_menu(hwnd, (x, y), &items));
        let Some(card) = self.deck.current_mut() else {
            return;
        };
        if card.picks_open_with(picked) {
            let Some(path) = card.file().map(names::from_os) else {
                return;
            };
            if let Err(error) = self.action_on(actions::Action::OpenWith, path) {
                log(&format!("card open with: {error:#}"));
            }
            return;
        }
        // Only Reset size is left, which never launches anything, so there is no late failure to report.
        match card.menu_picked(picked, |_| {}) {
            Ok(true) if self.visible => self.hide(),
            Ok(true) => self.close_preview(),
            Ok(false) => self.arm_preview(),
            Err(error) => self.preview_redrawn(Err(error.into())),
        }
    }

    /// The open card's find box is open and takes the typing (`deck::offer_key`, `deck::offer_char`).
    pub(super) fn preview_has_text_field(&self) -> bool {
        self.deck
            .current()
            .is_some_and(|card| card.shown && card.has_text_field())
    }

    /// The search box was clicked: the open card's find box closes, so typing goes to the search box again.
    pub(super) fn preview_leave_text_field(&mut self) {
        let Some(card) = self.deck.current_mut().filter(|card| card.shown) else {
            return;
        };
        match card.leave_text_field() {
            Ok(true) => self.arm_preview(),
            Ok(false) => {}
            Err(error) => self.preview_redrawn(Err(error.into())),
        }
    }
}

impl Popup {
    /// Runs `show` (a menu owned by the popup's window, for a card that never has the foreground) like the popup's
    /// own menus, so losing the foreground to it doesn't read as leaving; leaves afterward if the popup lost it.
    pub(super) fn owned_menu<R>(&mut self, show: impl FnOnce(HWND) -> R) -> R {
        self.menu = true;
        self.host.menu_active.set(true);
        let picked = show(self.hwnd);
        self.host.menu_active.set(false);
        self.menu = false;
        if self.visible && !self.keeps_foreground() {
            self.leave();
        }
        picked
    }

    /// The suite's dark menu of `items` at the screen pixel `anchor`, for a card's "⋯" button.
    pub(super) fn card_more_menu(&mut self, items: &[Pick], anchor: (i32, i32)) -> Option<Pick> {
        let labels: Vec<String> = items.iter().map(|pick| pick.label()).collect();
        let rows: Vec<(&str, bool)> = labels.iter().map(|label| (label.as_str(), true)).collect();
        let picked = self.owned_menu(|hwnd| preview_card::menu(hwnd, anchor, &rows));
        picked.and_then(|index| items.get(index).copied())
    }
}

/// A card's "⋯" menu: its items and where the menu drops from, if the card shows the button.
pub(super) fn more_of(card: &Preview) -> Option<(Vec<Pick>, (i32, i32))> {
    card.more_anchor().map(|anchor| (card.more_items(), anchor))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn escape_closes_the_preview_before_clearing_the_search_before_hiding() {
        for empty in [false, true] {
            assert_eq!(escape_step(true, empty, true), EscapeStep::ClosePreview);
            assert_eq!(escape_step(false, empty, true), EscapeStep::LeaveFolder);
        }
        assert_eq!(escape_step(true, false, false), EscapeStep::ClosePreview);
        assert_eq!(escape_step(true, true, false), EscapeStep::ClosePreview);
        assert_eq!(escape_step(false, false, false), EscapeStep::ClearSearch);
        assert_eq!(escape_step(false, true, false), EscapeStep::HidePopup);
    }
}
