//! The preview card's turns in the app's loop: its timer or per-refresh frames, and its right-click menu.
use super::*;

impl App {
    /// Runs the card's turn (a grab following the pointer, content that changes by itself) and schedules the next
    /// one, and the end of a closing card.
    pub(super) fn arm_preview(&mut self) {
        // The deck runs the shown card's turn with the kept cards', and keeps a closing card's window alive until its
        // close motion completes.
        let tick = self.deck.tick();
        self.note_card_on_screen();
        if tick.current_failed {
            self.drop_preview();
            self.fail("Couldn't draw this preview. Try again.".into());
        }
        if let Err(error) = self.follow_card_width(false, false) {
            log(&format!("preview placement failed: {error}"));
            self.drop_preview();
        }
        let next = tick.next;
        self.add_edited();
        // Moving content draws once per display refresh, paced by the message loop (each of those turns comes back
        // here, which also sees a closing card end); otherwise this wakes for whichever comes first, a card's next
        // turn or a closing card's end.
        self.pacer.arm(next);
    }

    /// One frame of the card's moving content while the panel is still: handles what's waiting, runs the card's
    /// turn, and waits one display refresh.
    pub(super) fn preview_frame(&mut self, msg: &mut MSG) {
        // SAFETY: the app's own message pump on its UI thread.
        unsafe {
            while PeekMessageW(msg, None, 0, 0, PM_REMOVE).as_bool() {
                dispatch(msg);
            }
        }
        self.arm_preview();
        sill::motion::wait_for_refresh(); // right after the frame
    }

    /// A right-click on the card at screen pixel (x, y): the card's menu ("Open with…", "Reset size";
    /// `Card::menu_items`), shown like the panel's own menus. Open with closes the panel, card and all, as Open
    /// from the card does, so the dialog comes up uncovered.
    pub(super) fn card_menu(&mut self, x: i32, y: i32) {
        let Some(items) = self.deck.current().filter(|p| p.shown).map(|p| p.menu_items()) else { return };
        let picked = self.card_menu_pick(&items, x, y);
        let Some(card) = self.deck.current_mut() else { return };
        match card.menu_picked(picked, notification::late_failure) {
            Ok(true) => self.panel.leave(),
            Ok(false) => self.arm_preview(),
            Err(error) => self.preview_redrawn(Err(error)),
        }
    }

    /// The card's right-click menu of `items` (`Card::menu_items`) in the panel's menu: the index picked, for
    /// `Card::menu_picked`. The panel's menu takes commands, where zero is a grayed line, so each item's command is
    /// its index plus one.
    pub(super) fn card_menu_pick(&mut self, items: &[(&str, bool)], x: i32, y: i32) -> Option<usize> {
        let rows: Vec<(usize, &str, bool)> = items
            .iter()
            .enumerate()
            .map(|(index, &(label, enabled))| (if enabled { index + 1 } else { 0 }, label, false))
            .collect();
        self.menu(&rows, x, y).checked_sub(1)
    }
}
