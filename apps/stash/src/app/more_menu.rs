//! The panel's More menu (⋯): Start with Windows, Check for updates daily, Edit settings…, Clear history…, an
//! extension's items, Keyboard shortcuts, the About group, the undo history line, and Quit Stash.

use super::*;

impl App {
    pub(super) fn more_menu(&mut self, x: i32, y: i32) -> bool {
        const STARTUP: usize = 1;
        const SETTINGS: usize = 2;
        const CLEAR: usize = 3;
        const QUIT: usize = 4;
        const OPEN_LOG: usize = 5;
        const COPY_DIAGNOSTICS: usize = 6;
        const SHORTCUTS: usize = 7;
        const CLEAR_UNDO_HISTORY: usize = 8;
        const UPDATES: usize = 9;
        let extension_items = self.extension_menu();
        let mut items = vec![
            (STARTUP, "Start with Windows…", false),
            (UPDATES, sill::update::MENU_ITEM, updates_on()),
            (SETTINGS, sill::about::EDIT_SETTINGS, false),
            // The dots say a question follows (Windows' menu guidance on ellipses); its button reads "Clear history".
            (if self.history.entries().iter().any(|e| !e.pinned) { CLEAR } else { 0 }, "Clear history…", false),
        ];
        items.extend(extension_items.iter().map(|(id, label)| (*id, label.as_str(), false)));
        items.push((SHORTCUTS, sill::shortcuts::MENU_ITEM, false));
        let version = about::version_line();
        items.extend(about::menu_items(OPEN_LOG, COPY_DIAGNOSTICS, &version));
        // Read before the menu opens, so its line is the store as it is now.
        let undo_history = preview_card::undo_history::row(log);
        // Id 0 draws grayed, as for Clear history… above.
        let clear_undo_history = if undo_history.enabled { CLEAR_UNDO_HISTORY } else { 0 };
        items.extend([(0, undo_history.line.as_str(), false), (clear_undo_history, undo_history.item, false)]);
        items.extend([(0, "", false), (QUIT, "Quit Stash", false)]);
        let chosen = self.menu(&items, x, y);
        match chosen {
            STARTUP => sill::launch::open(startup::settings_page(), |error| {
                log(&format!("open Startup apps: {error}"));
                notification::late_failure("Couldn't open Startup apps in Settings.");
            }),
            UPDATES => match sill::update::toggle(config::settings_path().as_deref()) {
                Ok(()) => self.settings_watch.accept_own_write(),
                Err(e) => {
                    log(&format!("update check switch: {e}"));
                    self.fail(sill::update::TOGGLE_FAILED.to_owned());
                }
            },
            SETTINGS => match config::settings_path() {
                Some(path) if path.exists() => {
                    open_file(&path);
                    self.panel.set_info("Settings changes take effect after restarting Stash.".into());
                }
                _ => {
                    log("edit settings: settings.json isn't there");
                    self.fail(sill::about::OPEN_SETTINGS_FAILED.into());
                }
            },
            CLEAR => {
                let count = self.history.entries().iter().filter(|e| !e.pinned).count();
                if count != 0 && self.with_real_focus(|app| confirm_clear(app.panel.hwnd, count)) {
                    self.history.clear();
                    self.local_images.queued = None;
                    self.drop_preview();
                    self.changed();
                    self.schedule_save();
                }
            }
            SHORTCUTS => self.show_shortcuts(),
            OPEN_LOG => self.open_log(),
            COPY_DIAGNOSTICS => self.copy_diagnostics(),
            CLEAR_UNDO_HISTORY => {
                if let Some(Err(error)) = self.with_real_focus(|app| undo_history.ask_and_run(app.panel.hwnd, "Stash")) {
                    log(&format!("clear undo history: {error}"));
                    self.fail(undo_history.failed.into());
                }
            }
            QUIT => return false,
            _ => self.extension_menu_chosen(chosen),
        }
        true
    }
}

/// Whether the daily update check is on (`sill::update`), stored in Stash's settings file.
pub(super) fn updates_on() -> bool {
    sill::update::enabled(config::settings_path().as_deref())
}

/// The Clear history… question.
fn clear_question(count: usize) -> String {
    format!("Clear {count} {}? Pinned entries stay.", if count == 1 { "entry" } else { "entries" })
}

/// Asks the Clear history… question (`sill::about::confirm`: "Clear history" and Cancel, Cancel the default).
fn confirm_clear(owner: HWND, count: usize) -> bool {
    match sill::about::confirm(owner, "Stash", &clear_question(count), "Clear history") {
        Ok(clear) => clear,
        Err(e) => {
            log(&format!("clear confirmation failed: {e}"));
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clear_question_uses_the_number_of_clearable_entries() {
        assert_eq!(clear_question(1), "Clear 1 entry? Pinned entries stay.");
        assert_eq!(clear_question(2), "Clear 2 entries? Pinned entries stay.");
    }
}
