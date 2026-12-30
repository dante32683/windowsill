//! The shortcut card's rows (`sill::shortcuts`): Peep's keys are fixed, so the list is the keys the preview takes.
//! Keys that need the card's keyboard (F, Ctrl+C, K, J, L, M) don't apply to a card over a file dialog
//! (`docs/design.md`).

use sill::shortcuts::{self, Shortcut};

/// The file whose existence means the card has shown once; it sits beside the log.
const MARKER: &str = "shortcuts-shown";

/// What each key does in the preview, in the order the card lists them.
const ROWS: [(&str, &str); 19] = [
    ("Preview the selected file", "Space"),
    ("Close", "Space or Esc"),
    ("Fill the screen", "F"),
    ("Open", "Enter"),
    ("Copy file", "Ctrl+C"),
    ("File info", "I"),
    ("Index sheet", "G"),
    ("Rotate a picture right or left", "Ctrl+R or Ctrl+Shift+R"),
    ("Undo the last save", "Ctrl+Z"),
    // Text, Markdown, and the details card have a find box (`peep_viewer::find`); Enter steps like F3 too.
    ("Find, then the next or previous match", "Ctrl+F, then F3 or Shift+F3"),
    ("Play or pause", "K"),
    ("Back or ahead 10 seconds", "J or L"),
    ("Mute", "M"),
    ("Go to a PDF page", "Type its number"),
    ("Back or forward after a jump in a PDF", "Backspace or Shift+Backspace"),
    ("Next or previous PDF page", "Ctrl+PgDn or Ctrl+PgUp"),
    ("Zoom a PDF out or in", "- or ="),
    ("Show a PDF's contents, or go to them", "T"),
    ("Pin or unpin a PDF's contents (in the list)", "P"),
];

fn rows() -> Vec<Shortcut> {
    ROWS.iter().map(|(action, keys)| Shortcut::new(*action, *keys)).collect()
}

/// The tray's "Keyboard shortcuts".
pub fn show() {
    shortcuts::show("Peep", rows(), crate::app::log);
}

/// Arms the card for the end of the tray resident's first preview (`sill::shortcuts::used`).
pub fn arm_first_use() {
    if let Some(log) = crate::app::log_path() {
        shortcuts::arm_first_use(log.with_file_name(MARKER), "Peep", rows, crate::app::log);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_rows_are_the_preview_keys_in_order() {
        let rows = rows();
        assert_eq!(rows.len(), 19);
        assert_eq!(rows[0], Shortcut::new("Preview the selected file", "Space"));
        assert_eq!(rows[1], Shortcut::new("Close", "Space or Esc"));
        // One name for one thing: Scout's row menu's "Copy file", the index sheet button's "Index sheet".
        assert_eq!(rows[4], Shortcut::new("Copy file", "Ctrl+C"));
        assert_eq!(rows[6], Shortcut::new("Index sheet", "G"));
        assert_eq!(rows[7], Shortcut::new("Rotate a picture right or left", "Ctrl+R or Ctrl+Shift+R"));
        assert_eq!(rows[8], Shortcut::new("Undo the last save", "Ctrl+Z"));
        assert_eq!(rows[9], Shortcut::new("Find, then the next or previous match", "Ctrl+F, then F3 or Shift+F3"));
        assert_eq!(rows[13], Shortcut::new("Go to a PDF page", "Type its number"));
        assert_eq!(rows[14], Shortcut::new("Back or forward after a jump in a PDF", "Backspace or Shift+Backspace"));
        assert_eq!(rows[17], Shortcut::new("Show a PDF's contents, or go to them", "T"));
        assert_eq!(rows[18], Shortcut::new("Pin or unpin a PDF's contents (in the list)", "P"));
    }
}
