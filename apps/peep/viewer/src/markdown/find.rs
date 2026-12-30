//! Find (Ctrl+F) in the rendered document: the same box, keys, and search as the text viewer (`crate::find`), over
//! the text a reader sees, one searchable text per heading, paragraph, table cell, and code block (list markers and
//! image notes are skipped). The texts come from the parsed blocks, so a match is found before its block is laid
//! out; stepping to one lays the document out through its block first. Highlights follow wrapped lines through each
//! text's `IDWriteTextLayout::HitTestTextRange`.

use super::layout::{Kind, Laid, code_text, range_boxes};
use super::parse::Block;
use super::{Markdown, Size};
use crate::{
    find::{self, FindBox, Handled, REVEAL_DIVISOR},
    gfx, style,
};
use std::time::Instant;
use windows::{
    Win32::Graphics::{
        Direct2D::ID2D1DeviceContext,
        DirectWrite::{DWRITE_HIT_TEST_METRICS, IDWriteTextLayout},
    },
    core::{BOOL, Result},
};

/// Visual rows one match may cover and still be shaded: a 200-character query (`find::MAX_QUERY_CHARS`) wraps
/// over this many rows only in a column a few characters wide. Past it the match goes unshaded; the count and
/// stepping still reach it.
const MATCH_BOX_LIMIT: usize = 64;

/// The document's searchable texts, in the order `Build` lays them out.
pub(super) struct Texts {
    pub(super) texts: Vec<String>,
    /// The first text of each top-level block, with the text count at the end, so block `i` holds texts
    /// `first[i]..first[i + 1]`.
    pub(super) first: Vec<u32>,
}

impl Texts {
    pub(super) fn of(blocks: &[Block]) -> Texts {
        let mut texts = Vec::new();
        let mut first = Vec::with_capacity(blocks.len() + 1);
        for block in blocks {
            first.push(texts.len() as u32);
            collect(block, &mut texts);
        }
        first.push(texts.len() as u32);
        Texts { texts, first }
    }

    /// The top-level block that holds text `index`.
    fn block_of(&self, index: usize) -> usize {
        self.first.partition_point(|&first| first as usize <= index).saturating_sub(1)
    }
}

/// Appends a block's texts in layout order (`Build::block`): a table's header cells, then each row's cells.
fn collect(block: &Block, out: &mut Vec<String>) {
    match block {
        Block::Heading(_, inl) | Block::Para(inl) | Block::Math(inl) => out.push(inl.text.clone()),
        Block::Code { text, .. } => out.push(code_text(text)),
        Block::Quote(blocks) => blocks.iter().for_each(|b| collect(b, out)),
        Block::List { items, .. } => items.iter().flat_map(|li| &li.blocks).for_each(|b| collect(b, out)),
        Block::Table { head, rows, .. } => {
            out.extend(head.iter().chain(rows.iter().flatten()).map(|cell| cell.text.clone()));
        }
        Block::Rule | Block::Image { .. } => {}
    }
}

/// The character at UTF-16 offset `units` in `text`.
fn col_at(text: &str, units: u32) -> usize {
    let mut seen = 0;
    text.chars()
        .take_while(|c| {
            seen += c.len_utf16() as u32;
            seen <= units
        })
        .count()
}

/// Where the match conversion stands in the current text: its index, and the characters, bytes, and UTF-16 units
/// already walked.
#[derive(Default)]
struct Cursor {
    text: usize,
    chars: usize,
    bytes: usize,
    units: u32,
}

/// The open box, plus each match's UTF-16 range (DirectWrite's positions), converted once as the search finds them.
pub(super) struct Finder {
    pub(super) bar: FindBox,
    units: Vec<(u32, u32)>,
    cursor: Cursor,
}

impl Finder {
    fn new() -> Finder {
        Finder { bar: FindBox::new(), units: Vec::new(), cursor: Cursor::default() }
    }

    /// Converts the matches found since the last call. A new query starts over.
    fn convert(&mut self, texts: &[String]) {
        if self.units.len() > self.bar.search.matches.len() {
            self.units.clear();
            self.cursor = Cursor::default();
        }
        for m in &self.bar.search.matches[self.units.len()..] {
            let (index, col) = (m.line as usize, m.col as usize);
            if self.cursor.text != index || self.cursor.chars > col {
                self.cursor = Cursor { text: index, ..Cursor::default() };
            }
            let text = &texts[index];
            for c in text[self.cursor.bytes..].chars().take(col - self.cursor.chars) {
                self.cursor.bytes += c.len_utf8();
                self.cursor.units += c.len_utf16() as u32;
            }
            self.cursor.chars = col;
            let len = text[self.cursor.bytes..].chars().take(m.len as usize).map(|c| c.len_utf16() as u32).sum();
            self.units.push((self.cursor.units, len));
        }
    }

    /// The query changed (or may have): its matches are converted again from the start.
    fn restarted(&mut self) {
        if self.bar.pick_start {
            self.units.clear();
            self.cursor = Cursor::default();
        }
    }

    /// Shades text `piece`'s matches on its `layout`, drawn with its origin at (`x`, `y`).
    pub(super) fn shade(&self, dc: &ID2D1DeviceContext, piece: u32, layout: &IDWriteTextLayout, x: f32, y: f32) -> Result<()> {
        let matches = &self.bar.search.matches;
        let first = matches.partition_point(|m| m.line < piece);
        let count = matches[first..].iter().take_while(|m| m.line == piece).count();
        for index in first..first + count {
            let Some(&(start, len)) = self.units.get(index) else { break };
            let alpha = if self.bar.current == Some(index) { style::FIND_CURRENT_ALPHA } else { style::FIND_MATCH_ALPHA };
            let brush = gfx::brush(dc, style::accent_alpha(alpha))?;
            let boxes =
                range_boxes::<MATCH_BOX_LIMIT>(|hits, n| unsafe { layout.HitTestTextRange(start, len, x, y, Some(hits), n) });
            for area in boxes {
                unsafe { dc.FillRectangle(&area, &brush) };
            }
        }
        Ok(())
    }
}

/// The laid-out text item for searchable text `piece`: its layout and origin, in document coordinates.
fn item_of(laid: &Laid, piece: u32) -> Option<(IDWriteTextLayout, f32, f32)> {
    laid.items.iter().find_map(|item| match &item.kind {
        Kind::Text { layout, x, y, piece: Some(p), .. } if *p == piece => Some((layout.clone(), *x, *y)),
        _ => None,
    })
}

impl Markdown {
    /// Ctrl+F: opens the box, or selects its query when it is already open.
    fn open_find(&mut self) {
        match self.find.as_mut() {
            Some(find) => find.bar.field.select_all(),
            None => self.find = Some(Finder::new()),
        }
    }

    pub(super) fn find_key(&mut self, key: crate::Key, size: Size) -> Option<bool> {
        if key.ctrl && key.vk == windows::Win32::UI::Input::KeyboardAndMouse::VK_F.0 {
            self.open_find();
            return Some(true);
        }
        let find = self.find.as_mut()?;
        let handled = find.bar.handle_key(key, self.texts.texts.as_slice());
        find.restarted();
        match handled {
            Handled::Unused => None,
            Handled::Close => {
                self.find = None;
                Some(true)
            }
            Handled::Used(redraw) => Some(redraw),
            Handled::Step(forward) => {
                self.step_match(forward, size);
                Some(true)
            }
        }
    }

    pub(super) fn find_char(&mut self, ch: char) -> Option<bool> {
        let find = self.find.as_mut()?;
        let typed = find.bar.type_char(ch, self.texts.texts.as_slice());
        find.restarted();
        Some(typed)
    }

    /// Searches on if the last slice did not finish, then goes to the first match once the search has. Every frame
    /// calls it, after laying out what it shows.
    pub(super) fn work_find(&mut self, size: Size) {
        let Some(find) = self.find.as_mut() else { return };
        if !find.bar.search.done() {
            find.bar.search.advance(self.texts.texts.as_slice(), Instant::now() + find::SLICE);
        }
        find.convert(&self.texts.texts);
        self.settle_find(size);
    }

    pub(super) fn searching(&self) -> bool {
        self.find.as_ref().is_some_and(|f| !f.bar.search.done() || f.bar.pick_start)
    }

    /// The searchable text and character at the top of the view: the first text whose item reaches below the
    /// view's top, at the character the top crosses. Past the last text, the text count (which wraps to the first).
    fn view_start(&self) -> (usize, usize) {
        let end = (self.texts.texts.len(), 0);
        let laid = self.laid.borrow();
        let Some((_, Ok(laid))) = laid.as_ref() else { return end };
        let top = self.top - self.pad();
        let hit = laid
            .items
            .iter()
            .filter(|item| item.bottom > top)
            .filter_map(|item| match &item.kind {
                Kind::Text { layout, y, piece: Some(p), .. } => Some((*p, layout, *y)),
                _ => None,
            })
            .min_by_key(|(p, ..)| *p);
        let Some((piece, layout, y)) = hit else { return end };
        if y >= top {
            return (piece as usize, 0);
        }
        let (mut trailing, mut inside, mut metrics) = (BOOL::default(), BOOL::default(), DWRITE_HIT_TEST_METRICS::default());
        let position = unsafe { layout.HitTestPoint(0.0, top - y, &mut trailing, &mut inside, &mut metrics) }
            .map_or(0, |()| metrics.textPosition);
        (piece as usize, col_at(&self.texts.texts[piece as usize], position))
    }

    /// After a new query's search is done, makes the first match at or after the top of the view the current one.
    fn settle_find(&mut self, size: Size) {
        let (text, col) = self.view_start();
        let Some(find) = self.find.as_mut() else { return };
        if !find.bar.pick_start || !find.bar.search.done() {
            return;
        }
        find.bar.pick_start = false;
        find.bar.current = find::first_from(&find.bar.search.matches, text, col);
        if let Some(index) = find.bar.current {
            self.reveal(index, size);
        }
    }

    /// Enter, F3 (forward) and Shift+Enter, Shift+F3 (backward): the next match, wrapping around the document.
    pub(super) fn step_match(&mut self, forward: bool, size: Size) {
        self.settle_find(size);
        let Some(find) = self.find.as_mut() else { return };
        let count = find.bar.search.matches.len();
        if !find.bar.search.done() || count == 0 {
            return;
        }
        let next = find.bar.current.map_or(0, |current| find::step(current, count, forward));
        find.bar.current = Some(next);
        self.reveal(next, size);
    }

    /// Lays the document out through top-level block `block` at this width, a block at a time.
    fn lay_through(&self, col_w: f32, block: usize) -> Result<()> {
        // Reaching nowhere: only makes sure the layout is for this width.
        self.extend(col_w, 0.0, None)?;
        loop {
            let height = match self.laid.borrow().as_ref() {
                Some((_, Ok(laid))) if laid.next <= block && laid.next < self.blocks.len() => laid.height,
                _ => return Ok(()),
            };
            // Just past the end lays exactly one more block.
            self.extend(col_w, height + 1.0, None)?;
        }
    }

    /// Where match `index` starts in the laid-out document: the top and bottom of its first row, None when its
    /// text is not laid out (yet).
    fn match_box(&self, index: usize) -> Option<(f32, f32)> {
        let find = self.find.as_ref()?;
        let (found, &(start, len)) = (find.bar.search.matches.get(index)?, find.units.get(index)?);
        let laid = self.laid.borrow();
        let Some((_, Ok(laid))) = laid.as_ref() else { return None };
        let (layout, x, y) = item_of(laid, found.line)?;
        let boxes = range_boxes::<MATCH_BOX_LIMIT>(|hits, n| unsafe { layout.HitTestTextRange(start, len, x, y, Some(hits), n) });
        boxes.first().map(|b| (b.top, b.bottom))
    }

    /// Scrolls so match `index` is in view, leaving it alone if it already is. Its block is laid out first.
    fn reveal(&mut self, index: usize, size: Size) {
        let Some(find) = self.find.as_mut() else { return };
        find.convert(&self.texts.texts);
        let Some(found) = find.bar.search.matches.get(index).copied() else { return };
        if self.lay_through(self.col_w(size.w), self.texts.block_of(found.line as usize)).is_err() {
            return;
        }
        let Some((top, bottom)) = self.match_box(index) else { return };
        // The document's `top` DIPs down shows at `top + pad - self.top` in the view.
        let (shown_top, shown_bottom) = (top + self.pad() - self.top, bottom + self.pad() - self.top);
        if shown_top < 0.0 || shown_bottom > size.h {
            self.scroll_to(top + self.pad() - size.h / REVEAL_DIVISOR as f32, size);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::parse::parse;
    use super::*;
    use crate::find::{Match, Search};

    /// UTF-16 offset of character `col` in `text`.
    fn units_before(text: &str, col: usize) -> u32 {
        text.chars().take(col).map(|c| c.len_utf16() as u32).sum()
    }

    fn texts(src: &str) -> Texts {
        Texts::of(&parse(src).blocks)
    }

    fn found(query: &str, texts: &Texts) -> Vec<Match> {
        let mut search = Search::new(query, texts.texts.len());
        search.advance(texts.texts.as_slice(), Instant::now() + crate::style::UNHURRIED);
        assert!(search.done());
        search.matches
    }

    const DOC: &str = "# Needle heading\n\nA paragraph with **a needle** in it.\n\n- first item\n- [ ] a needle task\n  \
                       1. nested needle\n\n| name | value |\n|---|---|\n| needle cell | x |\n| y | NEEDLE |\n\n> quoted \
                       needle\n\n```rust\nfn main() {\n\tlet needle = 1;\n}\n```\n\n---\n\n![needle](missing.png)\n";

    #[test]
    fn texts_are_what_the_reader_sees_in_layout_order() {
        let t = texts(DOC);
        assert_eq!(
            t.texts,
            [
                "Needle heading",
                "A paragraph with a needle in it.",
                "first item",
                "a needle task",
                "nested needle",
                "name",
                "value",
                "needle cell",
                "x",
                "y",
                "NEEDLE",
                "quoted needle",
                "fn main() {\n    let needle = 1;\n}",
            ]
        );
        // Heading, paragraph, list, table, quote, code, rule, image: the rule and the image hold no text.
        assert_eq!(t.first, [0, 1, 2, 5, 11, 12, 13, 13, 13]);
        assert_eq!(t.block_of(0), 0);
        assert_eq!(t.block_of(4), 2);
        assert_eq!(t.block_of(10), 3);
        assert_eq!(t.block_of(12), 5);
    }

    #[test]
    fn matching_spans_headings_lists_cells_and_code_and_ignores_case() {
        let t = texts(DOC);
        let at: Vec<(u32, u32)> = found("needle", &t).iter().map(|m| (m.line, m.col)).collect();
        assert_eq!(at, [(0, 0), (1, 19), (3, 2), (4, 7), (7, 0), (10, 0), (11, 7), (12, 20)]);
        // The image's alt text is not shown as text, and Markdown syntax is not searched.
        assert!(found("**", &t).is_empty());
        assert!(found("missing.png", &t).is_empty());
    }

    #[test]
    fn stepping_goes_in_reading_order_and_wraps() {
        let t = texts(DOC);
        let matches = found("needle", &t);
        // From the top of the document, the heading's match is first.
        let mut current = find::first_from(&matches, 0, 0).unwrap();
        let mut order = vec![matches[current].line];
        for _ in 0..matches.len() {
            current = find::step(current, matches.len(), true);
            order.push(matches[current].line);
        }
        assert_eq!(order, [0, 1, 3, 4, 7, 10, 11, 12, 0]);
        assert_eq!(matches[find::step(0, matches.len(), false)].line, 12, "back from the first wraps to the code");
        // From the middle of the paragraph (past its match), the next is the task item.
        assert_eq!(matches[find::first_from(&matches, 1, 25).unwrap()].line, 3);
    }

    /// A viewer over `src`, without a window: DirectWrite and WIC only, as `Markdown::open` gets them from `Gfx`.
    fn viewer(src: &str) -> Result<Markdown> {
        use windows::Win32::{
            Graphics::{
                DirectWrite::{DWRITE_FACTORY_TYPE_SHARED, DWriteCreateFactory},
                Imaging::CLSID_WICImagingFactory,
            },
            System::Com::{CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx},
        };
        unsafe { CoInitializeEx(None, COINIT_MULTITHREADED).ok()? };
        let dw = unsafe { DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED)? };
        let wic = unsafe { CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER)? };
        Ok(Markdown::new(parse(src).blocks, std::path::PathBuf::new(), dw, wic, Instant::now()))
    }

    /// Filler paragraphs, with "needle" in the ones listed.
    fn long_doc(count: usize, needles: &[usize]) -> String {
        (0..count)
            .map(
                |i| {
                    if needles.contains(&i) {
                        format!("Paragraph {i} has the needle.\n\n")
                    } else {
                        format!("Paragraph {i}.\n\n")
                    }
                },
            )
            .collect()
    }

    const SIZE: Size = Size { w: 800.0, h: 600.0 };

    /// What `PreviewCard::open_find_with` does for Scout's content rows: Ctrl+F, then the phrase a character at a time.
    fn open_find_with(md: &mut Markdown, phrase: &str) {
        use crate::Content;
        let ctrl_f =
            crate::Key { vk: windows::Win32::UI::Input::KeyboardAndMouse::VK_F.0, ctrl: true, shift: false, repeat: false };
        assert_eq!(md.handle_key(ctrl_f, SIZE), Some(true));
        for ch in phrase.chars() {
            assert_eq!(md.type_char(ch, SIZE), Some(true));
        }
    }

    fn in_view(md: &Markdown, index: usize) -> bool {
        let (top, bottom) = md.match_box(index).expect("the match is laid out");
        top + md.pad() >= md.top && bottom + md.pad() <= md.top + SIZE.h
    }

    fn enter(md: &mut Markdown, shift: bool) {
        use crate::Content;
        let enter =
            crate::Key { vk: windows::Win32::UI::Input::KeyboardAndMouse::VK_RETURN.0, ctrl: false, shift, repeat: false };
        assert_eq!(md.handle_key(enter, SIZE), Some(true));
    }

    #[test]
    fn the_hand_off_opens_at_a_match_whose_block_was_not_laid_out() -> Result<()> {
        use crate::Content;
        let mut md = viewer(&long_doc(400, &[300]))?;
        md.fit(SIZE, 1.0);
        let laid = |md: &Markdown| md.laid.borrow().as_ref().unwrap().1.as_ref().unwrap().next;
        assert!(laid(&md) < 300, "only the first screen is laid out");
        open_find_with(&mut md, "NEEDLE");
        // The next frame settles on the match, laying out through its block and scrolling to it.
        assert!(md.begin_frame(SIZE));
        let find = md.find.as_ref().unwrap();
        assert_eq!((find.bar.current, find.bar.label().as_str()), (Some(0), "1 of 1"));
        assert!(laid(&md) > 300 && md.top > 0.0);
        assert!(in_view(&md, 0));
        assert!(!md.searching());
        Ok(())
    }

    #[test]
    fn enter_steps_through_the_document_and_wraps_and_typing_starts_from_the_view() -> Result<()> {
        use crate::Content;
        let mut md = viewer(&long_doc(400, &[2, 150, 390]))?;
        md.fit(SIZE, 1.0);
        open_find_with(&mut md, "needle");
        assert!(md.begin_frame(SIZE));
        let current = |md: &Markdown| md.find.as_ref().unwrap().bar.current;
        assert_eq!((current(&md), md.top), (Some(0), 0.0), "the first match is on the first screen: no scroll");
        for expected in [1, 2, 0, 1] {
            enter(&mut md, false);
            assert_eq!(current(&md), Some(expected));
            assert!(in_view(&md, expected));
        }
        enter(&mut md, true);
        assert_eq!(current(&md), Some(0));
        assert!(in_view(&md, 0));
        // Esc closes the box first; then, scrolled just past the second match, a new query lands on the third.
        enter(&mut md, false);
        let second = md.match_box(1).unwrap();
        let esc =
            crate::Key { vk: windows::Win32::UI::Input::KeyboardAndMouse::VK_ESCAPE.0, ctrl: false, shift: false, repeat: false };
        assert_eq!(md.handle_key(esc, SIZE), Some(true));
        assert!(md.find.is_none() && md.handle_key(esc, SIZE).is_none());
        md.scroll_to(second.1 + md.pad() + 1.0, SIZE);
        open_find_with(&mut md, "needle");
        assert!(md.begin_frame(SIZE));
        assert_eq!(current(&md), Some(2));
        assert!(in_view(&md, 2));
        Ok(())
    }

    #[test]
    fn every_searchable_text_is_laid_out_once_in_order() -> Result<()> {
        let md = viewer(DOC)?;
        md.extend(md.col_w(SIZE.w), f32::INFINITY, None)?;
        let laid = md.laid.borrow();
        let laid = laid.as_ref().unwrap().1.as_ref().unwrap();
        let pieces: Vec<u32> = laid
            .items
            .iter()
            .filter_map(|item| match item.kind {
                Kind::Text { piece, .. } => piece,
                _ => None,
            })
            .collect();
        assert_eq!(pieces, (0..md.texts.texts.len() as u32).collect::<Vec<_>>());
        Ok(())
    }

    #[test]
    fn utf16_positions_follow_the_text() {
        assert_eq!(units_before("a😀b", 2), 3);
        assert_eq!(col_at("a😀b", 3), 2);
        assert_eq!(col_at("a😀b", 0), 0);
        let mut finder = Finder::new();
        let lines = vec!["😀 needle 😀 needle".to_string()];
        finder.bar.type_char('n', lines.as_slice());
        for ch in "eedle".chars() {
            finder.bar.type_char(ch, lines.as_slice());
        }
        finder.convert(&lines);
        assert_eq!(finder.units, [(units_before(&lines[0], 2), 6), (units_before(&lines[0], 11), 6)]);
    }
}
