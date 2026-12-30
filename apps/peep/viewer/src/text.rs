//! Code and plain text: a monospace view with a line-number gutter, soft wrapping, and syntax colors.
//!
//! The file is read up to 4 MB and decoded (UTF-16, UTF-8 even with a few bad bytes, else Windows-1252). Colors come from
//! syntect with bat's syntaxes; that set is slow and large, so it loads on a background thread while the
//! plain text is already on screen, and goes away with the preview. Lines are highlighted lazily, a few
//! hundred at a time as they scroll into view, with parse-state checkpoints so scrolling back is cheap. JSON whose
//! lines run long shows formatted (`json.rs`).

use crate::{
    Click, Content, Gfx, Key, Kind, NavKey, Size, ViewState,
    find::{FindBox, Handled},
    gfx, keys,
    scrollbar::Scrollbar,
    style,
};
use std::{
    cell::{Cell, RefCell},
    collections::HashMap,
    ops::Range,
    path::Path,
    sync::{Arc, Mutex, Weak, mpsc},
    time::{Duration, Instant},
};
use syntect::{
    highlighting::{HighlightIterator, HighlightState, Highlighter, Theme},
    parsing::{ParseState, ScopeStack, SyntaxReference, SyntaxSet},
};
use unicode_width::UnicodeWidthChar;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    VIRTUAL_KEY, VK_0, VK_9, VK_A, VK_DIVIDE, VK_F, VK_NUMPAD0, VK_OEM_1, VK_OEM_3, VK_OEM_4, VK_OEM_8, VK_OEM_102, VK_SPACE,
    VK_Z,
};
use windows::{
    Win32::Graphics::{
        Direct2D::{
            Common::{D2D_RECT_F, D2D1_COLOR_F},
            ID2D1DeviceContext, ID2D1SolidColorBrush,
        },
        DirectWrite::{
            DWRITE_FONT_WEIGHT_NORMAL, DWRITE_PARAGRAPH_ALIGNMENT_NEAR, DWRITE_TEXT_ALIGNMENT_TRAILING, DWRITE_TEXT_METRICS,
            DWRITE_TEXT_RANGE, DWRITE_WORD_WRAPPING_NO_WRAP, IDWriteTextFormat, IDWriteTextLayout,
        },
    },
    core::{Interface, Result},
};

/// Application input cap: 4 MiB per preview bounds decoded text and highlighting work.
pub(crate) const MAX_BYTES: usize = 4 * 1024 * 1024;
/// Files past 20,000 lines are drawn plain to bound syntax state and parsing work.
const HL_MAX_LINES: usize = 20_000;
/// Longer lines are drawn plain, and skipped while parsing, so a minified file can't stall the view.
const HL_MAX_LINE_BYTES: usize = 2_000;
/// Parse state is saved every this many lines.
const CHECKPOINT: usize = 64;
/// Most time one frame spends highlighting before it draws what it has and asks for another frame.
const HL_BUDGET: Duration = Duration::from_millis(25);
// Existing parser cadence checks its deadline every 16 lines to amortize clock reads.
const HL_CLOCK_CHECK_LINES: usize = 16;
const TAB: &str = "    ";
use style::{CLIP_MIN_W, GUTTER_PAD, MIN_GUTTER_DIGITS};
mod links;
mod urls;
#[cfg(test)]
use urls::{URL_CACHE_ROWS, urls};
use urls::{cached_urls, row_links};
mod decode;
mod find_view;
mod json;
pub(crate) use decode::{UTF32_BE_BOM, decode, utf16_without_bom};
#[cfg(test)]
use decode::{UTF32_LE_BOM, Utf16Order};
mod scroll;
pub(crate) mod warm;
/// Clear cached DirectWrite row layouts after this many rows to cap per-preview layout memory.
const ROW_CACHE: usize = 600;

/// Whether a key types a character (Space, digits, letters, the numpad, punctuation), which the find box takes
/// from the character message instead.
pub(crate) fn types_character(vk: u16) -> bool {
    const RANGES: [(VIRTUAL_KEY, VIRTUAL_KEY); 6] =
        [(VK_SPACE, VK_SPACE), (VK_0, VK_9), (VK_A, VK_Z), (VK_NUMPAD0, VK_DIVIDE), (VK_OEM_1, VK_OEM_3), (VK_OEM_4, VK_OEM_8)];
    RANGES.iter().any(|(first, last)| (first.0..=last.0).contains(&vk)) || vk == VK_OEM_102.0
}

struct LinkRow {
    layout: IDWriteTextLayout,
    line: usize,
    y: f32,
    /// DirectWrite UTF-16 range and index into the logical line's URL ranges.
    links: Vec<(DWRITE_TEXT_RANGE, usize)>,
}

/// Tabs become four spaces and control characters become the replacement character.
pub(crate) fn normalize(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '\t' => out.push_str(TAB),
            '\n' | '\r' => out.push(c),
            c if (c as u32) < 0x20 || c == '\u{7F}' => out.push('\u{FFFD}'),
            c => out.push(c),
        }
    }
    out
}

// ---- lines and wrapping ----

/// The decoded text split into lines, with each line's length in characters.
pub(crate) struct Lines {
    text: String,
    /// Byte range of each line, without its line ending.
    ranges: Vec<(u32, u32)>,
    /// Characters in each line.
    chars: Vec<u32>,
    /// Display columns in each line: a wide character (CJK, most emoji) takes two, a combining mark none. Equal to
    /// `chars` for most lines, which wrap by character count; a line where they differ wraps by `Lines::row_starts`.
    widths: Vec<u32>,
    /// For each long line with non-ASCII text, the byte offset of every `MARK_EVERY`th character. Finding a
    /// character otherwise walks the line from its start, which made the rows near the end of a very long
    /// line each cost megabytes.
    marks: HashMap<usize, Vec<u32>>,
}

/// Distance in characters between the byte offsets kept for a long non-ASCII line (`Lines::marks`). A chosen
/// size: a lookup walks at most this many characters, and the table is a few KB per megabyte of text.
const MARK_EVERY: usize = 1024;

impl Lines {
    pub(crate) fn new(text: String) -> Lines {
        let mut ranges = Vec::new();
        let mut start = 0usize;
        let bytes = text.as_bytes();
        let mut i = 0;
        while i < bytes.len() {
            // A line ends at LF, CR LF, or a CR alone (classic Mac files).
            match bytes[i] {
                b'\n' => {
                    ranges.push((start as u32, i as u32));
                    start = i + 1;
                }
                b'\r' => {
                    ranges.push((start as u32, i as u32));
                    if bytes.get(i + 1) == Some(&b'\n') {
                        i += 1;
                    }
                    start = i + 1;
                }
                _ => {}
            }
            i += 1;
        }
        if start < text.len() || ranges.is_empty() {
            ranges.push((start as u32, text.len() as u32));
        }
        let mut chars = Vec::with_capacity(ranges.len());
        let mut widths = Vec::with_capacity(ranges.len());
        let mut marks = HashMap::new();
        for (index, &(s, e)) in ranges.iter().enumerate() {
            let line = &text[s as usize..e as usize];
            if line.is_ascii() {
                chars.push(line.len() as u32);
                widths.push(line.len() as u32);
                continue;
            }
            let count = line.chars().count();
            chars.push(count as u32);
            widths.push(line.chars().map(char_columns).sum::<usize>() as u32);
            if count > MARK_EVERY {
                let offsets = line.char_indices().step_by(MARK_EVERY).map(|(byte, _)| byte as u32).collect();
                marks.insert(index, offsets);
            }
        }
        Lines { text, ranges, chars, widths, marks }
    }

    /// True if line `i` has a character that is not one column wide, so it wraps by `row_starts`.
    fn is_mixed(&self, i: usize) -> bool {
        self.chars[i] != self.widths[i]
    }

    /// For a mixed line, the character index each screen row starts at when rows hold `cols` columns. A wide
    /// character that would cross the right edge starts the next row instead.
    fn row_starts(&self, i: usize, cols: usize) -> Vec<u32> {
        let mut starts = vec![0];
        let mut used = 0;
        for (index, c) in self.get(i).chars().enumerate() {
            let width = char_columns(c);
            if used + width > cols && used > 0 {
                starts.push(index as u32);
                used = 0;
            }
            used += width;
        }
        starts
    }

    /// Screen rows line `i` takes at `cols` columns.
    fn rows(&self, i: usize, cols: usize) -> usize {
        if self.is_mixed(i) { self.row_starts(i, cols).len() } else { rows_of(self.chars[i] as usize, cols) }
    }

    /// Screen rows of the whole text at `cols` columns.
    fn total_rows(&self, cols: usize) -> usize {
        (0..self.len()).map(|i| self.rows(i, cols)).sum()
    }

    /// Display columns of the characters `from..to` of line `i`.
    fn columns_between(&self, i: usize, from: usize, to: usize) -> usize {
        if self.is_mixed(i) { self.slice(i, from, to).chars().map(char_columns).sum() } else { to.saturating_sub(from) }
    }

    pub(crate) fn len(&self) -> usize {
        self.ranges.len()
    }

    pub(crate) fn get(&self, i: usize) -> &str {
        let (s, e) = self.ranges[i];
        &self.text[s as usize..e as usize]
    }

    /// The characters `from..to` of line `i`.
    fn slice(&self, i: usize, from: usize, to: usize) -> &str {
        let line = self.get(i);
        if self.chars[i] as usize == line.len() {
            return &line[from.min(line.len())..to.min(line.len())];
        }
        let b0 = self.byte_of(i, from);
        let b1 = line[b0..].char_indices().nth(to.saturating_sub(from)).map_or(line.len(), |(b, _)| b0 + b);
        &line[b0..b1]
    }

    /// Byte offset of the character `from` in line `i`.
    fn byte_of(&self, i: usize, from: usize) -> usize {
        let line = self.get(i);
        if self.chars[i] as usize == line.len() {
            return from.min(line.len());
        }
        // Start from the nearest kept offset at or before the character instead of the line's start.
        let (base_chars, base_byte) = match self.marks.get(&i) {
            Some(offsets) => {
                let k = (from / MARK_EVERY).min(offsets.len() - 1);
                (k * MARK_EVERY, offsets[k] as usize)
            }
            None => (0, 0),
        };
        line[base_byte..].char_indices().nth(from - base_chars).map_or(line.len(), |(b, _)| base_byte + b)
    }
}

/// Display columns of `c`: two for East Asian wide and fullwidth characters and emoji, none for combining marks.
/// Control characters (which `unicode-width` has no answer for) count as one, since they draw as a box.
fn char_columns(c: char) -> usize {
    UnicodeWidthChar::width(c).unwrap_or(1)
}

/// How many screen rows a line of `chars` one-column characters takes at `cols` columns.
pub(crate) fn rows_of(chars: usize, cols: usize) -> usize {
    chars.div_ceil(cols.max(1)).max(1)
}

/// Where each mixed line's rows start, by line: see `Lines::row_starts`. Other lines wrap every `cols` characters.
type RowStarts = HashMap<usize, Vec<u32>>;

/// Rows before each line, plus the total at the end, and the row starts of the lines that need them.
fn cumulative_rows(lines: &Lines, cols: usize) -> (Vec<u32>, RowStarts) {
    let mut cum = Vec::with_capacity(lines.len() + 1);
    let mut starts = RowStarts::new();
    let mut total = 0u32;
    for i in 0..lines.len() {
        cum.push(total);
        if lines.is_mixed(i) {
            let line_starts = lines.row_starts(i, cols);
            total += line_starts.len() as u32;
            starts.insert(i, line_starts);
        } else {
            total += rows_of(lines.chars[i] as usize, cols) as u32;
        }
    }
    cum.push(total);
    (cum, starts)
}

/// The line and the row within it that screen row `row` shows.
pub(crate) fn locate(cum: &[u32], row: usize) -> (usize, usize) {
    let lines = cum.len() - 1;
    let line = cum.partition_point(|&c| c as usize <= row).saturating_sub(1).min(lines.saturating_sub(1));
    (line, row - cum[line] as usize)
}

/// The farthest the view can scroll: the top row that still fills the view.
pub(crate) fn max_top(total_rows: usize, view_rows: usize) -> usize {
    total_rows.saturating_sub(view_rows.max(1))
}

// ---- syntax highlighting ----

/// What the highlighter needs, loaded once and shared while any preview holds it.
pub(crate) struct Syntaxes {
    set: SyntaxSet,
    theme: Theme,
}

static CACHE: Mutex<Weak<Syntaxes>> = Mutex::new(Weak::new());

fn load_syntaxes() -> Arc<Syntaxes> {
    let mut cache = CACHE.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(shared) = cache.upgrade() {
        return shared;
    }
    let themes = two_face::theme::extra();
    let name = two_face::theme::EmbeddedLazyThemeSet::theme_names()
        .iter()
        .copied()
        .find(|n| n.as_name() == style::CODE_THEME)
        .unwrap_or(two_face::theme::EmbeddedThemeName::OneHalfDark);
    let shared = Arc::new(Syntaxes { set: two_face::syntax::extra_newlines(), theme: themes.get(name).clone() });
    *cache = Arc::downgrade(&shared);
    shared
}

/// What picks a syntax: the file's extension, its whole name (`Makefile`), then its first line (a shebang).
#[derive(Clone)]
pub(crate) struct Hint {
    pub ext: String,
    pub name: String,
    pub first_line: String,
}

impl Hint {
    pub(crate) fn of_path(path: &Path, first_line: &str) -> Hint {
        Hint {
            ext: path.extension().map(|e| e.to_string_lossy().into_owned()).unwrap_or_default(),
            name: path.file_name().map(|e| e.to_string_lossy().into_owned()).unwrap_or_default(),
            first_line: first_line.to_string(),
        }
    }

    pub(crate) fn lang(ext: &str) -> Hint {
        Hint { ext: ext.to_string(), name: ext.to_string(), first_line: String::new() }
    }

    /// Plain text never has colors, so there is no point loading the syntax set for it.
    pub(crate) fn surely_plain(&self) -> bool {
        matches!(self.ext.to_lowercase().as_str(), "txt" | "text" | "log" | "csv" | "tsv" | "nfo" | "srt")
    }
}

/// bat has no PowerShell syntax, so shell files borrow Bash colors; `.mts` modules borrow TypeScript colors.
fn similar(ext: &str) -> &'static str {
    match ext {
        "ps1" | "psm1" | "psd1" => "sh",
        "mts" => "ts",
        "jsonl" | "ndjson" => "json",
        _ => "",
    }
}

fn pick_syntax<'a>(set: &'a SyntaxSet, hint: &Hint) -> Option<&'a SyntaxReference> {
    let real = |s: &&SyntaxReference| s.name != "Plain Text";
    let by_name = |key: &str| if key.is_empty() { None } else { set.find_syntax_by_extension(key).filter(real) };
    by_name(&hint.ext)
        .or_else(|| by_name(&hint.ext.to_lowercase()))
        .or_else(|| by_name(&hint.name))
        .or_else(|| by_name(similar(&hint.ext.to_lowercase())))
        .or_else(|| set.find_syntax_by_token(&hint.ext).filter(real))
        .or_else(|| set.find_syntax_by_first_line(&hint.first_line).filter(real))
}

/// A highlighted piece of a line: a byte range and its color.
pub(crate) type Span = (u32, u32, u32);

/// Sequential highlighting with saved states, asked for line by line.
pub(crate) struct Hl {
    syn: Arc<Syntaxes>,
    /// Parse and highlight state at the start of line `k * CHECKPOINT`.
    checkpoints: Vec<(ParseState, HighlightState)>,
    cur: (ParseState, HighlightState),
    cur_line: usize,
    spans: HashMap<usize, Vec<Span>>,
}

impl Hl {
    /// None when the file has no syntax of its own.
    pub(crate) fn new(syn: Arc<Syntaxes>, hint: &Hint) -> Option<Hl> {
        let syntax = pick_syntax(&syn.set, hint)?;
        let state = (ParseState::new(syntax), HighlightState::new(&Highlighter::new(&syn.theme), ScopeStack::new()));
        Some(Hl { syn, checkpoints: Vec::new(), cur: state, cur_line: 0, spans: HashMap::new() })
    }

    /// Highlights lines up to and including `line`, stopping at `deadline`. True once `line` is done.
    pub(crate) fn ensure(&mut self, lines: &Lines, line: usize, deadline: Instant) -> bool {
        if line >= HL_MAX_LINES || line >= lines.len() || self.spans.contains_key(&line) {
            return true;
        }
        let k = line / CHECKPOINT;
        if self.cur_line > line || self.cur_line < k * CHECKPOINT {
            let k = k.min(self.checkpoints.len().saturating_sub(1));
            if let Some(cp) = self.checkpoints.get(k) {
                self.cur = cp.clone();
                self.cur_line = k * CHECKPOINT;
            }
        }
        let highlighter = Highlighter::new(&self.syn.theme);
        while self.cur_line <= line {
            if self.cur_line.is_multiple_of(CHECKPOINT) && self.checkpoints.len() == self.cur_line / CHECKPOINT {
                self.checkpoints.push(self.cur.clone());
            }
            if self.cur_line.is_multiple_of(HL_CLOCK_CHECK_LINES) && Instant::now() >= deadline {
                return false;
            }
            let i = self.cur_line;
            let text = lines.get(i);
            let mut out = Vec::new();
            if text.len() <= HL_MAX_LINE_BYTES && !self.spans.contains_key(&i) {
                let mut with_newline = String::with_capacity(text.len() + 1);
                with_newline.push_str(text);
                with_newline.push('\n');
                let (parse, hstate) = &mut self.cur;
                if let Ok(ops) = parse.parse_line(&with_newline, &self.syn.set) {
                    let mut at = 0u32;
                    for (style, piece) in HighlightIterator::new(hstate, &ops, &with_newline, &highlighter) {
                        let end = (at + piece.len() as u32).min(text.len() as u32);
                        let c = style.foreground;
                        if end > at {
                            out.push((at, end, u32::from(c.r) << 16 | u32::from(c.g) << 8 | u32::from(c.b)));
                        }
                        at += piece.len() as u32;
                    }
                }
                self.spans.insert(i, out);
            }
            self.cur_line += 1;
        }
        true
    }

    pub(crate) fn spans(&self, line: usize) -> Option<&[Span]> {
        self.spans.get(&line).map(Vec::as_slice)
    }
}

// ---- the viewer ----

pub struct Text {
    lines: Lines,
    truncated: bool,
    wheel_remainder: f32,
    format: IDWriteTextFormat,
    num_format: IDWriteTextFormat,
    /// Text from memory (a Stash clip) rather than a file: no line numbers, and the view hugs the text.
    clip: bool,
    note_format: IDWriteTextFormat,
    adv: f32,
    lh: f32,
    hint: Hint,
    loader: Option<mpsc::Receiver<Arc<Syntaxes>>>,
    arrived: RefCell<Option<Arc<Syntaxes>>>,
    hl: Option<Hl>,
    hl_pending: Cell<bool>,
    bar: Scrollbar,
    top: usize,
    /// How far the top row is scrolled off the top, in DIPs: under a row, and nonzero only while the wheel glides.
    slide: f32,
    glide: crate::wheel::Glide,
    cum: Vec<u32>,
    cum_cols: usize,
    /// Row starts of the lines with wide characters, for `cum_cols`.
    row_starts: RowStarts,
    layouts: HashMap<(usize, usize), IDWriteTextLayout>,
    brushes: HashMap<u32, ID2D1SolidColorBrush>,
    urls: HashMap<usize, Vec<Range<usize>>>,
    visible: Vec<LinkRow>,
    pointer: Option<(f32, f32)>,
    ctrl: bool,
    hovered: Option<(usize, usize)>,
    pressed: Option<(usize, usize)>,
    /// The URL a Ctrl+click activated, until the host takes it (`Content::take_link`).
    link: Option<String>,
    /// The most the view could scroll when last drawn or scrolled, in rows (zero while everything fits).
    last_max_top: usize,
    /// The find box, while Ctrl+F has it open.
    find: Option<FindBox>,
    /// The file's own line numbers for JSON Lines shown formatted: one per shown line, 0 where a value continues.
    labels: Option<Vec<u32>>,
    /// The file's line count when it shows formatted (`json.rs`), for the facts.
    formatted_from: Option<usize>,
}

fn io_err() -> windows::core::Error {
    windows::core::Error::empty()
}

fn mono(gfx: &Gfx) -> Result<IDWriteTextFormat> {
    let f = gfx.format(style::MONO_FONT, style::CODE_SIZE, DWRITE_FONT_WEIGHT_NORMAL)?;
    unsafe {
        f.SetWordWrapping(DWRITE_WORD_WRAPPING_NO_WRAP)?;
        f.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_NEAR)?;
    }
    Ok(f)
}

impl Text {
    pub fn open(gfx: &Gfx, path: &Path) -> Result<Text> {
        use std::io::Read;
        let file = std::fs::File::open(path).map_err(|_| io_err())?;
        let mut bytes = Vec::new();
        file.take(MAX_BYTES as u64 + 1).read_to_end(&mut bytes).map_err(|_| io_err())?;
        let truncated = bytes.len() > MAX_BYTES;
        bytes.truncate(MAX_BYTES);
        let decoded = decode(&bytes, truncated);
        let ext = path.extension().map(|e| e.to_string_lossy().into_owned()).unwrap_or_default();
        let formatted = json::shape(&ext).and_then(|shape| json::format(&decoded, shape, truncated));
        let lines = Lines::new(normalize(formatted.as_ref().map_or(&decoded, |f| &f.text)));
        let hint = Hint::of_path(path, lines.get(0));
        let mut text = Text::with_lines(gfx, lines, truncated, hint)?;
        if let Some(formatted) = formatted {
            // The labels follow the formatter's lines, which split where `Lines` does; numbering in order is the
            // safe fallback should they ever disagree.
            text.labels = formatted.labels.filter(|labels| labels.len() == text.lines.len());
            text.formatted_from = Some(formatted.file_lines);
        }
        Ok(text)
    }

    /// Plain text held in memory (Stash's clips), with the same look and no syntax colors.
    pub fn in_memory(gfx: &Gfx, text: &str) -> Result<Text> {
        let truncated = text.len() > MAX_BYTES;
        let mut end = text.len().min(MAX_BYTES);
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        let lines = Lines::new(normalize(&text[..end]));
        let mut t = Text::with_lines(gfx, lines, truncated, Hint::lang("txt"))?;
        t.clip = true;
        Ok(t)
    }

    fn with_lines(gfx: &Gfx, lines: Lines, truncated: bool, hint: Hint) -> Result<Text> {
        let format = mono(gfx)?;
        let num_format = mono(gfx)?;
        let note_format = gfx.format(style::UI_FONT, style::SMALL_SIZE, DWRITE_FONT_WEIGHT_NORMAL)?;
        unsafe {
            num_format.SetTextAlignment(DWRITE_TEXT_ALIGNMENT_TRAILING)?;
        }
        let probe = gfx.layout("M", &format, 1000.0, 1000.0)?;
        let mut m = DWRITE_TEXT_METRICS::default();
        unsafe { probe.cast::<IDWriteTextLayout>()?.GetMetrics(&mut m)? };
        let loader = (!hint.surely_plain()).then(|| warm::load(&hint, &lines));
        Ok(Text {
            lines,
            truncated,
            wheel_remainder: 0.0,
            format,
            num_format,
            clip: false,
            note_format,
            adv: m.widthIncludingTrailingWhitespace.max(1.0),
            lh: m.height.max(1.0).ceil(),
            hint,
            loader,
            arrived: RefCell::new(None),
            hl: None,
            hl_pending: Cell::new(false),
            bar: Scrollbar::default(),
            top: 0,
            slide: 0.0,
            glide: crate::wheel::Glide::default(),
            cum: Vec::new(),
            cum_cols: 0,
            row_starts: RowStarts::new(),
            layouts: HashMap::new(),
            brushes: HashMap::new(),
            urls: HashMap::new(),
            visible: Vec::new(),
            pointer: None,
            ctrl: false,
            hovered: None,
            pressed: None,
            link: None,
            last_max_top: 0,
            find: None,
            labels: None,
            formatted_from: None,
        })
    }

    /// The number the gutter shows beside line `line`, if any.
    fn line_number(&self, line: usize) -> Option<usize> {
        match &self.labels {
            Some(labels) => labels.get(line).filter(|&&n| n > 0).map(|&n| n as usize),
            None => Some(line + 1),
        }
    }

    fn gutter_w(&self) -> f32 {
        if self.clip {
            return 0.0;
        }
        let highest = if self.labels.is_some() { self.formatted_from.unwrap_or(0) } else { self.lines.len() };
        let digits = highest.max(1).to_string().len().max(MIN_GUTTER_DIGITS) as f32;
        digits * self.adv + 2.0 * GUTTER_PAD
    }

    fn text_x(&self) -> f32 {
        if self.clip { style::TEXT_PAD } else { self.gutter_w() + 12.0 }
    }

    fn cols_for(&self, w: f32) -> usize {
        (((w - self.text_x() - style::TEXT_PAD) / self.adv).floor() as usize).max(1)
    }

    fn pad_v(&self) -> f32 {
        if self.clip { style::CLIP_PAD_Y } else { style::TEXT_PAD / 2.0 }
    }

    fn view_rows(&self, h: f32) -> usize {
        (((h - 2.0 * self.pad_v()) / self.lh).floor() as usize).max(1)
    }

    fn total_rows(&self, cols: usize) -> usize {
        self.lines.total_rows(cols) + usize::from(self.truncated)
    }

    /// The characters `(from, to)` that screen row `sub` of `line` shows.
    fn row_span(&self, line: usize, sub: usize, cols: usize) -> (usize, usize) {
        match self.row_starts.get(&line) {
            Some(starts) => {
                (starts[sub] as usize, starts.get(sub + 1).map_or(self.lines.chars[line] as usize, |&next| next as usize))
            }
            None => (sub * cols, (sub + 1) * cols),
        }
    }

    /// The screen row of `line` that holds character `col`.
    fn sub_row_of(&self, line: usize, col: usize, cols: usize) -> usize {
        match self.row_starts.get(&line) {
            Some(starts) => starts.partition_point(|&start| start as usize <= col).saturating_sub(1),
            None => col / cols,
        }
    }

    fn ensure_cum(&mut self, cols: usize) {
        if self.cum_cols != cols {
            (self.cum, self.row_starts) = cumulative_rows(&self.lines, cols);
            self.cum_cols = cols;
            self.layouts.clear();
        }
    }

    /// Takes the syntax set if it has arrived, and starts highlighting.
    fn poll_loader(&self) {
        if let Some(rx) = &self.loader
            && self.arrived.borrow().is_none()
            && let Ok(syn) = rx.try_recv()
        {
            *self.arrived.borrow_mut() = Some(syn);
        }
    }

    fn adopt(&mut self) {
        if let Some(syn) = self.arrived.borrow_mut().take() {
            self.loader = None;
            // A file with no syntax of its own drops the set right away.
            self.hl = Hl::new(syn, &self.hint);
            self.layouts.clear();
        }
    }

    fn brush(&mut self, dc: &ID2D1DeviceContext, color: u32) -> Result<ID2D1SolidColorBrush> {
        if let Some(b) = self.brushes.get(&color) {
            return Ok(b.clone());
        }
        let b = gfx::brush(dc, style::rgb(color))?;
        self.brushes.insert(color, b.clone());
        Ok(b)
    }

    fn row_layout(
        &mut self,
        gfx: &Gfx,
        dc: &ID2D1DeviceContext,
        line: usize,
        sub: usize,
        cols: usize,
        colored: bool,
    ) -> Result<IDWriteTextLayout> {
        if let Some(l) = self.layouts.get(&(line, sub)) {
            return Ok(l.clone());
        }
        let (from, to) = self.row_span(line, sub, cols);
        let chunk = self.lines.slice(line, from, to).to_string();
        let layout = gfx.layout(&chunk, &self.format, 100_000.0, self.lh)?;
        let b0 = self.lines.byte_of(line, from);
        let b1 = b0 + chunk.len();
        let spans: Vec<Span> = self.hl.as_ref().and_then(|h| h.spans(line)).map(<[Span]>::to_vec).unwrap_or_default();
        for (s, e, color) in spans {
            let (s, e) = ((s as usize).max(b0), (e as usize).min(b1));
            if s >= e || color == style_rgb(style::TEXT) {
                continue;
            }
            let start = chunk[..s - b0].encode_utf16().count() as u32;
            let length = chunk[s - b0..e - b0].encode_utf16().count() as u32;
            let brush = self.brush(dc, color)?;
            unsafe { layout.SetDrawingEffect(&brush, DWRITE_TEXT_RANGE { startPosition: start, length })? };
        }
        if colored && self.layouts.len() > ROW_CACHE {
            self.layouts.clear();
        }
        if colored {
            self.layouts.insert((line, sub), layout.clone());
        }
        Ok(layout)
    }

    fn link_row(&mut self, layout: IDWriteTextLayout, line: usize, sub: usize, cols: usize, y: f32) -> LinkRow {
        let text = self.lines.get(line);
        let (from, to) = self.row_span(line, sub, cols);
        let start = self.lines.byte_of(line, from);
        let end = self.lines.byte_of(line, to);
        let urls = cached_urls(&mut self.urls, line, text);
        let links = row_links(text, urls, start..end);
        LinkRow { layout, line, y, links }
    }
}

/// Fills a rectangle with one color.
pub(crate) fn fill(dc: &ID2D1DeviceContext, area: D2D_RECT_F, color: D2D1_COLOR_F) -> Result<()> {
    let b = gfx::brush(dc, color)?;
    unsafe { dc.FillRectangle(&area, &b) };
    Ok(())
}

fn style_rgb(c: D2D1_COLOR_F) -> u32 {
    let q = |v: f32| (v * 255.0).round() as u32;
    q(c.r) << 16 | q(c.g) << 8 | q(c.b)
}

impl Content for Text {
    fn fit(&self, room: Size, _scale: f32) -> Size {
        let max_w = style::READING_W.min(room.w);
        // A clip is sized to its text, like a tooltip that grew, rather than a file's fixed reading width.
        let w = if self.clip {
            let longest = self.lines.widths.iter().copied().max().unwrap_or(0) as f32;
            (self.text_x() + longest * self.adv + style::TEXT_PAD + 1.0).clamp(CLIP_MIN_W.min(max_w), max_w)
        } else {
            max_w
        };
        let rows = self.total_rows(self.cols_for(w));
        let h = rows as f32 * self.lh + 2.0 * self.pad_v();
        let min_h = if self.clip { 0.0 } else { style::MIN_H };
        Size { w, h: h.clamp(min_h.min(room.h), room.h) }
    }

    fn draw(&mut self, gfx: &Gfx, dc: &ID2D1DeviceContext, size: Size) -> Result<()> {
        self.draw_view(gfx, dc, size)
    }

    fn slide(&self) -> Option<crate::Slide> {
        self.wheel_slide()
    }

    fn draw_page(&mut self, gfx: &Gfx, dc: &ID2D1DeviceContext, size: Size, span: crate::Span) -> Result<bool> {
        self.draw_page_rows(gfx, dc, size, span)
    }

    fn draw_overlay(&mut self, gfx: &Gfx, dc: &ID2D1DeviceContext, size: Size) -> Result<()> {
        self.draw_over_page(gfx, dc, size)
    }

    fn wheel(&mut self, notches: f32, size: Size) -> bool {
        let distance = crate::wheel::distance(notches, 1.0, self.view_rows(size.h) as f32);
        let step = crate::wheel::rows(&mut self.wheel_remainder, distance);
        if step == 0 {
            return false;
        }
        self.wheel_rows(step, size)
    }

    fn key(&mut self, key: NavKey, size: Size) -> bool {
        let page = self.view_rows(size.h).saturating_sub(1).max(1);
        let top = match key {
            NavKey::PageUp => self.top.saturating_sub(page),
            NavKey::PageDown => self.top + page,
            NavKey::Home => 0,
            NavKey::End => usize::MAX,
            _ => return false,
        };
        self.scroll_to(top, size)
    }

    fn handle_key(&mut self, key: Key, size: Size) -> Option<bool> {
        if key.ctrl && key.vk == VK_F.0 {
            self.open_find();
            return Some(true);
        }
        match self.find.as_mut()?.handle_key(key, &self.lines) {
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

    fn type_char(&mut self, ch: char, _size: Size) -> Option<bool> {
        Some(self.find.as_mut()?.type_char(ch, &self.lines))
    }

    fn has_text_field(&self) -> bool {
        self.find.is_some()
    }

    // F3 steps on every card: the find box takes the typing while it is open (`offers_typing`).
    fn tip(&self, size: Size, _keys: bool) -> Option<([f32; 4], &'static str)> {
        self.find.as_ref()?.tip(size)
    }

    fn hover(&mut self, at: Option<(f32, f32)>, size: Size) -> bool {
        self.pointer = at;
        let changed = self.update_hover(keys::ctrl_held());
        let arrows = self.find.as_mut().is_some_and(|find| find.hover(size, at));
        (at.is_some() && self.bar.poke()) || changed || arrows
    }

    fn pointer_down(&mut self, x: f32, y: f32, size: Size) -> bool {
        // A press on the find box is the box's, even off its arrows, so it never Ctrl+clicks a link under it.
        if self.find.as_mut().is_some_and(|find| find.press(size, x, y)) {
            return true;
        }
        self.pressed = if keys::ctrl_held() { self.link_at(x, y) } else { None };
        self.pressed.is_some()
    }

    fn double_click(&self, x: f32, y: f32, size: Size) -> bool {
        !self.find.as_ref().is_some_and(|find| find.contains(size, x, y))
    }

    fn pointer_up(&mut self, x: f32, y: f32, size: Size) -> Click {
        if let Some(forward) = self.find.as_mut().and_then(|find| find.release(size, x, y)) {
            self.step_match(forward, size);
            return Click::Redraw;
        }
        if let Some(pressed) = self.pressed.take()
            && keys::ctrl_held()
            && self.link_at(x, y) == Some(pressed)
        {
            self.activate_link(pressed);
        }
        Click::None
    }

    fn take_link(&mut self) -> Option<String> {
        self.link.take()
    }

    fn cancel_pointer(&mut self) -> bool {
        let arrow = self.find.as_mut().is_some_and(FindBox::cancel_press);
        self.pressed.take().is_some() || arrow
    }

    fn modifiers_changed(&mut self, ctrl: bool) -> bool {
        self.update_hover(ctrl)
    }

    fn kind(&self) -> Kind {
        Kind::Text
    }

    fn facts(&self) -> Option<String> {
        let cut = self.truncated.then_some(MAX_BYTES as u64);
        match self.formatted_from {
            Some(file_lines) => crate::facts::join([Some(crate::facts::lines(file_lines, cut)), Some("formatted".into())]),
            None => Some(crate::facts::lines(self.lines.len(), cut)),
        }
    }

    fn view_state(&self) -> Option<ViewState> {
        // Text that fits has nowhere to scroll, so it never follows a growing end.
        Some(ViewState { scroll: self.top as f32, at_end: self.last_max_top > 0 && self.top >= self.last_max_top })
    }

    fn restore_view(&mut self, state: ViewState) {
        // `draw` holds the row to the file, whatever it measures this time.
        self.top = if state.at_end { usize::MAX } else { state.scroll as usize };
    }

    fn due(&self) -> Option<Instant> {
        self.poll_loader();
        let now = Instant::now();
        let load = if self.arrived.borrow().is_some() || self.hl_pending.get() {
            Some(now)
        } else if self.loader.is_some() {
            Some(now + Duration::from_millis(style::LOAD_POLL_MS))
        } else {
            None
        };
        let searching = self.find.as_ref().is_some_and(|f| !f.search.done()).then_some(now);
        [load, searching, self.bar.due(), self.glide.due()].into_iter().flatten().min()
    }
}

#[cfg(test)]
mod tests;
