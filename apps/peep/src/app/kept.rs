//! Peep's side of the shared deck (`preview_card::Deck`, `preview-card/docs/actions.md`): how a card opens its file,
//! shows its menus, and which keys are Peep's own (the index sheet, Space, the arrows). The deck routes the current
//! card's input and the kept cards'. A kept card leaves the preview session; Space on another file opens a new card.

use super::{App, Event, log, push};
use crate::{hook, tray};
use peep_viewer::Key;
use preview_card::{Card, Deck, DeckHost, Opened, Pick, Slot};
use windows::{
    Win32::UI::Input::KeyboardAndMouse::{VK_DOWN, VK_ESCAPE, VK_G, VK_LEFT, VK_RIGHT, VK_SPACE, VK_UP},
    core::Result,
};

impl App {
    /// Runs `show` (a menu on a card's window) with the keyboard hook lowered while a current card is up: the hook
    /// claims Esc and Space to close the preview, and while a menu is up they are the menu's. For the current card's
    /// menus and the kept cards' alike.
    fn with_hook_lowered<R>(&mut self, show: impl FnOnce(&mut App) -> R) -> R {
        let hook_up = self.deck.has_current();
        if hook_up {
            hook::set_showing(false, false);
        }
        let shown = show(self);
        if hook_up {
            hook::set_showing(self.deck.has_current(), self.in_dialog());
        }
        shown
    }

    /// Peep's own keys on the current card, once the card and Esc's conversion and File info steps have passed on
    /// them: Esc on the sheet's grid goes back to the file the preview was on, G shows the sheet or the highlighted
    /// file, Space closes the preview, and the arrows step the selection.
    fn current_key(&mut self, key: Key) -> Result<bool> {
        let plain = !key.repeat && !key.ctrl;
        match key.vk {
            k if k == VK_ESCAPE.0 && self.links.showing() && plain => self.leave_sheet()?,
            k if k == VK_G.0 && plain => self.toggle_sheet()?,
            k if k == VK_SPACE.0 && !key.repeat => self.dismiss(),
            k if [VK_LEFT.0, VK_UP.0, VK_RIGHT.0, VK_DOWN.0].contains(&k) => self.arrow(k, key.repeat)?,
            _ => return Ok(false),
        }
        Ok(true)
    }
}

impl DeckHost<()> for App {
    fn deck(&mut self) -> &mut Deck<()> {
        &mut self.deck
    }

    /// The current card's file opens as Enter does, through the session's source, and the card closes without giving
    /// focus back (`open_current`, which says so on the card when it couldn't). A kept card's opens from the desktop.
    fn open(&mut self, slot: Slot) -> Opened {
        let Slot::Kept(id) = slot else {
            self.open_current();
            return Opened::Handled;
        };
        let Some(path) = self.deck.file(id) else { return Opened::NoFile };
        match crate::explorer::open_from_desktop(&path) {
            Ok(()) => Opened::Yes,
            Err(e) => {
                log(&format!("open {}: {e}", path.display()));
                Opened::Failed
            }
        }
    }

    /// On the card's own window. A current card over a file dialog has none: it never takes the foreground there, and
    /// a menu on a window that isn't in front doesn't close when the user clicks elsewhere. The current card's Open
    /// with closes it here (`close`, without giving focus back).
    fn context_menu(&mut self, slot: Slot, (x, y): (i32, i32)) -> Result<bool> {
        if slot == Slot::Current && self.in_dialog() {
            return Ok(false);
        }
        let failed = tray::late_failure(self.host);
        let shown = self.with_hook_lowered(|app| app.deck.at_mut(slot).map_or(Ok(false), |card| card.show_menu(x, y, failed)));
        match slot {
            Slot::Current => {
                if shown? {
                    self.close();
                }
                Ok(false)
            }
            Slot::Kept(_) => shown,
        }
    }

    fn more_menu(&mut self, slot: Slot) -> Result<Option<Pick>> {
        self.with_hook_lowered(|app| app.deck.at_mut(slot).map_or(Ok(None), Card::more_menu))
    }

    /// Ctrl+C copies the card's file: the current card's off the window thread (`copy_current`), a kept card's on
    /// the card's own worker.
    fn copy(&mut self, slot: Slot) -> Result<()> {
        let Slot::Kept(id) = slot else {
            self.copy_current();
            return Ok(());
        };
        if let Some(card) = self.deck.card_mut(id) {
            card.copy_with(|file, window| {
                crate::clipboard::copy_file(windows::Win32::Foundation::HWND(window as *mut _), file).map_err(|e| e.to_string())
            })?;
        }
        Ok(())
    }

    /// A `peep view` run ends with its last card. A kept card that closed drops its files.
    fn changed(&mut self) {
        let deck = &self.deck;
        self.kept_sets.retain(|id, _| deck.card(*id).is_some());
        self.quit_if_done();
    }

    /// Keep on top on the current card: it leaves the session and stays where it is, on top, with its own input (its
    /// id).
    fn keep_current(&mut self) -> Result<Option<u64>> {
        let Some(id) = self.deck.keep_current(|id| Box::new(move |input| push(Event::Kept(id, input))))? else {
            return Ok(None);
        };
        // Its files go with it, so its index sheet keeps working in the kept card (`sheet.rs`, `KeptSet`).
        let mut session = self.session.take();
        self.keep_set(id, session.as_mut());
        // The session is over: its keyboard hook stands down, so Space and Esc are the source window's again.
        self.end_session();
        Ok(Some(id))
    }

    /// Esc, the X, and Alt+F4 on the current card: it closes and the keyboard goes straight back to the source.
    fn close_current(&mut self) {
        self.dismiss();
    }

    fn key(&mut self, slot: Slot, key: Key) -> Result<bool> {
        match slot {
            Slot::Current => self.current_key(key),
            Slot::Kept(id) => self.kept_sheet_key(id, key.vk, key.repeat),
        }
    }

    /// The card is gone (the deck dropped it): the session ends and Peep says so, as for a failed draw.
    fn current_failed(&mut self) {
        self.hide();
        self.preview_failed();
    }
}
