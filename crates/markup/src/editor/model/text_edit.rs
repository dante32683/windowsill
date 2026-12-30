//! The open text of the Text tool: its characters and caret, and the text-field keys on them (word moves and
//! deletes on `sill::chips`' word rule, Ctrl+A), split from `model.rs`.

/// The cursor is a UTF-8 byte offset, always kept at a Unicode scalar boundary.
/// Moving and deleting treat one Unicode scalar as a character.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TextEdit {
    pub text: String,
    pub cursor: usize,
    /// Ctrl+A selected all of the text: the next typing, paste, Backspace, or Delete replaces it, and a caret move
    /// ends the selection, as in `sill::chips::ChipField`.
    pub all: bool,
}

impl TextEdit {
    pub fn new(text: impl Into<String>) -> Self {
        let text = text.into();
        let cursor = text.len();
        Self { text, cursor, all: false }
    }

    /// Ctrl+A: selects all of the text (nothing to select in an empty one), with the caret at its end.
    pub fn select_all(&mut self) {
        self.all = !self.text.is_empty();
        self.cursor = self.text.len();
    }

    /// Removes the text Ctrl+A selected, if it did. True when it did, so Backspace and Delete stop there.
    fn take_selection(&mut self) -> bool {
        if !std::mem::take(&mut self.all) {
            return false;
        }
        self.text.clear();
        self.cursor = 0;
        true
    }

    fn normalize_cursor(&mut self) {
        self.cursor = self.cursor.min(self.text.len());
        while !self.text.is_char_boundary(self.cursor) {
            self.cursor -= 1;
        }
    }

    pub fn insert(&mut self, text: &str) {
        self.take_selection();
        self.normalize_cursor();
        self.text.insert_str(self.cursor, text);
        self.cursor += text.len();
    }

    pub fn newline(&mut self) {
        self.insert("\n");
    }

    /// One character left, or with `word` (Ctrl) to the start of the word before the caret (`sill::chips`'s word
    /// rule, so every text field in the suite moves alike).
    pub fn left(&mut self, word: bool) {
        self.all = false;
        self.normalize_cursor();
        self.cursor = if word {
            sill::chips::word_start(&self.text, self.cursor)
        } else {
            self.text[..self.cursor].char_indices().next_back().map_or(0, |(index, _)| index)
        };
    }

    /// One character right, or with `word` (Ctrl) to the end of the word after the caret.
    pub fn right(&mut self, word: bool) {
        self.all = false;
        self.normalize_cursor();
        if word {
            self.cursor = sill::chips::word_end(&self.text, self.cursor);
        } else if let Some(character) = self.text[self.cursor..].chars().next() {
            self.cursor += character.len_utf8();
        }
    }

    /// Deletes the character before the caret, or with `word` (Ctrl) back to the start of that word; the text Ctrl+A
    /// selected, if any.
    pub fn backspace(&mut self, word: bool) {
        if self.take_selection() {
            return;
        }
        self.normalize_cursor();
        let end = self.cursor;
        self.left(word);
        self.text.replace_range(self.cursor..end, "");
    }

    /// Deletes the character after the caret, or with `word` (Ctrl) to the end of the next word; the text Ctrl+A
    /// selected, if any.
    pub fn delete(&mut self, word: bool) {
        if self.take_selection() {
            return;
        }
        self.normalize_cursor();
        let start = self.cursor;
        self.right(word);
        self.text.replace_range(start..self.cursor, "");
        self.cursor = start;
    }

    pub fn home(&mut self) {
        self.all = false;
        self.normalize_cursor();
        self.cursor = self.text[..self.cursor].rfind('\n').map_or(0, |index| index + 1);
    }

    pub fn end(&mut self) {
        self.all = false;
        self.normalize_cursor();
        self.cursor += self.text[self.cursor..].find('\n').unwrap_or(self.text.len() - self.cursor);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_unicode_cursor_insert_backspace_and_delete() {
        let mut edit = TextEdit::new("Aé🦀界");
        edit.left(false);
        assert_eq!(edit.cursor, "Aé🦀".len());
        edit.backspace(false);
        assert_eq!(edit.text, "Aé界");
        edit.insert("😀");
        assert_eq!(edit.text, "Aé😀界");
        edit.delete(false);
        assert_eq!(edit.text, "Aé😀");
        edit.left(false);
        edit.left(false);
        assert_eq!(edit.cursor, 1);
        edit.right(false);
        assert_eq!(edit.cursor, "Aé".len());
        edit.delete(false);
        assert_eq!(edit.text, "Aé");
    }

    #[test]
    fn text_home_end_and_newline_are_line_relative() {
        let mut edit = TextEdit::new("αβ\ncat\n😀");
        edit.home();
        assert_eq!(edit.cursor, "αβ\ncat\n".len());
        edit.left(false);
        edit.home();
        assert_eq!(edit.cursor, "αβ\n".len());
        edit.right(false);
        edit.end();
        assert_eq!(edit.cursor, "αβ\ncat".len());
        edit.newline();
        assert_eq!(edit.text, "αβ\ncat\n\n😀");
        edit.backspace(false);
        assert_eq!(edit.text, "αβ\ncat\n😀");
    }

    #[test]
    fn text_boundary_operations_and_invalid_external_cursor_are_safe() {
        let mut edit = TextEdit::default();
        edit.left(false);
        edit.right(false);
        edit.home();
        edit.end();
        edit.backspace(false);
        edit.delete(false);
        assert_eq!(edit, TextEdit::default());
        edit.insert("é");
        edit.cursor = 1;
        edit.insert("a");
        assert_eq!(edit.text, "aé");
        edit.cursor = usize::MAX;
        edit.right(false);
        assert_eq!(edit.cursor, edit.text.len());
        edit.delete(false);
        assert_eq!(edit.text, "aé");
    }

    #[test]
    fn ctrl_moves_and_deletes_by_word_as_the_suite_text_fields_do() {
        let mut edit = TextEdit::new("one two  three");
        edit.left(true);
        assert_eq!(edit.cursor, "one two  ".len());
        edit.left(true);
        assert_eq!(edit.cursor, "one ".len());
        edit.right(true);
        assert_eq!(edit.cursor, "one two".len());
        edit.delete(true);
        assert_eq!(edit.text, "one two");
        assert_eq!(edit.cursor, "one two".len());
        edit.backspace(true);
        assert_eq!(edit.text, "one ");
        // Words cross lines, as Windows' multi-line text boxes do.
        let mut lines = TextEdit::new("first\nsecond");
        lines.backspace(true);
        assert_eq!(lines.text, "first\n");
        lines.backspace(true);
        assert_eq!(lines.text, "");
    }

    #[test]
    fn select_all_is_replaced_by_the_next_edit_and_ended_by_a_move() {
        let mut edit = TextEdit::new("old words");
        edit.select_all();
        edit.insert("n");
        assert_eq!((edit.text.as_str(), edit.cursor, edit.all), ("n", 1, false));
        let mut edit = TextEdit::new("old");
        edit.select_all();
        edit.backspace(false);
        assert_eq!(edit, TextEdit::default());
        let mut edit = TextEdit::new("old");
        edit.select_all();
        edit.delete(true);
        assert_eq!(edit, TextEdit::default());
        let mut edit = TextEdit::new("old");
        edit.select_all();
        edit.left(false);
        assert_eq!((edit.text.as_str(), edit.cursor, edit.all), ("old", 2, false));
        let mut empty = TextEdit::default();
        empty.select_all();
        assert!(!empty.all, "an empty text has nothing to select");
    }
}
