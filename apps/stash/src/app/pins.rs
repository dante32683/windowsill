//! Pin actions share the same footer failure path for keys and a full pin budget.
use super::*;

impl App {
    pub(super) fn note_added(&mut self, added: Added) -> u64 {
        if matches!(added, Added::FormattingKept(_)) {
            self.remember_failure("Pins are full. Kept the previous formatting.");
        }
        added.id()
    }

    pub(super) fn toggle_pin(&mut self, id: u64) {
        let Some(entry) = self.history.get(id) else { return };
        if entry.secret {
            self.fail("Couldn't pin this key. Keys are never saved.".into());
            return;
        }
        let pinned = entry.pinned;
        if self.history.set_pinned(id, !pinned) {
            self.schedule_save();
            self.changed();
        } else {
            self.fail("Pins are full. Unpin one first.".into());
        }
    }
}
