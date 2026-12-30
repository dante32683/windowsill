//! Noticing an edit to the settings file made outside Stash. The edit only shows a "restart to apply" line in the
//! panel, so the file is read when the panel opens and while it is up, never while Stash sits hidden.
use super::*;

impl App {
    /// Reads the settings file for an edit made outside Stash and keeps reading while the panel is up (the
    /// timer ends itself once the panel has left). True when the file changed since the last read.
    pub(super) fn check_settings_file(&mut self) -> bool {
        let changed = match self.settings_watch.poll() {
            Ok(changed) => changed,
            Err(error) => {
                log(&format!("settings watch couldn't read the file: {error}"));
                false
            }
        };
        unsafe {
            SetTimer(Some(self.host), SETTINGS_TIMER, SETTINGS_POLL_MS, None);
        }
        changed
    }

    /// The settings timer fired: read again while the panel is up, and stop once it has left.
    pub(super) fn on_settings_timer(&mut self) {
        if self.panel.is_visible() {
            if self.check_settings_file() && self.panel.is_open() {
                self.panel.set_info(SETTINGS_CHANGED.into());
            }
        } else {
            // No timer left to stop is fine too.
            let _ = unsafe { KillTimer(Some(self.host), SETTINGS_TIMER) };
        }
    }
}
