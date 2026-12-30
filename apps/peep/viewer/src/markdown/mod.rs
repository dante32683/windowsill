//! Markdown, rendered as a readable document with DirectWrite: headings, styled paragraphs, lists with task
//! boxes, quotes, highlighted code blocks, tables, rules, and local images. The document is laid out per column
//! width into a list of positioned items, from the top and a block at a time: the first screenful is ready for the
//! first frame and the rest fills in over later frames. Only the items in view are drawn.

use crate::gfx::rect;
use crate::{
    Content, Gfx, NavKey, Size, ViewState, gfx, image,
    scrollbar::Scrollbar,
    style::{self, BLOCK_GAP, HEADING_SIZES},
    text::{Hint, Hl, Lines, Syntaxes, decode, normalize, warm},
};
use pulldown_cmark::Alignment;
use std::{
    cell::{Cell, RefCell},
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{Arc, mpsc},
    time::{Duration, Instant},
};
use windows::{
    Win32::Graphics::{
        Direct2D::{
            Common::{D2D_RECT_F, D2D1_ALPHA_MODE_PREMULTIPLIED, D2D1_COLOR_F, D2D1_PIXEL_FORMAT},
            D2D1_BITMAP_OPTIONS_NONE, D2D1_BITMAP_PROPERTIES1, D2D1_DRAW_TEXT_OPTIONS_NONE,
            D2D1_INTERPOLATION_MODE_HIGH_QUALITY_CUBIC, D2D1_ROUNDED_RECT, ID2D1Bitmap1, ID2D1DeviceContext,
            ID2D1SolidColorBrush,
        },
        DirectWrite::{
            DWRITE_FONT_STRETCH_NORMAL, DWRITE_FONT_STYLE_ITALIC, DWRITE_FONT_STYLE_NORMAL, DWRITE_FONT_WEIGHT,
            DWRITE_FONT_WEIGHT_NORMAL, DWRITE_FONT_WEIGHT_SEMI_BOLD, DWRITE_HIT_TEST_METRICS, DWRITE_LINE_SPACING_METHOD_UNIFORM,
            DWRITE_TEXT_ALIGNMENT, DWRITE_TEXT_ALIGNMENT_CENTER, DWRITE_TEXT_ALIGNMENT_LEADING, DWRITE_TEXT_ALIGNMENT_TRAILING,
            DWRITE_TEXT_METRICS, DWRITE_TEXT_RANGE, IDWriteFactory, IDWriteTextFormat, IDWriteTextLayout,
        },
        Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM,
        Imaging::{IWICBitmapFrameDecode, IWICBitmapSource, IWICImagingFactory, WICBitmapInterpolationModeHighQualityCubic},
    },
    core::{HSTRING, Interface, Result, w},
};
use windows_numerics::Vector2;

// Existing 4 MiB document cap bounds parsing and retained source memory.
pub(crate) const MAX_BYTES: usize = 4 * 1024 * 1024;
use style::{
    CODE_PAD, LIST_ITEM_GAP as ITEM_GAP, MARKDOWN_IMAGE_MAX_H as MAX_IMAGE_H, MARKDOWN_LINE_FACTOR as LINE_FACTOR,
    TABLE_CELL_PAD_X as CELL_PAD_X, TABLE_CELL_PAD_Y as CELL_PAD_Y, TASK_CHECK_SIZE as CHECK,
};
// Existing per-block highlighting limits keep long fenced code readable without parsing every line.
const CODE_HL_LINES: usize = 400;
const CODE_HL_BUDGET: Duration = Duration::from_secs(5);
// Keep embedded resources below one modest photo collection, even in a 4 MiB document.
const IMAGE_SOURCE_BYTES: u64 = 32 * 1024 * 1024;
const IMAGE_CACHE_BYTES: u64 = 32 * 1024 * 1024;
// Bound scaled output, not source dimensions; WIC scales before allocating the bitmap.
const IMAGE_MAX_PIXELS: u64 = 16 * 1024 * 1024;
// Existing per-document resource cap, independent of the source and bitmap byte budgets.
const IMAGE_MAX_COUNT: usize = 32;
// DXGI_FORMAT_B8G8R8A8_UNORM stores four one-byte channels.
const BGRA_BYTES_PER_PIXEL: u64 = 4;

mod find;
mod layout;
mod parse;
mod tex;
use layout::{Build, Kind, Laid, advance, estimated_height, evict_offscreen, gap_before, image_bitmap, image_size, load_once};
use parse::{BOLD, Block, CODE, ITALIC, Inline, LINK, MATH, STRIKE, code_lang, code_samples, parse};

/// One visible explanation even when both the byte cap and a layout budget cut the document.
fn document(src: &str, byte_cut: bool) -> Vec<Block> {
    let parsed = parse(src);
    let mut blocks = parsed.blocks;
    if byte_cut || parsed.cut {
        let mut note = Inline::default();
        note.push(&if parsed.cut {
            "Only the first part is shown. The rest is too long to preview.".to_string()
        } else {
            crate::truncation_note(MAX_BYTES)
        });
        blocks.push(Block::Para(note));
    }
    blocks
}

/// Commit only a complete layout, and remember a failure at the same width instead of retrying every frame.
fn ensure_layout<T>(cache: &mut Option<(f32, Result<T>)>, width: f32, build: impl FnOnce() -> Result<T>) -> Result<()> {
    if cache.as_ref().is_none_or(|(cached_width, _)| (cached_width - width).abs() >= style::MARKDOWN_WIDTH_CHANGE_EPSILON) {
        *cache = Some((width, build()));
    }
    cache.as_ref().expect("layout attempted").1.as_ref().map(|_| ()).map_err(Clone::clone)
}

// ---- the viewer ----

pub struct Markdown {
    blocks: Vec<Block>,
    /// What find searches: the blocks' text as the reader sees it.
    texts: find::Texts,
    /// The find box, while Ctrl+F has it open.
    find: Option<find::Finder>,
    dir: PathBuf,
    dw: IDWriteFactory,
    wic: IWICImagingFactory,
    loader: Option<mpsc::Receiver<Arc<Syntaxes>>>,
    arrived: RefCell<Option<Arc<Syntaxes>>>,
    syn: Option<Arc<Syntaxes>>,
    // Cache failures too: a redraw must not retry a broken layout or use its partial items.
    laid: RefCell<Option<(f32, Result<Laid>)>>,
    top: f32,
    glide: crate::wheel::Glide,
    bar: Scrollbar,
    brushes: HashMap<u32, ID2D1SolidColorBrush>,
    drawn_once: bool,
    opened_at: Instant,
    parse_ms: f64,
    /// Timing lines for the host's log, handed over by `take_log`.
    notes: RefCell<Vec<String>>,
    first_screen_noted: Cell<bool>,
    complete_noted: Cell<bool>,
}

impl Markdown {
    pub fn open(gfx: &Gfx, path: &Path) -> Result<Markdown> {
        use std::io::Read;
        let file = std::fs::File::open(path).map_err(|_| windows::core::Error::empty())?;
        let opened_at = Instant::now();
        let mut bytes = Vec::new();
        file.take(MAX_BYTES as u64 + 1).read_to_end(&mut bytes).map_err(|_| windows::core::Error::empty())?;
        let cut = bytes.len() > MAX_BYTES;
        bytes.truncate(MAX_BYTES);
        let blocks = document(&decode(&bytes, cut), cut);
        let dir = path.parent().map(Path::to_path_buf).unwrap_or_default();
        Ok(Markdown::new(blocks, dir, gfx.dwrite.clone(), gfx.wic.clone(), opened_at))
    }

    /// The viewer for parsed `blocks`, parsed since `opened_at`, with images found beside `dir`.
    fn new(blocks: Vec<Block>, dir: PathBuf, dw: IDWriteFactory, wic: IWICImagingFactory, opened_at: Instant) -> Markdown {
        let texts = find::Texts::of(&blocks);
        let parse_ms = opened_at.elapsed().as_secs_f64() * 1000.0;
        // The set loads, and each code language's patterns compile, on a background thread (`warm::load_samples`).
        let samples = code_samples(&blocks);
        let loader = (!samples.is_empty()).then(|| warm::load_samples(samples));
        Markdown {
            blocks,
            texts,
            find: None,
            dir,
            dw,
            wic,
            loader,
            arrived: RefCell::new(None),
            syn: None,
            laid: RefCell::new(None),
            top: 0.0,
            glide: crate::wheel::Glide::default(),
            bar: Scrollbar::default(),
            brushes: HashMap::new(),
            drawn_once: false,
            opened_at,
            parse_ms,
            notes: RefCell::new(Vec::new()),
            first_screen_noted: Cell::new(false),
            complete_noted: Cell::new(false),
        }
    }

    fn pad(&self) -> f32 {
        style::TEXT_PAD
    }

    /// The reading column's width for a view `w` DIPs wide.
    fn col_w(&self, w: f32) -> f32 {
        (style::READING_W.min(w) - 2.0 * self.pad()).max(style::MARKDOWN_MIN_COLUMN_W)
    }

    /// Lays the document out for this column width until it reaches `target` DIPs down, or to the end if that
    /// comes first. Blocks already laid for this width are kept. With a `deadline` it stops after the first block
    /// laid past it, which lets the rest of the document fill in a few milliseconds per frame.
    fn extend(&self, col_w: f32, target: f32, deadline: Option<Instant>) -> Result<()> {
        ensure_layout(&mut self.laid.borrow_mut(), col_w, || Ok(Laid::empty()))?;
        let mut cache = self.laid.borrow_mut();
        let (_, slot) = cache.as_mut().expect("layout attempted");
        let laid = match &mut *slot {
            Ok(laid) => laid,
            Err(error) => return Err(error.clone()),
        };
        let mut b = Build {
            dw: &self.dw,
            wic: &self.wic,
            syn: self.syn.as_ref(),
            dir: &self.dir,
            images: std::mem::take(&mut laid.images),
            items: std::mem::take(&mut laid.items),
            image_source_bytes: laid.image_source_bytes,
            piece: 0,
        };
        let mut y = laid.height;
        let outcome = advance(
            &mut laid.next,
            self.blocks.len(),
            &mut y,
            target,
            || deadline.is_some_and(|d| Instant::now() >= d),
            |i, y| {
                if i > 0 {
                    *y += gap_before(&self.blocks[i], BLOCK_GAP);
                }
                b.piece = self.texts.first[i];
                b.block(&self.blocks[i], 0.0, col_w, y, false)
            },
        );
        match outcome {
            Ok(()) => {
                laid.height = y;
                laid.items = b.items;
                laid.images = b.images;
                laid.image_source_bytes = b.image_source_bytes;
                if laid.next == self.blocks.len() && !self.complete_noted.replace(true) {
                    let line = format!(
                        "markdown: all {} blocks laid out {:.0} ms after open",
                        self.blocks.len(),
                        self.opened_at.elapsed().as_secs_f64() * 1000.0
                    );
                    self.notes.borrow_mut().push(line);
                }
                Ok(())
            }
            Err(error) => {
                // A failed layout drops its partial items, and stays failed at this width.
                *slot = Err(error.clone());
                Err(error)
            }
        }
    }

    /// Whether blocks remain to be laid out at the current width.
    fn incomplete(&self) -> bool {
        matches!(self.laid.borrow().as_ref(), Some((_, Ok(laid))) if laid.next < self.blocks.len())
    }

    /// The document's height, estimated until the last block is laid out.
    fn doc_h(&self) -> f32 {
        let count = self.blocks.len();
        self.laid
            .borrow()
            .as_ref()
            .and_then(|(_, result)| result.as_ref().ok())
            .map_or(0.0, |l| estimated_height(l.height, l.next, count))
            + 2.0 * self.pad()
    }

    fn poll(&self) {
        if let Some(rx) = &self.loader
            && self.arrived.borrow().is_none()
            && let Ok(s) = rx.try_recv()
        {
            *self.arrived.borrow_mut() = Some(s);
        }
    }

    fn scroll_to(&mut self, top: f32, size: Size) -> bool {
        // Lay out far enough to land on `top`; End asks for the end, so it lays out everything.
        if self.extend(self.col_w(size.w), top + size.h, None).is_err() {
            return false;
        }
        let max = (self.doc_h() - size.h).max(0.0);
        let top = top.clamp(0.0, max);
        let changed = (top - self.top).abs() > style::MARKDOWN_SCROLL_EPSILON;
        self.top = top;
        if changed {
            self.bar.poke();
        }
        changed
    }
}

impl Content for Markdown {
    fn kind(&self) -> crate::Kind {
        crate::Kind::Markdown
    }

    fn view_state(&self) -> Option<ViewState> {
        Some(ViewState { scroll: self.top, at_end: false })
    }

    fn restore_view(&mut self, state: ViewState) {
        // `draw` holds the scroll to the document, whatever it measures this time.
        self.top = state.scroll;
    }

    fn fit(&self, room: Size, _scale: f32) -> Size {
        let w = style::READING_W.min(room.w);
        // A failed layout gets the minimum card size; draw shows the error in that card. A long document needs
        // only its first screenful: the card is full height whatever the rest measures.
        let _ = self.extend(self.col_w(w), room.h, None);
        if !self.first_screen_noted.replace(true) {
            let line = format!(
                "markdown: parsed in {:.0} ms, first screen laid out {:.0} ms after open",
                self.parse_ms,
                self.opened_at.elapsed().as_secs_f64() * 1000.0
            );
            self.notes.borrow_mut().push(line);
        }
        Size { w, h: self.doc_h().clamp(style::MIN_H.min(room.h), room.h) }
    }

    fn draw(&mut self, gfx: &Gfx, dc: &ID2D1DeviceContext, size: Size) -> Result<()> {
        if !self.begin_frame(size) {
            let format = gfx.format(style::UI_FONT, style::SMALL_SIZE, DWRITE_FONT_WEIGHT_NORMAL)?;
            return crate::draw_text(
                dc,
                "Couldn't lay out document",
                &format,
                rect(self.pad(), self.pad(), size.w - self.pad(), size.h),
                style::TEXT_DIM,
            );
        }
        self.draw_items(gfx, dc, size, crate::Span { top: self.top.into(), height: size.h })?;
        self.draw_fixed(gfx, dc, size)
    }

    fn slide(&self) -> Option<crate::Slide> {
        // The syntax definitions recolor (and lay out again) every code block when they arrive.
        if self.loader.is_some() || self.arrived.borrow().is_some() {
            return None;
        }
        self.glide.slide(self.top.into(), 0.0, 0.0)
    }

    fn draw_page(&mut self, gfx: &Gfx, dc: &ID2D1DeviceContext, size: Size, span: crate::Span) -> Result<bool> {
        // Lay out as far as the page reaches. A document that can't be laid out has no page.
        if self.extend(self.col_w(size.w), span.top as f32 + span.height, None).is_err() {
            return Ok(false);
        }
        self.draw_items(gfx, dc, size, span).map(|()| true)
    }

    fn draw_overlay(&mut self, gfx: &Gfx, dc: &ID2D1DeviceContext, size: Size) -> Result<()> {
        if self.begin_frame(size) {
            self.draw_fixed(gfx, dc, size)?;
        }
        Ok(())
    }

    fn wheel(&mut self, notches: f32, size: Size) -> bool {
        let at = f64::from(self.top);
        let turned = self.glide.target(at) - f64::from(crate::wheel::distance(notches, style::MARKDOWN_LINE_H, size.h));
        // Lay out as far as the notch reaches, so the document's height (the far end) is known there.
        if self.extend(self.col_w(size.w), turned as f32 + size.h, None).is_err() {
            return false;
        }
        match self.glide.turn(at, turned.clamp(0.0, f64::from((self.doc_h() - size.h).max(0.0)))) {
            crate::wheel::Turn::Still => false,
            crate::wheel::Turn::Jump(to) => self.scroll_to(to as f32, size),
            crate::wheel::Turn::Glide => true,
        }
    }

    fn key(&mut self, key: NavKey, size: Size) -> bool {
        let page = (size.h - style::MARKDOWN_PAGE_SCROLL_INSET).max(style::MARKDOWN_PAGE_SCROLL_INSET);
        let top = match key {
            NavKey::PageUp => self.top - page,
            NavKey::PageDown => self.top + page,
            NavKey::Home => 0.0,
            NavKey::End => f32::MAX / 4.0,
            _ => return false,
        };
        self.scroll_to(top, size)
    }

    fn handle_key(&mut self, key: crate::Key, size: Size) -> Option<bool> {
        self.find_key(key, size)
    }

    fn type_char(&mut self, ch: char, _size: Size) -> Option<bool> {
        self.find_char(ch)
    }

    fn has_text_field(&self) -> bool {
        self.find.is_some()
    }

    fn tip(&self, size: Size, _keys: bool) -> Option<([f32; 4], &'static str)> {
        self.find.as_ref()?.bar.tip(size)
    }

    fn hover(&mut self, at: Option<(f32, f32)>, size: Size) -> bool {
        let arrows = self.find.as_mut().is_some_and(|find| find.bar.hover(size, at));
        (at.is_some() && self.bar.poke()) || arrows
    }

    fn pointer_down(&mut self, x: f32, y: f32, size: Size) -> bool {
        // A press on the find box is the box's.
        self.find.as_mut().is_some_and(|find| find.bar.press(size, x, y))
    }

    fn double_click(&self, x: f32, y: f32, size: Size) -> bool {
        !self.find.as_ref().is_some_and(|find| find.bar.contains(size, x, y))
    }

    fn pointer_up(&mut self, x: f32, y: f32, size: Size) -> crate::Click {
        match self.find.as_mut().and_then(|find| find.bar.release(size, x, y)) {
            Some(forward) => {
                self.step_match(forward, size);
                crate::Click::Redraw
            }
            None => crate::Click::None,
        }
    }

    fn cancel_pointer(&mut self) -> bool {
        self.find.as_mut().is_some_and(|find| find.bar.cancel_press())
    }

    fn due(&self) -> Option<Instant> {
        self.poll();
        let now = Instant::now();
        let load = if self.arrived.borrow().is_some() || self.incomplete() || self.searching() {
            Some(now)
        } else if self.loader.is_some() {
            Some(now + Duration::from_millis(style::LOAD_POLL_MS))
        } else {
            None
        };
        [load, self.bar.due(), self.glide.due()].into_iter().flatten().min()
    }

    fn take_log(&mut self) -> Vec<String> {
        std::mem::take(&mut *self.notes.borrow_mut())
    }
}

impl Markdown {
    /// What every draw starts with: takes in the syntax definitions, advances the wheel's glide by a frame, lays
    /// out what the view shows (and, after the first frame, a slice of the rest), and holds the scroll to the
    /// document. False when the document couldn't be laid out.
    fn begin_frame(&mut self, size: Size) -> bool {
        self.poll();
        if let Some(s) = self.arrived.borrow_mut().take() {
            self.loader = None;
            self.syn = Some(s);
            *self.laid.borrow_mut() = None;
        }
        if let Some(gliding) = self.glide.step(self.top.into()) {
            self.scroll_to(gliding as f32, size);
        }
        let col_w = self.col_w(size.w);
        // The first frame lays out only what it shows; every later frame also lays out a slice of the rest.
        let mut shown = self.extend(col_w, self.top + size.h, None);
        if shown.is_ok() && self.drawn_once && self.incomplete() {
            let slice = Duration::from_millis(style::MARKDOWN_LAYOUT_SLICE_MS);
            shown = self.extend(col_w, f32::INFINITY, Some(Instant::now() + slice));
        }
        self.drawn_once = true;
        if shown.is_ok() {
            self.top = self.top.clamp(0.0, (self.doc_h() - size.h).max(0.0));
        }
        // Even a document that can't be laid out finishes its search, so `due` stops asking for frames.
        self.work_find(size);
        shown.is_ok()
    }

    /// What stays put over the page: the scroll thumb and the find box.
    fn draw_fixed(&mut self, gfx: &Gfx, dc: &ID2D1DeviceContext, size: Size) -> Result<()> {
        self.bar.draw(dc, rect(0.0, 0.0, size.w, size.h), size.h, self.doc_h(), self.top)?;
        match &self.find {
            Some(find) => find.bar.draw(gfx, dc, size),
            None => Ok(()),
        }
    }

    /// Draws the laid-out items inside `span` (the page, which scrolls), with the document `span.top` DIPs down at
    /// the top of the drawing. The layout must reach the span's end (`extend`).
    fn draw_items(&mut self, gfx: &Gfx, dc: &ID2D1DeviceContext, size: Size, span: crate::Span) -> Result<()> {
        let col_w = self.col_w(size.w);
        let span_top = span.top as f32;
        let ox = (size.w - (col_w + 2.0 * self.pad())) / 2.0 + self.pad();
        let oy = self.pad() - span_top;
        let (view_top, view_bottom) = (span_top - self.pad(), span_top - self.pad() + span.height);
        let mut dpi = style::DIPS_PER_INCH;
        let mut _y = style::DIPS_PER_INCH;
        unsafe { dc.GetDpi(&mut dpi, &mut _y) };
        let scale = dpi / style::DIPS_PER_INCH;
        let shift = |r: &D2D_RECT_F| rect(r.left + ox, r.top + oy, r.right + ox, r.bottom + oy);

        let mut laid_ref = self.laid.borrow_mut();
        let laid = laid_ref.as_mut().expect("laid out").1.as_mut().expect("successful layout");
        let Laid { items, images, image_bytes, .. } = laid;
        let mut visible_images = vec![false; images.len()];
        for item in items.iter() {
            if item.bottom >= view_top
                && item.top <= view_bottom
                && let Kind::Image { slot, .. } = item.kind
            {
                visible_images[slot] = true;
            }
        }
        *image_bytes = 0;
        for (slot, visible) in images.iter_mut().zip(visible_images) {
            evict_offscreen(&mut slot.bitmap, visible);
            if let Some(Ok(bitmap)) = &slot.bitmap {
                let pixels = unsafe { bitmap.GetPixelSize() };
                *image_bytes += u64::from(pixels.width) * u64::from(pixels.height) * BGRA_BYTES_PER_PIXEL;
            }
        }
        for item in items.iter_mut() {
            if item.bottom < view_top || item.top > view_bottom {
                continue;
            }
            match &mut item.kind {
                Kind::Rect { rect: r, fill, stroke, radius } => {
                    let rr = D2D1_ROUNDED_RECT { rect: shift(r), radiusX: *radius, radiusY: *radius };
                    unsafe {
                        if let Some(c) = fill {
                            dc.FillRoundedRectangle(&rr, &gfx::brush(dc, *c)?);
                        }
                        if let Some((c, wd)) = stroke {
                            dc.DrawRoundedRectangle(&rr, &gfx::brush(dc, *c)?, *wd, None);
                        }
                    }
                }
                Kind::Line { from, to, color, width } => unsafe {
                    dc.DrawLine(
                        Vector2 { X: from.0 + ox, Y: from.1 + oy },
                        Vector2 { X: to.0 + ox, Y: to.1 + oy },
                        &gfx::brush(dc, *color)?,
                        *width,
                        None,
                    );
                },
                Kind::Check { rect: r, done } => {
                    let r = shift(r);
                    let rr = D2D1_ROUNDED_RECT { rect: r, radiusX: style::TASK_CHECK_RADIUS, radiusY: style::TASK_CHECK_RADIUS };
                    unsafe {
                        if *done {
                            dc.FillRoundedRectangle(&rr, &gfx::brush(dc, style::accent())?);
                            let b = gfx::brush(dc, style::CARD)?;
                            let (l, t) = (r.left, r.top);
                            let p = |a: f32, c: f32| Vector2 { X: l + a, Y: t + c };
                            let [start, joint, end] = style::TASK_CHECK_MARK_POINTS;
                            dc.DrawLine(p(start.0, start.1), p(joint.0, joint.1), &b, style::TASK_CHECK_MARK_W, None);
                            dc.DrawLine(p(joint.0, joint.1), p(end.0, end.1), &b, style::TASK_CHECK_MARK_W, None);
                        } else {
                            dc.DrawRoundedRectangle(&rr, &gfx::brush(dc, style::TEXT_DIM)?, style::TASK_CHECK_OUTLINE_W, None);
                        }
                    }
                }
                Kind::Image { slot, rect: r } => {
                    let r = shift(r);
                    let px = (((r.right - r.left) * scale).ceil() as u32).max(1);
                    let s = &mut images[*slot];
                    // Lack of cache room is temporary, not a failed decode. Retry it after scrolling
                    // evicts old images instead of permanently caching the budget rejection.
                    let dimensions = image_size(s.width, s.height, px, IMAGE_CACHE_BYTES.saturating_sub(*image_bytes));
                    let bitmap = if s.bitmap.is_none() && dimensions.is_none() {
                        Err(windows::core::Error::empty())
                    } else {
                        load_once(&mut s.bitmap, || {
                            let (w, h) = dimensions.expect("uncached image fits the budget");
                            let bitmap = image_bitmap(&self.wic, dc, &s.frame, w, h)?;
                            *image_bytes += u64::from(w) * u64::from(h) * BGRA_BYTES_PER_PIXEL;
                            Ok(bitmap)
                        })
                    };
                    match bitmap {
                        Ok(bm) => unsafe {
                            dc.DrawBitmap(bm, Some(&r), 1.0, D2D1_INTERPOLATION_MODE_HIGH_QUALITY_CUBIC, None, None)
                        },
                        Err(_) => {
                            let format = gfx.format(style::UI_FONT, style::SMALL_SIZE, DWRITE_FONT_WEIGHT_NORMAL)?;
                            crate::draw_text(dc, "Couldn't load image", &format, r, style::TEXT_DIM)?;
                        }
                    }
                }
                Kind::Text { layout, x, y, piece, colors, boxes, dim, applied } => {
                    if !*applied {
                        for (range, color) in colors.iter() {
                            let b = match self.brushes.get(color) {
                                Some(b) => b.clone(),
                                None => {
                                    let b = gfx::brush(dc, style::rgb(*color))?;
                                    self.brushes.insert(*color, b.clone());
                                    b
                                }
                            };
                            unsafe { layout.SetDrawingEffect(&b, *range)? };
                        }
                        *applied = true;
                    }
                    for bx in boxes.iter() {
                        let r = rect(
                            bx.left + *x + ox - style::CODE_INLINE_PAD_X,
                            bx.top + *y + oy + style::CODE_INLINE_INSET_Y,
                            bx.right + *x + ox + style::CODE_INLINE_PAD_X,
                            bx.bottom + *y + oy - style::CODE_INLINE_INSET_Y,
                        );
                        let rr = D2D1_ROUNDED_RECT {
                            rect: r,
                            radiusX: sill::shape::CONTROL_RADIUS,
                            radiusY: sill::shape::CONTROL_RADIUS,
                        };
                        unsafe { dc.FillRoundedRectangle(&rr, &gfx::brush(dc, style::RAISED)?) };
                    }
                    if let (Some(find), Some(piece)) = (&self.find, *piece) {
                        find.shade(dc, piece, layout, *x + ox, *y + oy)?;
                    }
                    let base = gfx::brush(dc, if *dim { style::TEXT_DIM } else { style::TEXT })?;
                    unsafe {
                        dc.DrawTextLayout(Vector2 { X: *x + ox, Y: *y + oy }, &*layout, &base, D2D1_DRAW_TEXT_OPTIONS_NONE)
                    };
                }
            }
        }
        drop(laid_ref);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn structural_and_byte_cuts_append_one_note() {
        let source = "- task\n".repeat(2_000);
        for byte_cut in [false, true] {
            let blocks = super::document(&source, byte_cut);
            assert_eq!(blocks.len(), 2);
            assert!(matches!(&blocks[0], super::Block::List { items, .. } if items.len() == 1_000));
            assert!(matches!(&blocks[1], super::Block::Para(note)
                if note.text == "Only the first part is shown. The rest is too long to preview."));
        }
        let blocks = super::document("ordinary", true);
        assert_eq!(blocks.len(), 2);
        assert!(matches!(&blocks[1], super::Block::Para(note) if note.text == crate::truncation_note(super::MAX_BYTES)));
        assert_eq!(super::document("ordinary", false).len(), 1);
    }

    fn parse(src: &str) -> Vec<super::Block> {
        super::parse(src).blocks
    }

    use super::layout::{fit_columns, local_image};

    #[test]
    fn failed_layout_discards_partial_content_and_is_cached_until_width_changes() {
        let mut cache = None;
        assert!(ensure_layout(&mut cache, 300.0, || Ok(vec!["complete"])).is_ok());
        assert!(ensure_layout(&mut cache, 300.0, || panic!("already laid out")).is_ok());
        assert!(
            ensure_layout(&mut cache, 400.0, || {
                let _partial = ["first block"];
                Err(windows::core::Error::empty())
            })
            .is_err()
        );
        assert!(cache.as_ref().unwrap().1.is_err());
        assert!(ensure_layout(&mut cache, 400.0, || panic!("failed width must not retry")).is_err());
        assert!(ensure_layout(&mut cache, 500.0, || Ok(vec!["new layout"])).is_ok());
        assert_eq!(cache.unwrap().1.unwrap(), vec!["new layout"]);
    }

    #[test]
    fn layout_advances_one_block_at_a_time_until_the_target_is_reached() {
        let (mut next, mut y) = (0, 0.0);
        let mut laid = Vec::new();
        // Each block is 10 tall; a 25-tall target needs three blocks.
        let step = |i: usize, y: &mut f32| -> std::result::Result<(), ()> {
            *y += 10.0;
            laid.push(i);
            Ok(())
        };
        advance(&mut next, 100, &mut y, 25.0, || false, step).unwrap();
        assert_eq!((next, y), (3, 30.0));
        assert_eq!(laid, vec![0, 1, 2]);
        // Already past the target: nothing more is laid.
        advance(
            &mut next,
            100,
            &mut y,
            25.0,
            || false,
            |_, _| -> std::result::Result<(), ()> { panic!("target already reached") },
        )
        .unwrap();
        assert_eq!(next, 3);
    }

    #[test]
    fn layout_stops_at_the_end_and_when_time_runs_out_but_always_lays_one_block() {
        let (mut next, mut y) = (0, 0.0);
        let down = |_: usize, y: &mut f32| -> std::result::Result<(), ()> {
            *y += 1.0;
            Ok(())
        };
        advance(&mut next, 4, &mut y, f32::INFINITY, || false, down).unwrap();
        assert_eq!(next, 4);
        let (mut next, mut y) = (0, 0.0);
        advance(&mut next, 4, &mut y, f32::INFINITY, || true, down).unwrap();
        assert_eq!(next, 1);
        let (mut next, mut y) = (0, 0.0);
        advance(&mut next, 0, &mut y, 10.0, || false, |_, _| -> std::result::Result<(), ()> { panic!("no blocks") }).unwrap();
        assert_eq!(next, 0);
    }

    #[test]
    fn a_failed_block_stays_unlaid_and_stops_the_chunk() {
        let (mut next, mut y) = (0, 0.0);
        let result = advance(&mut next, 5, &mut y, f32::INFINITY, || false, |i, _| if i == 2 { Err("broken") } else { Ok(()) });
        assert_eq!(result, Err("broken"));
        assert_eq!(next, 2);
    }

    #[test]
    fn the_height_is_estimated_from_the_blocks_laid_so_far() {
        assert_eq!(estimated_height(300.0, 3, 30), 3000.0);
        assert_eq!(estimated_height(300.0, 30, 30), 300.0);
        assert_eq!(estimated_height(0.0, 0, 5), 0.0);
        assert_eq!(estimated_height(0.0, 0, 0), 0.0);
        assert!(estimated_height(120.0, 4, 9) >= 120.0);
    }

    #[test]
    fn headings_get_extra_space_above_them() {
        let heading = &parse("# H\n")[0];
        let para = &parse("text\n")[0];
        assert_eq!(gap_before(para, 10.0), 10.0);
        assert_eq!(gap_before(heading, 10.0), 10.0 + style::HEADING_GAP_EXTRA);
    }

    #[test]
    fn parses_a_document_at_the_preview_byte_limit() {
        let source = "x".repeat(MAX_BYTES);
        let blocks = parse(&source);
        assert_eq!(blocks.len(), 1);
        assert_eq!(text_of(&blocks[0]).len(), MAX_BYTES);
    }
    use super::*;

    #[test]
    fn image_failures_are_not_retried_on_redraw() {
        let mut state: Option<Result<()>> = None;
        assert!(load_once(&mut state, || Err(windows::core::Error::empty())).is_err());
        assert!(load_once(&mut state, || panic!("must not retry")).is_err());
        let mut ready = None;
        assert_eq!(*load_once(&mut ready, || Ok(42)).unwrap(), 42);
        assert_eq!(*load_once(&mut ready, || panic!("already loaded")).unwrap(), 42);
    }

    #[test]
    fn embedded_images_obey_source_pixel_and_cache_limits() {
        assert_eq!(image_size(0, 12, 10, IMAGE_CACHE_BYTES), None);
        assert_eq!(image_size(u32::MAX, u32::MAX, 10, IMAGE_CACHE_BYTES), Some((10, 10)));
        assert_eq!(image_size(8000, 6000, 1000, IMAGE_CACHE_BYTES), Some((1000, 750)));
        assert_eq!(image_size(1, u32::MAX, 1, IMAGE_CACHE_BYTES), None);
        assert_eq!(image_size(4000, 3000, 1000, 3_000_000), Some((1000, 750)));
        assert_eq!(image_size(4000, 3000, 1000, 2_999_999), None);
    }

    #[test]
    fn scrolling_releases_offscreen_images_but_preserves_real_decode_failures() {
        let mut cache = Some(Ok(42));
        super::evict_offscreen(&mut cache, true);
        assert_eq!(*super::load_once(&mut cache, || panic!("visible image retained")).unwrap(), 42);
        super::evict_offscreen(&mut cache, false);
        assert!(cache.is_none());
        assert_eq!(*super::load_once(&mut cache, || Ok(84)).unwrap(), 84);
        let mut failure: Option<windows::core::Result<i32>> = Some(Err(windows::core::Error::empty()));
        super::evict_offscreen(&mut failure, false);
        assert!(super::load_once(&mut failure, || panic!("broken image must not retry")).is_err());
    }

    fn text_of(b: &Block) -> &str {
        match b {
            Block::Heading(_, i) | Block::Para(i) => &i.text,
            _ => "",
        }
    }

    #[test]
    fn blocks_headings_paragraphs_rules() {
        let b = parse("# Title\n\nSome *em* and **strong** and `code` text.\n\n---\n\n### Third\n");
        assert_eq!(b.len(), 4);
        assert!(matches!(&b[0], Block::Heading(1, i) if i.text == "Title"));
        assert_eq!(text_of(&b[1]), "Some em and strong and code text.");
        assert!(matches!(b[2], Block::Rule));
        assert!(matches!(&b[3], Block::Heading(3, _)));
        let Block::Para(p) = &b[1] else { panic!() };
        assert!(p.spans.contains(&(5, 7, ITALIC)));
        assert!(p.spans.contains(&(12, 18, BOLD)));
        assert!(p.spans.contains(&(23, 27, CODE)));
    }

    #[test]
    fn spans_count_utf16_units() {
        let b = parse("\u{1F600} **x**");
        let Block::Para(p) = &b[0] else { panic!() };
        assert_eq!(p.spans, vec![(3, 4, BOLD)]);
    }

    #[test]
    fn nested_lists_and_tasks() {
        let b = parse("- one\n  - inner\n- [x] done\n- [ ] todo\n\n3. a\n4. b\n");
        let Block::List { start: None, items } = &b[0] else { panic!("{b:?}") };
        assert_eq!(items.len(), 3);
        assert!(matches!(&items[0].blocks[1], Block::List { items, .. } if items.len() == 1));
        assert_eq!(items[1].task, Some(true));
        assert_eq!(items[2].task, Some(false));
        assert_eq!(text_of(&items[1].blocks[0]), "done");
        assert!(matches!(&b[1], Block::List { start: Some(3), items } if items.len() == 2));
    }

    #[test]
    fn quotes_code_and_images() {
        let b = parse("> quoted\n\n```rust,ignore\nlet x = 1;\n```\n\n![a cat](cat.png)\n");
        assert!(matches!(&b[0], Block::Quote(v) if v.len() == 1));
        assert!(matches!(&b[1], Block::Code { lang, text } if lang == "rust,ignore" && text == "let x = 1;\n"));
        assert!(matches!(&b[2], Block::Image { url, alt } if url == "cat.png" && alt == "a cat"));
        assert_eq!(code_lang("rust,ignore"), "rust");
        assert_eq!(code_lang("py {.x}"), "py");
        let samples = code_samples(&b);
        assert_eq!(samples.len(), 1);
        assert_eq!((samples[0].hint.ext.as_str(), samples[0].text.as_str()), ("rust", "let x = 1;\n"));
        assert!(code_samples(&parse("```\nplain\n```\n")).is_empty());
    }

    #[test]
    fn tables_parse_with_alignment_and_strikethrough() {
        let b = parse("| a | b |\n|:--|--:|\n| 1 | ~~2~~ |\n| 3 | 4 |\n");
        let Block::Table { aligns, head, rows } = &b[0] else { panic!("{b:?}") };
        assert_eq!(aligns, &vec![Alignment::Left, Alignment::Right]);
        assert_eq!(head.len(), 2);
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0][1].spans, vec![(0, 1, STRIKE)]);
    }

    #[test]
    fn table_columns_keep_small_ones_and_share_the_rest() {
        assert!(fit_columns(&[], 300.0).is_empty());
        assert_eq!(fit_columns(&[], 0.0), Vec::<f32>::new());
        assert_eq!(fit_columns(&[50.0], 0.0), vec![0.0]);
        assert_eq!(fit_columns(&[500.0, 500.0], 1.0), vec![0.5, 0.5]);
        assert_eq!(fit_columns(&[50.0, 60.0], 200.0), vec![50.0, 60.0]);
        let w = fit_columns(&[40.0, 400.0, 400.0], 300.0);
        assert_eq!(w[0], 40.0);
        assert!((w[1] - 130.0).abs() < 0.01 && (w[2] - 130.0).abs() < 0.01);
        assert!(fit_columns(&[500.0; 10], 300.0).iter().sum::<f32>() <= 300.0 + 0.01);
        // Four columns too wide for the floor split 300 DIPs evenly.
        assert_eq!(fit_columns(&[500.0; 4], 300.0), vec![300.0 / 4.0; 4]);
    }

    #[test]
    fn local_images_resolve_beside_the_file() {
        let dir = std::env::temp_dir();
        for url in ["http://x.test/a.png", "https://x.test/a.png", "data:image/png;base64,aA==", "file:///C:/a.png"] {
            assert_eq!(local_image(&dir, url), None);
        }
        assert_eq!(local_image(&dir, "nope-does-not-exist.png"), None);
        assert_eq!(local_image(&dir, "logo.svg"), None);
        assert_eq!(local_image(&dir, "%aé.png"), None);
    }

    #[test]
    fn local_image_urls_resolve_percent_encoding_and_drop_query_and_fragment() {
        use std::time::{SystemTime, UNIX_EPOCH};

        let dir = std::env::temp_dir();
        let stamp = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let name = format!("peep markdown {} {stamp}.png", std::process::id());
        let path = dir.join(&name);
        std::fs::write(&path, []).unwrap();
        let url = format!("{}?width=320#preview", name.replace(' ', "%20"));

        let resolved = local_image(&dir, &url).and_then(|path| path.canonicalize().ok());
        let expected = path.canonicalize().unwrap();
        // Preserve the existing local-file policy: absolute and parent-relative image paths are allowed.
        let absolute = local_image(&dir, &path.to_string_lossy()).and_then(|path| path.canonicalize().ok());
        let child = dir.join(format!("peep-markdown-{}-{stamp}", std::process::id()));
        std::fs::create_dir(&child).unwrap();
        let parent = local_image(&child, &format!("../{name}")).and_then(|path| path.canonicalize().ok());
        std::fs::remove_dir(child).unwrap();
        std::fs::remove_file(path).unwrap();

        assert_eq!(resolved, Some(expected.clone()));
        assert_eq!(absolute, Some(expected.clone()));
        assert_eq!(parent, Some(expected));
    }
}

#[cfg(test)]
mod budget_bench;
