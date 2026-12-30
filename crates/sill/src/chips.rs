//! A search box with one real chip, the way Finder's search tokens work (chosen 2026-11-12).
//!
//! The box holds an optional leading chip plus ordinary text. Typing a filter word and a space turns the word into
//! the chip and consumes the space; the chip keeps its own gap before the text; with the caret right after the chip,
//! one Backspace removes it whole. An app whose `is_word` accepts two words joined by a space (Scout's `pdf today`)
//! gets a second chip for a second word typed right after the first: `chip` holds both words, `chips` lists them
//! one per chip to draw, and Backspace takes the last chip off first.
//! The model is pure. Each app supplies its filter words (`is_word`) and parses
//! `ChipField::query` with the parser it already has, so what the words mean stays in the app.
//!
//! Drawing is split the same way. The chip is a small control, so its corners use `shape::CONTROL_RADIUS`. The text
//! after the chip is laid out from `text_origin`, the chip's right edge plus `CHIP_GAP`, not from painted padding.

use crate::shape;
use windows::Win32::Graphics::Direct2D::Common::D2D_RECT_F;
use windows::Win32::Graphics::Direct2D::{
    D2D1_DRAW_TEXT_OPTIONS_NONE, D2D1_ROUNDED_RECT, ID2D1DeviceContext, ID2D1SolidColorBrush,
};
use windows::Win32::Graphics::DirectWrite::{DWRITE_TEXT_METRICS, IDWriteTextLayout};
use windows_numerics::Vector2;

/// Padding between the chip's edge and its label, left and right. A layout choice carried over from Scout's and
/// Stash's painted chip.
pub const CHIP_PAD_X: f32 = 5.0;
/// Space between the chip's right edge and the text after it. About one space character at the 14 DIP body size,
/// and the chip's own, so it never depends on what the user typed.
pub const CHIP_GAP: f32 = 6.0;

/// Width of a chip whose label is `label_width` wide, in DIPs.
pub fn chip_width(label_width: f32) -> f32 {
    label_width + 2.0 * CHIP_PAD_X
}

/// Where the text after the chip starts, in DIPs from the chip's left edge.
pub fn text_origin(label_width: f32) -> f32 {
    chip_width(label_width) + CHIP_GAP
}

/// Where the text after a row of chips starts, in DIPs from the first chip's left edge, given each chip's label
/// width: each chip and its gap in turn.
pub fn row_origin(label_widths: &[f32]) -> f32 {
    label_widths.iter().map(|&w| text_origin(w)).sum()
}

/// Natural width of a chip's label layout, in DIPs.
pub fn label_width(label: &IDWriteTextLayout) -> windows_core::Result<f32> {
    let mut metrics = DWRITE_TEXT_METRICS::default();
    // SAFETY: DirectWrite writes only to this stack output, and the layout is live for the call.
    unsafe { label.GetMetrics(&mut metrics)? };
    Ok(metrics.width)
}

/// Where a chip sits, in the coordinates of the device context's current transform.
pub struct ChipPlacement {
    /// Left edge of the chip.
    pub left: f32,
    /// Top and bottom of the chip's box.
    pub top: f32,
    pub bottom: f32,
    /// Top of the label layout, which is as tall as the search bar and centers its text vertically.
    pub label_top: f32,
}

/// Draws the chip: a rounded `fill` box with the label in `ink`. Returns the chip's width.
pub fn draw_chip(
    dc: &ID2D1DeviceContext,
    place: &ChipPlacement,
    label: &IDWriteTextLayout,
    fill: &ID2D1SolidColorBrush,
    ink: &ID2D1SolidColorBrush,
) -> windows_core::Result<f32> {
    let width = chip_width(label_width(label)?);
    let bounds = D2D_RECT_F {
        left: place.left,
        top: place.top,
        right: place.left + width,
        bottom: place.bottom,
    };
    let rounded = D2D1_ROUNDED_RECT {
        rect: bounds,
        radiusX: shape::CONTROL_RADIUS,
        radiusY: shape::CONTROL_RADIUS,
    };
    // SAFETY: both brushes and the layout belong to this device context's device and are live for the calls.
    unsafe {
        dc.FillRoundedRectangle(&rounded, fill);
        dc.DrawTextLayout(
            Vector2 {
                X: place.left + CHIP_PAD_X,
                Y: place.label_top,
            },
            label,
            ink,
            D2D1_DRAW_TEXT_OPTIONS_NONE,
        );
    }
    Ok(width)
}

fn prev_boundary(s: &str, i: usize) -> usize {
    s[..i].char_indices().next_back().map_or(0, |(j, _)| j)
}

fn next_boundary(s: &str, i: usize) -> usize {
    s[i..].chars().next().map_or(i, |c| i + c.len_utf8())
}

/// Start of the word before byte `i` (a character boundary): skip spaces, then the word. Ctrl+Backspace and
/// Ctrl+Left go here, in this field and in every text field of the suite (Markup's text, `markup::editor::TextEdit`).
pub fn word_start(s: &str, i: usize) -> usize {
    let head = &s[..i];
    let trimmed = head.trim_end();
    trimmed.rfind(char::is_whitespace).map_or(0, |j| {
        j + trimmed[j..].chars().next().map_or(1, char::len_utf8)
    })
}

/// End of the word after byte `i` (a character boundary): skip spaces, then the word. Ctrl+Delete and Ctrl+Right go
/// here, as `word_start` goes back.
pub fn word_end(s: &str, i: usize) -> usize {
    let tail = &s[i..];
    let skip = tail.len() - tail.trim_start().len();
    let rest = &tail[skip..];
    i + skip + rest.find(char::is_whitespace).unwrap_or(rest.len())
}

/// How strongly selected text (Ctrl+A in a field) is tinted with the accent: Scout's and Stash's search boxes and
/// Markup's text.
pub const SELECTION_ALPHA: f64 = 0.45;

/// The search box's content and editing: an optional chip, then text with a caret.
#[derive(Clone)]
pub struct ChipField {
    /// The chip's filter word, shown as a chip before the text.
    pub chip: Option<String>,
    /// The text after the chip.
    pub text: String,
    /// Byte index of the caret in `text`, always on a character boundary. Zero is right after the chip.
    pub caret: usize,
    /// Ctrl+A selected the chip and the text, so the next edit replaces both.
    pub all: bool,
    /// Whether a word is one of the app's filter words (case-sensitive, as the apps' parsers are).
    is_word: fn(&str) -> bool,
    /// A context label is drawn as the chip but is supplied to the app separately from its query.
    context: bool,
}

impl ChipField {
    pub fn new(is_word: fn(&str) -> bool) -> ChipField {
        ChipField {
            chip: None,
            context: false,
            text: String::new(),
            caret: 0,
            all: false,
            is_word,
        }
    }

    /// A field holding `text`, with the caret at its end; a leading filter word and space become the chip.
    pub fn with_text(is_word: fn(&str) -> bool, text: &str) -> ChipField {
        let mut field = ChipField::new(is_word);
        field.insert(text);
        field
    }

    pub fn is_empty(&self) -> bool {
        self.chip.is_none() && self.text.is_empty()
    }

    pub fn clear(&mut self) {
        self.chip = None;
        self.context = false;
        // Keep ordinary query storage, but release an accidental large paste on clear (64 KiB is already
        // thousands of ordinary search terms). This also covers Ctrl+A followed by typing.
        const MAX_RETAINED_QUERY_BYTES: usize = 64 * 1024;
        if self.text.capacity() > MAX_RETAINED_QUERY_BYTES {
            self.text = String::new();
        } else {
            self.text.clear();
        }
        self.caret = 0;
        self.all = false;
    }

    /// What the app parses: the chip's word, a space, then the text. Without a chip it is the text alone.
    pub fn query(&self) -> String {
        if self.context {
            return self.text.clone();
        }
        match &self.chip {
            Some(word) => format!("{word} {}", self.text),
            None => self.text.clone(),
        }
    }

    /// Occupies the one chip slot without adding the label to the parsed search. Existing text stays editable.
    pub fn set_context(&mut self, label: String) {
        self.chip = Some(label);
        self.context = true;
    }

    /// Whether the app's context still occupies the chip (Ctrl+A and Backspace can remove it).
    pub fn has_context(&self) -> bool {
        self.context && self.chip.is_some()
    }

    /// The chips to draw, in order: each word of a filter chip as its own chip (`pdf`, `today`), or a context label
    /// whole, since a folder's name may hold spaces. Empty without a chip.
    pub fn chips(&self) -> Vec<&str> {
        match &self.chip {
            None => Vec::new(),
            Some(label) if self.context => vec![label.as_str()],
            Some(label) => label.split(' ').collect(),
        }
    }

    /// The chip and text, to compare before and after an edit (moving the caret changes neither).
    pub fn content(&self) -> (Option<&str>, &str) {
        (self.chip.as_deref(), &self.text)
    }

    /// The caret as a UTF-16 index into `text`, for DirectWrite.
    pub fn caret_utf16(&self) -> u32 {
        self.text[..self.caret].encode_utf16().count() as u32
    }

    /// Turns a leading filter word followed by whitespace into the chip and consumes that one whitespace character.
    /// A word typed or pasted without a chip becomes one the moment its space arrives. With a chip already there
    /// (not a context label), the word joins it when the app accepts the pair (`is_word("pdf today")`).
    fn promote(&mut self) {
        if self.context {
            return;
        }
        let trimmed = self.text.trim_start();
        let lead = self.text.len() - trimmed.len();
        let Some(word_len) = trimmed.find(char::is_whitespace) else {
            return;
        };
        let word = &trimmed[..word_len];
        let label = match &self.chip {
            Some(chip) => format!("{chip} {word}"),
            None => word.to_owned(),
        };
        if !(self.is_word)(&label) {
            return;
        }
        let space = trimmed[word_len..].chars().next().map_or(0, char::len_utf8);
        let consumed = lead + word_len + space;
        self.context = false;
        self.chip = Some(label);
        self.text.drain(..consumed);
        // A caret inside the consumed part lands right after the chip.
        self.caret = self.caret.saturating_sub(consumed);
        // A pasted "pdf today notes" makes both chips, as typing it does.
        self.promote();
    }

    fn take_selection(&mut self) -> bool {
        if self.all {
            self.clear();
            return true;
        }
        false
    }

    pub fn insert(&mut self, s: &str) {
        self.take_selection();
        let clean: String = s
            .chars()
            .map(|c| if c.is_control() { ' ' } else { c })
            .collect();
        // The chip's own gap separates it from the text, so spaces typed right after it add nothing.
        let clean = if self.chip.is_some() && self.caret == 0 {
            clean.trim_start_matches(' ')
        } else {
            &clean
        };
        self.text.insert_str(self.caret, clean);
        self.caret += clean.len();
        self.promote();
    }

    /// Backspace deletes before the caret; with the caret right after the chip it removes the whole chip.
    pub fn backspace(&mut self, word: bool) {
        if self.take_selection() {
            return;
        }
        if self.caret == 0 {
            // A two-word chip loses its last word first; a context label or a one-word chip goes whole.
            self.chip = match self.chip.take() {
                Some(chip) if !self.context => {
                    chip.rsplit_once(' ').map(|(first, _)| first.to_owned())
                }
                _ => None,
            };
            if self.chip.is_none() {
                self.context = false;
            }
            return;
        }
        let from = if word {
            word_start(&self.text, self.caret)
        } else {
            prev_boundary(&self.text, self.caret)
        };
        self.text.replace_range(from..self.caret, "");
        self.caret = from;
        self.promote();
    }

    pub fn delete(&mut self, word: bool) {
        if self.take_selection() || self.caret == self.text.len() {
            return;
        }
        let to = if word {
            word_end(&self.text, self.caret)
        } else {
            next_boundary(&self.text, self.caret)
        };
        self.text.replace_range(self.caret..to, "");
        self.promote();
    }

    pub fn left(&mut self, word: bool) {
        self.all = false;
        self.caret = if word {
            word_start(&self.text, self.caret)
        } else {
            prev_boundary(&self.text, self.caret)
        };
    }

    pub fn right(&mut self, word: bool) {
        self.all = false;
        self.caret = if word {
            word_end(&self.text, self.caret)
        } else {
            next_boundary(&self.text, self.caret)
        };
    }

    pub fn home(&mut self) {
        self.all = false;
        self.caret = 0;
    }

    pub fn end(&mut self) {
        self.all = false;
        self.caret = self.text.len();
    }

    pub fn select_all(&mut self) {
        self.all = !self.is_empty();
        self.caret = self.text.len();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn is_word(word: &str) -> bool {
        ["img", "pdf", "link"].contains(&word)
    }

    fn field(text: &str) -> ChipField {
        ChipField::with_text(is_word, text)
    }

    fn type_text(f: &mut ChipField, s: &str) {
        for c in s.chars() {
            f.insert(&c.to_string());
        }
    }

    #[test]
    fn a_filter_word_and_space_become_a_chip() {
        let mut f = ChipField::new(is_word);
        type_text(&mut f, "img");
        assert_eq!((f.chip.as_deref(), f.text.as_str()), (None, "img"));
        type_text(&mut f, " ");
        assert_eq!(
            (f.chip.as_deref(), f.text.as_str(), f.caret),
            (Some("img"), "", 0)
        );
        type_text(&mut f, "syllabus");
        assert_eq!(f.query(), "img syllabus");
        assert_eq!(f.caret, "syllabus".len());
    }

    #[test]
    fn only_filter_words_become_chips() {
        for text in ["pinball ", "imgs ", "Img ", "x img ", "link"] {
            let f = field(text);
            assert_eq!(f.chip, None, "{text:?}");
            assert_eq!(f.text, text);
        }
        // A second filter word is plain text, as the apps' parsers treat it.
        let f = field("img pdf ");
        assert_eq!((f.chip.as_deref(), f.text.as_str()), (Some("img"), "pdf "));
    }

    #[test]
    fn pasted_and_late_words_promote_too() {
        let f = field("  pdf  report");
        assert_eq!(
            (f.chip.as_deref(), f.text.as_str()),
            (Some("pdf"), " report")
        );
        let mut f = field("report");
        f.home();
        type_text(&mut f, "img ");
        assert_eq!(
            (f.chip.as_deref(), f.text.as_str(), f.caret),
            (Some("img"), "report", 0)
        );
    }

    /// An app that accepts a type and a date word together, as Scout does.
    fn is_pair(word: &str) -> bool {
        ["pdf", "today", "pdf today", "today pdf"].contains(&word)
    }

    #[test]
    fn a_second_word_the_app_accepts_is_a_second_chip_and_backspace_takes_it_off_first() {
        let mut f = ChipField::new(is_pair);
        type_text(&mut f, "pdf today notes");
        assert_eq!(
            (f.chip.as_deref(), f.text.as_str()),
            (Some("pdf today"), "notes")
        );
        assert_eq!(f.chips(), ["pdf", "today"]);
        assert_eq!(f.query(), "pdf today notes");
        f.home();
        f.backspace(false);
        assert_eq!((f.chip.as_deref(), f.text.as_str()), (Some("pdf"), "notes"));
        assert_eq!(f.chips(), ["pdf"]);
        f.backspace(false);
        assert_eq!((f.chip.as_deref(), f.text.as_str()), (None, "notes"));
        // A pair the app refuses stays text, and a context label never grows.
        let f = ChipField::with_text(is_pair, "pdf pdf ");
        assert_eq!((f.chip.as_deref(), f.text.as_str()), (Some("pdf"), "pdf "));
        let mut f = ChipField::new(is_pair);
        f.set_context("Downloads".into());
        type_text(&mut f, "today ");
        assert_eq!(
            (f.chip.as_deref(), f.text.as_str()),
            (Some("Downloads"), "today ")
        );
    }

    #[test]
    fn one_backspace_removes_the_whole_chip() {
        let mut f = field("img ");
        f.backspace(false);
        assert!(f.is_empty());
        let mut f = field("img notes");
        f.home();
        f.backspace(false);
        assert_eq!((f.chip.as_deref(), f.text.as_str()), (None, "notes"));
        let mut f = field("link ");
        f.backspace(true);
        assert!(f.is_empty());
    }

    #[test]
    fn backspace_inside_text_leaves_the_chip_until_the_caret_is_after_it() {
        let mut f = field("pdf ab");
        f.backspace(false);
        f.backspace(false);
        assert_eq!(
            (f.chip.as_deref(), f.text.as_str(), f.caret),
            (Some("pdf"), "", 0)
        );
        f.backspace(false);
        assert!(f.is_empty());
    }

    #[test]
    fn spaces_right_after_the_chip_are_ignored() {
        let mut f = field("img ");
        f.insert(" ");
        f.insert("  ");
        assert_eq!(f.text, "");
        type_text(&mut f, "a b");
        assert_eq!(f.text, "a b");
        f.home();
        f.insert(" ");
        assert_eq!(f.text, "a b");
    }

    #[test]
    fn moving_stops_at_the_chip() {
        let mut f = field("img ab");
        f.left(false);
        f.left(true);
        assert_eq!(f.caret, 0);
        f.left(false);
        assert_eq!(f.caret, 0);
        assert_eq!(f.chip.as_deref(), Some("img"));
        f.end();
        assert_eq!(f.caret, 2);
    }

    #[test]
    fn query_joins_the_chip_and_text_for_the_apps_parser() {
        assert_eq!(field("img ").query(), "img ");
        assert_eq!(field("img a b").query(), "img a b");
        assert_eq!(field("a b").query(), "a b");
        assert_eq!(field("").query(), "");
        assert_eq!(field("img").query(), "img");
    }

    #[test]
    fn select_all_replaces_the_chip_and_text() {
        let mut f = field("img old");
        f.select_all();
        assert!(f.all);
        f.insert("n");
        assert_eq!((f.chip.as_deref(), f.text.as_str()), (None, "n"));
        let mut f = field("img old");
        f.select_all();
        f.backspace(false);
        assert!(f.is_empty());
        // A chip alone is something to select; an empty box is not.
        let mut f = field("img ");
        f.select_all();
        assert!(f.all);
        let mut empty = ChipField::new(is_word);
        empty.select_all();
        assert!(!empty.all);
    }

    #[test]
    fn content_ignores_caret_moves_but_not_edits() {
        let mut f = field("img ab");
        let before = f.clone();
        f.left(false);
        f.home();
        assert_eq!(before.content(), f.content());
        f.backspace(false);
        assert_eq!(f.chip, None);
        assert_ne!(before.content(), f.content());
    }

    #[test]
    fn clear_empties_everything() {
        let mut f = field("img ab");
        f.select_all();
        f.clear();
        assert!(f.is_empty() && !f.all && f.caret == 0);
    }

    #[test]
    fn clearing_or_replacing_a_large_paste_releases_its_storage() {
        let mut f = field(&"x".repeat(5 * 1024 * 1024));
        f.clear();
        assert_eq!(f.text.capacity(), 0);
        f.insert(&"x".repeat(5 * 1024 * 1024));
        f.select_all();
        f.insert("small");
        assert_eq!(f.text, "small");
        assert!(f.text.capacity() < 64 * 1024);
        let capacity = f.text.capacity();
        f.clear();
        assert_eq!(f.text.capacity(), capacity);
    }

    #[test]
    fn supplementary_character_editing_preserves_utf16_caret_positions() {
        let mut f = field("a😀b");
        assert_eq!(f.caret_utf16(), 4);
        f.left(false);
        assert_eq!(f.caret_utf16(), 3);
        f.left(false);
        assert_eq!(f.caret_utf16(), 1);
        f.delete(false);
        assert_eq!(f.text, "ab");
        f.insert("😀");
        assert_eq!(f.caret_utf16(), 3);
        f.backspace(false);
        assert_eq!(f.text, "ab");
        assert_eq!(f.caret_utf16(), 1);
    }

    #[test]
    fn types_and_deletes_at_the_caret() {
        let mut f = ChipField::new(is_word);
        f.insert("héllo");
        f.left(false);
        f.insert("X");
        assert_eq!(f.text, "héllXo");
        f.backspace(false);
        f.backspace(false);
        assert_eq!(f.text, "hélo");
        f.home();
        f.delete(false);
        assert_eq!(f.text, "élo");
    }

    #[test]
    fn word_moves_and_deletes() {
        let mut f = field("notes github  stash");
        f.backspace(true);
        assert_eq!(f.text, "notes github  ");
        f.backspace(true);
        assert_eq!(f.text, "notes ");
        f.home();
        f.right(true);
        assert_eq!(f.caret, 5);
        f.delete(true);
        assert_eq!(f.text, "notes");
    }

    #[test]
    fn word_edits_keep_non_bmp_characters_intact() {
        let mut f = field("hi\u{2003}😀é");
        assert_eq!(f.caret_utf16(), 6);
        f.left(true);
        assert_eq!(&f.text[f.caret..], "😀é");
        f.delete(true);
        assert_eq!(f.text, "hi\u{2003}");
        f.backspace(true);
        assert!(f.text.is_empty());
        assert_eq!(f.caret_utf16(), 0);
    }

    #[test]
    fn pasted_newlines_become_spaces() {
        let mut f = ChipField::new(is_word);
        f.insert("a\r\nb");
        assert_eq!(f.text, "a  b");
        assert_eq!(f.caret_utf16(), 4);
    }

    #[test]
    fn a_pasted_newline_after_a_filter_word_makes_the_chip() {
        let f = field("img\nsunset");
        assert_eq!(
            (f.chip.as_deref(), f.text.as_str()),
            (Some("img"), "sunset")
        );
    }

    #[test]
    fn context_occupies_one_slot_and_never_becomes_a_search_word() {
        let mut f = field("");
        f.set_context("pdf".into());
        type_text(&mut f, "img sunset");
        assert_eq!(f.query(), "img sunset");
        assert_eq!(f.chip.as_deref(), Some("pdf"));
        f.home();
        f.backspace(false);
        assert!(!f.has_context());
        assert_eq!(f.query(), "img sunset");
        f.end();
        f.insert(" ");
        assert_eq!(f.chip.as_deref(), Some("img"));
        assert_eq!(f.query(), "img sunset ");
        f.set_context("folder".into());
        f.select_all();
        f.insert("pdf report");
        assert!(!f.has_context());
        assert_eq!(f.query(), "pdf report");
    }

    #[test]
    fn geometry_puts_the_text_after_the_chip_and_its_gap() {
        let width = chip_width(20.0);
        assert_eq!(width, 20.0 + 2.0 * CHIP_PAD_X);
        assert_eq!(text_origin(20.0), width + CHIP_GAP);
        assert_eq!(row_origin(&[20.0]), text_origin(20.0));
        assert_eq!(
            row_origin(&[20.0, 30.0]),
            text_origin(20.0) + text_origin(30.0)
        );
        assert_eq!(row_origin(&[]), 0.0);
    }

    #[test]
    fn a_context_label_with_spaces_stays_one_chip() {
        let mut f = ChipField::new(is_pair);
        f.set_context("My Documents".into());
        assert_eq!(f.chips(), ["My Documents"]);
        assert!(ChipField::new(is_pair).chips().is_empty());
    }
}
