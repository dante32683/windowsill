//! Fallible DirectWrite layout and bounded embedded image resources.

use super::parse::Li;
use super::*;

/// Column widths for a table: every column that fits keeps its natural width, and the wide ones share what is
/// left equally. The floor gives way when the columns cannot all fit at it.
pub(super) fn fit_columns(natural: &[f32], avail: f32) -> Vec<f32> {
    if natural.iter().sum::<f32>() <= avail {
        return natural.to_vec();
    }
    let floor = style::TABLE_MIN_COLUMN_W.min(avail / natural.len() as f32);
    let mut order: Vec<usize> = (0..natural.len()).collect();
    order.sort_by(|&a, &b| natural[a].total_cmp(&natural[b]));
    let mut widths = natural.to_vec();
    let mut rem = avail;
    for (k, &i) in order.iter().enumerate() {
        let share = (rem / (natural.len() - k) as f32).max(floor);
        if natural[i] <= share {
            rem -= natural[i];
        } else {
            for &j in &order[k..] {
                widths[j] = share;
            }
            break;
        }
    }
    widths
}

/// Resolves an image address relative to the Markdown file; None for web, data, UNC, and other remote addresses
/// (see `local_ref`), which Peep never loads.
pub(super) fn local_image(dir: &Path, url: &str) -> Option<PathBuf> {
    let url = url.split(['#', '?']).next().unwrap_or("");
    if url.is_empty() || url.contains("://") || url.starts_with("data:") {
        return None;
    }
    let decoded = crate::local_ref::percent_decoded(url);
    // Check after decoding: `%5C%5Chost` is a UNC path once decoded.
    if !crate::local_ref::is_local_reference(&decoded) {
        return None;
    }
    if crate::local_ref::reaches_remote_link(dir, Path::new(&decoded)) {
        return None;
    }
    let path = dir.join(&decoded);
    let ext = path.extension().map(|e| e.to_string_lossy().to_lowercase()).unwrap_or_default();
    (ext != "svg" && path.is_file()).then_some(path)
}

// ---- layout ----

pub(super) enum Kind {
    Text {
        layout: IDWriteTextLayout,
        x: f32,
        y: f32,
        /// Which of the document's searchable texts (`find::Texts`) this is; None for a list marker or an image
        /// note, which find skips.
        piece: Option<u32>,
        colors: Vec<(DWRITE_TEXT_RANGE, u32)>,
        boxes: Vec<D2D_RECT_F>,
        dim: bool,
        applied: bool,
    },
    Rect {
        rect: D2D_RECT_F,
        fill: Option<D2D1_COLOR_F>,
        stroke: Option<(D2D1_COLOR_F, f32)>,
        radius: f32,
    },
    Line {
        from: (f32, f32),
        to: (f32, f32),
        color: D2D1_COLOR_F,
        width: f32,
    },
    Check {
        rect: D2D_RECT_F,
        done: bool,
    },
    Image {
        slot: usize,
        rect: D2D_RECT_F,
    },
}

pub(super) struct Item {
    pub(super) top: f32,
    pub(super) bottom: f32,
    pub(super) kind: Kind,
}

pub(super) struct ImageSlot {
    pub(super) frame: IWICBitmapFrameDecode,
    pub(super) width: u32,
    pub(super) height: u32,
    pub(super) bitmap: Option<Result<ID2D1Bitmap1>>,
}

/// A document laid out from the top, one top-level block at a time. Everything above `height` is final, so
/// laying out more never moves what is already there.
pub(super) struct Laid {
    /// Where the next block starts (the end of the last laid block).
    pub(super) height: f32,
    /// How many top-level blocks are laid out.
    pub(super) next: usize,
    pub(super) items: Vec<Item>,
    pub(super) images: Vec<ImageSlot>,
    pub(super) image_bytes: u64,
    /// Source bytes of the images decoded so far, against `IMAGE_SOURCE_BYTES`.
    pub(super) image_source_bytes: u64,
}

impl Laid {
    pub(super) fn empty() -> Laid {
        Laid { height: 0.0, next: 0, items: Vec::new(), images: Vec::new(), image_bytes: 0, image_source_bytes: 0 }
    }
}

/// The space above a block that follows another one.
pub(super) fn gap_before(block: &Block, gap: f32) -> f32 {
    if matches!(block, Block::Heading(..)) { gap + style::HEADING_GAP_EXTRA } else { gap }
}

/// Lays out blocks `*next..count` with `lay` (which moves `y` down) until `y` reaches `target`, the blocks run
/// out, or `out_of_time` says stop. It always lays at least one block, so repeated calls make progress.
/// A failure leaves `next` at the block that failed.
pub(super) fn advance<E>(
    next: &mut usize,
    count: usize,
    y: &mut f32,
    target: f32,
    out_of_time: impl Fn() -> bool,
    mut lay: impl FnMut(usize, &mut f32) -> std::result::Result<(), E>,
) -> std::result::Result<(), E> {
    while *next < count && *y < target {
        lay(*next, y)?;
        *next += 1;
        if out_of_time() {
            break;
        }
    }
    Ok(())
}

/// The document's height when only `next` of `count` blocks are laid out (`laid` tall): the rest is guessed at
/// the average height so far, so a scroll bar can be sized before the end is reached.
pub(super) fn estimated_height(laid: f32, next: usize, count: usize) -> f32 {
    if next == 0 || next >= count { laid } else { laid + (count - next) as f32 * laid / next as f32 }
}

struct Styled {
    layout: IDWriteTextLayout,
    colors: Vec<(DWRITE_TEXT_RANGE, u32)>,
    boxes: Vec<D2D_RECT_F>,
    w: f32,
    h: f32,
}

pub(super) struct Build<'a> {
    pub(super) dw: &'a IDWriteFactory,
    pub(super) wic: &'a IWICImagingFactory,
    pub(super) syn: Option<&'a Arc<Syntaxes>>,
    pub(super) dir: &'a Path,
    pub(super) images: Vec<ImageSlot>,
    pub(super) items: Vec<Item>,
    pub(super) image_source_bytes: u64,
    /// The searchable text the next heading, paragraph, cell, or code block is (`find::Texts`). The caller sets it
    /// to the block's first text before laying out each top-level block.
    pub(super) piece: u32,
}

/// A failed decode stays failed until the document is laid out again.
pub(super) fn load_once<T>(state: &mut Option<Result<T>>, load: impl FnOnce() -> Result<T>) -> Result<&T> {
    state.get_or_insert_with(load).as_ref().map_err(Clone::clone)
}

/// Decode failures stay cached; successful offscreen bitmaps release their GPU memory.
pub(super) fn evict_offscreen<T>(state: &mut Option<Result<T>>, visible: bool) {
    if !visible && state.as_ref().is_some_and(Result::is_ok) {
        *state = None;
    }
}

pub(super) fn image_size(width: u32, height: u32, want: u32, budget: u64) -> Option<(u32, u32)> {
    if width == 0 || height == 0 {
        return None;
    }
    let w = want.max(1).min(width);
    let h = (f64::from(height) * f64::from(w) / f64::from(width)).round().max(1.0) as u32;
    let pixels = u64::from(w) * u64::from(h);
    let bytes = pixels.checked_mul(BGRA_BYTES_PER_PIXEL)?;
    (pixels <= IMAGE_MAX_PIXELS && bytes <= budget).then_some((w, h))
}

fn rgb(c: D2D1_COLOR_F) -> u32 {
    let q = |v: f32| (v * 255.0).round() as u32;
    q(c.r) << 16 | q(c.g) << 8 | q(c.b)
}

// Existing decoration budget: at most 24 visual rows per inline code range. If DirectWrite
// needs more, omit its optional background; the code text still renders normally.
const CODE_BOX_LIMIT: usize = 24;

fn code_boxes(hit_test: impl FnOnce(&mut [DWRITE_HIT_TEST_METRICS], &mut u32) -> Result<()>) -> Vec<D2D_RECT_F> {
    range_boxes::<CODE_BOX_LIMIT>(hit_test)
}

/// The boxes `hit_test` (a layout's `HitTestTextRange`) gives, one per visual row, at most `LIMIT`; none at all
/// when it fails or needs more, so a caller never draws a partial set.
pub(super) fn range_boxes<const LIMIT: usize>(
    hit_test: impl FnOnce(&mut [DWRITE_HIT_TEST_METRICS], &mut u32) -> Result<()>,
) -> Vec<D2D_RECT_F> {
    let mut hits = [DWRITE_HIT_TEST_METRICS::default(); LIMIT];
    let mut count = 0u32;
    if hit_test(&mut hits, &mut count).is_err() || count as usize > hits.len() {
        return Vec::new();
    }
    hits[..count as usize].iter().map(|h| rect(h.left, h.top, h.left + h.width, h.top + h.height)).collect()
}

fn rect(l: f32, t: f32, r: f32, b: f32) -> D2D_RECT_F {
    gfx::rect(l, t, r, b)
}

/// A code block's text as it is laid out and searched: one line ending, tabs as spaces, no trailing blank lines.
pub(super) fn code_text(text: &str) -> String {
    normalize(&text.replace("\r\n", "\n")).trim_end_matches('\n').to_string()
}

impl Build<'_> {
    fn fmt(&self, family: &str, size: f32, weight: DWRITE_FONT_WEIGHT) -> Result<IDWriteTextFormat> {
        unsafe {
            self.dw.CreateTextFormat(
                &HSTRING::from(family),
                None,
                weight,
                DWRITE_FONT_STYLE_NORMAL,
                DWRITE_FONT_STRETCH_NORMAL,
                size,
                w!("en-us"),
            )
        }
    }

    fn make(&self, text: &str, format: &IDWriteTextFormat, w: f32, spaced: bool, size: f32) -> Result<IDWriteTextLayout> {
        let layout = unsafe {
            self.dw.CreateTextLayout(&gfx::wide(text), format, w.max(style::MIN_TEXT_LAYOUT_W), style::MAX_MARKDOWN_LAYOUT_H)?
        };
        if spaced {
            let line = size * LINE_FACTOR;
            unsafe { layout.SetLineSpacing(DWRITE_LINE_SPACING_METHOD_UNIFORM, line, line * style::MARKDOWN_BASELINE_FACTOR)? };
        }
        Ok(layout)
    }

    fn styled(
        &self,
        inl: &Inline,
        w: f32,
        family: &str,
        size: f32,
        weight: DWRITE_FONT_WEIGHT,
        align: DWRITE_TEXT_ALIGNMENT,
    ) -> Result<Styled> {
        let format = self.fmt(family, size, weight)?;
        let text = if inl.text.is_empty() { " " } else { inl.text.as_str() };
        let layout = self.make(text, &format, w, true, size)?;
        let mut colors = Vec::new();
        let mut codes = Vec::new();
        unsafe {
            layout.SetTextAlignment(align)?;
            for &(s, e, flag) in &inl.spans {
                let range = DWRITE_TEXT_RANGE { startPosition: s, length: e - s };
                match flag {
                    BOLD => layout.SetFontWeight(DWRITE_FONT_WEIGHT_SEMI_BOLD, range)?,
                    ITALIC => layout.SetFontStyle(DWRITE_FONT_STYLE_ITALIC, range)?,
                    STRIKE => layout.SetStrikethrough(true, range)?,
                    CODE => {
                        layout.SetFontFamilyName(&HSTRING::from(style::MONO_FONT), range)?;
                        layout.SetFontSize(size * style::INLINE_CODE_SIZE_FACTOR, range)?;
                        codes.push(range);
                    }
                    LINK => {
                        layout.SetUnderline(true, range)?;
                        colors.push((range, rgb(style::link())));
                    }
                    MATH => layout.SetFontFamilyName(&HSTRING::from(style::MATH_FONT), range)?,
                    _ => {}
                }
            }
        }
        let mut boxes = Vec::new();
        for range in codes {
            boxes.extend(code_boxes(|hits, count| unsafe {
                layout.HitTestTextRange(range.startPosition, range.length, 0.0, 0.0, Some(hits), count)
            }));
        }
        let mut m = DWRITE_TEXT_METRICS::default();
        unsafe { layout.GetMetrics(&mut m)? };
        Ok(Styled { layout, colors, boxes, w: m.widthIncludingTrailingWhitespace, h: m.height })
    }

    fn body(&self, inl: &Inline, w: f32, bold: bool, align: DWRITE_TEXT_ALIGNMENT) -> Result<Styled> {
        let (family, weight) = if bold {
            (style::UI_FONT_SEMIBOLD, DWRITE_FONT_WEIGHT_SEMI_BOLD)
        } else {
            (style::UI_FONT, DWRITE_FONT_WEIGHT_NORMAL)
        };
        self.styled(inl, w, family, style::BODY_SIZE, weight, align)
    }

    /// The searchable-text number for the next text find reads, and moves past it.
    fn next_piece(&mut self) -> Option<u32> {
        let piece = self.piece;
        self.piece += 1;
        Some(piece)
    }

    fn put_text(&mut self, s: Styled, x: f32, y: f32, dim: bool, piece: Option<u32>) -> f32 {
        let h = s.h;
        self.items.push(Item {
            top: y,
            bottom: y + h,
            kind: Kind::Text { layout: s.layout, x, y, piece, colors: s.colors, boxes: s.boxes, dim, applied: false },
        });
        h
    }

    fn put_rect(&mut self, rect: D2D_RECT_F, fill: Option<D2D1_COLOR_F>, stroke: Option<(D2D1_COLOR_F, f32)>, radius: f32) {
        self.items.push(Item { top: rect.top, bottom: rect.bottom, kind: Kind::Rect { rect, fill, stroke, radius } });
    }

    fn put_line(&mut self, from: (f32, f32), to: (f32, f32), color: D2D1_COLOR_F) {
        self.items.push(Item {
            top: from.1.min(to.1) - style::MARKDOWN_RULE_W,
            bottom: from.1.max(to.1) + style::MARKDOWN_RULE_W,
            kind: Kind::Line { from, to, color, width: style::MARKDOWN_RULE_W },
        });
    }

    pub(super) fn blocks(&mut self, bs: &[Block], x: f32, w: f32, y: &mut f32, dim: bool, gap: f32) -> Result<()> {
        for (i, b) in bs.iter().enumerate() {
            if i > 0 {
                *y += gap_before(b, gap);
            }
            self.block(b, x, w, y, dim)?;
        }
        Ok(())
    }

    pub(super) fn block(&mut self, b: &Block, x: f32, w: f32, y: &mut f32, dim: bool) -> Result<()> {
        match b {
            Block::Heading(level, inl) => {
                let size = HEADING_SIZES[(*level as usize).clamp(1, 6) - 1];
                let s = self.styled(
                    inl,
                    w,
                    style::UI_FONT_SEMIBOLD,
                    size,
                    DWRITE_FONT_WEIGHT_SEMI_BOLD,
                    DWRITE_TEXT_ALIGNMENT_LEADING,
                )?;
                let piece = self.next_piece();
                *y += self.put_text(s, x, *y, dim || *level == 6, piece);
                if *level <= 2 {
                    *y += style::HEADING_RULE_GAP;
                    self.put_line((x, *y), (x + w, *y), style::HAIRLINE);
                    *y += style::MARKDOWN_RULE_W;
                }
            }
            Block::Para(inl) => {
                let s = self.body(inl, w, false, DWRITE_TEXT_ALIGNMENT_LEADING)?;
                let piece = self.next_piece();
                *y += self.put_text(s, x, *y, dim, piece);
            }
            Block::Code { lang, text } => self.code(lang, text, x, w, y)?,
            Block::Quote(bs) => {
                let top = *y;
                self.blocks(bs, x + style::QUOTE_INDENT, w - style::QUOTE_INDENT, y, true, style::QUOTE_BLOCK_GAP)?;
                self.put_rect(rect(x, top, x + style::QUOTE_BAR_W, *y), Some(style::QUOTE_BAR), None, style::QUOTE_BAR_RADIUS);
            }
            Block::List { start, items } => self.list(*start, items, x, w, y, dim)?,
            Block::Table { aligns, head, rows } => self.table((aligns, head, rows), x, w, y, dim)?,
            Block::Rule => {
                *y += style::RULE_GAP_BEFORE;
                self.put_line((x, *y), (x + w, *y), style::HAIRLINE);
                *y += style::RULE_GAP_AFTER;
            }
            Block::Image { url, alt } => self.image(url, alt, x, w, y)?,
            Block::Math(inl) => {
                let s = self.body(inl, w, false, DWRITE_TEXT_ALIGNMENT_CENTER)?;
                let piece = self.next_piece();
                *y += self.put_text(s, x, *y, dim, piece);
            }
        }
        Ok(())
    }

    fn code(&mut self, lang: &str, text: &str, x: f32, w: f32, y: &mut f32) -> Result<()> {
        let clean = code_text(text);
        let clean = clean.as_str();
        let format = self.fmt(style::MONO_FONT, style::CODE_SIZE, DWRITE_FONT_WEIGHT_NORMAL)?;
        let layout = self.make(if clean.is_empty() { " " } else { clean }, &format, w - 2.0 * CODE_PAD, false, 0.0)?;
        let mut m = DWRITE_TEXT_METRICS::default();
        unsafe { layout.GetMetrics(&mut m)? };
        let mut colors = Vec::new();
        if let Some(syn) = self.syn
            && let Some(mut hl) = Hl::new(syn.clone(), &Hint::lang(&code_lang(lang)))
        {
            let lines = Lines::new(clean.to_string());
            let far = Instant::now() + CODE_HL_BUDGET;
            let mut start = 0u32;
            for i in 0..lines.len() {
                let line = lines.get(i);
                if i < CODE_HL_LINES && hl.ensure(&lines, i, far) {
                    for &(s, e, color) in hl.spans(i).unwrap_or(&[]) {
                        let a = line[..s as usize].encode_utf16().count() as u32;
                        let len = line[s as usize..e as usize].encode_utf16().count() as u32;
                        colors.push((DWRITE_TEXT_RANGE { startPosition: start + a, length: len }, color));
                    }
                }
                start += line.encode_utf16().count() as u32 + 1;
            }
        }
        let h = m.height + 2.0 * CODE_PAD;
        self.put_rect(rect(x, *y, x + w, *y + h), Some(style::RAISED), None, style::CODE_RADIUS);
        let piece = self.next_piece();
        self.items.push(Item {
            top: *y,
            bottom: *y + h,
            kind: Kind::Text {
                layout,
                x: x + CODE_PAD,
                y: *y + CODE_PAD,
                piece,
                colors,
                boxes: Vec::new(),
                dim: false,
                applied: false,
            },
        });
        *y += h;
        Ok(())
    }

    fn list(&mut self, start: Option<u64>, items: &[Li], x: f32, w: f32, y: &mut f32, dim: bool) -> Result<()> {
        let last = start.map_or(0, |s| s + items.len() as u64);
        let indent = style::LIST_BASE_INDENT
            + style::LIST_NUMBER_DIGIT_STEP * (last.max(1).to_string().len() as f32 - 1.0).max(0.0)
            + if start.is_some() { style::LIST_NUMBER_GAP } else { 0.0 };
        let line = style::BODY_SIZE * LINE_FACTOR;
        for (i, li) in items.iter().enumerate() {
            if i > 0 {
                *y += ITEM_GAP;
            }
            let top = *y;
            match li.task {
                Some(done) => {
                    let cy = top + (line - CHECK) / 2.0;
                    let r =
                        rect(x + indent - CHECK - style::LIST_MARKER_GAP, cy, x + indent - style::LIST_MARKER_GAP, cy + CHECK);
                    self.items.push(Item { top: cy, bottom: cy + CHECK, kind: Kind::Check { rect: r, done } });
                }
                None => {
                    let marker = match start {
                        Some(s) => format!("{}.", s + i as u64),
                        None => "\u{2022}".to_string(),
                    };
                    let mut inl = Inline::default();
                    inl.push(&marker);
                    let s = self.body(&inl, indent - style::LIST_MARKER_GAP, false, DWRITE_TEXT_ALIGNMENT_TRAILING)?;
                    self.put_text(s, x, top, true, None);
                }
            }
            if li.blocks.is_empty() {
                *y += line;
            } else {
                self.blocks(&li.blocks, x + indent, w - indent, y, dim, style::NESTED_LIST_BLOCK_GAP)?;
            }
        }
        Ok(())
    }

    fn table(
        &mut self,
        (aligns, head, rows): (&[Alignment], &[Inline], &[Vec<Inline>]),
        x: f32,
        w: f32,
        y: &mut f32,
        dim: bool,
    ) -> Result<()> {
        let all: Vec<(&[Inline], bool)> =
            std::iter::once((head, true)).chain(rows.iter().map(|r| (r.as_slice(), false))).collect();
        let cols = all.iter().map(|(r, _)| r.len()).max().unwrap_or(0);
        if cols == 0 {
            return Ok(());
        }
        let mut natural = vec![0.0f32; cols];
        for (row, bold) in &all {
            for (c, cell) in row.iter().enumerate() {
                let s = self.body(cell, style::TABLE_MEASURE_W, *bold, DWRITE_TEXT_ALIGNMENT_LEADING)?;
                natural[c] = natural[c].max(s.w.ceil() + 2.0 * CELL_PAD_X);
            }
        }
        let widths = fit_columns(&natural, w);
        let total: f32 = widths.iter().sum::<f32>().min(w);
        let top = *y;
        let mut row_y = top;
        let mut bounds = Vec::new();
        for (r, (row, bold)) in all.iter().enumerate() {
            if row.is_empty() {
                continue;
            }
            let mut cells = Vec::new();
            let mut h = 0.0f32;
            for (c, cell) in row.iter().enumerate() {
                let align = match aligns.get(c) {
                    Some(Alignment::Center) => DWRITE_TEXT_ALIGNMENT_CENTER,
                    Some(Alignment::Right) => DWRITE_TEXT_ALIGNMENT_TRAILING,
                    _ => DWRITE_TEXT_ALIGNMENT_LEADING,
                };
                // DirectWrite needs a positive layout width, even when cell padding consumes the column.
                const MIN_CELL_LAYOUT_WIDTH: f32 = style::MIN_TEXT_LAYOUT_W;
                let s = self.body(cell, (widths[c] - 2.0 * CELL_PAD_X).max(MIN_CELL_LAYOUT_WIDTH), *bold, align)?;
                h = h.max(s.h);
                cells.push(s);
            }
            let row_h = h + 2.0 * CELL_PAD_Y;
            if r == 0 {
                self.put_rect(rect(x, row_y, x + total, row_y + row_h), Some(style::RAISED), None, 0.0);
            }
            let mut cx = x;
            for (c, s) in cells.into_iter().enumerate() {
                let piece = self.next_piece();
                self.put_text(s, cx + CELL_PAD_X, row_y + CELL_PAD_Y, dim, piece);
                cx += widths[c];
            }
            row_y += row_h;
            bounds.push(row_y);
        }
        for &b in &bounds[..bounds.len().saturating_sub(1)] {
            self.put_line((x, b), (x + total, b), style::HAIRLINE);
        }
        let mut cx = x;
        for &cw in &widths[..cols - 1] {
            cx += cw;
            self.items.push(Item {
                top,
                bottom: row_y,
                kind: Kind::Line { from: (cx, top), to: (cx, row_y), color: style::HAIRLINE, width: style::MARKDOWN_RULE_W },
            });
        }
        self.put_rect(rect(x, top, x + total, row_y), None, Some((style::HAIRLINE, style::MARKDOWN_RULE_W)), 0.0);
        *y = row_y;
        Ok(())
    }

    fn image(&mut self, url: &str, alt: &str, x: f32, w: f32, y: &mut f32) -> Result<()> {
        let frame = local_image(self.dir, url).and_then(|path| unsafe {
            let bytes = path.metadata().ok()?.len();
            if self.images.len() >= IMAGE_MAX_COUNT || bytes > IMAGE_SOURCE_BYTES.saturating_sub(self.image_source_bytes) {
                return None;
            }
            self.image_source_bytes += bytes;
            image::open_decoder(self.wic, &path).ok()?.GetFrame(0).ok()
        });
        if let Some(frame) = frame {
            let (mut pw, mut ph) = (0, 0);
            if unsafe { frame.GetSize(&mut pw, &mut ph) }.is_ok() && image_size(pw, ph, 1, IMAGE_CACHE_BYTES).is_some() {
                let k = (w / pw as f32).min(MAX_IMAGE_H / ph as f32).min(1.0);
                let (dw, dh) = (pw as f32 * k, ph as f32 * k);
                self.images.push(ImageSlot { frame, width: pw, height: ph, bitmap: None });
                let r = rect(x, *y, x + dw, *y + dh);
                self.items.push(Item {
                    top: r.top,
                    bottom: r.bottom,
                    kind: Kind::Image { slot: self.images.len() - 1, rect: r },
                });
                *y += dh;
                return Ok(());
            }
        }
        let mut inl = Inline::default();
        let label = if url.starts_with("data:") {
            "Data image omitted"
        } else if crate::local_ref::is_remote(url) {
            "Remote image omitted"
        } else {
            "Couldn't load image"
        };
        inl.push(&if alt.is_empty() { label.to_string() } else { format!("{label}: {alt}") });
        let s = self.body(&inl, w - 2.0 * style::IMAGE_NOTE_PAD_X, false, DWRITE_TEXT_ALIGNMENT_LEADING)?;
        let h = s.h + 2.0 * style::IMAGE_NOTE_PAD_Y;
        self.put_rect(rect(x, *y, x + w, *y + h), Some(style::RAISED), None, style::CODE_RADIUS);
        self.put_text(s, x + style::IMAGE_NOTE_PAD_X, *y + style::IMAGE_NOTE_PAD_Y, true, None);
        *y += h;
        Ok(())
    }
}

pub(super) fn image_bitmap(
    wic: &IWICImagingFactory,
    dc: &ID2D1DeviceContext,
    frame: &IWICBitmapFrameDecode,
    width: u32,
    height: u32,
) -> Result<ID2D1Bitmap1> {
    unsafe {
        let mut source: IWICBitmapSource = frame.cast()?;
        {
            let scaler = wic.CreateBitmapScaler()?;
            scaler.Initialize(&source, width, height, WICBitmapInterpolationModeHighQualityCubic)?;
            source = scaler.cast()?;
        }
        source = image::to_srgb(wic, frame, source);
        let props = D2D1_BITMAP_PROPERTIES1 {
            pixelFormat: D2D1_PIXEL_FORMAT { format: DXGI_FORMAT_B8G8R8A8_UNORM, alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED },
            dpiX: style::DIPS_PER_INCH,
            dpiY: style::DIPS_PER_INCH,
            bitmapOptions: D2D1_BITMAP_OPTIONS_NONE,
            ..Default::default()
        };
        dc.CreateBitmapFromWicBitmap(&image::to_pbgra(wic, &source)?, Some(&props))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::Graphics::DirectWrite::{DWRITE_FACTORY_TYPE_SHARED, DWriteCreateFactory};

    #[test]
    fn failed_hit_tests_never_publish_partially_written_boxes() {
        let boxes = code_boxes(|hits, count| {
            hits[0].left = 123.0;
            *count = 1;
            Err(windows::core::Error::empty())
        });
        assert!(boxes.is_empty());
        assert!(
            code_boxes(|_, count| {
                *count = 0;
                Ok(())
            })
            .is_empty()
        );
        assert!(
            code_boxes(|_, count| {
                *count = u32::MAX;
                Ok(())
            })
            .is_empty()
        );
    }

    #[test]
    fn multiline_code_beyond_the_decoration_budget_keeps_no_partial_boxes() -> Result<()> {
        let dw: IDWriteFactory = unsafe { DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED)? };
        let format = unsafe {
            dw.CreateTextFormat(
                w!("Segoe UI"),
                None,
                DWRITE_FONT_WEIGHT_NORMAL,
                DWRITE_FONT_STYLE_NORMAL,
                DWRITE_FONT_STRETCH_NORMAL,
                style::BODY_SIZE,
                w!("en-us"),
            )?
        };
        let text = gfx::wide(&"x\n".repeat(CODE_BOX_LIMIT + 1));
        let layout = unsafe { dw.CreateTextLayout(&text, &format, 100.0, style::MAX_MARKDOWN_LAYOUT_H)? };
        let range = DWRITE_TEXT_RANGE { startPosition: 0, length: text.len() as u32 };
        let mut required = 0;
        let result = unsafe { layout.HitTestTextRange(range.startPosition, range.length, 0.0, 0.0, None, &mut required) };
        assert!(result.is_err());
        assert!(required as usize > CODE_BOX_LIMIT);
        let boxes = code_boxes(|hits, count| unsafe {
            layout.HitTestTextRange(range.startPosition, range.length, 0.0, 0.0, Some(hits), count)
        });
        assert!(boxes.is_empty());
        let short = code_boxes(|hits, count| unsafe { layout.HitTestTextRange(0, 1, 0.0, 0.0, Some(hits), count) });
        assert_eq!(short.len(), 1);
        assert!(short[0].right > short[0].left && short[0].bottom > short[0].top);
        Ok(())
    }
}
