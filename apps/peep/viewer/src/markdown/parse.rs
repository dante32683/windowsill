//! Markdown syntax and the document model, independent of Windows layout.

use crate::text::Hint;
use crate::text::warm::{Sample, WARM_LINES};
use pulldown_cmark::{Alignment, CodeBlockKind, Event, Options, Parser, Tag, TagEnd};

pub(super) const BOLD: u8 = 1;
pub(super) const ITALIC: u8 = 2;
pub(super) const STRIKE: u8 = 4;
pub(super) const CODE: u8 = 8;
pub(super) const LINK: u8 = 16;
/// TeX math, converted to Unicode text (`tex.rs`) and set in the math font.
pub(super) const MATH: u8 = 32;

/// A run of inline text with styled ranges, counted in UTF-16 units as DirectWrite counts them.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct Inline {
    pub(super) text: String,
    pub(super) len: u32,
    pub(super) spans: Vec<(u32, u32, u8)>,
}

impl Inline {
    pub(super) fn push(&mut self, s: &str) {
        self.text.push_str(s);
        self.len += s.encode_utf16().count() as u32;
    }

    /// Drops trailing whitespace, such as the line break's space before display math, and spans' ends with it.
    fn trim_end(&mut self) {
        let kept = self.text.trim_end().len();
        let cut = self.text[kept..].encode_utf16().count() as u32;
        self.text.truncate(kept);
        self.len -= cut;
        let len = self.len;
        self.spans.retain_mut(|span| {
            span.1 = span.1.min(len);
            span.0 < span.1
        });
    }
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Li {
    pub(super) task: Option<bool>,
    pub(super) blocks: Vec<Block>,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Block {
    Heading(u8, Inline),
    Para(Inline),
    Code {
        lang: String,
        text: String,
    },
    Quote(Vec<Block>),
    List {
        start: Option<u64>,
        items: Vec<Li>,
    },
    Table {
        aligns: Vec<Alignment>,
        head: Vec<Inline>,
        rows: Vec<Vec<Inline>>,
    },
    Rule,
    Image {
        url: String,
        alt: String,
    },
    /// Display math (`$$...$$`), centered on its own lines; the inline is all `MATH`.
    Math(Inline),
}

/// Most containers (quotes, lists, and list items) that may be open at once. Real documents stay far below it.
/// Layout and `code_samples` recurse once per level, and dropping the tree does too, so the cap keeps all three
/// within a small stack; pulldown-cmark itself keeps its tree on the heap, so deep input only costs us here.
pub(super) const MAX_NESTING: usize = 32;

// Layout yields only between top-level blocks. Bound breadth too, so one list or table cannot retain millions
// of DirectWrite layouts before the next deadline check. These are per-document budgets, shared by containers.
// Lists need a marker and content layout per item; tables measure each cell and then lay it out again.
const MAX_LIST_ITEMS: usize = 1_000;
const MAX_TABLE_CELLS: usize = 1_400;
// Includes nested blocks and their containers, not just the root vector. This also bounds quoted documents.
const MAX_BLOCKS: usize = 1_200;
// Release measurements and method, on a desktop PC: budget_bench.rs and apps/peep/docs/markdown-budgets.md.
// Conservative per-layout charges share a 28 MiB allowance, so mixed shapes cannot add their full caps together.
const MAX_LAYOUT_BYTES: usize = 28 * 1024 * 1024;
const BLOCK_LAYOUT_BYTES: usize = 22 * 1024;
const CELL_LAYOUT_BYTES: usize = 20 * 1024;
const MARKER_LAYOUT_BYTES: usize = 2 * 1024;
// The charges above leave out the text's length. Layout can't yield inside one top-level block, and on a laptop
// (budget_bench.rs, `opening_measure`) it took 0.2 ms per thousand UTF-16 units and kept 32 to 40 bytes per unit: a
// block at its cap costs about 0.1 s before the card can show, and a document at its cap about 40 MiB.
const MAX_BLOCK_UNITS: usize = 512 * 1024;
const MAX_TEXT_UNITS: usize = 1024 * 1024;
// DirectWrite's cost per styled run grows with the runs already in that layout: 4,000 took up to 98 ms, 16,000 a
// second. `RUN_UNITS` is what a run counts for in its top-level block, so many such paragraphs can't share one.
const MAX_LAYOUT_RUNS: usize = 4_000;
const RUN_UNITS: usize = 64;

enum Cont {
    Quote(Vec<Block>),
    List { start: Option<u64>, items: Vec<Li> },
    Item(Li),
}

#[derive(Default)]
struct TableB {
    aligns: Vec<Alignment>,
    head: Vec<Inline>,
    rows: Vec<Vec<Inline>>,
    row: Vec<Inline>,
}

#[derive(Default)]
struct Parse {
    root: Vec<Block>,
    stack: Vec<Cont>,
    /// Containers opened past `MAX_NESTING`, not on `stack`: their content joins the deepest allowed one as
    /// plain blocks, and their end events only count this down.
    flattened: usize,
    /// Container starts rejected at the cut; their synthetic ends must not pop retained parents.
    skipped: usize,
    skipped_cell: bool,
    cur: Inline,
    styles: Vec<(u8, u32)>,
    heading: Option<u8>,
    code: Option<(String, String)>,
    image: Option<(String, String)>,
    table: Option<TableB>,
    blocks: usize,
    layout_bytes: usize,
    list_items: usize,
    table_cells: usize,
    /// Text and styled runs retained in the top-level block being read, and text in the document, in UTF-16 units.
    block_units: usize,
    text_units: usize,
    /// A budget ran out: nothing more is kept.
    limited: bool,
    /// The text ran out inside a block: its first part is still kept, and reading stops.
    text_full: bool,
}

impl Parse {
    fn push(&mut self, b: Block) {
        if !self.reserve_block() || !self.reserve_layout(BLOCK_LAYOUT_BYTES) {
            return;
        }
        // Flattening an item at the depth cap can create one implicit item in an otherwise empty list.
        if matches!(self.stack.last(), Some(Cont::List { items, .. }) if items.is_empty()) {
            if self.list_items >= MAX_LIST_ITEMS {
                self.limited = true;
                return;
            }
            if !self.reserve_layout(MARKER_LAYOUT_BYTES) {
                return;
            }
            self.list_items += 1;
        }
        self.append(b);
    }

    fn reserve_block(&mut self) -> bool {
        if self.limited || self.blocks >= MAX_BLOCKS {
            self.limited = true;
            return false;
        }
        self.blocks += 1;
        true
    }

    fn reserve_layout(&mut self, bytes: usize) -> bool {
        if bytes > MAX_LAYOUT_BYTES.saturating_sub(self.layout_bytes) {
            self.limited = true;
            return false;
        }
        self.layout_bytes += bytes;
        true
    }

    // Containers reserve their block on entry, so closing them cannot lose retained children at the cap.
    fn append(&mut self, b: Block) {
        match self.stack.last_mut() {
            Some(Cont::Quote(v)) => v.push(b),
            Some(Cont::Item(li)) => li.blocks.push(b),
            // A flattened item's content, when the cap left a list on top: it joins the list's last item.
            Some(Cont::List { items, .. }) => match items.last_mut() {
                Some(li) => li.blocks.push(b),
                None => items.push(Li { task: None, blocks: vec![b] }),
            },
            None => {
                self.root.push(b);
                self.block_units = 0;
            }
        }
    }

    /// The part of `s` that the text budgets still have room for, charged to them.
    fn take<'a>(&mut self, s: &'a str) -> &'a str {
        let left = (MAX_BLOCK_UNITS.saturating_sub(self.block_units)).min(MAX_TEXT_UNITS.saturating_sub(self.text_units));
        let (mut units, mut end) = (0, 0);
        for c in s.chars() {
            if units + c.len_utf16() > left {
                self.text_full = true;
                break;
            }
            units += c.len_utf16();
            end += c.len_utf8();
        }
        self.block_units += units;
        self.text_units += units;
        &s[..end]
    }

    /// Styles the current text from `start` on.
    fn span(&mut self, start: u32, flag: u8) {
        if self.cur.len > start {
            self.cur.spans.push((start, self.cur.len, flag));
            self.block_units += RUN_UNITS;
            self.text_full |= self.cur.spans.len() >= MAX_LAYOUT_RUNS;
        }
    }

    fn flush(&mut self) {
        if self.cur.text.trim().is_empty() {
            self.cur = Inline::default();
            return;
        }
        let inl = std::mem::take(&mut self.cur);
        match self.heading {
            Some(l) => self.push(Block::Heading(l, inl)),
            None => self.push(Block::Para(inl)),
        }
    }

    /// Opens a container, or flattens it into the current one when the stack is at `MAX_NESTING`.
    fn open_container(&mut self, cont: Cont) {
        self.flush();
        if self.limited {
            self.skipped += 1;
            return;
        }
        if self.stack.len() >= MAX_NESTING {
            self.flattened += 1;
        } else {
            if matches!(cont, Cont::Item(_)) {
                if self.list_items >= MAX_LIST_ITEMS {
                    self.limited = true;
                    self.skipped += 1;
                    return;
                }
                if !self.reserve_layout(MARKER_LAYOUT_BYTES) {
                    self.skipped += 1;
                    return;
                }
                self.list_items += 1;
            }
            if !matches!(cont, Cont::Item(_)) && !self.reserve_block() {
                self.skipped += 1;
                return;
            }
            self.stack.push(cont);
        }
    }

    /// True when this end event closes a flattened container, which has nothing on the stack to pop.
    fn close_flattened(&mut self) -> bool {
        if self.skipped > 0 {
            self.skipped -= 1;
            return true;
        }
        if self.flattened == 0 {
            return false;
        }
        self.flattened -= 1;
        true
    }

    /// Inline math joins the current text in the math font; inside an image's alt text it is plain text.
    fn inline_math(&mut self, tex: &str) {
        let text = super::tex::to_unicode(tex);
        let text = self.take(&text);
        if let Some((_, alt)) = &mut self.image {
            alt.push_str(text);
            return;
        }
        let start = self.cur.len;
        self.cur.push(text);
        self.span(start, MATH);
    }

    /// Display math ends the paragraph it sits in and stands as its own block. In a heading, a table cell, or an
    /// image's alt text, which hold one line, it stays inline.
    fn display_math(&mut self, tex: &str) {
        if self.heading.is_some() || self.table.is_some() || self.image.is_some() {
            self.inline_math(tex);
            return;
        }
        self.cur.trim_end();
        self.flush();
        let mut math = Inline::default();
        math.push(self.take(&super::tex::to_unicode(tex)));
        math.spans.push((0, math.len, MATH));
        self.push(Block::Math(math));
        // Emphasis open around the display carries on into the text after it, which starts a new paragraph.
        for style in &mut self.styles {
            style.1 = 0;
        }
    }

    fn open(&mut self, flag: u8) {
        self.styles.push((flag, self.cur.len));
    }

    fn close(&mut self, flag: u8) {
        if let Some(i) = self.styles.iter().rposition(|s| s.0 == flag) {
            let (_, start) = self.styles.remove(i);
            self.span(start, flag);
        }
    }

    fn event(&mut self, ev: Event) {
        match ev {
            Event::Start(tag) => match tag {
                Tag::Paragraph => {}
                Tag::Heading { level, .. } => {
                    self.flush();
                    self.heading = Some(level as u8);
                }
                Tag::BlockQuote(_) => self.open_container(Cont::Quote(Vec::new())),
                Tag::CodeBlock(kind) => {
                    self.flush();
                    let lang = match kind {
                        CodeBlockKind::Fenced(l) => l.to_string(),
                        CodeBlockKind::Indented => String::new(),
                    };
                    self.code = Some((lang, String::new()));
                }
                Tag::List(start) => self.open_container(Cont::List { start, items: Vec::new() }),
                Tag::Item => self.open_container(Cont::Item(Li { task: None, blocks: Vec::new() })),
                Tag::Table(aligns) => {
                    self.flush();
                    if self.reserve_block() {
                        // Keep the first cells even when a header is wider than the whole document budget.
                        let mut aligns = aligns;
                        aligns.truncate(MAX_TABLE_CELLS.saturating_sub(self.table_cells));
                        self.table = Some(TableB { aligns, ..Default::default() });
                    }
                }
                Tag::TableCell => {
                    if self.table_cells >= MAX_TABLE_CELLS {
                        self.limited = true;
                        self.skipped_cell = true;
                        return;
                    }
                    if !self.reserve_layout(CELL_LAYOUT_BYTES) {
                        self.skipped_cell = true;
                        return;
                    }
                    self.table_cells += 1;
                }
                Tag::Emphasis => self.open(ITALIC),
                Tag::Strong => self.open(BOLD),
                Tag::Strikethrough => self.open(STRIKE),
                Tag::Link { .. } => self.open(LINK),
                Tag::Image { dest_url, .. } => {
                    if self.table.is_none() {
                        self.flush();
                    }
                    self.image = Some((dest_url.to_string(), String::new()));
                }
                _ => {}
            },
            Event::End(end) => match end {
                TagEnd::Paragraph => self.flush(),
                TagEnd::Heading(_) => {
                    self.flush();
                    self.heading = None;
                }
                TagEnd::BlockQuote(_) => {
                    self.flush();
                    if self.close_flattened() {
                        return;
                    }
                    if let Some(Cont::Quote(v)) = self.stack.pop() {
                        self.append(Block::Quote(v));
                    }
                }
                TagEnd::CodeBlock => {
                    if let Some((lang, text)) = self.code.take() {
                        self.push(Block::Code { lang, text });
                    }
                }
                TagEnd::List(_) => {
                    if self.close_flattened() {
                        return;
                    }
                    if let Some(Cont::List { start, items }) = self.stack.pop() {
                        self.append(Block::List { start, items });
                    }
                }
                TagEnd::Item => {
                    self.flush();
                    if self.close_flattened() {
                        return;
                    }
                    if let Some(Cont::Item(li)) = self.stack.pop()
                        && let Some(Cont::List { items, .. }) = self.stack.last_mut()
                    {
                        items.push(li);
                    }
                }
                TagEnd::TableCell => {
                    if std::mem::take(&mut self.skipped_cell) {
                        return;
                    }
                    let cell = std::mem::take(&mut self.cur);
                    if let Some(t) = &mut self.table {
                        t.row.push(cell);
                    }
                }
                TagEnd::TableHead => {
                    if let Some(t) = &mut self.table {
                        t.head = std::mem::take(&mut t.row);
                    }
                }
                TagEnd::TableRow => {
                    if let Some(t) = &mut self.table {
                        let row = std::mem::take(&mut t.row);
                        if !row.is_empty() {
                            t.rows.push(row);
                        }
                    }
                }
                TagEnd::Table => {
                    if let Some(t) = self.table.take() {
                        self.append(Block::Table { aligns: t.aligns, head: t.head, rows: t.rows });
                    }
                }
                TagEnd::Emphasis => self.close(ITALIC),
                TagEnd::Strong => self.close(BOLD),
                TagEnd::Strikethrough => self.close(STRIKE),
                TagEnd::Link => self.close(LINK),
                TagEnd::Image => {
                    if let Some((url, alt)) = self.image.take() {
                        if self.table.is_some() {
                            self.cur.push(&alt);
                        } else {
                            self.push(Block::Image { url, alt });
                        }
                    }
                }
                _ => {}
            },
            Event::Text(t) => {
                let t = self.take(&t);
                if let Some((_, code)) = &mut self.code {
                    code.push_str(t);
                } else if let Some((_, alt)) = &mut self.image {
                    alt.push_str(t);
                } else {
                    self.cur.push(t);
                }
            }
            Event::Code(t) => {
                let t = self.take(&t);
                if let Some((_, alt)) = &mut self.image {
                    alt.push_str(t);
                } else {
                    let start = self.cur.len;
                    self.cur.push(t);
                    self.span(start, CODE);
                }
            }
            Event::InlineMath(t) => self.inline_math(&t),
            Event::DisplayMath(t) => self.display_math(&t),
            Event::SoftBreak => {
                // A paragraph that display math cut starts at the next word, not with this break's space.
                if self.image.is_none() && !self.cur.text.is_empty() {
                    self.cur.push(" ");
                }
            }
            Event::HardBreak => self.cur.push("\n"),
            Event::Rule => {
                self.flush();
                self.push(Block::Rule);
            }
            Event::TaskListMarker(done) => {
                if let Some(Cont::Item(li)) = self.stack.last_mut() {
                    li.task = Some(done);
                }
            }
            _ => {}
        }
    }
}

/// A retained prefix and whether a document budget cut off later content.
pub(crate) struct Parsed {
    pub(super) blocks: Vec<Block>,
    pub(super) cut: bool,
}

/// Stop reading events at the first exhausted budget, then close only the starts already seen.
/// This avoids walking the omitted million-item tail and keeps lists, tables, and quotes well formed.
pub(crate) fn parse(src: &str) -> Parsed {
    // Math follows GitHub's `$...$` and `$$...$$` rules (pulldown-cmark's `ENABLE_MATH`).
    let options = Options::ENABLE_TABLES | Options::ENABLE_STRIKETHROUGH | Options::ENABLE_TASKLISTS | Options::ENABLE_MATH;
    let mut p = Parse::default();
    let mut ends = Vec::new();
    for ev in Parser::new_ext(src, options) {
        match &ev {
            Event::Start(tag) => ends.push(tag.to_end()),
            Event::End(_) => {
                ends.pop();
            }
            _ => {}
        }
        p.event(ev);
        if p.limited || p.text_full {
            break;
        }
    }
    for end in ends.into_iter().rev() {
        p.event(Event::End(end));
    }
    p.flush();
    Parsed { blocks: p.root, cut: p.limited || p.text_full }
}

/// True if any code block has a language, so syntax colors are worth loading.
/// The code to warm the syntax set up with, off the UI thread: for each language that gets colors, its blocks'
/// lines up to `WARM_LINES`, each block its own sample. Empty when no block gets colors, so no set loads.
pub(super) fn code_samples(blocks: &[Block]) -> Vec<Sample> {
    let mut samples = Vec::new();
    let mut lines_per_lang = std::collections::HashMap::new();
    collect_samples(blocks, &mut samples, &mut lines_per_lang);
    samples
}

fn collect_samples(blocks: &[Block], samples: &mut Vec<Sample>, lines_per_lang: &mut std::collections::HashMap<String, usize>) {
    for block in blocks {
        match block {
            Block::Code { lang, text } => {
                let lang = code_lang(lang);
                let hint = Hint::lang(&lang);
                if lang.is_empty() || hint.surely_plain() {
                    continue;
                }
                let used = lines_per_lang.entry(lang).or_insert(0);
                let take = WARM_LINES.saturating_sub(*used);
                let text: String = text.split_inclusive('\n').take(take).collect();
                *used += text.split_inclusive('\n').count();
                samples.push(Sample { hint, text });
            }
            Block::Quote(v) => collect_samples(v, samples, lines_per_lang),
            Block::List { items, .. } => items.iter().for_each(|li| collect_samples(&li.blocks, samples, lines_per_lang)),
            _ => {}
        }
    }
}

/// "rust,ignore" and "rust {.numbered}" are both Rust.
pub(super) fn code_lang(info: &str) -> String {
    info.split([',', ' ', '{', '\t']).next().unwrap_or("").to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(src: &str) -> Vec<Block> {
        super::parse(src).blocks
    }

    /// Container depth: one per quote, list, and list item, the same unit as `MAX_NESTING`.
    fn depth(blocks: &[Block]) -> usize {
        blocks
            .iter()
            .map(|b| match b {
                Block::Quote(v) => 1 + depth(v),
                Block::List { items, .. } => 1 + items.iter().map(|li| 1 + depth(&li.blocks)).max().unwrap_or(0),
                _ => 0,
            })
            .max()
            .unwrap_or(0)
    }

    fn text_of(blocks: &[Block]) -> String {
        blocks
            .iter()
            .map(|b| match b {
                Block::Heading(_, i) | Block::Para(i) => i.text.clone(),
                Block::Quote(v) => text_of(v),
                Block::List { items, .. } => items.iter().map(|li| text_of(&li.blocks)).collect(),
                _ => String::new(),
            })
            .collect()
    }

    #[test]
    fn deep_quotes_are_capped_and_keep_their_text() {
        let blocks = parse(&format!("{} deep text", ">".repeat(1_000)));
        assert!(depth(&blocks) <= MAX_NESTING);
        assert_eq!(text_of(&blocks), "deep text");
        assert!(code_samples(&blocks).is_empty());
    }

    #[test]
    fn code_samples_take_each_languages_first_lines_only() {
        let long = "x = 1\n".repeat(WARM_LINES - 10);
        let doc = format!("```py\n{long}```\n\n> ```python\n> a = 2\n> ```\n\n```py\n{long}```\n\n```rs\nfn f() {{}}\n```\n");
        let samples = code_samples(&parse(&doc));
        let lines = |ext: &str| samples.iter().filter(|s| s.hint.ext == ext).map(|s| s.text.lines().count()).sum::<usize>();
        assert_eq!(lines("py"), WARM_LINES, "a language's blocks share one budget");
        assert_eq!(lines("python"), 1, "a quoted block is sampled too");
        assert_eq!(lines("rs"), 1);
    }

    #[test]
    fn very_deep_quotes_parse_and_drop() {
        let blocks = parse(&format!("{} x", ">".repeat(100_000)));
        assert!(depth(&blocks) <= MAX_NESTING);
    }

    #[test]
    fn deep_lists_are_capped_and_keep_their_text() {
        let mut src = String::new();
        for level in 0..1_000 {
            src.push_str(&" ".repeat(level * 2));
            src.push_str("- item\n");
        }
        let blocks = parse(&src);
        assert!(depth(&blocks) <= MAX_NESTING);
        assert_eq!(text_of(&blocks).matches("item").count(), 1_000);
    }

    #[test]
    fn a_flattened_item_stays_inside_its_list() {
        // 31 quotes and a list fill the stack, so the list's first item is flattened.
        let blocks = parse(&format!("{} - deep", ">".repeat(MAX_NESTING - 1)));
        assert_eq!(blocks.len(), 1);
        assert_eq!(text_of(&blocks), "deep");
        // The item the list gets for the flattened content is one level past the cap, and only ever one.
        assert!(depth(&blocks) <= MAX_NESTING + 1);
    }

    #[test]
    fn content_after_a_flattened_container_returns_to_the_root() {
        let blocks = parse(&format!("{} inner\n\nafter", ">".repeat(100)));
        assert_eq!(text_of(&blocks), "innerafter");
        assert!(matches!(blocks.last(), Some(Block::Para(_))));
    }

    // A huge parse is bounded by `style::UNHURRIED` (a minute): the million-item list took 2.1 s in a debug build alone
    // on a desktop PC (2026-11-23), and a 5 s bound failed in 4 of 6 full runs under load. A quadratic parse takes minutes,
    // so a minute still catches what these tests are for.

    #[test]
    fn million_item_list_below_the_byte_cap_is_cut() {
        let source = "- x\n".repeat(1_000_000);
        assert!(source.len() < crate::markdown::MAX_BYTES);
        let start = std::time::Instant::now();
        let result = super::parse(&source);
        assert!(result.cut);
        assert!(!result.blocks.is_empty());
        assert!(start.elapsed() < crate::style::UNHURRIED);
        let whole = super::parse(&"- x\n".repeat(MAX_LIST_ITEMS));
        assert!(!whole.cut);
        let blocks = whole.blocks;
        assert!(matches!(&blocks[0], Block::List { items, .. } if items.len() == MAX_LIST_ITEMS));
        let over = super::parse(&"- x\n".repeat(MAX_LIST_ITEMS + 1));
        assert!(over.cut);
        assert_eq!(over.blocks, blocks);
    }

    #[test]
    fn empty_items_and_separate_lists_share_the_item_budget() {
        assert!(super::parse(&"-\n".repeat(MAX_LIST_ITEMS + 1)).cut);
        let one_list = format!("{}\nseparator\n\n", "- x\n".repeat(MAX_LIST_ITEMS / 2));
        assert!(!super::parse(&one_list.repeat(2)).cut);
        assert!(super::parse(&format!("{}- extra\n", one_list.repeat(2))).cut);
    }

    #[test]
    fn huge_table_below_the_byte_cap_is_cut() {
        let source = format!("| a | b |\n| - | - |\n{}", "| x | y |\n".repeat(100_000));
        assert!(source.len() < crate::markdown::MAX_BYTES);
        let start = std::time::Instant::now();
        let result = super::parse(&source);
        assert!(result.cut);
        assert!(!result.blocks.is_empty());
        assert!(start.elapsed() < crate::style::UNHURRIED);
        let at_limit = format!("| a | b |\n| - | - |\n{}", "| x | y |\n".repeat(MAX_TABLE_CELLS / 2 - 1));
        let whole = super::parse(&at_limit);
        assert!(!whole.cut);
        let blocks = whole.blocks;
        assert!(matches!(&blocks[0], Block::Table { head, rows, .. }
            if head.len() + rows.iter().map(Vec::len).sum::<usize>() == MAX_TABLE_CELLS));
        let over = super::parse(&format!("{at_limit}| x | y |\n"));
        assert!(over.cut);
        assert_eq!(over.blocks, blocks);
    }

    #[test]
    fn wide_headers_and_separate_tables_share_the_cell_budget() {
        let columns = MAX_TABLE_CELLS + 1;
        let wide = format!("|{}\n|{}\n", "x|".repeat(columns), "-|".repeat(columns));
        assert!(super::parse(&wide).cut);
        let table = format!("| a |\n| - |\n{}\nseparator\n\n", "| x |\n".repeat(MAX_TABLE_CELLS / 2 - 1));
        assert!(!super::parse(&table.repeat(2)).cut);
        assert!(super::parse(&table.repeat(3)).cut);
    }

    #[test]
    fn retained_block_budget_counts_roots_children_and_containers() {
        let whole = super::parse(&"x\n\n".repeat(MAX_BLOCKS));
        assert!(!whole.cut);
        assert_eq!(whole.blocks.len(), MAX_BLOCKS);
        let over = super::parse(&"x\n\n".repeat(MAX_BLOCKS + 1));
        assert!(over.cut);
        assert_eq!(over.blocks, whole.blocks);
        // One quote encloses all these paragraphs, so its own block consumes the final slot.
        let quoted = "> x\n>\n".repeat(MAX_BLOCKS - 1);
        assert!(matches!(&parse(&quoted)[0], Block::Quote(children) if children.len() == MAX_BLOCKS - 1));
        assert!(super::parse(&format!("{quoted}> extra\n")).cut);
    }

    #[test]
    fn cut_closes_retained_parents_and_skips_the_rejected_item() {
        let src = format!("{}- rejected\n\nafter", "- first\n".repeat(MAX_LIST_ITEMS));
        let result = super::parse(&src);
        assert!(result.cut);
        assert_eq!(result.blocks.len(), 1);
        assert!(matches!(&result.blocks[0], Block::List { items, .. }
            if items.len() == MAX_LIST_ITEMS && text_of(&items.last().unwrap().blocks) == "first"));
        let quoted = format!("{}> > rejected", "> x\n>\n".repeat(MAX_BLOCKS - 1));
        let result = super::parse(&quoted);
        assert!(result.cut);
        assert!(matches!(&result.blocks[0], Block::Quote(children) if children.len() == MAX_BLOCKS - 1));
    }

    #[test]
    fn cut_keeps_partial_table_rows_and_headers() {
        for columns in [3, MAX_TABLE_CELLS + 1] {
            let src = format!(
                "|{}\n|{}\n{}",
                "x|".repeat(columns),
                "-|".repeat(columns),
                format!("|{}\n", "y|".repeat(columns)).repeat(MAX_TABLE_CELLS / columns + 1)
            );
            let result = super::parse(&src);
            assert!(result.cut);
            assert!(matches!(&result.blocks[0], Block::Table { aligns, head, rows }
                if aligns.len() == columns.min(MAX_TABLE_CELLS)
                    && head.len() + rows.iter().map(Vec::len).sum::<usize>() == MAX_TABLE_CELLS));
        }
    }

    #[test]
    fn ordinary_task_list_and_sixty_row_table_parse_whole() {
        assert!(!super::parse(&"- [ ] task\n".repeat(300)).cut);
        let table =
            format!("|{}\n|{}\n{}", "heading|".repeat(10), "-|".repeat(10), format!("|{}\n", "value|".repeat(10)).repeat(60));
        assert!(!super::parse(&table).cut);
        assert!(!super::parse(include_str!("../../../../../docs/settings.md")).cut);
    }

    #[test]
    fn inline_math_is_unicode_in_the_math_style() {
        let b = parse("cells $(x, y, z)$, so $6^3 = 216$ cells.");
        let Block::Para(p) = &b[0] else { panic!("{b:?}") };
        assert_eq!(p.text, "cells (x, y, z), so 6³ = 216 cells.");
        let math: Vec<String> = p
            .spans
            .iter()
            .filter(|s| s.2 == MATH)
            .map(|&(s, e, _)| String::from_utf16_lossy(&p.text.encode_utf16().collect::<Vec<_>>()[s as usize..e as usize]))
            .collect();
        assert_eq!(math, ["(x, y, z)", "6³ = 216"]);
    }

    #[test]
    fn display_math_stands_as_its_own_block() {
        let b = parse("the lines:\n$$\\frac{8^3 - 6^3}{2} = 148.$$\nso **all** of them.");
        assert!(matches!(&b[0], Block::Para(p) if p.text == "the lines:"), "{b:?}");
        assert!(matches!(&b[1], Block::Math(m) if m.text == "(8³ − 6³)/2 = 148." && m.spans == [(0, m.len, MATH)]));
        assert!(matches!(&b[2], Block::Para(p) if p.text == "so all of them." && p.spans == [(3, 6, BOLD)]), "{b:?}");
        let own = parse("$$\nx \\le y\n$$");
        assert!(matches!(own.as_slice(), [Block::Math(m)] if m.text == "x ≤ y"), "{own:?}");
    }

    #[test]
    fn display_math_in_a_table_cell_or_heading_stays_inline() {
        let b = parse("# Size $$n^d$$\n\n| a |\n| - |\n| $$x_1$$ |\n");
        assert!(matches!(&b[0], Block::Heading(1, h) if h.text == "Size nᵈ"));
        assert!(matches!(&b[1], Block::Table { rows, .. } if rows[0][0].text == "x₁"));
    }

    #[test]
    fn prices_stay_text() {
        let b = parse("It costs $5 and $10.");
        assert!(matches!(&b[0], Block::Para(p) if p.text == "It costs $5 and $10." && p.spans.is_empty()), "{b:?}");
    }

    /// The text length of the whole document, in UTF-16 units.
    fn units(blocks: &[Block]) -> usize {
        text_of(blocks).encode_utf16().count()
    }

    #[test]
    fn one_long_block_keeps_its_first_part() {
        // Layout can't yield inside a block, so its length is bounded too.
        let words = "word ".repeat(MAX_BLOCK_UNITS / 5 + 100);
        for src in [words.clone(), format!("> {words}"), format!("- {words}"), format!("# {words}")] {
            let result = super::parse(&format!("{src}\n\nafter"));
            assert!(result.cut);
            assert_eq!(result.blocks.len(), 1);
            assert!((MAX_BLOCK_UNITS - 1..=MAX_BLOCK_UNITS).contains(&units(&result.blocks)));
        }
        let code = super::parse(&format!("```\n{}```\n\nafter", "let x = 1;\n".repeat(MAX_BLOCK_UNITS / 11 + 100)));
        assert!(code.cut);
        assert!(matches!(code.blocks.as_slice(), [Block::Code { text, .. }] if text.len() == MAX_BLOCK_UNITS));
        // A character outside the basic plane takes two units and isn't split.
        let wide = super::parse(&format!("x{}", "\u{1F600}".repeat(MAX_BLOCK_UNITS / 2)));
        assert!(wide.cut);
        assert_eq!(units(&wide.blocks), MAX_BLOCK_UNITS - 1);
    }

    #[test]
    fn the_text_budget_is_per_block_then_per_document() {
        let half = "word ".repeat(MAX_BLOCK_UNITS / 10);
        let two = super::parse(&format!("{half}\n\n{half}\n\n{half}"));
        assert!(!two.cut, "three blocks, each under the block cap");
        let many = super::parse(&format!("{half}\n\n").repeat(6));
        assert!(many.cut);
        assert!((MAX_TEXT_UNITS - 8..=MAX_TEXT_UNITS).contains(&units(&many.blocks)));
    }

    #[test]
    fn a_paragraph_holds_a_bounded_number_of_styled_runs() {
        let result = super::parse(&"`code` word ".repeat(MAX_LAYOUT_RUNS * 2));
        assert!(result.cut);
        assert!(matches!(result.blocks.as_slice(), [Block::Para(p)] if p.spans.len() == MAX_LAYOUT_RUNS));
        // Runs spread over a list's items are each in a layout of their own.
        assert!(!super::parse(&"- `a` and **b** and [c](d)\n".repeat(MAX_LIST_ITEMS)).cut);
    }

    #[test]
    fn mixed_documents_share_the_layout_allowance() {
        let table = format!("|{}\n|{}\n{}", "a|".repeat(10), "-|".repeat(10), format!("|{}\n", "x|".repeat(10)).repeat(69));
        let src = format!("{}\n{table}\n{}", "- task\n".repeat(500), "paragraph\n\n".repeat(500));
        let result = super::parse(&src);
        assert!(result.cut);
        // Each individual cap would permit this; the shared estimated layout cost cuts the paragraphs.
        assert!(result.blocks.len() > 2 && result.blocks.len() < 502);
        assert!(matches!(&result.blocks[0], Block::List { items, .. } if items.len() == 500));
        assert!(matches!(&result.blocks[1], Block::Table { rows, .. } if rows.len() == 69));
    }
}
