//! A font specimen from a private, single-face DirectWrite collection. Nothing is installed. A font without Latin
//! letters shows a grid of its own glyphs instead (`grid.rs`).

mod grid;

use crate::{Content, Gfx, NavKey, Scrollbar, Size, Slide, Span, gfx, style};
use std::{
    cell::RefCell,
    fs::File,
    io::{Read, Seek},
    os::windows::fs::OpenOptionsExt,
    path::Path,
    time::Instant,
};
use windows::{
    Win32::{
        Foundation::E_INVALIDARG,
        Graphics::{
            Direct2D::{D2D1_ANTIALIAS_MODE_ALIASED, D2D1_DRAW_TEXT_OPTIONS_CLIP, ID2D1DeviceContext},
            DirectWrite::{
                DWRITE_CONTAINER_TYPE_WOFF, DWRITE_FACTORY_TYPE_ISOLATED, DWRITE_FONT_FILE_TYPE, DWRITE_FONT_SIMULATIONS_NONE,
                DWRITE_FONT_WEIGHT_NORMAL, DWRITE_TEXT_ALIGNMENT_CENTER, DWRITE_TEXT_METRICS, DWRITE_WORD_WRAPPING_WRAP,
                DWriteCreateFactory, IDWriteFactory3, IDWriteFactory5, IDWriteFont, IDWriteFontCollection, IDWriteFontFallback,
                IDWriteFontFile, IDWriteInMemoryFontFileLoader, IDWriteLocalizedStrings, IDWriteTextFormat, IDWriteTextFormat1,
                IDWriteTextLayout,
            },
        },
        Storage::FileSystem::FILE_SHARE_READ,
    },
    core::{BOOL, Error, HSTRING, Interface, Result, w},
};
use windows_numerics::Vector2;

// A font preview never needs a large font archive. Bound native parsing and metadata allocations.
pub(crate) const MAX_FILE_BYTES: u64 = 64 * 1024 * 1024;
// Native unpacking temporarily holds compressed input, the unpacked stream, and the loader's copy.
// Keep their combined data below 48 MiB, before ordinary DirectWrite object overhead.
pub(crate) const MAX_WEB_FONT_BYTES: u64 = 16 * 1024 * 1024;
const MAX_WEB_TABLES: usize = 256;
// WOFF 1.0 §4–5: https://www.w3.org/TR/WOFF/#WOFFHeader
const WOFF_HEADER_BYTES: usize = 44;
const WOFF_TABLE_BYTES: usize = 20;
const SFNT_HEADER_BYTES: u64 = 12;
const SFNT_TABLE_BYTES: u64 = 16;
const SFNT_ALIGNMENT: u64 = 4;
const MAX_FACES: u32 = 256;
const MAX_NAME_UNITS: u32 = 4096;
const MAX_HEADING_CHARS: usize = 256;
// A short specimen should never have a multi-screen line box, even with hostile font metrics.
const MAX_LAYOUT_HEIGHT: f32 = 4096.0;
const FIRST_FACE: u32 = 0;
const SENTENCE: &str = "The quick brown fox jumps over the lazy dog.";
const GLYPHS: [&str; 4] =
    ["ABCDEFGHIJKLMNOPQRSTUVWXYZ", "abcdefghijklmnopqrstuvwxyz", "0123456789", "!\"#$%&'()*+,-./:;<=>?@[\\]^_`{|}~"];

fn rejected() -> Error {
    Error::from_hresult(E_INVALIDARG)
}

fn bounded_file_size(bytes: u64) -> bool {
    // Even the smallest SFNT header needs 12 bytes; empty and truncated files fail before DirectWrite.
    (12..=MAX_FILE_BYTES).contains(&bytes)
}

fn bounded_face_count(count: u32) -> bool {
    (1..=MAX_FACES).contains(&count)
}

fn bounded_name_length(length: u32) -> bool {
    (1..=MAX_NAME_UNITS).contains(&length)
}

fn be_u32(bytes: &[u8], offset: usize) -> Option<u32> {
    let units = bytes.get(offset..offset + 4)?.try_into().ok()?;
    Some(u32::from_be_bytes(units))
}

/// Validate WOFF's actual table expansion before asking the native decoder to allocate it.
fn woff_size(bytes: &[u8]) -> Option<u64> {
    if bytes.len() < WOFF_HEADER_BYTES || bytes.len() as u64 > MAX_WEB_FONT_BYTES || !bytes.starts_with(b"wOFF") {
        return None;
    }
    if be_u32(bytes, 8)? as usize != bytes.len() || bytes[14..16] != [0, 0] {
        return None;
    }
    let tables = u16::from_be_bytes(bytes[12..14].try_into().ok()?) as usize;
    if !(1..=MAX_WEB_TABLES).contains(&tables) {
        return None;
    }
    let directory_end = WOFF_HEADER_BYTES + tables * WOFF_TABLE_BYTES;
    if directory_end > bytes.len() {
        return None;
    }
    let mut expanded = SFNT_HEADER_BYTES + tables as u64 * SFNT_TABLE_BYTES;
    for table in 0..tables {
        let entry = WOFF_HEADER_BYTES + table * WOFF_TABLE_BYTES;
        let offset = be_u32(bytes, entry + 4)? as u64;
        let compressed = be_u32(bytes, entry + 8)? as u64;
        let original = be_u32(bytes, entry + 12)? as u64;
        if offset < directory_end as u64
            || !offset.is_multiple_of(SFNT_ALIGNMENT)
            || compressed > original
            || offset + compressed > bytes.len() as u64
        {
            return None;
        }
        expanded += original.next_multiple_of(SFNT_ALIGNMENT);
        if expanded > MAX_WEB_FONT_BYTES {
            return None;
        }
    }
    // Optional metadata must also have a bounded advertised expansion, even though it isn't rendered.
    if be_u32(bytes, 32)? as u64 > MAX_WEB_FONT_BYTES || expanded != be_u32(bytes, 16)? as u64 {
        return None;
    }
    Some(expanded)
}

struct RegisteredLoader {
    loader: IDWriteInMemoryFontFileLoader,
    factory: IDWriteFactory5,
}

struct LoadedFile {
    file: IDWriteFontFile,
    // Field order also releases the file before unregistering on an early error during font analysis.
    loader: Option<RegisteredLoader>,
}

impl RegisteredLoader {
    fn new(factory: IDWriteFactory5) -> Result<Self> {
        // SAFETY: the factory is live; windows-rs owns the returned loader reference, which remains
        // owned by this guard until after every font object using the registration has been dropped.
        let loader = unsafe { factory.CreateInMemoryFontFileLoader()? };
        // SAFETY: loader remains alive for this registration, and Drop unregisters it exactly once.
        unsafe { factory.RegisterFontFileLoader(&loader)? };
        Ok(Self { loader, factory })
    }
}

impl Drop for RegisteredLoader {
    fn drop(&mut self) {
        // SAFETY: only successfully registered loaders construct this guard, and both interfaces
        // remain live until this destructor finishes. Font resources release before the guard drops.
        let _ = unsafe { self.factory.UnregisterFontFileLoader(&self.loader) };
    }
}

fn unpack_woff(dw: &IDWriteFactory3, source: &mut File) -> Result<(IDWriteFontFile, RegisteredLoader)> {
    if source.metadata()?.len() > MAX_WEB_FONT_BYTES {
        return Err(rejected());
    }
    let mut bytes = Vec::new();
    source.take(MAX_WEB_FONT_BYTES + 1).read_to_end(&mut bytes)?;
    let expected = woff_size(&bytes).ok_or_else(rejected)?;
    let factory: IDWriteFactory5 = dw.cast()?;
    // SAFETY: the compressed slice is bounded and stays alive through the stream's lifetime below.
    // WOFF directory checks bound every table's expansion before UnpackFontFile can allocate it.
    let stream = unsafe {
        let container = factory.AnalyzeContainerType(bytes.as_ptr().cast(), bytes.len() as u32);
        if container != DWRITE_CONTAINER_TYPE_WOFF {
            return Err(rejected());
        }
        factory.UnpackFontFile(container, bytes.as_ptr().cast(), bytes.len() as u32)?
    };
    // SAFETY: stream is live and DirectWrite returns its native byte count by value.
    let size = unsafe { stream.GetFileSize()? };
    if size != expected || size > MAX_WEB_FONT_BYTES {
        return Err(rejected());
    }
    let registration = RegisteredLoader::new(factory)?;
    let mut fragment = std::ptr::null_mut();
    let mut context = std::ptr::null_mut();
    // SAFETY: the requested range is the validated stream size and both outputs are writable.
    unsafe { stream.ReadFileFragment(&mut fragment, 0, size, &mut context)? };
    // SAFETY: ReadFileFragment keeps these bytes valid until the matching release below. A NULL
    // owner requests an owned native copy, so the returned font never retains the fragment pointer.
    let file = unsafe { registration.loader.CreateInMemoryFontFileReference(dw, fragment.cast_const(), size as u32, None) };
    // SAFETY: this releases exactly the context returned by the successful read, including when
    // CreateInMemoryFontFileReference failed. No early return occurs between the read and release.
    unsafe { stream.ReleaseFileFragment(context) };
    Ok((file?, registration))
}

fn heading_name(name: &str) -> String {
    let mut chars = name.chars().map(|c| if c.is_control() { ' ' } else { c });
    let mut heading: String = chars.by_ref().take(MAX_HEADING_CHARS).collect();
    if chars.next().is_some() {
        heading.push('…');
    }
    heading
}

/// Read one bounded localized name; prefer English, then the first name supplied by the file.
fn localized_name(names: &IDWriteLocalizedStrings) -> Result<String> {
    // SAFETY: names is a live COM interface. Output scalars are initialized, and GetString receives
    // the reported, bounded UTF-16 length plus its terminating NUL in writable storage.
    unsafe {
        if names.GetCount() == 0 {
            return Err(rejected());
        }
        let mut index = 0;
        let mut found = BOOL::default();
        names.FindLocaleName(w!("en-us"), &mut index, &mut found)?;
        if !found.as_bool() {
            index = 0;
        }
        let length = names.GetStringLength(index)?;
        if !bounded_name_length(length) {
            return Err(rejected());
        }
        let mut units = vec![0; length as usize + 1];
        names.GetString(index, &mut units)?;
        let name = String::from_utf16(&units[..length as usize]).map_err(|_| rejected())?;
        if name.trim().is_empty() || name.contains('\0') {
            return Err(rejected());
        }
        Ok(name)
    }
}

struct PrivateFont {
    face: IDWriteFont,
    collection: IDWriteFontCollection,
    // An empty fallback prevents missing glyphs from silently displaying a different installed font.
    fallback: IDWriteFontFallback,
    // Font references release before this guard unregisters their optional in-memory loader.
    _loader: Option<RegisteredLoader>,
    dw: IDWriteFactory3,
    family: String,
    style: String,
    faces: u32,
    // Denying writes and deletion keeps the path and its size stable while DirectWrite reads lazily.
    // Keep this last so the collection and factory release their resources before the handle closes.
    _source: File,
}

impl PrivateFont {
    fn open(path: &Path) -> Result<Self> {
        let mut source = File::options().read(true).share_mode(FILE_SHARE_READ.0).open(path)?;
        let metadata = source.metadata()?;
        if !metadata.is_file() || !bounded_file_size(metadata.len()) {
            return Err(rejected());
        }
        // An isolated factory also releases its font cache when the preview closes.
        // SAFETY: DirectWrite creates the requested interface and windows-rs owns its returned reference.
        let dw: IDWriteFactory3 = unsafe { DWriteCreateFactory(DWRITE_FACTORY_TYPE_ISOLATED)? };
        let absolute = std::fs::canonicalize(path)?;
        let font_path = HSTRING::from(absolute.as_os_str());
        let mut signature = [0; 4];
        source.read_exact(&mut signature)?;
        source.rewind()?;
        let loaded = if &signature == b"wOFF" {
            let (file, loader) = unpack_woff(&dw, &mut source)?;
            LoadedFile { file, loader: Some(loader) }
        } else if &signature == b"wOF2" {
            // WOFF2 §3.2 says totalSfntSize is reference-only and reconstructed glyph tables may
            // grow substantially. UnpackFontFile has no output budget, so keep the icon fallback.
            return Err(rejected());
        } else {
            // SAFETY: font_path is a live NUL-terminated path and source prevents writes or deletion.
            LoadedFile { file: unsafe { dw.CreateFontFileReference(&font_path, None)? }, loader: None }
        };
        // SAFETY: loaded owns its file and any loader registration. Analyze's outputs are writable,
        // the read handle prevents mutation during native parsing, and
        // validated face counts make FIRST_FACE valid. Every subsequent COM argument remains owned here.
        unsafe {
            let mut supported = BOOL::default();
            let mut file_type = DWRITE_FONT_FILE_TYPE::default();
            let mut faces = 0;
            loaded.file.Analyze(&mut supported, &mut file_type, None, &mut faces)?;
            if !supported.as_bool() || !bounded_face_count(faces) {
                return Err(rejected());
            }
            let reference = dw.CreateFontFaceReference(&loaded.file, FIRST_FACE, DWRITE_FONT_SIMULATIONS_NONE)?;
            let builder = dw.CreateFontSetBuilder()?;
            builder.AddFontFaceReference2(&reference)?;
            let set = builder.CreateFontSet()?;
            let private_collection = dw.CreateFontCollectionFromFontSet(&set)?;
            let collection: IDWriteFontCollection = private_collection.cast()?;
            let family_object = collection.GetFontFamily(0)?;
            let face = family_object.GetFont(0)?;
            let family_names = family_object.GetFamilyNames()?;
            let face_names = face.GetFaceNames()?;
            let family = localized_name(&family_names)?;
            let style = localized_name(&face_names)?;
            let fallback_builder = dw.CreateFontFallbackBuilder()?;
            let fallback = fallback_builder.CreateFontFallback()?;
            Ok(Self { dw, collection, face, family, style, faces, fallback, _loader: loaded.loader, _source: source })
        }
    }

    fn format(&self, size: f32) -> Result<IDWriteTextFormat> {
        // SAFETY: the private collection, face, and fallback outlive these calls. Family and locale
        // strings are NUL-terminated, and size comes from the positive specimen-size style tokens.
        unsafe {
            let format = self.dw.CreateTextFormat(
                &HSTRING::from(&self.family),
                &self.collection,
                self.face.GetWeight(),
                self.face.GetStyle(),
                self.face.GetStretch(),
                size,
                w!("en-us"),
            )?;
            // Wrap only between words: a sample that fits on one line stays on one, and a longer one breaks at
            // a space. DirectWrite still splits a single word wider than the column, which keeps the layout bounded.
            format.SetWordWrapping(DWRITE_WORD_WRAPPING_WRAP)?;
            let extended: IDWriteTextFormat1 = format.cast()?;
            extended.SetFontFallback(&self.fallback)?;
            Ok(format)
        }
    }

    fn layout(&self, text: &str, format: &IDWriteTextFormat, width: f32) -> Result<(IDWriteTextLayout, f32)> {
        // SAFETY: CreateTextLayout receives a valid UTF-16 slice and live format for the call. Width
        // is positive, height is bounded, and GetMetrics writes into initialized writable storage.
        unsafe {
            let layout = self.dw.CreateTextLayout(&gfx::wide(text), format, width, MAX_LAYOUT_HEIGHT)?;
            let mut metrics = DWRITE_TEXT_METRICS::default();
            layout.GetMetrics(&mut metrics)?;
            if !metrics.height.is_finite() || metrics.height <= 0.0 || metrics.height >= MAX_LAYOUT_HEIGHT {
                return Err(rejected());
            }
            Ok((layout, metrics.height))
        }
    }
}

struct Row {
    layout: IDWriteTextLayout,
    label: Option<IDWriteTextLayout>,
    y: f32,
    height: f32,
    specimen: bool,
    /// Drawn in the secondary color (the grid's summary line).
    dim: bool,
}

struct Layout {
    rows: Vec<Row>,
    height: f32,
    /// The glyph grid's top and column count, for a font that shows one.
    grid: Option<(f32, usize)>,
}

/// "256 characters", or "First 256 of 1,421 characters" when the font maps more than the grid shows.
fn grid_summary(shown: usize, total: u64) -> String {
    if total as usize > shown {
        format!("First {shown} of {} characters", crate::facts::group(total))
    } else {
        crate::facts::count(shown, "character", "characters")
    }
}

pub struct Font {
    // Cache the complete layout (including failures) by width, including calls through fit(&self).
    laid: RefCell<Option<(f32, Result<Layout>)>>,
    heading: IDWriteTextFormat,
    label: IDWriteTextFormat,
    /// The grid's code point labels, centered under each glyph.
    grid_label: IDWriteTextFormat,
    /// The glyph grid that replaces the Latin specimen, for a font without Latin letters.
    glyphs: Option<grid::Glyphs>,
    top: f32,
    glide: crate::wheel::Glide,
    bar: Scrollbar,
    // Layouts release their font references before the private collection and its file lock drop.
    font: PrivateFont,
}

impl Font {
    pub fn open(gfx: &Gfx, path: &Path) -> Result<Self> {
        let font = PrivateFont::open(path)?;
        let heading = gfx.format(style::UI_FONT, style::FONT_HEADING_SIZE, DWRITE_FONT_WEIGHT_NORMAL)?;
        let label = gfx.format(style::UI_FONT, style::SMALL_SIZE, DWRITE_FONT_WEIGHT_NORMAL)?;
        let grid_label = gfx.format(style::UI_FONT, style::SMALL_SIZE, DWRITE_FONT_WEIGHT_NORMAL)?;
        // SAFETY: a plain setter on the format just made.
        unsafe { grid_label.SetTextAlignment(DWRITE_TEXT_ALIGNMENT_CENTER)? };
        // A font whose map can't be read, or that has no glyph with ink, keeps the specimen.
        let glyphs =
            if grid::wants_grid(&font.face) { grid::collect(&font.face).ok().filter(|glyphs| glyphs.shown() > 0) } else { None };
        let viewer = Self {
            font,
            heading,
            label,
            grid_label,
            glyphs,
            laid: RefCell::new(None),
            top: 0.0,
            glide: crate::wheel::Glide::default(),
            bar: Scrollbar::default(),
        };
        // Catch native shaping failures before handing content to the caller, so its icon fallback stays available.
        viewer.ensure_layout(style::READING_W)?;
        Ok(viewer)
    }

    fn build_layout(&self, width: f32) -> Result<Layout> {
        let column = (width - 2.0 * style::TEXT_PAD).max(style::MIN_TEXT_LAYOUT_W);
        let sample_width = (column - style::FONT_SAMPLE_LABEL_W).max(style::MIN_TEXT_LAYOUT_W);
        let title = format!("{} — {}", heading_name(&self.font.family), heading_name(&self.font.style));
        let (layout, height) = self.font.layout(&title, &self.heading, column)?;
        let mut rows = vec![Row { layout, label: None, y: style::TEXT_PAD, height, specimen: false, dim: false }];
        let mut y = style::TEXT_PAD + height + style::BLOCK_GAP;
        if let Some(glyphs) = &self.glyphs {
            let (layout, height) = self.font.layout(&grid_summary(glyphs.shown(), glyphs.total), &self.label, column)?;
            rows.push(Row { layout, label: None, y, height, specimen: false, dim: true });
            y += height + style::BLOCK_GAP;
            let columns = grid::Glyphs::columns(column);
            let height = y + glyphs.height(columns) + style::TEXT_PAD;
            return Ok(Layout { rows, height, grid: Some((y, columns)) });
        }
        for size in style::FONT_SAMPLE_SIZES {
            let format = self.font.format(size)?;
            let (layout, height) = self.font.layout(SENTENCE, &format, sample_width)?;
            let (label, label_height) = self.font.layout(&format!("{size:.0}"), &self.label, style::FONT_SAMPLE_LABEL_W)?;
            let height = height.max(label_height);
            rows.push(Row { layout, label: Some(label), y, height, specimen: true, dim: false });
            y += height + style::BLOCK_GAP;
        }
        let format = self.font.format(style::FONT_GLYPH_SIZE)?;
        for text in GLYPHS {
            let (layout, height) = self.font.layout(text, &format, sample_width)?;
            rows.push(Row { layout, label: None, y, height, specimen: true, dim: false });
            y += height + style::BLOCK_GAP;
        }
        Ok(Layout { rows, height: y - style::BLOCK_GAP + style::TEXT_PAD, grid: None })
    }

    fn ensure_layout(&self, width: f32) -> Result<()> {
        let width = width.clamp(style::MIN_TEXT_LAYOUT_W, style::READING_W);
        let mut cache = self.laid.borrow_mut();
        if cache.as_ref().is_none_or(|(cached, _)| *cached != width) {
            *cache = Some((width, self.build_layout(width)));
        }
        cache.as_ref().expect("font layout attempted").1.as_ref().map(|_| ()).map_err(Clone::clone)
    }

    /// What every draw starts with: lays the specimens out for this width, advances the wheel's glide by a frame,
    /// and holds the scroll to the layout. Returns the layout's height.
    fn begin_frame(&mut self, size: Size) -> Result<f32> {
        self.ensure_layout(size.w)?;
        if let Some(gliding) = self.glide.step(self.top.into()) {
            self.scroll_to(gliding as f32, size);
        }
        let cache = self.laid.borrow();
        let layout = cache.as_ref().expect("font layout attempted").1.as_ref().map_err(Clone::clone)?;
        self.top = self.top.clamp(0.0, (layout.height - size.h).max(0.0));
        Ok(layout.height)
    }

    /// Draws the rows of `span` (the page, which scrolls); the layout must be current (`ensure_layout`).
    fn draw_rows(&self, dc: &ID2D1DeviceContext, size: Size, span: Span) -> Result<()> {
        let cache = self.laid.borrow();
        let layout = cache.as_ref().expect("font layout attempted").1.as_ref().map_err(Clone::clone)?;
        let ink = gfx::brush(dc, style::TEXT)?;
        let dim = gfx::brush(dc, style::TEXT_DIM)?;
        let column_x = (size.w - size.w.min(style::READING_W)) / 2.0 + style::TEXT_PAD;
        // SAFETY: the host supplies a live device context inside BeginDraw/EndDraw and finite DIP
        // bounds. The matching Pop follows below with no fallible calls or early returns between them.
        unsafe { dc.PushAxisAlignedClip(&gfx::rect(0.0, 0.0, size.w, span.height), D2D1_ANTIALIAS_MODE_ALIASED) };
        for row in &layout.rows {
            let y = span.y_of(row.y.into());
            if y + row.height < 0.0 || y > span.height {
                continue;
            }
            let x = column_x + if row.specimen { style::FONT_SAMPLE_LABEL_W } else { 0.0 };
            // SAFETY: layouts and brushes remain owned through each draw, coordinates are finite,
            // and the active clip contains specimen drawing within the host's content area.
            unsafe {
                dc.DrawTextLayout(
                    Vector2 { X: x, Y: y },
                    &row.layout,
                    if row.dim { &dim } else { &ink },
                    D2D1_DRAW_TEXT_OPTIONS_CLIP,
                );
                if let Some(label) = &row.label {
                    dc.DrawTextLayout(Vector2 { X: column_x, Y: y }, label, &dim, D2D1_DRAW_TEXT_OPTIONS_CLIP);
                }
            }
        }
        if let (Some(glyphs), Some((grid_y, columns))) = (&self.glyphs, layout.grid) {
            glyphs.draw(
                dc,
                (column_x, span.y_of(grid_y.into())),
                columns,
                span.height,
                &ink.cast()?,
                &dim.cast()?,
                &self.grid_label,
            );
        }
        // SAFETY: this balances the single PushAxisAlignedClip above on every path that reaches it.
        unsafe { dc.PopAxisAlignedClip() };
        Ok(())
    }

    fn scroll_to(&mut self, top: f32, size: Size) -> bool {
        if self.ensure_layout(size.w).is_err() {
            return false;
        }
        let cache = self.laid.borrow();
        let Some((_, Ok(layout))) = cache.as_ref() else { return false };
        let next = top.clamp(0.0, (layout.height - size.h).max(0.0));
        if next == self.top {
            return false;
        }
        self.top = next;
        self.bar.poke();
        true
    }
}

impl Content for Font {
    fn kind(&self) -> crate::Kind {
        crate::Kind::Font
    }
    fn fit(&self, room: Size, _scale: f32) -> Size {
        let w = room.w.min(style::READING_W);
        let h = if self.ensure_layout(w).is_ok() {
            let cache = self.laid.borrow();
            cache.as_ref().and_then(|(_, result)| result.as_ref().ok()).map_or(style::FONT_PREVIEW_H, |layout| layout.height)
        } else {
            style::FONT_PREVIEW_H
        };
        Size { w, h: h.min(style::FONT_PREVIEW_H).min(room.h) }
    }

    fn draw(&mut self, _gfx: &Gfx, dc: &ID2D1DeviceContext, size: Size) -> Result<()> {
        let height = self.begin_frame(size)?;
        self.draw_rows(dc, size, Span { top: self.top.into(), height: size.h })?;
        self.bar.draw(dc, gfx::rect(0.0, 0.0, size.w, size.h), size.h, height, self.top)
    }

    fn slide(&self) -> Option<Slide> {
        self.glide.slide(self.top.into(), 0.0, 0.0)
    }

    fn draw_page(&mut self, _gfx: &Gfx, dc: &ID2D1DeviceContext, size: Size, span: Span) -> Result<bool> {
        self.ensure_layout(size.w)?;
        self.draw_rows(dc, size, span).map(|()| true)
    }

    fn draw_overlay(&mut self, _gfx: &Gfx, dc: &ID2D1DeviceContext, size: Size) -> Result<()> {
        let height = self.begin_frame(size)?;
        self.bar.draw(dc, gfx::rect(0.0, 0.0, size.w, size.h), size.h, height, self.top)
    }

    fn wheel(&mut self, notches: f32, size: Size) -> bool {
        if self.ensure_layout(size.w).is_err() {
            return false;
        }
        let height = self.laid.borrow().as_ref().and_then(|(_, laid)| laid.as_ref().ok()).map_or(0.0, |layout| layout.height);
        let (at, max) = (f64::from(self.top), f64::from((height - size.h).max(0.0)));
        let turned = self.glide.target(at) - f64::from(crate::wheel::distance(notches, style::MARKDOWN_LINE_H, size.h));
        match self.glide.turn(at, turned.clamp(0.0, max)) {
            crate::wheel::Turn::Still => false,
            crate::wheel::Turn::Jump(to) => self.scroll_to(to as f32, size),
            crate::wheel::Turn::Glide => true,
        }
    }

    fn key(&mut self, key: NavKey, size: Size) -> bool {
        let page = (size.h - 2.0 * style::TEXT_PAD).max(style::MARKDOWN_LINE_H);
        let top = match key {
            NavKey::PageUp => self.top - page,
            NavKey::PageDown => self.top + page,
            NavKey::Home => 0.0,
            NavKey::End => f32::MAX,
            _ => return false,
        };
        self.scroll_to(top, size)
    }

    fn hover(&mut self, at: Option<(f32, f32)>, _size: Size) -> bool {
        at.is_some() && self.bar.poke()
    }

    fn due(&self) -> Option<Instant> {
        [self.bar.due(), self.glide.due()].into_iter().flatten().min()
    }

    fn facts(&self) -> Option<String> {
        let face = format!("{} · {}", heading_name(&self.font.family), heading_name(&self.font.style));
        Some(if self.font.faces > 1 { format!("{face} · 1 of {}", self.font.faces) } else { face })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn woff_preflight_checks_actual_table_expansion_before_native_unpacking() {
        // One uncompressed four-byte table: 44-byte WOFF header + 20-byte directory + table data.
        let mut bytes = vec![0; 68];
        bytes[..4].copy_from_slice(b"wOFF");
        bytes[8..12].copy_from_slice(&68u32.to_be_bytes());
        bytes[12..14].copy_from_slice(&1u16.to_be_bytes());
        bytes[16..20].copy_from_slice(&32u32.to_be_bytes());
        bytes[48..52].copy_from_slice(&64u32.to_be_bytes());
        bytes[52..56].copy_from_slice(&4u32.to_be_bytes());
        bytes[56..60].copy_from_slice(&4u32.to_be_bytes());
        assert_eq!(woff_size(&bytes), Some(32));
        let mut forged = bytes.clone();
        forged[56..60].copy_from_slice(&(MAX_WEB_FONT_BYTES as u32).to_be_bytes());
        assert_eq!(woff_size(&forged), None);
        let mut outside_file = bytes.clone();
        outside_file[48..52].copy_from_slice(&68u32.to_be_bytes());
        assert_eq!(woff_size(&outside_file), None);
        let mut wrong_advertised_size = bytes.clone();
        wrong_advertised_size[16..20].copy_from_slice(&28u32.to_be_bytes());
        assert_eq!(woff_size(&wrong_advertised_size), None);
        bytes[..4].copy_from_slice(b"wOF2");
        assert_eq!(woff_size(&bytes), None);
        assert_eq!(woff_size(&[]), None);
    }

    #[test]
    fn native_loader_rejects_empty_broken_and_oversized_fonts_without_a_graphics_device() {
        struct Fixture(std::path::PathBuf);
        impl Drop for Fixture {
            fn drop(&mut self) {
                let _ = std::fs::remove_file(&self.0);
            }
        }
        let nonce = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        let fixture = Fixture(std::env::temp_dir().join(format!("peep-font-{}-{nonce}.ttf", std::process::id())));
        std::fs::write(&fixture.0, []).unwrap();
        assert!(PrivateFont::open(&fixture.0).is_err());
        std::fs::write(&fixture.0, b"This is not an OpenType font.").unwrap();
        assert!(PrivateFont::open(&fixture.0).is_err());
        let oversized = File::options().write(true).open(&fixture.0).unwrap();
        oversized.set_len(MAX_FILE_BYTES + 1).unwrap();
        drop(oversized);
        assert!(PrivateFont::open(&fixture.0).is_err());
    }

    #[test]
    fn font_input_budgets_reject_empty_truncated_and_excessive_files() {
        assert!(!bounded_file_size(0));
        assert!(!bounded_file_size(11));
        assert!(bounded_file_size(12));
        assert!(bounded_file_size(MAX_FILE_BYTES));
        assert!(!bounded_file_size(MAX_FILE_BYTES + 1));
        assert!(!bounded_face_count(0));
        assert!(bounded_face_count(MAX_FACES));
        assert!(!bounded_face_count(MAX_FACES + 1));
        assert!(!bounded_name_length(0));
        assert!(bounded_name_length(MAX_NAME_UNITS));
        assert!(!bounded_name_length(MAX_NAME_UNITS + 1));
    }

    #[test]
    fn icon_and_symbol_fonts_get_the_glyph_grid_and_text_fonts_keep_the_specimen() {
        let fonts = std::path::Path::new(r"C:\Windows\Fonts");
        let opened = |name: &str| PrivateFont::open(&fonts.join(name)).ok();
        // Windows ships these; a machine without one skips its case.
        for name in ["SegoeIcons.ttf", "segmdl2.ttf", "wingding.ttf"] {
            let Some(font) = opened(name) else { continue };
            assert!(grid::wants_grid(&font.face), "{name} gets the grid");
            let glyphs = grid::collect(&font.face).unwrap();
            assert!(glyphs.shown() > 0 && glyphs.total >= glyphs.shown() as u64, "{name}");
            assert!(glyphs.shown() <= style::FONT_GRID_MAX_GLYPHS);
        }
        for name in ["arial.ttf", "segoeui.ttf"] {
            let Some(font) = opened(name) else { continue };
            assert!(!grid::wants_grid(&font.face), "{name} keeps the specimen");
        }
    }

    #[test]
    fn the_grid_summary_says_how_much_it_shows() {
        assert_eq!(grid_summary(40, 40), "40 characters");
        assert_eq!(grid_summary(256, 1421), "First 256 of 1,421 characters");
    }

    #[test]
    fn headings_bound_unicode_names_and_keep_controls_out_of_the_layout() {
        assert_eq!(heading_name("Family\nRegular"), "Family Regular");
        assert_eq!(heading_name(&"😀".repeat(MAX_HEADING_CHARS + 1)), "😀".repeat(MAX_HEADING_CHARS) + "…");
        assert_eq!(heading_name(&"x".repeat(MAX_HEADING_CHARS)), "x".repeat(MAX_HEADING_CHARS));
    }
}
