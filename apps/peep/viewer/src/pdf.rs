//! PDF through Windows.Data.Pdf: pages stacked in one scrolling column, each rendered by Windows' own renderer
//! to pixels at the size it is drawn with. The rendering happens on a worker thread (`pdf_render`) that shares no
//! graphics object with the card, so a heavy page never freezes it: the UI thread requests pages, turns the
//! finished ones into Direct2D bitmaps each frame, and shows paper (or the page's older bitmap at another zoom)
//! until a page arrives. Only pages near the view are kept.
//!
//! Ctrl+wheel and Ctrl+= zoom the column between half and four times fit width. While the zoom moves, the pages
//! already rendered are drawn enlarged or shrunk; they are rendered again at the new size once it settles.

mod content;
mod contents;
mod draw;
mod history;
mod jump;
mod strip;
mod strip_cache;
use crate::{
    Content, Gfx, Kind, NavKey, Placement, Size, ViewState,
    cursor::{self, Shape},
    gfx::rect,
    keys,
    pdf_place::{max_hscroll, page_width, zoom_hscroll},
    pdf_render::{PageImage, Renderer, Request},
    pdf_sizes::{Aspects, Measurer, aspect_of, next_generation},
    scrollbar::Scrollbar,
    shared_file, style,
    zoom::{Panner, Zoom, zoomed},
};
use std::{
    collections::HashMap,
    ops::Range,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver, RecvTimeoutError},
    },
    time::{Duration, Instant},
};
use windows::{
    Data::Pdf::PdfDocument,
    Storage::{
        StorageFile,
        Streams::{DataWriter, IRandomAccessStream, InMemoryRandomAccessStream},
    },
    Win32::{
        Foundation::{E_FAIL, ERROR_INVALID_PASSWORD, ERROR_WRONG_PASSWORD},
        Graphics::{
            Direct2D::{
                Common::{D2D_SIZE_U, D2D1_ALPHA_MODE_PREMULTIPLIED, D2D1_PIXEL_FORMAT},
                D2D1_BITMAP_OPTIONS_NONE, D2D1_BITMAP_PROPERTIES1, D2D1_ROUNDED_RECT, ID2D1Bitmap1, ID2D1DeviceContext,
            },
            DirectWrite::{DWRITE_FONT_WEIGHT_NORMAL, DWRITE_TEXT_METRICS},
            Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM,
        },
        System::Com::{COINIT_MULTITHREADED, CoInitializeEx, CoUninitialize},
    },
    core::{Error, HRESULT, HSTRING, Interface, Result},
};

/// The largest bitmap side Direct2D is sure to accept.
const MAX_SIDE: u32 = 16384;
// DXGI_FORMAT_B8G8R8A8_UNORM stores four one-byte channels.
const BGRA_BYTES_PER_PIXEL: u64 = 4;
/// Reserve thumbnails inside the existing document bitmap budget, including queued pixels.
const PAGE_CACHE_BYTES: u64 = style::PDF_CACHE_BYTES - style::PDF_THUMB_CACHE_BYTES;
/// Avoid spinning on a corrupt page or a temporarily unavailable renderer.
const PAGE_RETRY_DELAY: Duration = Duration::from_secs(5);
/// How long `open` waits for the document to load before the card shows "Loading…" and finishes on its own. A
/// chosen budget, like the SVG viewer's `WORKER_WAIT`: the open note logs document loads of tens of milliseconds
/// on a local disk, so an ordinary PDF still opens with its first page drawn.
const LOAD_WAIT: Duration = Duration::from_millis(250);
// Existing counter measuring box, large enough for the SMALL_SIZE page label before pill padding.
const COUNTER_MEASURE_W: f32 = 200.0;
const COUNTER_MEASURE_H: f32 = 40.0;
// Existing scroll velocity filter: sample between one nominal 60 Hz frame and one second,
// and retain 40% of the previous velocity during a continuous gesture.
const SCROLL_MIN_SAMPLE_S: f32 = 1.0 / 60.0;
const SCROLL_MAX_SAMPLE_S: f32 = 1.0;
const SCROLL_NEW_WEIGHT: f32 = 0.6;
const SCROLL_GESTURE_PAUSE_S: f32 = 0.3;
// Existing half-DIP tolerance treats the end of the scrollbar as the final page.
const END_TOLERANCE_DIP: f32 = 0.5;
/// A page top within a DIP of the scroll counts as already there for Ctrl+PgDn and Ctrl+PgUp.
const PAGE_STEP_EPSILON: f32 = 1.0;

fn render_attempt<T>(retry_at: &mut Option<Instant>, now: Instant, render: impl FnOnce() -> Result<T>) -> Result<Option<T>> {
    if retry_at.is_some_and(|at| at > now) {
        return Ok(None);
    }
    match render() {
        Ok(value) => {
            *retry_at = None;
            Ok(Some(value))
        }
        Err(error) => {
            *retry_at = Some(now + PAGE_RETRY_DELAY);
            Err(error)
        }
    }
}

/// A page the worker has been asked for. Dropping it tells the worker to skip it if it hasn't started.
struct Rendering {
    cancelled: Arc<AtomicBool>,
    width: u32,
    height: u32,
    /// What the finished bitmap will hold, counted against the cache while the page renders.
    bytes: u64,
}

impl Drop for Rendering {
    fn drop(&mut self) {
        self.cancelled.store(true, Ordering::Relaxed);
    }
}

impl Drop for Pdf {
    /// Cancels what is queued first, so the worker only finishes the page it is on.
    fn drop(&mut self) {
        self.rendering.clear();
        self.strip.cancel();
    }
}

struct Cached {
    bitmap: ID2D1Bitmap1,
    /// Width in pixels it was rendered at.
    width: u32,
    height: u32,
    bytes: u64,
}

pub struct Pdf {
    strip: strip::Strip,
    /// The outline and its list (`contents.rs`).
    contents: contents::Contents,
    jump: jump::Jump,
    /// Where the view was before each jump (Backspace and Shift+Backspace).
    history: history::History,
    renderer: Renderer,
    /// Pages the worker was asked for and hasn't returned, by page number.
    rendering: HashMap<usize, Rendering>,
    /// Each page's height divided by its width; pages not measured yet have the first page's shape.
    aspects: Aspects,
    /// The worker still measuring pages, until every page has its real size.
    measurer: Option<Measurer>,
    scroll: f32,
    /// The wheel's vertical glide; zooming (Ctrl) and sideways scrolling (Shift) step at once.
    glide: crate::wheel::Glide,
    /// Counts changes to what the pages look like apart from scrolling (`Slide::revision`).
    page_revision: u64,
    /// Scroll speed in pages per second (negative is up), estimated from recent scroll steps.
    speed: f32,
    scrolled_at: Instant,
    bar: Scrollbar,
    pages: HashMap<usize, Cached>,
    zoom: Zoom,
    /// How far the pages are scrolled sideways when zoomed wider than the card, in DIPs.
    hscroll: f32,
    /// The spot the zoom holds still: the pointer, or the center for keys (DIPs from the content's top-left).
    anchor: (f32, f32),
    pointer: Option<(f32, f32)>,
    panner: Panner,
    /// The sideways and vertical scroll when the current press began.
    pan_origin: (f32, f32),
    /// Pixels per DIP at the last draw.
    scale: f32,
    /// One retry deadline per page, shared by visible and look-ahead rendering.
    failures: Vec<Option<Instant>>,
    retry_at: Option<Instant>,
    /// True once a frame has been drawn, and while pages near the view still need rendering.
    drawn: bool,
    pending: bool,
    opened_at: Instant,
    /// Timing lines for the host's log, handed over by `take_log`.
    notes: Vec<String>,
    first_frame_noted: bool,
}

/// Where the pages sit for a column `width` DIPs wide: each page's top and height, and the document's height.
struct Layout {
    tops: Vec<f32>,
    heights: Vec<f32>,
    total: f32,
}

fn layout(aspects: &[f32], width: f32) -> Layout {
    let page_w = (width - 2.0 * style::PAGE_GAP).max(1.0);
    let (mut tops, mut heights) = (Vec::with_capacity(aspects.len()), Vec::with_capacity(aspects.len()));
    let mut y = style::PAGE_GAP;
    for a in aspects {
        let h = page_w * a;
        tops.push(y);
        heights.push(h);
        y += h + style::PAGE_GAP;
    }
    Layout { tops, heights, total: y }
}

impl Layout {
    fn max_scroll(&self, view_h: f32) -> f32 {
        (self.total - view_h).max(0.0)
    }

    /// Indices of the pages that overlap the view.
    fn visible(&self, scroll: f32, view_h: f32) -> std::ops::Range<usize> {
        let first = self.tops.iter().zip(&self.heights).position(|(t, h)| t + h > scroll).unwrap_or(self.tops.len());
        let end = self.tops.iter().position(|t| *t >= scroll + view_h).unwrap_or(self.tops.len());
        first..end.max(first)
    }

    /// Where page `i` snaps to when a jump or step goes to it: its top, less the gap above it (page 0 shows its gap).
    fn page_top(&self, i: usize) -> f32 {
        (self.tops[i] - style::PAGE_GAP).max(0.0)
    }

    /// The scroll for Ctrl+PgDn (`forward`) or Ctrl+PgUp: the top of the first page that starts below `scroll`, or of
    /// the last page that starts above it, so the key moves a page even from mid-page. At either end it stays there.
    fn page_step(&self, scroll: f32, forward: bool, view_h: f32) -> f32 {
        let tops = (0..self.tops.len()).map(|i| self.page_top(i));
        if forward {
            tops.into_iter()
                .find(|top| *top > scroll + PAGE_STEP_EPSILON)
                .unwrap_or_else(|| self.max_scroll(view_h))
                .min(self.max_scroll(view_h))
        } else {
            tops.rev().find(|top| *top < scroll - PAGE_STEP_EPSILON).unwrap_or(0.0)
        }
    }

    /// The page the counter shows: the last one that starts above the middle of the view, or the last page at the end.
    fn current(&self, scroll: f32, view_h: f32) -> usize {
        if scroll >= self.max_scroll(view_h) - END_TOLERANCE_DIP {
            return self.tops.len().saturating_sub(1);
        }
        self.tops.iter().rposition(|t| *t <= scroll + view_h / 2.0).unwrap_or(0)
    }
}

/// The pages a markup edit can draw on (`crates/preview-card/docs/canvas.md`, section 13.6): every measured page in
/// view, plus one either side so a stroke that runs past the edge still maps, each with its place in the content
/// area (`left` is the column's left edge, `scroll` the vertical scroll) and its shown size in points as its
/// pixels. A page whose size isn't known yet has none, so a press on it draws nothing.
fn page_placements(aspects: &Aspects, lay: &Layout, page_w: f32, left: f32, scroll: f32, view_h: f32) -> Vec<Placement> {
    let visible = lay.visible(scroll, view_h);
    let around = visible.start.saturating_sub(1)..(visible.end + 1).min(lay.tops.len());
    around
        .filter_map(|i| {
            let (w, h) = aspects.points(i)?;
            let top = lay.tops[i] - scroll;
            Some(Placement {
                part: i as u32,
                rect: [left, top, left + page_w, top + lay.heights[i]],
                pixels: (w.round().max(1.0) as u32, h.round().max(1.0) as u32),
            })
        })
        .collect()
}

/// The scroll position that keeps the same spot of the same page at the top of the view when the layout changes
/// from `before` to `after` (pages above it were resized). Past the last page it keeps the distance to the end.
fn anchored_scroll(before: &Layout, after: &Layout, scroll: f32) -> f32 {
    let anchor = before.tops.iter().zip(&before.heights).position(|(top, height)| top + height > scroll);
    match anchor {
        Some(i) => after.tops[i] + (scroll - before.tops[i]),
        None => after.total - (before.total - scroll),
    }
}

/// The scroll that keeps the spot at card y `anchor_y` still when the layout changes from `before` to `after` (the
/// pages got wider or narrower). A spot in a page keeps its fraction of the page's height; a spot in a margin
/// keeps its distance below the page above.
fn zoom_scroll(before: &Layout, after: &Layout, scroll: f32, anchor_y: f32) -> f32 {
    let y = scroll + anchor_y;
    let mapped = match before.tops.iter().rposition(|top| *top <= y) {
        None => y,
        Some(i) => {
            let into = y - before.tops[i];
            if before.heights[i] > 0.0 && into < before.heights[i] {
                after.tops[i] + into / before.heights[i] * after.heights[i]
            } else {
                after.tops[i] + after.heights[i] + (into - before.heights[i])
            }
        }
    };
    mapped - anchor_y
}

/// The card size for a first page of the given aspect: it fills the room's height, page and margins included.
fn fit_size(aspect: f32, room: Size) -> Size {
    let gap = 2.0 * style::PAGE_GAP;
    let w = ((room.h - gap) / aspect + gap).min(room.w);
    Size { w, h: room.h }
}

fn bitmap_bytes(w: u32, h: u32) -> u64 {
    u64::from(w) * u64::from(h) * BGRA_BYTES_PER_PIXEL
}

/// Preserve the page's aspect while fitting both Direct2D's side limit and its share of the cache.
fn render_size(width: u32, aspect: f32, budget: u64) -> Option<(u32, u32)> {
    if budget < BGRA_BYTES_PER_PIXEL || !aspect.is_finite() || aspect <= 0.0 {
        return None;
    }
    let w = f64::from(width.max(1));
    let h = (w * f64::from(aspect)).max(1.0);
    let scale = (f64::from(MAX_SIDE) / w)
        .min(f64::from(MAX_SIDE) / h)
        .min((budget as f64 / (w * h * BGRA_BYTES_PER_PIXEL as f64)).sqrt())
        .min(1.0);
    let mut w = (w * scale).floor().max(1.0) as u32;
    let mut h = (h * scale).floor().max(1.0) as u32;
    // An extreme aspect can round its short side up to one pixel. Cap the long side again.
    let pixels = budget / BGRA_BYTES_PER_PIXEL;
    w = u64::from(w).min((pixels / u64::from(h)).max(1)) as u32;
    h = u64::from(h).min((pixels / u64::from(w)).max(1)) as u32;
    Some((w, h))
}

fn millis(from: Instant, to: Instant) -> f64 {
    (to - from).as_secs_f64() * 1000.0
}

/// The most of a PDF with a path past MAX_PATH that is read into memory to open it (see `memory_stream`). Chosen
/// small because the stream keeps the whole file for the life of the preview, and RAM is a laptop's limit.
const LONG_PATH_PDF_MAX_BYTES: u64 = 64 * 1024 * 1024;
/// How much of a long-path PDF goes to the in-memory stream at a time, so the file is never also held whole in a Vec.
const LONG_PATH_PDF_CHUNK_BYTES: usize = 1024 * 1024;

/// The file's bytes in an in-memory stream. `StorageFile` takes no path past MAX_PATH, and a stream wrapped
/// around the open file deadlocks the thread that waits for the document (the PDF reader calls back into the
/// stream's own apartment), so a long path's file is read here with Rust's file API (which takes long paths,
/// and shares the file) and copied in chunks. Only long paths take this route, so the cap rarely matters.
fn memory_stream(path: &Path) -> Result<IRandomAccessStream> {
    use std::io::Read;
    let mut file = std::fs::File::open(path)?;
    if file.metadata()?.len() > LONG_PATH_PDF_MAX_BYTES {
        return Err(Error::empty());
    }
    let stream = InMemoryRandomAccessStream::new()?;
    let writer = DataWriter::CreateDataWriter(&stream)?;
    let mut chunk = vec![0u8; LONG_PATH_PDF_CHUNK_BYTES];
    let mut total = 0u64;
    loop {
        let read = file.read(&mut chunk)?;
        if read == 0 {
            break;
        }
        // The length above can be out of date if the file grows while it is read.
        total += read as u64;
        if total > LONG_PATH_PDF_MAX_BYTES {
            return Err(Error::empty());
        }
        writer.WriteBytes(&chunk[..read])?;
        writer.StoreAsync()?.join()?;
    }
    // Detached, so closing the writer leaves the stream open.
    writer.DetachStream()?;
    stream.Seek(0)?;
    stream.cast()
}

/// A Direct2D bitmap from a rendered page's pixels.
fn bitmap_from(dc: &ID2D1DeviceContext, image: &PageImage) -> Result<ID2D1Bitmap1> {
    let props = D2D1_BITMAP_PROPERTIES1 {
        pixelFormat: D2D1_PIXEL_FORMAT { format: DXGI_FORMAT_B8G8R8A8_UNORM, alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED },
        dpiX: style::DIPS_PER_INCH,
        dpiY: style::DIPS_PER_INCH,
        bitmapOptions: D2D1_BITMAP_OPTIONS_NONE,
        ..Default::default()
    };
    // SAFETY: `bgra` holds `height` rows of `width * 4` bytes (made by `pdf_render::render`) and outlives the
    // call, which copies it.
    unsafe {
        dc.CreateBitmap(
            D2D_SIZE_U { width: image.width, height: image.height },
            Some(image.bgra.as_ptr().cast()),
            image.width * BGRA_BYTES_PER_PIXEL as u32,
            &props,
        )
    }
}

fn open_error(error: Error) -> crate::PreviewError {
    // Windows.Data.Pdf reports a required or wrong password as a Win32 password HRESULT.
    if [ERROR_INVALID_PASSWORD, ERROR_WRONG_PASSWORD].iter().any(|code| error.code() == HRESULT::from_win32(code.0)) {
        crate::PreviewError::PdfProtected
    } else {
        error.into()
    }
}

/// What the load worker sends back: the document, or the HRESULT of its failure (which, unlike `Error`, is plain
/// data to send between threads), what it found of the outline just before Windows read the file (`pdf_outline::look`:
/// the file's stamp, for the outline read to check it reads the same file, and the remembered outline or whether
/// there is one; only where Contents shows), and whether its Contents was pinned when it last showed (`pdf_pins`, read
/// here so the first look at the remembered list is off the UI thread).
struct Loaded {
    doc: std::result::Result<PdfDocument, HRESULT>,
    outline: Option<crate::pdf_outline::Look>,
    pinned: bool,
}

/// Loads the document at `path`: the `StorageFile` lookup, the file read, and the parse, all of which can block on a
/// slow disk. Runs on a worker thread.
pub(crate) fn load_document(path: &Path) -> Result<PdfDocument> {
    let loading = if shared_file::is_long(path) {
        PdfDocument::LoadFromStreamAsync(&memory_stream(path)?)
    } else {
        let file = StorageFile::GetFileFromPathAsync(&HSTRING::from(path.as_os_str()))?.join()?;
        PdfDocument::LoadFromFileAsync(&file)
    }?;
    loading.join()
}

/// Where the load worker finds the host's wake callback once the card has one: the worker may finish first.
type WakeSlot = Arc<Mutex<Option<Box<dyn FnOnce() + Send>>>>;

/// Opens the PDF at `path`. The document loads on a worker; the card waits up to `LOAD_WAIT` for it, so a PDF on
/// a slow disk can stall the UI thread for that long and no longer. Past that the card is a "Loading…" note that
/// swaps in the PDF when the worker is done.
pub fn open(_gfx: &Gfx, path: &Path) -> std::result::Result<Box<dyn Content>, crate::PreviewError> {
    let started = Instant::now();
    let path = std::path::absolute(path)?;
    let (send, reply) = mpsc::channel();
    let wake = WakeSlot::default();
    let (worker_path, worker_wake) = (path.clone(), Arc::clone(&wake));
    std::thread::Builder::new().name("peep-pdf-load".into()).spawn(move || {
        // SAFETY: initializes COM for this thread only, ended below if it succeeded.
        let com = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        // Taken before Windows opens the file. Accepted: `Stamp` says which swap (out and back) this can't catch.
        let outline = crate::pdf_outline::look(&worker_path);
        let pinned = outline.is_some() && crate::pdf_pins::is_pinned(&worker_path);
        let loaded = Loaded { doc: load_document(&worker_path).map_err(|error| error.code()), outline, pinned };
        if com.is_ok() {
            // SAFETY: balances the successful CoInitializeEx above.
            unsafe { CoUninitialize() };
        }
        // A closed preview dropped the receiver; there is nobody to wake.
        if send.send(loaded).is_ok()
            && let Some(wake) = worker_wake.lock().ok().and_then(|mut slot| slot.take())
        {
            wake();
        }
    })?;
    match reply.recv_timeout(LOAD_WAIT) {
        Ok(loaded) => Ok(Box::new(Pdf::from_loaded(loaded, started, &path)?)),
        Err(RecvTimeoutError::Timeout) => Ok(Box::new(Loading { path, started, reply, wake, name: None })),
        Err(RecvTimeoutError::Disconnected) => Err(Error::empty().into()),
    }
}

/// A PDF whose document is still loading on its worker.
struct Loading {
    path: PathBuf,
    started: Instant,
    reply: Receiver<Loaded>,
    wake: WakeSlot,
    name: Option<String>,
}

impl Content for Loading {
    fn pending(&self) -> bool {
        true
    }
    fn start_loading(&mut self, wake: Box<dyn FnOnce() + Send>) {
        if let Ok(mut slot) = self.wake.lock() {
            *slot = Some(wake);
        }
    }
    fn take_loaded(&mut self, gfx: &Gfx) -> Option<Box<dyn Content>> {
        let loaded = match self.reply.try_recv() {
            Ok(loaded) => loaded,
            Err(mpsc::TryRecvError::Empty) => return None,
            Err(mpsc::TryRecvError::Disconnected) => Loaded { doc: Err(E_FAIL), outline: None, pinned: false },
        };
        let mut content: Box<dyn Content> = match Pdf::from_loaded(loaded, self.started, &self.path) {
            Ok(pdf) => Box::new(pdf),
            Err(error) => crate::failed(gfx, &self.path, error.reason(Kind::Pdf)),
        };
        if let Some(name) = &self.name {
            content.set_name(name);
        }
        Some(content)
    }
    fn set_name(&mut self, name: &str) {
        self.name = Some(name.to_owned());
    }
    fn fit(&self, room: Size, _scale: f32) -> Size {
        Size { w: style::FALLBACK_W.min(room.w), h: style::FALLBACK_H.min(room.h) }
    }
    fn draw(&mut self, gfx: &Gfx, dc: &ID2D1DeviceContext, size: Size) -> Result<()> {
        crate::waiting::draw_note(gfx, dc, size, "Loading…")
    }
    // Also poll at the file-watch cadence in case the wake arrived before the card had a callback to wake.
    fn due(&self) -> Option<Instant> {
        Some(Instant::now() + Duration::from_millis(style::FILE_WATCH_MS))
    }
}

impl Pdf {
    /// The PDF at `path` for what the load worker sent.
    fn from_loaded(loaded: Loaded, started: Instant, path: &Path) -> std::result::Result<Pdf, crate::PreviewError> {
        let doc = loaded.doc.map_err(|code| open_error(Error::from(code)))?;
        let doc_loaded = Instant::now();
        if doc.IsPasswordProtected()? {
            return Err(crate::PreviewError::PdfProtected);
        }
        let count = doc.PageCount()?;
        if count == 0 {
            return Err(crate::PreviewError::PdfEmpty);
        }
        // Only the first page is needed to size the card; a worker measures the other pages.
        let first_size = doc.GetPage(0)?.Size()?;
        let first = aspect_of(first_size.Width, first_size.Height);
        let first_measured = Instant::now();
        let generation = next_generation();
        let first_width = first_size.Width.max(0.0) * crate::pdf_sizes::POINTS_PER_DIP;
        let mut aspects = Aspects::new(generation, count as usize, first, first_width);
        let measurer = Measurer::spawn(doc.clone(), generation, count, first);
        if measurer.is_none() {
            aspects.accept_placeholders();
        }
        let note = format!(
            "pdf open: {count} pages; document loaded after {:.0} ms, first page size {:.0} ms",
            millis(started, doc_loaded),
            millis(doc_loaded, first_measured),
        );
        let renderer = Renderer::spawn(doc)?;
        Ok(Pdf {
            strip: strip::Strip::default(),
            contents: contents::Contents::start(path, count as usize, loaded.outline, loaded.pinned),
            jump: jump::Jump::default(),
            history: history::History::default(),
            renderer,
            rendering: HashMap::new(),
            aspects,
            measurer,
            scroll: 0.0,
            glide: crate::wheel::Glide::default(),
            page_revision: 0,
            speed: 0.0,
            scrolled_at: Instant::now(),
            bar: Scrollbar::default(),
            pages: HashMap::new(),
            zoom: Zoom::new(),
            hscroll: 0.0,
            anchor: (0.0, 0.0),
            pointer: None,
            panner: Panner::default(),
            pan_origin: (0.0, 0.0),
            scale: 1.0,
            failures: vec![None; count as usize],
            retry_at: None,
            drawn: false,
            pending: false,
            opened_at: started,
            notes: vec![note],
            first_frame_noted: false,
        })
    }

    /// Takes in the pages the worker has finished since the last frame. A page that failed keeps its older
    /// bitmap or paper, and waits `PAGE_RETRY_DELAY` before another try.
    fn collect_rendered(&mut self, dc: &ID2D1DeviceContext) {
        while let Some(done) = self.renderer.take() {
            if done.thumbnail {
                self.strip.collect(done, dc);
                continue;
            }
            let wanted = self.rendering.get(&done.page).is_some_and(|r| (r.width, r.height) == (done.width, done.height));
            if !wanted {
                continue;
            }
            let Some(rendering) = self.rendering.remove(&done.page) else { continue };
            match done.image.and_then(|image| bitmap_from(dc, &image)) {
                Ok(bitmap) => {
                    self.failures[done.page] = None;
                    let (width, height, bytes) = (rendering.width, rendering.height, rendering.bytes);
                    self.pages.insert(done.page, Cached { bitmap, width, height, bytes });
                    self.page_revision += 1;
                }
                Err(_) => self.failures[done.page] = Some(Instant::now() + PAGE_RETRY_DELAY),
            }
        }
    }

    /// The first frame's wait for page `page`, for at most `PDF_FIRST_PAGE_WAIT_MS` after `from`, so the card
    /// opens with its page drawn. Gives up early if the page isn't on the worker or has failed.
    fn wait_for_page(&mut self, page: usize, from: Instant, dc: &ID2D1DeviceContext) {
        let deadline = from + Duration::from_millis(style::PDF_FIRST_PAGE_WAIT_MS);
        self.collect_rendered(dc);
        while self.rendering.contains_key(&page) {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                break;
            }
            self.renderer.wait(left);
            self.collect_rendered(dc);
        }
    }

    /// Bytes held by cached pages and by renders under way.
    fn cache_used(&self) -> u64 {
        self.pages.values().map(|c| c.bytes).sum::<u64>() + self.rendering.values().map(|r| r.bytes).sum::<u64>()
    }

    /// Scrolls the view to keep the spot under the zoom's anchor still as the zoom goes from `before` to `after`.
    fn rezoom(&mut self, view_w: f32, before: f32, after: f32) {
        if before == after {
            return;
        }
        let (was, now) = (page_width(view_w, before), page_width(view_w, after));
        self.hscroll = zoom_hscroll(view_w, was, self.hscroll, now, self.anchor.0);
        let gap = 2.0 * style::PAGE_GAP;
        self.scroll =
            zoom_scroll(&layout(&self.aspects, was + gap), &layout(&self.aspects, now + gap), self.scroll, self.anchor.1);
    }

    /// Aims the zoom at `target` (within the PDF range), holding the spot `anchor` still. True if it changed.
    fn zoom_to(&mut self, target: f32, anchor: (f32, f32), size: Size) -> bool {
        let target = target.clamp(style::PDF_ZOOM_MIN, style::PDF_ZOOM_MAX);
        if (target - self.zoom.target()).abs() < f32::EPSILON {
            return false;
        }
        self.anchor = anchor;
        let before = self.zoom.value();
        self.zoom.aim(target);
        // With animations off the zoom jumped, and no frame will step it.
        self.rezoom(self.main_size(size).w, before, self.zoom.value());
        true
    }

    /// True when the pages are wider than the card, so a drag can move them sideways.
    fn pannable(&self, size: Size) -> bool {
        let size = self.main_size(size);
        max_hscroll(size.w, page_width(size.w, self.zoom.value())) > 0.0
    }

    /// The grab hand while the pages can be panned, else the arrow, whenever the pointer is over the content (`size`,
    /// the whole content area).
    fn show_cursor(&self, size: Size) {
        let pages = self.split(size).1;
        if self.pointer.is_some() {
            cursor::set(if self.panner.dragging() {
                Shape::Grabbing
            } else if self.pannable(pages) && !self.over_strip(pages) && !self.pointer_over_contents(size) {
                Shape::Grab
            } else {
                Shape::Arrow
            });
        }
    }

    fn scroll_sideways(&mut self, x: f32, size: Size) -> bool {
        let size = self.main_size(size);
        let x = x.clamp(0.0, max_hscroll(size.w, page_width(size.w, self.zoom.value())));
        if (x - self.hscroll).abs() <= f32::EPSILON {
            return false;
        }
        self.hscroll = x;
        self.page_revision += 1;
        self.bar.poke();
        true
    }

    /// Makes sure page `i` is cached at the width it is drawn with, or on its way: a page at another size keeps
    /// its older bitmap until the new render finishes.
    fn ensure(&mut self, i: usize, page_w: f32, scale: f32, budget: u64, visible: &Range<usize>) -> Result<()> {
        // An unmeasured page has a guessed shape, so rendering it now would stretch it; it shows paper until measured.
        if !self.aspects.is_measured(i) {
            return Ok(());
        }
        let want = ((page_w * scale).round() as u32).clamp(1, MAX_SIDE);
        let (w, h) = render_size(want, self.aspects[i], budget).ok_or_else(windows::core::Error::empty)?;
        if self.pages.get(&i).is_some_and(|c| (c.width, c.height) == (w, h)) {
            self.failures[i] = None;
            return Ok(());
        }
        if self.rendering.get(&i).is_some_and(|r| (r.width, r.height) == (w, h)) {
            return Ok(());
        }
        if self.failures[i].is_some_and(|at| at > Instant::now()) {
            return Ok(());
        }
        // A render at a size no longer wanted is dropped, which cancels it.
        self.rendering.remove(&i);
        if self.rendering.len() >= style::PDF_RENDERS_AT_ONCE {
            return Ok(());
        }
        // Release enough look-ahead pages before allocating the replacement.
        let bytes = bitmap_bytes(w, h);
        while self.cache_used() + bytes > PAGE_CACHE_BYTES {
            let victim = self
                .pages
                .keys()
                .copied()
                .filter(|p| !visible.contains(p))
                .max_by_key(|p| p.abs_diff(i))
                // Then pages in view still at an older zoom: they are about to be rendered again anyway.
                .or_else(|| {
                    let current = |p: usize, c: &Cached| render_size(want, self.aspects[p], budget) == Some((c.width, c.height));
                    self.pages.iter().find(|(p, c)| !current(**p, c)).map(|(p, _)| *p)
                });
            let Some(victim) = victim else { return Err(windows::core::Error::empty()) };
            self.pages.remove(&victim);
        }
        let mut retry_at = self.failures[i];
        let cancelled = Arc::new(AtomicBool::new(false));
        let request =
            Request { thumbnail: false, page: i, width: w, height: h, cancelled: Arc::clone(&cancelled), page_colors: false };
        let result = render_attempt(&mut retry_at, Instant::now(), || {
            if self.renderer.request(request) { Ok(()) } else { Err(Error::empty()) }
        });
        self.failures[i] = retry_at;
        if result?.is_some() {
            self.rendering.insert(i, Rendering { cancelled, width: w, height: h, bytes });
        }
        Ok(())
    }

    /// The pages the view is heading toward: as many as it covers in `LOOKAHEAD_S` at its current speed.
    fn ahead(&self, visible: &Range<usize>) -> Range<usize> {
        let n = ((self.speed.abs() * style::LOOKAHEAD_S).ceil() as usize).clamp(style::PDF_AHEAD_MIN, style::PDF_AHEAD_MAX);
        if self.speed < 0.0 {
            visible.start.saturating_sub(n)..visible.start
        } else {
            visible.end.min(self.aspects.len())..(visible.end + n).min(self.aspects.len())
        }
    }

    /// The nearest page in the look-ahead window that isn't cached at width `w` and still fits the budget.
    fn next_ahead(&self, ahead: &Range<usize>, w: u32, budget: u64) -> Option<usize> {
        let used = self.cache_used();
        let mut nearest: Vec<usize> = ahead.clone().collect();
        if self.speed < 0.0 {
            nearest.reverse();
        }
        nearest.into_iter().filter(|i| self.aspects.is_measured(*i)).find(|i| {
            let Some((w, h)) = render_size(w, self.aspects[*i], budget) else { return false };
            self.failures[*i].is_none_or(|at| at <= Instant::now())
                && self.rendering.get(i).is_none_or(|r| (r.width, r.height) != (w, h))
                && self.pages.get(i).is_none_or(|c| (c.width, c.height) != (w, h))
                && used + bitmap_bytes(w, h) <= PAGE_CACHE_BYTES
        })
    }

    /// Drops pages outside the view, the look-ahead window, and one page behind, then the farthest others
    /// until the cache fits its budget.
    fn evict(&mut self, visible: &Range<usize>, ahead: &Range<usize>) {
        let keep = visible.start.saturating_sub(1).min(ahead.start)..(visible.end + 1).max(ahead.end);
        self.pages.retain(|i, _| keep.contains(i));
        self.rendering.retain(|i, _| keep.contains(i));
        for (i, failure) in self.failures.iter_mut().enumerate() {
            if !keep.contains(&i) {
                *failure = None;
            }
        }
        let mid = (visible.start + visible.end) / 2;
        while self.cache_used() > PAGE_CACHE_BYTES {
            let victim = self.pages.keys().copied().filter(|i| !visible.contains(i)).max_by_key(|i| i.abs_diff(mid));
            match victim {
                Some(i) => self.pages.remove(&i),
                None => break,
            };
        }
    }

    /// Applies page sizes the worker has measured since the last frame, keeping the content in view where it was:
    /// pages above the view that grew or shrank move the scroll position by the same amount.
    fn apply_measured(&mut self, width: f32) {
        let Some(measurer) = self.measurer.as_mut() else { return };
        if !measurer.has_news() {
            return;
        }
        let before = layout(&self.aspects, width);
        if measurer.drain(&mut self.aspects) {
            self.scroll = anchored_scroll(&before, &layout(&self.aspects, width), self.scroll);
            self.page_revision += 1;
        }
        if self.aspects.complete() {
            self.measurer = None;
            let note = format!(
                "pdf: all {} page sizes measured {:.0} ms after open",
                self.aspects.len(),
                millis(self.opened_at, Instant::now())
            );
            self.notes.push(note);
        }
    }

    /// The pages' layout at the zoom now.
    fn column_layout(&self, size: Size) -> Layout {
        let size = self.main_size(size);
        layout(&self.aspects, page_width(size.w, self.zoom.value()) + 2.0 * style::PAGE_GAP)
    }

    fn scroll_to(&mut self, y: f32, size: Size) -> bool {
        let lay = self.column_layout(size);
        let y = y.clamp(0.0, lay.max_scroll(size.h));
        if (y - self.scroll).abs() <= f32::EPSILON {
            return false;
        }
        // The same speed estimate as every scrolling list: a held key or a flicked wheel reads as fast,
        // a single step after a pause as slow.
        let dt = self.scrolled_at.elapsed().as_secs_f32();
        self.scrolled_at = Instant::now();
        let step =
            (y - self.scroll) / (lay.total / self.aspects.len() as f32) / dt.clamp(SCROLL_MIN_SAMPLE_S, SCROLL_MAX_SAMPLE_S);
        self.speed = if dt < SCROLL_GESTURE_PAUSE_S && step.signum() == self.speed.signum() {
            SCROLL_NEW_WEIGHT * step + (1.0 - SCROLL_NEW_WEIGHT) * self.speed
        } else {
            step
        };
        self.scroll = y;
        self.bar.poke();
        true
    }

    fn counter(&self, gfx: &Gfx, dc: &ID2D1DeviceContext, size: Size, current: usize) -> Result<()> {
        let label = match self.jump.text() {
            Some(digits) => format!("Go to {digits}"),
            None => format!("{} of {}", current + 1, self.aspects.len()),
        };
        let format = gfx.format(style::UI_FONT, style::SMALL_SIZE, DWRITE_FONT_WEIGHT_NORMAL)?;
        let text = gfx.layout(&label, &format, COUNTER_MEASURE_W, COUNTER_MEASURE_H)?;
        let mut m = DWRITE_TEXT_METRICS::default();
        unsafe { text.GetMetrics(&mut m)? };
        let (w, h) =
            (m.widthIncludingTrailingWhitespace.ceil() + 2.0 * style::PILL_PAD_X, m.height.ceil() + 2.0 * style::PILL_PAD_Y);
        let (right, bottom) = (size.w - style::PILL_MARGIN, size.h - style::PILL_MARGIN);
        let area = rect(right - w, bottom - h, right, bottom);
        let pill = D2D1_ROUNDED_RECT { rect: area, radiusX: h / 2.0, radiusY: h / 2.0 };
        // Opaque, in the title row's color: the see-through scrim it had turned light gray over a page and near black
        // over the gap between pages, so it flashed as pages scrolled under it (hand check, 2026-11-16).
        unsafe { dc.FillRoundedRectangle(&pill, &crate::brush(dc, style::HEADER)?) };
        crate::draw_text(dc, &label, &format, area_inset(area), style::TEXT)
    }
}

fn area_inset(
    a: windows::Win32::Graphics::Direct2D::Common::D2D_RECT_F,
) -> windows::Win32::Graphics::Direct2D::Common::D2D_RECT_F {
    rect(a.left + style::PILL_PAD_X, a.top + style::PILL_PAD_Y, a.right - style::PILL_PAD_X, a.bottom - style::PILL_PAD_Y)
}

#[cfg(test)]
mod tests;
