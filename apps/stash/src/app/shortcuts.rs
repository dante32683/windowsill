//! The shortcut card's rows (`sill::shortcuts`): the configured open key when there is one, then the panel's keys.

use super::*;
use sill::{
    hotkey,
    shortcuts::{self, Shortcut},
};

/// The file whose existence means the card has shown once; it sits beside the log.
const MARKER: &str = "shortcuts-shown";

/// The keys inside the panel, in the order the card lists them (`docs/design.md`, Keys).
const PANEL_ROWS: [(&str, &str); 9] = [
    ("Paste", "Enter"),
    ("Paste as plain text", "Ctrl+Enter"),
    ("Paste row 1 to 9", "Ctrl+1 to 9"),
    ("Paste as…", "Shift+Enter"),
    ("Preview", "Tab"),
    ("Pin", "Ctrl+P"),
    ("Delete", "Ctrl+Delete"),
    ("Row menu", "Shift+F10"),
    ("More menu", "Ctrl+M"),
];

/// "Open Stash" with `key` (the setting's spelling, or "none" for no key), then the panel's keys.
pub(super) fn rows(key: &str) -> Vec<Shortcut> {
    let open = (key != hotkey::NONE).then(|| Shortcut::new("Open Stash", key));
    open.into_iter().chain(PANEL_ROWS.iter().map(|(action, keys)| Shortcut::new(*action, *keys))).collect()
}

impl App {
    /// The More menu's "Keyboard shortcuts".
    pub(super) fn show_shortcuts(&self) {
        shortcuts::show("Stash", rows(&self.hotkey), log);
    }

    /// Arms the card for the end of the resident's first use of the panel (`sill::shortcuts::used`).
    pub(super) fn arm_shortcuts_first_use(&self) {
        let key = self.hotkey.clone();
        shortcuts::arm_first_use(about::log_path().with_file_name(MARKER), "Stash", move || rows(&key), log);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_open_key_leads_and_none_drops_its_row() {
        let with = rows("Win+V");
        assert_eq!(with.len(), 10);
        assert_eq!(with[0], Shortcut::new("Open Stash", "Win+V"));
        assert_eq!(with[1], Shortcut::new("Paste", "Enter"));
        assert_eq!(with[3], Shortcut::new("Paste row 1 to 9", "Ctrl+1 to 9"));
        assert_eq!(with[9], Shortcut::new("More menu", "Ctrl+M"));
        let without = rows("none");
        assert_eq!(without.len(), 9);
        assert_eq!(without[0], Shortcut::new("Paste", "Enter"));
    }
}
