//! Find in text (Ctrl+F): case-insensitive matches over the lines the text viewer already holds, found a slice of
//! the file at a time so a 4 MB file never stalls a frame, plus the small box that shows the query and the count.
//!
//! Matches are in characters of the viewer's normalized lines (tabs already spaces), which is also how the viewer
//! wraps and positions text, so a match's column is a grid position. The search reads its lines through
//! `Haystack`: the text viewer's `Lines`, the details card's rows, and the Markdown viewer's block texts (one
//! "line" per laid-out text, which may hold line breaks of its own).
//!
//! The box's query is a text field as Scout's and Stash's search boxes are: the pointer is the I-beam over it, and a
//! click in it puts the caret at the character clicked, hit-tested on the layout the last draw set the query in.

use crate::{
    Gfx, Key, Size,
    cursor::{self, Shape},
    gfx::{brush, rect, text},
    style,
    text::{Lines, types_character},
};
use sill::{chips::ChipField, shape, smoke::SmokeTokens};
use std::{
    cell::RefCell,
    time::{Duration, Instant},
};
use windows::{
    Win32::Graphics::{
        Direct2D::{
            Common::{D2D_RECT_F, D2D1_COLOR_F},
            D2D1_ANTIALIAS_MODE_PER_PRIMITIVE, D2D1_ROUNDED_RECT, ID2D1DeviceContext,
        },
        DirectWrite::{
            DWRITE_FONT_WEIGHT_NORMAL, DWRITE_HIT_TEST_METRICS, DWRITE_PARAGRAPH_ALIGNMENT_CENTER, DWRITE_TEXT_ALIGNMENT_CENTER,
            DWRITE_TEXT_ALIGNMENT_TRAILING, DWRITE_TEXT_METRICS, DWRITE_WORD_WRAPPING_NO_WRAP, IDWriteTextLayout,
        },
    },
    Win32::UI::Input::KeyboardAndMouse::{
        VK_A, VK_BACK, VK_DELETE, VK_END, VK_ESCAPE, VK_F3, VK_HOME, VK_LEFT, VK_RETURN, VK_RIGHT,
    },
    core::Result,
};

/// Matches kept. A one-letter query in a 4 MB file would otherwise hold millions.
pub(crate) const MAX_MATCHES: usize = 50_000;
/// The longest query, in characters.
pub(crate) const MAX_QUERY_CHARS: usize = 200;
/// The most time one frame (or one keystroke) spends searching before it draws what it has.
pub(crate) const SLICE: Duration = Duration::from_millis(4);
/// The clock is read once per this many lines, and a slice always searches at least that many.
const CLOCK_CHECK_LINES: usize = 64;
/// The caret and the selection stop this far short of the box's top and bottom.
const CARET_INSET: f32 = 7.0;
/// The arrows' tooltips, with the keys that step the same way (`FindBox::handle_key`).
const PREVIOUS_TIP: &str = "Previous match (Shift+F3)";
const NEXT_TIP: &str = "Next match (F3)";
/// A match found out of view scrolls to this fraction of the view down (a third), with room above for context.
pub(crate) const REVEAL_DIVISOR: usize = 3;

/// What a search reads: numbered lines of text. A match never spans two of them.
pub(crate) trait Haystack {
    fn count(&self) -> usize;
    fn line(&self, index: usize) -> &str;
}

impl Haystack for Lines {
    fn count(&self) -> usize {
        self.len()
    }
    fn line(&self, index: usize) -> &str {
        self.get(index)
    }
}

impl Haystack for [String] {
    fn count(&self) -> usize {
        self.len()
    }
    fn line(&self, index: usize) -> &str {
        &self[index]
    }
}

/// One match: a line, the character column it starts at, and its length in characters.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Match {
    pub line: u32,
    pub col: u32,
    pub len: u32,
}

/// Case folding that keeps the character count: each character becomes the first character of its lowercase form.
fn fold(c: char) -> char {
    c.to_lowercase().next().unwrap_or(c)
}

/// The query, folded, plus its bytes when it is ASCII (the fast path for most code).
struct Needle {
    chars: Vec<char>,
    ascii: Option<Vec<u8>>,
}

impl Needle {
    fn new(query: &str) -> Needle {
        let chars: Vec<char> = query.chars().take(MAX_QUERY_CHARS).map(fold).collect();
        let ascii = chars.iter().all(char::is_ascii).then(|| chars.iter().map(|c| *c as u8).collect());
        Needle { chars, ascii }
    }

    /// Starting columns of the non-overlapping matches in `line`.
    fn columns_in(&self, line: &str) -> Vec<usize> {
        let mut found = Vec::new();
        let n = self.chars.len();
        if n == 0 {
            return found;
        }
        let mut i = 0;
        if let (true, Some(needle)) = (line.is_ascii(), &self.ascii) {
            let hay = line.as_bytes();
            while i + n <= hay.len() {
                if hay[i..i + n].iter().zip(needle).all(|(h, q)| h.to_ascii_lowercase() == *q) {
                    found.push(i);
                    i += n;
                } else {
                    i += 1;
                }
            }
        } else {
            let hay: Vec<char> = line.chars().map(fold).collect();
            while i + n <= hay.len() {
                if hay[i..i + n] == self.chars[..] {
                    found.push(i);
                    i += n;
                } else {
                    i += 1;
                }
            }
        }
        found
    }
}

/// A search through the lines, a slice at a time.
pub(crate) struct Search {
    needle: Needle,
    pub matches: Vec<Match>,
    next_line: usize,
    line_count: usize,
    /// True when `MAX_MATCHES` stopped the search.
    pub capped: bool,
}

impl Search {
    pub fn new(query: &str, line_count: usize) -> Search {
        Search { needle: Needle::new(query), matches: Vec::new(), next_line: 0, line_count, capped: false }
    }

    pub fn done(&self) -> bool {
        self.needle.chars.is_empty() || self.capped || self.next_line >= self.line_count
    }

    /// Searches more lines until `deadline` or the end.
    pub fn advance(&mut self, lines: &(impl Haystack + ?Sized), deadline: Instant) {
        let mut searched: usize = 0;
        while !self.done() {
            if searched > 0 && searched.is_multiple_of(CLOCK_CHECK_LINES) && Instant::now() >= deadline {
                return;
            }
            searched += 1;
            let line = self.next_line;
            self.next_line += 1;
            let len = self.needle.chars.len() as u32;
            for col in self.needle.columns_in(lines.line(line)) {
                if self.matches.len() >= MAX_MATCHES {
                    self.capped = true;
                    break;
                }
                self.matches.push(Match { line: line as u32, col: col as u32, len });
            }
        }
        if self.done() {
            // The first match is picked and highlighted on the frame after a finished search.
            sill::latency::ready(crate::timed::FIND);
        }
    }
}

/// The first match at or after (`line`, `col`), wrapping to the first match of all. None without matches.
pub(crate) fn first_from(matches: &[Match], line: usize, col: usize) -> Option<usize> {
    let after = matches.partition_point(|m| (m.line as usize, m.col as usize) < (line, col));
    (!matches.is_empty()).then_some(if after == matches.len() { 0 } else { after })
}

/// The match after (or before) `current` out of `count`, wrapping at the ends.
pub(crate) fn step(current: usize, count: usize, forward: bool) -> usize {
    if forward { (current + 1) % count } else { (current + count - 1) % count }
}

/// "3 of 12", "No matches", or "Searching" while the file is still being read.
pub(crate) fn label(query_empty: bool, done: bool, capped: bool, current: Option<usize>, count: usize) -> String {
    let plus = if capped { "+" } else { "" };
    match (query_empty, done, current) {
        (true, _, _) => String::new(),
        (false, false, _) => "Searching".to_owned(),
        (false, true, _) if count == 0 => "No matches".to_owned(),
        (false, true, Some(i)) => format!("{} of {count}{plus}", i + 1),
        (false, true, None) => format!("{count}{plus} matches"),
    }
}

/// What the find box did with a key. The viewer scrolls to the match itself, since only it knows where its rows are.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Handled {
    /// Not a find key: the host's own shortcuts apply.
    Unused,
    /// Esc: the viewer drops the box.
    Close,
    /// Used; true if it needs drawing again.
    Used(bool),
    /// Enter or F3 (forward), Shift+Enter or Shift+F3 (backward).
    Step(bool),
}

/// Where the box's parts sit in content of a given size.
struct Parts {
    area: D2D_RECT_F,
    field: D2D_RECT_F,
    count: D2D_RECT_F,
    previous: D2D_RECT_F,
    next: D2D_RECT_F,
}

fn parts(size: Size) -> Parts {
    let width = style::FIND_W.min(size.w - 2.0 * style::FIND_MARGIN).max(0.0);
    let (right, top) = (size.w - style::FIND_MARGIN, style::FIND_MARGIN);
    let area = rect(right - width, top, right, top + style::FIND_H);
    let arrow = |right: f32| {
        rect(right - style::FIND_ARROW_W, area.top + style::FIND_ARROW_INSET, right, area.bottom - style::FIND_ARROW_INSET)
    };
    let next = arrow(area.right - style::FIND_ARROW_INSET);
    let previous = arrow(next.left);
    let count = rect(previous.left - style::FIND_COUNT_W, area.top, previous.left - style::FIND_PAD_X / 2.0, area.bottom);
    let field = rect(
        area.left + style::FIND_PAD_X,
        area.top,
        (count.left - style::FIND_PAD_X).max(area.left + style::FIND_PAD_X),
        area.bottom,
    );
    Parts { area, field, count, previous, next }
}

fn inside(r: D2D_RECT_F, x: f32, y: f32) -> bool {
    x >= r.left && x < r.right && y >= r.top && y < r.bottom
}

/// Which arrow is at (x, y): Some(true) for next, Some(false) for previous.
fn arrow_at(size: Size, x: f32, y: f32) -> Option<bool> {
    let parts = parts(size);
    if inside(parts.next, x, y) {
        Some(true)
    } else if inside(parts.previous, x, y) {
        Some(false)
    } else {
        None
    }
}

/// The find box and its search.
pub(crate) struct FindBox {
    pub field: ChipField,
    pub search: Search,
    /// The match the view is on.
    pub current: Option<usize>,
    /// The query changed, so the view still has to go to the first match after where it is.
    pub pick_start: bool,
    /// The arrow under the pointer (true for next), and the arrow a press began on.
    hot: Option<bool>,
    pressed: Option<bool>,
    /// The pointer is over the query's field, so it shows the I-beam.
    over_query: bool,
    /// The query as the last draw laid it out, for placing the caret where a click lands.
    drawn: RefCell<Option<QueryLayout>>,
    fill: D2D1_COLOR_F,
    rim: D2D1_COLOR_F,
}

/// The query's text layout and the x (in content DIPs) its left edge was drawn at, after a long query's scroll.
struct QueryLayout {
    layout: IDWriteTextLayout,
    origin: f32,
}

/// The byte index in `text` of the character boundary at UTF-16 position `utf16` (DirectWrite's positions), or the
/// end of the text past its last character.
fn byte_at_utf16(text: &str, utf16: u32) -> usize {
    let mut units = 0;
    for (index, c) in text.char_indices() {
        if units >= utf16 {
            return index;
        }
        units += c.len_utf16() as u32;
    }
    text.len()
}

/// Smoke's panel fill and rim (docs/design.md). The fill is the tint's color at full opacity: there is no blur
/// behind the box inside the card, and the text under a see-through fill would hurt legibility.
fn smoke_colors() -> (D2D1_COLOR_F, D2D1_COLOR_F) {
    let tokens = SmokeTokens::NEUTRAL;
    let color = |c: sill::palette::Rgba, a: f32| D2D1_COLOR_F {
        r: f32::from(c.r) / 255.0,
        g: f32::from(c.g) / 255.0,
        b: f32::from(c.b) / 255.0,
        a,
    };
    (color(tokens.tint, 1.0), color(tokens.rim, tokens.rim.a as f32))
}

impl FindBox {
    /// An empty box: its search has no query, so it is done at once.
    pub fn new() -> FindBox {
        let (fill, rim) = smoke_colors();
        FindBox {
            field: ChipField::new(|_| false),
            search: Search::new("", 0),
            current: None,
            pick_start: false,
            hot: None,
            pressed: None,
            over_query: false,
            drawn: RefCell::new(None),
            fill,
            rim,
        }
    }

    /// Starts the search over for the field's text, doing the first slice at once.
    pub fn restart(&mut self, lines: &(impl Haystack + ?Sized)) {
        self.search = Search::new(&self.field.text, lines.count());
        self.current = None;
        self.pick_start = true;
        self.search.advance(lines, Instant::now() + SLICE);
    }

    /// What a key does while the box is open: every viewer that has find (text, Markdown, and the details card's
    /// rows) maps its keys here, so they can't drift apart.
    pub fn handle_key(&mut self, key: Key, lines: &(impl Haystack + ?Sized)) -> Handled {
        let ctrl = key.ctrl;
        match key.vk {
            vk if vk == VK_ESCAPE.0 => Handled::Close,
            vk if vk == VK_RETURN.0 || vk == VK_F3.0 => Handled::Step(!key.shift),
            vk if vk == VK_BACK.0 => self.edit(lines, |field| field.backspace(ctrl)),
            vk if vk == VK_DELETE.0 => self.edit(lines, |field| field.delete(ctrl)),
            vk if vk == VK_LEFT.0 => self.edit(lines, |field| field.left(ctrl)),
            vk if vk == VK_RIGHT.0 => self.edit(lines, |field| field.right(ctrl)),
            vk if vk == VK_HOME.0 => self.edit(lines, |field| field.home()),
            vk if vk == VK_END.0 => self.edit(lines, |field| field.end()),
            vk if vk == VK_A.0 && ctrl => self.edit(lines, |field| field.select_all()),
            // The character message types it; the key itself must not close the card or toggle full screen.
            vk if types_character(vk) && !ctrl => Handled::Used(false),
            _ => Handled::Unused,
        }
    }

    /// Edits the query and searches again if its text changed.
    fn edit(&mut self, lines: &(impl Haystack + ?Sized), edit: impl FnOnce(&mut ChipField)) -> Handled {
        let before = self.field.text.clone();
        edit(&mut self.field);
        if self.field.text != before {
            sill::latency::expect_later(crate::timed::FIND);
            self.restart(lines);
        }
        Handled::Used(true)
    }

    /// A typed character goes into the query (Space included). False when it was refused (a control character, or
    /// a query already at its limit).
    pub fn type_char(&mut self, ch: char, lines: &(impl Haystack + ?Sized)) -> bool {
        let room = self.field.all || self.field.text.chars().count() < MAX_QUERY_CHARS;
        if ch.is_control() || !room {
            return false;
        }
        self.field.insert(ch.encode_utf8(&mut [0; 4]));
        sill::latency::expect_later(crate::timed::FIND);
        self.restart(lines);
        true
    }

    /// The arrows step only through a finished search that found something, as Enter does.
    fn can_step(&self) -> bool {
        self.search.done() && !self.search.matches.is_empty()
    }

    /// Whether (x, y) is on the box, so a click or double-click there belongs to it, not to the text under it.
    pub fn contains(&self, size: Size, x: f32, y: f32) -> bool {
        inside(parts(size).area, x, y)
    }

    /// The pointer moved to `at` (None: it left). True when an arrow's highlight changed. Over the query the cursor
    /// is the I-beam, set on every move so it wins over the arrow a viewer sets for the text under the box; leaving
    /// the query gives the arrow back.
    pub fn hover(&mut self, size: Size, at: Option<(f32, f32)>) -> bool {
        let hot = at.and_then(|(x, y)| arrow_at(size, x, y));
        let over = at.is_some_and(|(x, y)| inside(parts(size).field, x, y));
        if over {
            cursor::set(Shape::IBeam);
        } else if self.over_query && at.is_some() {
            cursor::set(Shape::Arrow);
        }
        self.over_query = over;
        std::mem::replace(&mut self.hot, hot) != hot
    }

    /// The tooltip of the arrow under the pointer (`Content::tip`): its rectangle in content DIPs and its name with
    /// its key, as the trim row's frame steps name theirs (`docs/design.md`: glyph-only controls get `sill::tip`).
    pub fn tip(&self, size: Size) -> Option<([f32; 4], &'static str)> {
        let parts = parts(size);
        let (area, words) = match self.hot? {
            true => (parts.next, NEXT_TIP),
            false => (parts.previous, PREVIOUS_TIP),
        };
        Some(([area.left, area.top, area.right, area.bottom], words))
    }

    /// Whether the pointer is over the query, so a viewer that sets its own cursor leaves the I-beam alone.
    pub fn over_query(&self) -> bool {
        self.over_query
    }

    /// A press at (x, y). True when it landed on the box, which then keeps it from the text under it. A press in
    /// the query puts the caret at the character under it and drops a Ctrl+A selection.
    pub fn press(&mut self, size: Size, x: f32, y: f32) -> bool {
        self.pressed = arrow_at(size, x, y);
        if inside(parts(size).field, x, y) {
            self.place_caret(x);
        }
        self.contains(size, x, y)
    }

    /// Puts the caret at the character boundary nearest content x `x`, on the layout the last draw used; before the
    /// first draw, or with an empty query, the caret stays where it is.
    fn place_caret(&mut self, x: f32) {
        self.field.all = false;
        let drawn = self.drawn.borrow();
        let Some(query) = drawn.as_ref() else { return };
        let (mut trailing, mut inside, mut hit) = (false.into(), false.into(), DWRITE_HIT_TEST_METRICS::default());
        // SAFETY: a hit test on a layout this box made; the outputs are live locals.
        let tested =
            unsafe { query.layout.HitTestPoint(x - query.origin, style::FIND_H / 2.0, &mut trailing, &mut inside, &mut hit) };
        if tested.is_err() {
            return;
        }
        let utf16 = hit.textPosition + if trailing.as_bool() { hit.length } else { 0 };
        self.field.caret = byte_at_utf16(&self.field.text, utf16);
    }

    /// The press ended at (x, y): the way to step when it began and ended on the same arrow and there is a match.
    pub fn release(&mut self, size: Size, x: f32, y: f32) -> Option<bool> {
        let pressed = self.pressed.take()?;
        (arrow_at(size, x, y) == Some(pressed) && self.can_step()).then_some(pressed)
    }

    /// The press was canceled. True when an arrow was showing it.
    pub fn cancel_press(&mut self) -> bool {
        self.pressed.take().is_some()
    }

    pub fn label(&self) -> String {
        label(self.field.text.is_empty(), self.search.done(), self.search.capped, self.current, self.search.matches.len())
    }

    /// Draws the box in the content's top-right corner.
    pub fn draw(&self, gfx: &Gfx, dc: &ID2D1DeviceContext, size: Size) -> Result<()> {
        let Parts { area, field, count: count_rect, previous, next } = parts(size);
        let radius = shape::nested_radius(shape::WINDOW_RADIUS, style::FIND_MARGIN);
        let pill = D2D1_ROUNDED_RECT { rect: area, radiusX: radius, radiusY: radius };
        // The rim is a one-pixel line, so it is drawn half a pixel inside the edge.
        let half = 0.5;
        let rim_rect = D2D1_ROUNDED_RECT {
            rect: rect(area.left + half, area.top + half, area.right - half, area.bottom - half),
            radiusX: radius - half,
            radiusY: radius - half,
        };
        unsafe {
            dc.FillRoundedRectangle(&pill, &brush(dc, self.fill)?);
            dc.DrawRoundedRectangle(&rim_rect, &brush(dc, self.rim)?, 1.0, None);
        }

        let format = gfx.format(style::UI_FONT, style::FIND_TEXT_SIZE, DWRITE_FONT_WEIGHT_NORMAL)?;
        unsafe {
            format.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_CENTER)?;
            format.SetWordWrapping(DWRITE_WORD_WRAPPING_NO_WRAP)?;
        }
        let measure = |s: &str| -> Result<f32> {
            let layout = gfx.layout(s, &format, style::FIND_W * 4.0, style::FIND_H)?;
            let mut m = DWRITE_TEXT_METRICS::default();
            unsafe { layout.GetMetrics(&mut m)? };
            Ok(m.widthIncludingTrailingWhitespace)
        };
        let query = &self.field.text;
        let caret_x = measure(&query[..self.field.caret])?;
        let laid_out =
            if query.is_empty() { None } else { Some(gfx.layout(query, &format, style::FIND_W * 4.0, style::FIND_H)?) };
        // A long query scrolls left so the caret stays inside the field.
        let shift = (caret_x - (field.right - field.left) + style::FIND_CARET_W).max(0.0);
        let origin = field.left - shift;
        *self.drawn.borrow_mut() = laid_out.map(|layout| QueryLayout { layout, origin });
        unsafe { dc.PushAxisAlignedClip(&field, D2D1_ANTIALIAS_MODE_PER_PRIMITIVE) };
        // Whatever fails inside the clip, the clip is popped before the error leaves.
        let drawn = (|| -> Result<()> {
            if query.is_empty() {
                text(dc, "Find", &format, field, style::TEXT_DIM)?;
            } else {
                let width = measure(query)?;
                if self.field.all {
                    let selected = rect(origin, area.top + CARET_INSET, origin + width, area.bottom - CARET_INSET);
                    unsafe { dc.FillRectangle(&selected, &brush(dc, style::accent_alpha(style::FIND_CURRENT_ALPHA))?) };
                }
                text(dc, query, &format, rect(origin, field.top, origin + width + 1.0, field.bottom), style::TEXT)?;
            }
            if !self.field.all {
                let x = origin + caret_x;
                let caret = rect(x, area.top + CARET_INSET, x + style::FIND_CARET_W, area.bottom - CARET_INSET);
                unsafe { dc.FillRectangle(&caret, &brush(dc, style::TEXT)?) };
            }
            Ok(())
        })();
        unsafe { dc.PopAxisAlignedClip() };
        drawn?;

        let count = gfx.format(style::UI_FONT, style::SMALL_SIZE, DWRITE_FONT_WEIGHT_NORMAL)?;
        unsafe {
            count.SetTextAlignment(DWRITE_TEXT_ALIGNMENT_TRAILING)?;
            count.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_CENTER)?;
        }
        text(dc, &self.label(), &count, count_rect, style::TEXT_DIM)?;
        self.draw_arrows(gfx, dc, previous, next)
    }

    /// The previous and next arrows: in the disabled ink (`TEXT_DISABLED`, as the title row's disabled buttons) when
    /// there is nothing to step to.
    fn draw_arrows(&self, gfx: &Gfx, dc: &ID2D1DeviceContext, previous: D2D_RECT_F, next: D2D_RECT_F) -> Result<()> {
        let glyphs = gfx.format(style::ICON_FONT, style::FIND_ARROW_GLYPH_SIZE, DWRITE_FONT_WEIGHT_NORMAL)?;
        unsafe {
            glyphs.SetTextAlignment(DWRITE_TEXT_ALIGNMENT_CENTER)?;
            glyphs.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_CENTER)?;
        }
        let enabled = self.can_step();
        for (forward, area, glyph) in [(false, previous, style::FIND_PREVIOUS_GLYPH), (true, next, style::FIND_NEXT_GLYPH)] {
            let shade = match (enabled, self.pressed == Some(forward), self.hot == Some(forward)) {
                (false, _, _) => None,
                (true, true, true) => Some(style::FIND_ARROW_PRESS_ALPHA),
                (true, _, true) => Some(style::FIND_ARROW_HOVER_ALPHA),
                _ => None,
            };
            if let Some(alpha) = shade {
                let button =
                    D2D1_ROUNDED_RECT { rect: area, radiusX: style::FIND_ARROW_RADIUS, radiusY: style::FIND_ARROW_RADIUS };
                let white = D2D1_COLOR_F { r: 1.0, g: 1.0, b: 1.0, a: alpha };
                unsafe { dc.FillRoundedRectangle(&button, &brush(dc, white)?) };
            }
            text(dc, glyph, &glyphs, area, if enabled { style::TEXT } else { style::TEXT_DISABLED })?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn found(query: &str, text: &str) -> Vec<(u32, u32)> {
        let lines = Lines::new(text.to_owned());
        let mut search = Search::new(query, lines.len());
        search.advance(&lines, Instant::now() + crate::style::UNHURRIED);
        assert!(search.done());
        search.matches.iter().map(|m| (m.line, m.col)).collect()
    }

    #[test]
    fn matching_ignores_case_in_ascii_and_beyond() {
        assert_eq!(found("fn", "Fn main() { FN fn }"), [(0, 0), (0, 12), (0, 15)]);
        assert_eq!(found("STRASSE", "Strasse\nstrasse"), [(0, 0), (1, 0)]);
        // Non-ASCII text folds too, and columns count characters, not bytes.
        assert_eq!(found("ÉCOLE", "l'école, l'École"), [(0, 2), (0, 11)]);
        assert_eq!(found("日本", "あ日本語 日本"), [(0, 1), (0, 5)]);
        // An ASCII query still finds its letters in a line that has non-ASCII text.
        assert_eq!(found("ab", "é AB é ab"), [(0, 2), (0, 7)]);
        // 'İ' lowercases to two characters; folding keeps one character per character.
        assert_eq!(found("i", "İ"), [(0, 0)]);
    }

    #[test]
    fn matches_do_not_overlap_and_stay_on_their_line() {
        assert_eq!(found("aa", "aaaaa"), [(0, 0), (0, 2)]);
        assert_eq!(found("ab", "xa\nbx"), []);
        assert_eq!(found("x", "x\r\nx\n\nx"), [(0, 0), (1, 0), (3, 0)]);
        assert_eq!(found("", "text"), []);
        assert_eq!(found("longer than the line", "short"), []);
        assert_eq!(found("a b", "a b a  b"), [(0, 0)]);
    }

    #[test]
    fn a_search_in_slices_matches_one_pass() {
        let text: String = (0..1000).map(|i| format!("line {i} needle\n")).collect();
        let lines = Lines::new(text);
        let mut whole = Search::new("NEEDLE", lines.len());
        whole.advance(&lines, Instant::now() + crate::style::UNHURRIED);
        let mut sliced = Search::new("NEEDLE", lines.len());
        // An expired deadline still searches a clock-check's worth of lines, so the search advances in slices.
        let mut calls = 0;
        while !sliced.done() {
            sliced.advance(&lines, Instant::now());
            calls += 1;
            assert!(calls < 10_000);
        }
        assert_eq!(whole.matches, sliced.matches);
        assert_eq!(whole.matches.len(), 1000);
    }

    #[test]
    fn a_runaway_query_stops_at_the_match_cap() {
        let lines = Lines::new("e".repeat(MAX_MATCHES + 10) + "\n" + &"e\n".repeat(10));
        let mut search = Search::new("e", lines.len());
        search.advance(&lines, Instant::now() + crate::style::UNHURRIED);
        assert_eq!(search.matches.len(), MAX_MATCHES);
        assert!(search.capped && search.done());
    }

    #[test]
    fn long_queries_are_cut_to_the_limit() {
        let long = "a".repeat(MAX_QUERY_CHARS + 50);
        let lines = Lines::new("a".repeat(MAX_QUERY_CHARS + 50));
        let mut search = Search::new(&long, lines.len());
        search.advance(&lines, Instant::now() + crate::style::UNHURRIED);
        assert_eq!(search.matches.len(), 1);
        assert_eq!(search.matches[0].len as usize, MAX_QUERY_CHARS);
    }

    fn at(line: u32, col: u32) -> Match {
        Match { line, col, len: 1 }
    }

    #[test]
    fn the_first_match_after_the_view_wraps_to_the_top() {
        let matches = [at(1, 0), at(1, 5), at(4, 2)];
        assert_eq!(first_from(&matches, 0, 0), Some(0));
        assert_eq!(first_from(&matches, 1, 0), Some(0));
        assert_eq!(first_from(&matches, 1, 1), Some(1));
        assert_eq!(first_from(&matches, 2, 0), Some(2));
        assert_eq!(first_from(&matches, 4, 3), Some(0), "nothing after: wraps to the first");
        assert_eq!(first_from(&[], 0, 0), None);
    }

    #[test]
    fn next_and_previous_wrap_around() {
        assert_eq!(step(0, 3, true), 1);
        assert_eq!(step(2, 3, true), 0);
        assert_eq!(step(0, 3, false), 2);
        assert_eq!(step(1, 3, false), 0);
        assert_eq!(step(0, 1, true), 0);
        assert_eq!(step(0, 1, false), 0);
    }

    #[test]
    fn the_arrows_sit_right_of_the_count_and_a_click_steps_only_on_its_own_arrow() {
        let size = Size { w: 800.0, h: 600.0 };
        let p = parts(size);
        assert!(p.field.right <= p.count.left && p.count.right <= p.previous.left && p.previous.right <= p.next.left);
        assert!(p.next.right < p.area.right && p.previous.left > p.area.left);
        let mid = |r: D2D_RECT_F| ((r.left + r.right) / 2.0, (r.top + r.bottom) / 2.0);
        let (nx, ny) = mid(p.next);
        let (px, py) = mid(p.previous);
        assert_eq!(arrow_at(size, nx, ny), Some(true));
        assert_eq!(arrow_at(size, px, py), Some(false));
        assert_eq!(arrow_at(size, mid(p.field).0, ny), None);

        let lines = Lines::new("a\nb a\n".to_owned());
        let mut find = FindBox::new();
        // No query yet: the arrows are off, and a press on the box is still the box's.
        assert!(find.press(size, nx, ny));
        assert_eq!(find.release(size, nx, ny), None);
        find.type_char('a', &lines);
        assert!(find.press(size, nx, ny));
        assert_eq!(find.release(size, px, py), None, "released on the other arrow");
        find.press(size, px, py);
        assert_eq!(find.release(size, px, py), Some(false));
        assert!(!find.press(size, 0.0, 300.0), "a press on the text is not the box's");

        // Each arrow names itself and its key while the pointer is on it, and nothing else on the box has a tip.
        find.hover(size, Some((nx, ny)));
        assert_eq!(find.tip(size).map(|(_, words)| words), Some("Next match (F3)"));
        find.hover(size, Some((px, py)));
        assert_eq!(find.tip(size), Some(([p.previous.left, p.previous.top, p.previous.right, p.previous.bottom], PREVIOUS_TIP)));
        find.hover(size, Some(mid(p.field)));
        assert_eq!(find.tip(size), None);
    }

    #[test]
    fn a_click_maps_directwrites_utf16_position_to_the_queries_bytes() {
        assert_eq!(byte_at_utf16("abc", 0), 0);
        assert_eq!(byte_at_utf16("abc", 2), 2);
        assert_eq!(byte_at_utf16("abc", 9), 3, "past the end is the end");
        // "é" is two bytes and one unit; "😀" is four bytes and two units.
        assert_eq!(byte_at_utf16("é😀x", 1), 2);
        assert_eq!(byte_at_utf16("é😀x", 3), 6);
    }

    #[test]
    fn the_count_reads_naturally() {
        assert_eq!(label(true, true, false, None, 0), "");
        assert_eq!(label(false, false, false, None, 4), "Searching");
        assert_eq!(label(false, true, false, None, 0), "No matches");
        assert_eq!(label(false, true, false, Some(2), 12), "3 of 12");
        assert_eq!(label(false, true, true, Some(0), MAX_MATCHES), "1 of 50000+");
    }
}
