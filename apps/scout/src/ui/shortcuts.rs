//! The shortcut card's rows (`sill::shortcuts`): Scout's popup keys, led by the configured global key when the
//! resident has one.

use sill::{
    hotkey::Chord,
    shortcuts::{self, Shortcut},
};
use std::sync::OnceLock;

/// The file whose existence means the card has shown once; it sits beside the log.
const MARKER: &str = "shortcuts-shown";

/// The global key this process registered (None for "none", or in a process that doesn't take the key), set once
/// at start.
static HOTKEY: OnceLock<Option<Chord>> = OnceLock::new();

/// The keys inside the popup, in the order the card lists them (`docs/design.md`, Keys and Content search).
const POPUP_ROWS: [(&str, &str); 10] = [
    ("Open", "Enter"),
    (sill::launch::SHOW_IN_FOLDER, "Ctrl+Enter"),
    ("Preview", "Tab"),
    ("Copy file", "Ctrl+C"),
    ("Copy path", "Ctrl+Shift+C"),
    ("Search inside files", "> then text"),
    ("Go into a folder", "Right"),
    ("Back out of a folder", "Left"),
    ("Row menu", "Shift+F10"),
    ("More menu", "Ctrl+M"),
];

/// "Open Scout" with the global key when it is on, then the popup's keys.
fn rows(hotkey: Option<Chord>) -> Vec<Shortcut> {
    let open = hotkey.map(|chord| Shortcut::new("Open Scout", chord.to_string()));
    open.into_iter()
        .chain(
            POPUP_ROWS
                .iter()
                .map(|(action, keys)| Shortcut::new(*action, *keys)),
        )
        .collect()
}

/// Remembers the global key for the menu's "Keyboard shortcuts".
pub(super) fn remember(hotkey: Option<Chord>) {
    let _ = HOTKEY.set(hotkey);
}

/// The More menu's "Keyboard shortcuts".
pub(super) fn show() {
    shortcuts::show("Scout", rows(HOTKEY.get().copied().flatten()), super::log);
}

/// Arms the card for the end of the first search (`sill::shortcuts::used`), in the resident that owns the key.
pub(super) fn arm_first_use() {
    if let Some(log) = super::log_path() {
        shortcuts::arm_first_use(
            log.with_file_name(MARKER),
            "Scout",
            || rows(HOTKEY.get().copied().flatten()),
            super::log,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_configured_key_leads_and_none_drops_its_row() {
        let win_f: Chord = "Win+F".parse().unwrap();
        let with = rows(Some(win_f));
        assert_eq!(with.len(), 11);
        assert_eq!(with[0], Shortcut::new("Open Scout", "Win+F"));
        assert_eq!(with[1], Shortcut::new("Open", "Enter"));
        assert_eq!(with[10], Shortcut::new("More menu", "Ctrl+M"));
        // The row menu's own words ("Copy file", "Copy path"), one name for one thing.
        assert_eq!(with[4], Shortcut::new("Copy file", "Ctrl+C"));
        assert_eq!(with[5], Shortcut::new("Copy path", "Ctrl+Shift+C"));
        let without = rows(None);
        assert_eq!(without.len(), 10);
        assert_eq!(without[0], Shortcut::new("Open", "Enter"));
    }
}
