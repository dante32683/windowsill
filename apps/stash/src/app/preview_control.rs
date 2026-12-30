//! Opening, placing, stepping, and closing the panel's preview card.
use super::*;
use preview_card::Pick;

impl App {
    pub(super) fn toggle_preview(&mut self, id: u64) {
        if self.deck.has_current() {
            self.close_preview();
        } else {
            self.show_preview(id);
        }
    }

    /// Opens the preview for `id`, or shows it in the open card (which morphs to it). Keys never preview, and an
    /// entry with nothing to show says so.
    pub(super) fn show_preview(&mut self, id: u64) {
        let Some(entry) = self.history.get(id) else { return };
        if entry.secret {
            self.close_preview();
            return;
        }
        let missing_notice = match &entry.body {
            Body::Files { paths } => crate::rows::missing_files(paths.len(), paths.len()),
            _ => "This image is missing.".into(),
        };
        if !self.deck.has_current() {
            self.preview_choice = Some(preview::beside(self.panel.home_rect()).avoiding(self.deck.last_kept_rect()).choice());
        }
        let fresh = !self.deck.has_current();
        let layout = self.preview_layout();
        // Only the first card grows out of the row; stepping the selection changes the open card's content.
        let grow_from = if !self.deck.has_current() { self.panel.icon_rect(id) } else { None };
        let Some(entry) = self.history.get(id) else { return };
        let shown = match self.deck.current_mut() {
            Some(card) => preview::step(card, id, &entry.body, &self.dir, layout),
            None => preview::open(self.host, id, &entry.body, &self.dir, layout).map(|opened| {
                opened
                    .map(|mut card| {
                        card.grow_from(grow_from);
                        self.deck.set_current(card);
                    })
                    .is_some()
            }),
        };
        match shown {
            Ok(true) => {
                // The card is on screen from here: the panel's move aside below keeps its place in the z-order, under
                // the card, instead of rising over it.
                self.note_card_on_screen();
                // Place before computing the row icon's final position for the grow motion.
                if let Err(error) = self.follow_card_width(fresh, true) {
                    self.preview_redrawn(Err(error));
                    return;
                }
                if fresh {
                    let icon = self.panel.icon_rect(id);
                    if let Some(card) = self.deck.current_mut() {
                        card.grow_from(icon);
                    }
                }
                self.arm_preview();
            }
            Ok(false) => {
                self.drop_preview();
                self.fail(format!("Couldn't preview. {missing_notice}"));
            }
            Err(e) => {
                log(&format!("preview failed: {e}"));
                self.drop_preview();
                self.fail("Couldn't open this preview. Try again.".into());
            }
        }
    }

    fn preview_placement(&self) -> preview_card::place::Beside {
        let mut beside = preview::beside(self.panel.home_rect());
        beside.chosen = self.preview_choice;
        beside
    }

    /// Lay out against the most available room; slide only after the card's actual width is known.
    fn preview_layout(&self) -> preview_card::place::Layout {
        self.preview_placement().widest_layout().unwrap_or_else(|| preview::centered(self.panel.home_rect()))
    }

    /// Keep the chosen side while centering the pair, without retreating for a narrower subsequent card.
    pub(super) fn follow_card_width(&mut self, fresh: bool, relaid_out: bool) -> Result<()> {
        let Some(width) = self.deck.current().filter(|card| !card.grabbing()).map(|card| card.width_px()) else {
            return Ok(());
        };
        let already = if fresh { 0 } else { self.panel.rect().left - self.panel.home_rect().left };
        let Some(slide) = self.preview_placement().slide(width, already) else {
            // No room beside the panel: the card is centered on the work area, and the panel stays home.
            self.panel.move_aside(0);
            return Ok(());
        };
        if slide.shift == already && !relaid_out {
            return Ok(());
        }
        self.panel.move_aside(slide.shift);
        if let Some(card) = self.deck.current_mut() {
            card.set_layout(slide.layout)?;
        }
        Ok(())
    }

    /// Drops the card at once, without its close motion, and brings the panel back to its place.
    pub(super) fn drop_preview(&mut self) {
        self.deck.drop_current();
        self.note_card_on_screen();
        self.panel.move_aside(0);
    }

    /// Tells the panel whether a card (shown or closing) is on screen, so its moves don't raise it over the card.
    pub(super) fn note_card_on_screen(&mut self) {
        self.panel.card_on_screen = self.deck.current_on_screen();
    }

    /// Starts the card's close motion (a card that never appeared just goes) and brings the panel back.
    pub(super) fn close_preview(&mut self) {
        let id = self.deck.current().filter(|card| card.shown).map(|card| card.tag.id);
        self.panel.move_aside(0);
        // Shrink into the row's icon while the panel stays up and the row is still in view.
        let icon = id.filter(|_| self.panel.is_open()).and_then(|id| self.panel.icon_rect(id));
        self.deck.retire_current(icon);
        self.arm_preview();
    }

    /// Pointer-triggered redraws use the same visible recovery as timer-triggered redraws.
    pub(super) fn preview_redrawn(&mut self, drawn: Result<()>) {
        match drawn {
            Ok(()) => self.arm_preview(),
            Err(error) => {
                log(&format!("preview draw failed: {error}"));
                self.drop_preview();
                self.fail("Couldn't draw this preview. Try again.".into());
            }
        }
    }

    /// The search box was clicked: the open card's find box closes, so typing goes to the search box again.
    pub(super) fn preview_leave_text_field(&mut self) {
        let Some(card) = self.deck.current_mut().filter(|card| card.shown) else { return };
        match card.leave_text_field() {
            Ok(true) => self.arm_preview(),
            Ok(false) => {}
            Err(error) => self.preview_redrawn(Err(error)),
        }
    }

    /// Offers a key or typed character to the open card before the panel's own meaning: its find box (Ctrl+F opens
    /// it) takes keys and typing while it's open, Esc closing it first, and Ctrl+=, Ctrl+-, and Ctrl+0 zoom. True if
    /// the card used it.
    pub(super) fn preview_takes(&mut self, input: &Input) -> bool {
        // A click in the search box takes the keyboard back from the card's find box, which would otherwise keep
        // taking every character typed, as Scout's search box does. The panel still places its caret.
        if let Input::Click { x, y } = *input
            && crate::panel::native::in_query(x, y)
        {
            self.preview_leave_text_field();
            return false;
        }
        match *input {
            Input::Key { vk, ctrl, shift } => preview_card::deck::offer_key(self, peep_viewer::Key::new(vk, ctrl, shift)),
            Input::Char(c) => preview_card::deck::offer_char(self, c),
            _ => false,
        }
    }

    /// Keeps the preview on the selected entry, and closes it when the panel goes away.
    pub(super) fn sync_preview(&mut self) {
        let Some(open) = self.deck.current().map(|p| p.tag.id) else { return };
        if !self.panel.is_open() {
            self.close_preview();
        } else if self.panel.selected_id() != Some(open) {
            match self.panel.selected_id() {
                Some(id) => self.show_preview(id),
                None => {
                    self.close_preview();
                }
            }
        }
    }
}

impl App {
    /// The suite's dark menu of `items` at the screen pixel (x, y), for a card's "⋯" button.
    pub(super) fn card_more_menu(&mut self, items: &[Pick], x: i32, y: i32) -> Option<Pick> {
        let labels: Vec<String> = items.iter().map(|pick| pick.label()).collect();
        let rows: Vec<(&str, bool)> = labels.iter().map(|label| (label.as_str(), true)).collect();
        // The card's own "⋯" menu, right-aligned under its button (`Card::more_anchor`), owned by the panel.
        let picked = self.with_real_focus(|app| preview_card::menu(app.panel.hwnd, (x, y), &rows));
        picked.and_then(|index| items.get(index).copied())
    }
}
