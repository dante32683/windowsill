//! SVG through resvg: parsed once, rasterized at the size it is drawn, so vector art stays sharp at any
//! size. Parsing and every rasterization run on one worker thread, because what a document costs depends on its
//! filters and blurs, not its size, and the UI thread must never wait on that. Slow or oversized documents use
//! the host's normal icon fallback.
//!
//! The worker parses and draws a first bitmap while `open` waits at most `WORKER_WAIT`; past that the card is the
//! "timed out" fallback. After that the preview draws the bitmap it has, scaled, and asks the worker for the exact
//! size in the background (resize, zoom, a different display scale), swapping the sharper bitmap in when it lands.
//!
//! The wheel, Ctrl+=, and a drag zoom and pan as they do a photo (`zoom.rs`), and the art is drawn again at the
//! zoom it settles on, so it stays sharp. Up to the bitmap caps the worker draws the whole art at that size, and
//! panning needs nothing new. Past them it draws only the part in view (a `Region`), over the whole-art bitmap,
//! which shows, enlarged, wherever a pan uncovers art the part doesn't reach until the next part lands.

#[path = "svg/limits.rs"]
mod limits;
#[path = "svg/source.rs"]
mod source;
use source::{parse_svg, read_source};

use crate::{
    Content, Gfx, Kind, NavKey, Size,
    cursor::{self, Shape},
    gfx::rect,
    style,
    zoom::{Panner, Zoom, clamp_pan, pan_about, zoomed},
};
use std::{
    path::Path,
    sync::{
        Arc, LazyLock, Once,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver, Sender, SyncSender, TryRecvError},
    },
    time::{Duration, Instant},
};
use windows::{
    Win32::Graphics::{
        Direct2D::{
            Common::{D2D_RECT_F, D2D_SIZE_U, D2D1_ALPHA_MODE_PREMULTIPLIED, D2D1_PIXEL_FORMAT},
            D2D1_ANTIALIAS_MODE_ALIASED, D2D1_BITMAP_OPTIONS_NONE, D2D1_BITMAP_PROPERTIES1,
            D2D1_INTERPOLATION_MODE_HIGH_QUALITY_CUBIC, ID2D1Bitmap1, ID2D1DeviceContext,
        },
        Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM,
    },
    core::{Error, Result},
};

/// Existing SVG render cap; paired with MAX_PIXELS to bound CPU and GPU copies.
const MAX_SIDE: u32 = 8192;
// Bound both the parser's input and the CPU bitmap (16 MiB before its GPU copy).
pub(crate) const MAX_SOURCE_BYTES: usize = 4 * 1024 * 1024;
const MAX_PIXELS: u64 = 4 * 1024 * 1024;
/// How long `open` waits for the worker to parse the document and draw its first bitmap. A chosen budget: an
/// ordinary icon or illustration finishes well inside it, and a hostile filter stack fails the preview after it.
const WORKER_WAIT: Duration = Duration::from_millis(250);
/// The long side, in pixels, of the first bitmap. It is drawn before the card's real size is known, so it is a
/// middle size that a card enlarges or shrinks smoothly until the exact one arrives.
const FIRST_BITMAP_SIDE: f32 = 1024.0;
/// How often `due` asks the host to draw again while a bitmap is on its way.
const BITMAP_POLL: Duration = Duration::from_millis(16);
/// Smallest difference from fit that counts as zoomed.
const ZOOM_EPSILON: f32 = 1e-3;
/// How far, in DIPs, a part's edge may fall short of the art in view and still count as covering it (rounding).
const COVER_SLACK: f32 = 0.5;

// BGRA uses one byte per channel: blue, green, red, and alpha (DXGI_FORMAT_B8G8R8A8_UNORM).
const BGRA_BYTES_PER_PIXEL: u32 = 4;
/// `render_frame` doesn't halve a bitmap whose long side would end up under this.
const MIN_REDUCED_SIDE: u32 = 256;

static FONTS: LazyLock<Arc<resvg::usvg::fontdb::Database>> = LazyLock::new(|| {
    let mut db = resvg::usvg::fontdb::Database::new();
    db.load_system_fonts();
    Arc::new(db)
});
static FONT_WARMUP: Once = Once::new();
/// True while a worker is parsing a document or drawing its first bitmap: the work that can run away on a hostile
/// file and outlive the `WORKER_WAIT` that gave up on it. `open` refuses a new document meanwhile, so timed-out
/// workers can't pile up. A worker waiting for requests, or drawing a later size, doesn't count: arrowing from one
/// SVG to the next (or a reload after an edit) opens the new one while the old preview is still alive.
static STARTING: AtomicBool = AtomicBool::new(false);

/// Holds `STARTING` for the worker's start-up and clears it when dropped, even on a panic.
struct StartingGuard;

impl Drop for StartingGuard {
    fn drop(&mut self) {
        STARTING.store(false, Ordering::Release);
    }
}

pub(crate) fn warm_up() {
    FONT_WARMUP.call_once(|| {
        std::thread::spawn(|| {
            LazyLock::force(&FONTS);
        });
    });
}

/// A bitmap's place in the art: the art drawn `full` pixels big, and the rectangle of that drawing the bitmap
/// holds. Whole numbers, so the one asked for and the one received compare exactly.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Region {
    full: (u32, u32),
    origin: (u32, u32),
    size: (u32, u32),
}

impl Region {
    /// The whole art, `size` pixels big.
    fn whole(size: (u32, u32)) -> Region {
        Region { full: size, origin: (0, 0), size }
    }

    fn is_whole(&self) -> bool {
        self.origin == (0, 0) && self.size == self.full
    }

    /// Where this region lies when the whole art is drawn at `art` (x, y, width, height): left, top, right, bottom.
    fn on(&self, art: (f32, f32, f32, f32)) -> (f32, f32, f32, f32) {
        let (x, y, w, h) = art;
        let (kx, ky) = (w / self.full.0 as f32, h / self.full.1 as f32);
        (
            x + self.origin.0 as f32 * kx,
            y + self.origin.1 as f32 * ky,
            x + (self.origin.0 + self.size.0) as f32 * kx,
            y + (self.origin.1 + self.size.1) as f32 * ky,
        )
    }
}

/// The bitmap to draw for art shown at `art` (x, y, width, height, in pixels) in a view `view` pixels big with its
/// corner at the origin: the whole art when that is within the bitmap caps, else the part of it in view, drawn
/// smaller if even that is over the caps.
fn wanted_region(art: (f32, f32, f32, f32), view: (f32, f32)) -> Region {
    let (ax, ay, aw, ah) = art;
    let whole = raster_size(aw, ah);
    if (whole.0, whole.1) == (aw.max(1.0).floor() as u32, ah.max(1.0).floor() as u32) {
        return Region::whole(whole);
    }
    let (x0, y0) = ((-ax).clamp(0.0, aw), (-ay).clamp(0.0, ah));
    let (x1, y1) = ((view.0 - ax).clamp(x0, aw), (view.1 - ay).clamp(y0, ah));
    let (vw, vh) = (f64::from(x1 - x0).max(1.0), f64::from(y1 - y0).max(1.0));
    let k = (f64::from(MAX_SIDE) / vw).min(f64::from(MAX_SIDE) / vh).min((MAX_PIXELS as f64 / (vw * vh)).sqrt()).min(1.0) as f32;
    let full = (((aw * k).round() as u32).max(1), ((ah * k).round() as u32).max(1));
    let origin = (((x0 * k).floor() as u32).min(full.0 - 1), ((y0 * k).floor() as u32).min(full.1 - 1));
    let w = (((x1 * k).ceil() as u32).min(full.0) - origin.0).clamp(1, MAX_SIDE);
    let h = (((y1 * k).ceil() as u32).min(full.1) - origin.1).clamp(1, MAX_SIDE);
    // Rounding outward must not carry the bitmap over the area cap.
    Region { full, origin, size: (w, h.min((MAX_PIXELS / u64::from(w)).max(1) as u32)) }
}

/// How far past fit the art may be zoomed: `IMAGE_MAX_ZOOM` times its natural size, or times its fit size where
/// that is larger (art has no pixels to count, and a small icon is already shown enlarged).
fn zoom_limit(fit_w: f32, natural_w: f32) -> f32 {
    style::IMAGE_MAX_ZOOM * (natural_w / fit_w).max(1.0)
}

/// Premultiplied BGRA pixels, ready for Direct2D.
struct Frame {
    width: u32,
    height: u32,
    region: Region,
    bgra: Vec<u8>,
}

/// What the worker sends once the document is parsed and its first bitmap is drawn.
struct Ready {
    /// Natural size in DIPs.
    width: f32,
    height: f32,
    first: Frame,
}

/// The preview's end of the worker. The worker exits when `requests` is dropped.
struct Worker {
    /// The bitmap to draw next.
    requests: Sender<Region>,
    frames: Receiver<Frame>,
    /// Set by the worker after it sends a frame and cleared when the preview takes it, so `due` can tell a frame
    /// is waiting without taking it.
    frame_waiting: Arc<AtomicBool>,
}

pub struct Svg {
    /// Natural size in DIPs.
    width: f32,
    height: f32,
    /// None once the worker is gone (it failed on a later size): the last bitmap stays on screen.
    worker: Option<Worker>,
    /// The bitmap asked of the worker and not yet received.
    pending: Option<Region>,
    /// The newest frame received and not yet turned into a bitmap (that needs the device context).
    arrived: Option<Frame>,
    /// The whole art, at the size it was last drawn whole.
    base: Option<(ID2D1Bitmap1, Region)>,
    /// The part in view, while the art is zoomed past what one bitmap of the whole can hold.
    detail: Option<(ID2D1Bitmap1, Region)>,
    /// Zoom relative to fit, eased.
    zoom: Zoom,
    /// The offset of the zoomed art's center from the area's center, in DIPs.
    pan: (f32, f32),
    /// The spot the zoom holds still, measured from the area's center.
    anchor: (f32, f32),
    /// Where the pointer is over the content, if it is.
    pointer: Option<(f32, f32)>,
    panner: Panner,
    /// The pan when the press that drags it began.
    pan_origin: (f32, f32),
    /// Pixels per DIP at the last draw.
    scale: f32,
    /// The art draws over the checkerboard (`backing.rs`), decided from the first bitmap.
    backing: bool,
}

impl Svg {
    pub fn open(_gfx: &Gfx, path: &Path) -> std::result::Result<Svg, crate::PreviewError> {
        Svg::start(path, WORKER_WAIT)
    }

    /// Starts the worker and waits up to `wait` for its first bitmap. Needs no graphics device, so tests call it
    /// directly.
    fn start(path: &Path, wait: Duration) -> std::result::Result<Svg, crate::PreviewError> {
        let path = path.to_path_buf();
        let (ready_tx, ready_rx) = mpsc::sync_channel(1);
        let (requests_tx, requests_rx) = mpsc::channel();
        let (frames_tx, frames_rx) = mpsc::channel();
        if STARTING.compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire).is_err() {
            return Err(crate::PreviewError::SvgBusy);
        }
        let guard = StartingGuard;
        let frame_waiting = Arc::new(AtomicBool::new(false));
        let worker_waiting = Arc::clone(&frame_waiting);
        spawn_worker(move || run_worker(&path, ready_tx, requests_rx, frames_tx, &worker_waiting, guard))?;
        let ready = ready_rx.recv_timeout(wait).map_err(|error| match error {
            mpsc::RecvTimeoutError::Timeout => crate::PreviewError::SvgTimeout,
            mpsc::RecvTimeoutError::Disconnected => crate::PreviewError::from(Error::empty()),
        })?;
        let ready = ready?;
        let first = &ready.first;
        let backing = crate::backing::wants_buffer(
            &first.bgra,
            first.width,
            first.height,
            first.width as usize * BGRA_BYTES_PER_PIXEL as usize,
        );
        Ok(Svg {
            backing,
            width: ready.width,
            height: ready.height,
            worker: Some(Worker { requests: requests_tx, frames: frames_rx, frame_waiting }),
            pending: None,
            arrived: Some(ready.first),
            base: None,
            detail: None,
            zoom: Zoom::new(),
            pan: (0.0, 0.0),
            anchor: (0.0, 0.0),
            pointer: None,
            panner: Panner::default(),
            pan_origin: (0.0, 0.0),
            scale: 1.0,
        })
    }

    /// Where the art sits in `area` at fit (zoom 1): x, y, width, height.
    fn fit_rect(&self, area: Size) -> (f32, f32, f32, f32) {
        place(self.width, self.height, area)
    }

    /// How big the art is drawn now, in DIPs.
    fn shown(&self, area: Size) -> (f32, f32) {
        let (_, _, w, h) = self.fit_rect(area);
        let z = self.zoom.value();
        (w * z, h * z)
    }

    /// True when the zoomed art is bigger than the area, so a drag can move it.
    fn pannable(&self, area: Size) -> bool {
        let (w, h) = self.shown(area);
        w > area.w + ZOOM_EPSILON || h > area.h + ZOOM_EPSILON
    }

    /// Moves the pan by the same step the zoom took, so the anchor stays under the pointer.
    fn rezoom(&mut self, before: f32, after: f32) {
        if before != after {
            self.pan = (pan_about(self.pan.0, self.anchor.0, before, after), pan_about(self.pan.1, self.anchor.1, before, after));
        }
    }

    fn zoom_limit(&self, area: Size) -> f32 {
        let (_, _, fit_w, _) = self.fit_rect(area);
        zoom_limit(fit_w, self.width)
    }

    /// Aims the zoom at `target`, holding the spot `anchor` (from the area's center) still. True if it changed.
    fn zoom_to(&mut self, target: f32, anchor: (f32, f32), area: Size) -> bool {
        let target = target.clamp(1.0, self.zoom_limit(area));
        if (target - self.zoom.target()).abs() < f32::EPSILON {
            return false;
        }
        self.anchor = anchor;
        let before = self.zoom.value();
        self.zoom.aim(target);
        // With animations off the zoom jumped, and no frame will step it.
        self.rezoom(before, self.zoom.value());
        true
    }

    /// The grab hand while the art can be panned, else the arrow, whenever the pointer is over the content.
    fn show_cursor(&self, area: Size) {
        if self.pointer.is_some() {
            cursor::set(if self.panner.dragging() {
                Shape::Grabbing
            } else if self.pannable(area) {
                Shape::Grab
            } else {
                Shape::Arrow
            });
        }
    }

    /// Moves a frame from the worker into `arrived`, keeping only the newest.
    fn receive(&mut self) {
        let Some(worker) = &self.worker else { return };
        worker.frame_waiting.store(false, Ordering::Release);
        loop {
            match worker.frames.try_recv() {
                Ok(frame) => {
                    self.arrived = Some(frame);
                    self.pending = None;
                }
                Err(TryRecvError::Empty) => return,
                Err(TryRecvError::Disconnected) => {
                    self.worker = None;
                    self.pending = None;
                    return;
                }
            }
        }
    }

    /// Asks the worker for the bitmap `wanted` if the one held is another and none is on its way.
    fn request(&mut self, wanted: Region) {
        let held = if wanted.is_whole() { &self.base } else { &self.detail }.as_ref().map(|(_, region)| *region);
        if self.pending.is_some() || held == Some(wanted) || self.arrived.as_ref().is_some_and(|f| f.region == wanted) {
            return;
        }
        let Some(worker) = &self.worker else { return };
        if worker.requests.send(wanted).is_ok() {
            self.pending = Some(wanted);
        } else {
            self.worker = None;
        }
    }
}

/// Runs `work` on a thread whose stack holds the deepest document `parse_svg` admits.
fn spawn_worker(work: impl FnOnce() + Send + 'static) -> std::result::Result<(), Error> {
    std::thread::Builder::new().stack_size(source::WORKER_STACK_BYTES).spawn(work).map(drop).map_err(Error::from)
}

/// The worker thread: parse, draw the first bitmap, report, then draw whatever bitmaps are asked for until the
/// preview goes away. A parse or draw that fails is reported (before `ready`) or ends the thread (after it).
/// `starting` is released once the first bitmap is drawn or the start-up fails.
fn run_worker(
    path: &Path,
    ready: SyncSender<std::result::Result<Ready, crate::PreviewError>>,
    requests: Receiver<Region>,
    frames: Sender<Frame>,
    frame_waiting: &AtomicBool,
    starting: StartingGuard,
) {
    let tree = match read_source(std::fs::File::open(path).map_err(Error::from)).and_then(|data| parse_svg(&data, path.parent()))
    {
        Ok(tree) => tree,
        Err(error) => {
            let _ = ready.send(Err(error));
            return;
        }
    };
    let size = tree.size();
    let (width, height) = (size.width(), size.height());
    if !(width.is_finite() && height.is_finite()) || width < 1.0 || height < 1.0 {
        let _ = ready.send(Err(Error::empty().into()));
        return;
    }
    let (first_w, first_h) = first_raster_size(width, height);
    let Some(first) = render_frame(&tree, (width, height), Region::whole((first_w, first_h))) else {
        let _ = ready.send(Err(Error::empty().into()));
        return;
    };
    drop(starting);
    // A timed-out open has dropped the receiver; the worker then stops instead of waiting for requests.
    if ready.send(Ok(Ready { width, height, first })).is_err() {
        return;
    }
    while let Ok(mut wanted) = requests.recv() {
        // Draw only the newest of the bitmaps asked for while the last one was drawing.
        while let Ok(newer) = requests.try_recv() {
            wanted = newer;
        }
        let Some(frame) = render_frame(&tree, (width, height), wanted) else { return };
        if frames.send(frame).is_err() {
            return;
        }
        frame_waiting.store(true, Ordering::Release);
    }
}

/// Draws the `region` of `tree`, whose natural size is `natural` DIPs, into a bitmap. resvg's layers grow with the
/// bitmap it draws (up to 25 times its area when zoomed in), so one whose layers would take too much memory is drawn
/// at half the size, which the card stretches, again and again; `None` when even a small one's don't fit.
fn render_frame(tree: &resvg::usvg::Tree, natural: (f32, f32), region: Region) -> Option<Frame> {
    let (mut width, mut height) = region.size;
    let transform = loop {
        let transform =
            resvg::tiny_skia::Transform::from_scale(region.full.0 as f32 / natural.0, region.full.1 as f32 / natural.1)
                .post_translate(-(region.origin.0 as f32), -(region.origin.1 as f32))
                .post_scale(width as f32 / region.size.0 as f32, height as f32 / region.size.1 as f32);
        if limits::fits_in_memory(tree, transform, (width, height)) {
            break transform;
        }
        if width.max(height) < 2 * MIN_REDUCED_SIDE {
            return None;
        }
        (width, height) = (width.div_ceil(2), height.div_ceil(2));
    };
    let mut pixmap = resvg::tiny_skia::Pixmap::new(width, height)?;
    resvg::render(tree, transform, &mut pixmap.as_mut());
    let mut bgra = pixmap.take();
    rgba_to_bgra(&mut bgra);
    Some(Frame { width, height, region, bgra })
}

/// The first bitmap's size: the art's own size, raised to the minimum side the card draws it at, held to
/// `FIRST_BITMAP_SIDE`.
fn first_raster_size(w: f32, h: f32) -> (u32, u32) {
    let up = (style::SVG_MIN_SIDE / w.max(h)).max(1.0);
    let down = (FIRST_BITMAP_SIDE / (w.max(h) * up)).min(1.0);
    raster_size(w * up * down, h * up * down)
}

fn create_bitmap(dc: &ID2D1DeviceContext, frame: &Frame) -> Result<ID2D1Bitmap1> {
    let props = D2D1_BITMAP_PROPERTIES1 {
        pixelFormat: D2D1_PIXEL_FORMAT { format: DXGI_FORMAT_B8G8R8A8_UNORM, alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED },
        dpiX: style::DIPS_PER_INCH,
        dpiY: style::DIPS_PER_INCH,
        bitmapOptions: D2D1_BITMAP_OPTIONS_NONE,
        ..Default::default()
    };
    // SAFETY: `bgra` holds `height` rows of `width * 4` bytes (made by `render_frame`) and outlives the call,
    // which copies it.
    unsafe {
        dc.CreateBitmap(
            D2D_SIZE_U { width: frame.width, height: frame.height },
            Some(frame.bgra.as_ptr() as *const _),
            frame.width * BGRA_BYTES_PER_PIXEL,
            &props,
        )
    }
}

fn raster_size(w: f32, h: f32) -> (u32, u32) {
    let w = f64::from(w).max(1.0);
    let h = f64::from(h).max(1.0);
    let scale = (f64::from(MAX_SIDE) / w).min(f64::from(MAX_SIDE) / h).min((MAX_PIXELS as f64 / (w * h)).sqrt()).min(1.0);
    let w = (w * scale).floor().max(1.0) as u32;
    let h = (h * scale).floor().max(1.0) as u32;
    // Rounding an extreme aspect's short side to one must still respect the area cap.
    (w.min((MAX_PIXELS / u64::from(h)).max(1) as u32), h.min((MAX_PIXELS / u64::from(w)).max(1) as u32))
}

/// tiny-skia writes premultiplied RGBA; Direct2D wants premultiplied BGRA, so swap red and blue.
fn rgba_to_bgra(pixels: &mut [u8]) {
    for p in pixels.as_chunks_mut::<4>().0 {
        p.swap(0, 2);
    }
}

/// The size an SVG of `w` x `h` DIPs wants: its own size, or larger if its long side is under the minimum,
/// but never beyond `room`.
fn fit_size(w: f32, h: f32, room: Size) -> Size {
    let up = (style::SVG_MIN_SIDE / w.max(h)).max(1.0);
    let k = (room.w / (w * up)).min(room.h / (h * up)).min(1.0);
    Size { w: w * up * k, h: h * up * k }
}

/// Where the art sits inside `area`: scaled to fill it, keeping the aspect, centered. (x, y, w, h)
fn place(w: f32, h: f32, area: Size) -> (f32, f32, f32, f32) {
    let k = (area.w / w).min(area.h / h);
    let (dw, dh) = (w * k, h * k);
    ((area.w - dw) / 2.0, (area.h - dh) / 2.0, dw, dh)
}

impl Content for Svg {
    fn fit(&self, room: Size, _scale: f32) -> Size {
        fit_size(self.width, self.height, room)
    }

    fn kind(&self) -> Kind {
        Kind::Svg
    }

    fn facts(&self) -> Option<String> {
        Some(crate::facts::dimensions(self.width.round() as u32, self.height.round() as u32))
    }

    fn due(&self) -> Option<Instant> {
        if self.zoom.moving() {
            return Some(Instant::now());
        }
        // The host redraws only for a `due` that has passed when it wakes, so a frame waiting must read as now;
        // otherwise the host wakes again after the poll interval and looks again.
        let waiting = self.worker.as_ref().is_some_and(|worker| worker.frame_waiting.load(Ordering::Acquire));
        self.pending.map(|_| if waiting { Instant::now() } else { Instant::now() + BITMAP_POLL })
    }

    fn draw(&mut self, _gfx: &Gfx, dc: &ID2D1DeviceContext, size: Size) -> Result<()> {
        let (mut dpi, mut _y) = (style::DIPS_PER_INCH, style::DIPS_PER_INCH);
        unsafe { dc.GetDpi(&mut dpi, &mut _y) };
        let scale = dpi / style::DIPS_PER_INCH;
        self.scale = scale;
        let (before, after) = self.zoom.step();
        self.rezoom(before, after);
        let (w, h) = self.shown(size);
        self.pan = (clamp_pan(self.pan.0, w, size.w), clamp_pan(self.pan.1, h, size.h));
        let art = ((size.w - w) / 2.0 + self.pan.0, (size.h - h) / 2.0 + self.pan.1, w, h);
        self.show_cursor(size);
        self.receive();
        if let Some(frame) = self.arrived.take() {
            let bitmap = create_bitmap(dc, &frame)?;
            if frame.region.is_whole() {
                // A sharper whole replaces whatever part was held over the old one.
                self.base = Some((bitmap, frame.region));
                self.detail = None;
            } else {
                self.detail = Some((bitmap, frame.region));
            }
        }
        let wanted = wanted_region((art.0 * scale, art.1 * scale, w * scale, h * scale), (size.w * scale, size.h * scale));
        // The zoom draws one sharp bitmap where it settles, not one for every step on the way.
        if !self.zoom.moving() {
            self.request(wanted);
        }
        let Some((base, _)) = &self.base else { return Ok(()) };
        let whole = rect(art.0, art.1, art.0 + w, art.1 + h);
        if self.backing {
            crate::backing::draw(dc, whole)?;
        }
        let draw = |bitmap: &ID2D1Bitmap1, dest: &D2D_RECT_F| {
            // SAFETY: the bitmap belongs to this context's device, and `dest` outlives the call.
            unsafe { dc.DrawBitmap(bitmap, Some(dest), 1.0, D2D1_INTERPOLATION_MODE_HIGH_QUALITY_CUBIC, None, None) };
        };
        // A bitmap of another size than `wanted` is drawn scaled until the exact one arrives.
        let Some((detail, region)) = &self.detail else {
            draw(base, &whole);
            return Ok(());
        };
        let (left, top, right, bottom) = region.on(art);
        // The whole-art bitmap fills in around the part, each strip clipped so translucent art isn't drawn twice.
        // While the part covers all the art in view, the strips are off screen and cost nothing.
        let in_view = (art.0.max(0.0), art.1.max(0.0), (art.0 + w).min(size.w), (art.1 + h).min(size.h));
        let covers = left <= in_view.0 + COVER_SLACK
            && top <= in_view.1 + COVER_SLACK
            && right >= in_view.2 - COVER_SLACK
            && bottom >= in_view.3 - COVER_SLACK;
        if !covers {
            for strip in [
                rect(art.0, art.1, art.0 + w, top),
                rect(art.0, bottom, art.0 + w, art.1 + h),
                rect(art.0, top, left, bottom),
                rect(right, top, art.0 + w, bottom),
            ] {
                if strip.right > strip.left && strip.bottom > strip.top {
                    // SAFETY: each clip pushed is popped after the one draw inside it.
                    unsafe { dc.PushAxisAlignedClip(&strip, D2D1_ANTIALIAS_MODE_ALIASED) };
                    draw(base, &whole);
                    unsafe { dc.PopAxisAlignedClip() };
                }
            }
        }
        draw(detail, &rect(left, top, right, bottom));
        Ok(())
    }

    fn wheel(&mut self, notches: f32, size: Size) -> bool {
        let anchor = self.pointer.map_or((0.0, 0.0), |(px, py)| (px - size.w / 2.0, py - size.h / 2.0));
        let limit = self.zoom_limit(size);
        self.zoom_to(zoomed(self.zoom.target(), notches, 1.0, limit), anchor, size)
    }

    fn key(&mut self, key: NavKey, size: Size) -> bool {
        let target = match key {
            NavKey::ZoomIn => zoomed(self.zoom.target(), 1.0, 1.0, f32::MAX),
            NavKey::ZoomOut => zoomed(self.zoom.target(), -1.0, 1.0, f32::MAX),
            NavKey::ZoomFit => 1.0,
            _ => return false,
        };
        self.zoom_to(target, (0.0, 0.0), size)
    }

    fn pointer_down(&mut self, x: f32, y: f32, size: Size) -> bool {
        if self.pannable(size) {
            self.panner.press((x, y));
            self.pan_origin = self.pan;
        }
        false
    }

    fn pointer_up(&mut self, _x: f32, _y: f32, size: Size) -> crate::Click {
        self.panner.release();
        self.show_cursor(size);
        crate::Click::None
    }

    fn cancel_pointer(&mut self) -> bool {
        self.panner.release();
        false
    }

    fn hover(&mut self, at: Option<(f32, f32)>, size: Size) -> bool {
        self.pointer = at;
        let Some(at) = at else { return false };
        let dragged = self.panner.moved(at, self.scale);
        if let Some(drag) = &dragged {
            // Clamped here, not only when drawing, so pulling past an edge and back reverses at once.
            let (w, h) = self.shown(size);
            self.pan =
                (clamp_pan(self.pan_origin.0 + drag.delta.0, w, size.w), clamp_pan(self.pan_origin.1 + drag.delta.1, h, size.h));
        }
        self.show_cursor(size);
        dragged.is_some()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn red_and_blue_swap_and_the_rest_stays() {
        let mut px = [10, 20, 30, 40, 1, 2, 3, 4];
        rgba_to_bgra(&mut px);
        assert_eq!(px, [30, 20, 10, 40, 3, 2, 1, 4]);
    }

    #[test]
    fn source_and_raster_sizes_are_bounded() {
        assert_eq!(read_source(Ok(std::io::Cursor::new(b"svg"))).unwrap(), b"svg");
        assert!(matches!(read_source(Ok(std::io::repeat(b'x'))), Err(crate::PreviewError::SvgLarge)));
        for (w, h) in [(8192.0, 8192.0), (f32::MAX, 1.0), (1.0, f32::MAX), (120.0, 80.0)] {
            let (w, h) = raster_size(w, h);
            assert!(w > 0 && h > 0 && w <= MAX_SIDE && h <= MAX_SIDE);
            assert!(u64::from(w) * u64::from(h) <= MAX_PIXELS);
        }
        assert_eq!(raster_size(120.0, 80.0), (120, 80));
    }

    #[test]
    fn compressed_sources_cannot_bypass_the_source_cap() {
        use std::io::Write;

        assert!(parse_svg(&[0x1f, 0x8b], None).is_err());
        let svg = br#"<svg xmlns="http://www.w3.org/2000/svg" width="10" height="10"/>"#;
        let gzip = |data: &[u8]| {
            let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
            encoder.write_all(data).unwrap();
            encoder.finish().unwrap()
        };
        assert!(parse_svg(svg, None).is_ok());
        assert!(parse_svg(&gzip(svg), None).is_ok());
        assert!(matches!(parse_svg(&gzip(&vec![b' '; MAX_SOURCE_BYTES + 1]), None), Err(crate::PreviewError::SvgLarge)));
    }

    #[test]
    fn text_uses_shared_system_fonts_and_renders() {
        let svg = br#"<svg xmlns="http://www.w3.org/2000/svg" width="200" height="60"><text x="5" y="40" font-family="Arial" font-size="30">Peep text</text></svg>"#;
        let tree = parse_svg(svg, None).unwrap();
        assert!(Arc::ptr_eq(tree.fontdb(), &FONTS));
        let mut pixels = resvg::tiny_skia::Pixmap::new(200, 60).unwrap();
        resvg::render(&tree, resvg::tiny_skia::Transform::identity(), &mut pixels.as_mut());
        assert!(pixels.data().as_chunks::<4>().0.iter().any(|pixel| pixel[3] != 0));
    }

    #[test]
    fn small_art_scales_up_and_nothing_passes_the_room() {
        let room = Size { w: 1000.0, h: 800.0 };
        let s = fit_size(24.0, 24.0, room);
        assert_eq!((s.w, s.h), (256.0, 256.0));
        let s = fit_size(300.0, 150.0, room);
        assert_eq!((s.w, s.h), (300.0, 150.0));
        let s = fit_size(4000.0, 2000.0, room);
        assert_eq!((s.w, s.h), (1000.0, 500.0));
        let s = fit_size(100.0, 20.0, Size { w: 200.0, h: 200.0 });
        assert!((s.w - 200.0).abs() < 0.01 && (s.h - 40.0).abs() < 0.01);
    }

    #[test]
    fn remote_image_references_are_never_loaded() {
        // Each of these would make Windows connect to a host if the default resolver saw it.
        for href in [
            "//192.0.2.1/share/a.png",
            r"\\192.0.2.1\share\a.png",
            r"\\?\UNC\192.0.2.1\share\a.png",
            "http://192.0.2.1/a.png",
            "file://192.0.2.1/share/a.png",
        ] {
            let svg = format!(
                r#"<svg xmlns="http://www.w3.org/2000/svg" xmlns:xlink="http://www.w3.org/1999/xlink" width="10" height="10"><image width="10" height="10" xlink:href="{href}"/></svg>"#
            );
            let tree = parse_svg(svg.as_bytes(), Some(Path::new("."))).unwrap();
            assert!(tree.root().children().is_empty(), "{href}");
        }
    }

    #[test]
    fn first_bitmap_is_a_middle_size() {
        assert_eq!(first_raster_size(24.0, 24.0), (256, 256));
        assert_eq!(first_raster_size(300.0, 150.0), (300, 150));
        let (w, h) = first_raster_size(8000.0, 4000.0);
        assert_eq!((w, h), (1024, 512));
    }

    /// Runs the worker on a temporary file, the way `Svg::open` does, without Direct2D. The first value is the
    /// file's folder, which goes when it is dropped.
    fn start_worker(svg: &[u8]) -> (tempfile::TempDir, std::result::Result<Ready, crate::PreviewError>, Worker) {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("a.svg");
        std::fs::write(&file, svg).unwrap();
        let (ready_tx, ready_rx) = mpsc::sync_channel(1);
        let (requests_tx, requests_rx) = mpsc::channel();
        let (frames_tx, frames_rx) = mpsc::channel();
        let frame_waiting = Arc::new(AtomicBool::new(false));
        let worker_waiting = Arc::clone(&frame_waiting);
        spawn_worker(move || run_worker(&file, ready_tx, requests_rx, frames_tx, &worker_waiting, StartingGuard)).unwrap();
        (
            dir,
            ready_rx.recv_timeout(crate::style::UNHURRIED).unwrap(),
            Worker { requests: requests_tx, frames: frames_rx, frame_waiting },
        )
    }

    #[test]
    fn worker_draws_the_first_bitmap_and_then_the_sizes_asked_for() {
        let svg = br#"<svg xmlns="http://www.w3.org/2000/svg" width="100" height="50"><rect width="100" height="50" fill="red"/><rect x="50" width="50" height="50" fill="blue"/></svg>"#;
        let (_dir, ready, worker) = start_worker(svg);
        let ready = ready.unwrap();
        assert_eq!((ready.width, ready.height), (100.0, 50.0));
        assert_eq!((ready.first.width, ready.first.height), (256, 128));
        assert_eq!(ready.first.bgra.len(), 256 * 128 * 4);
        // Red, premultiplied, in BGRA order: blue 0, green 0, red 255, alpha 255.
        assert_eq!(&ready.first.bgra[..4], &[0, 0, 255, 255]);
        worker.requests.send(Region::whole((40, 20))).unwrap();
        let frame = worker.frames.recv_timeout(crate::style::UNHURRIED).unwrap();
        assert_eq!((frame.width, frame.height), (40, 20));
        // The right half of the art drawn 400 pixels wide. That half is blue: blue 255, green 0, red 0, alpha 255.
        let part = Region { full: (400, 200), origin: (200, 0), size: (200, 100) };
        worker.requests.send(part).unwrap();
        let frame = worker.frames.recv_timeout(crate::style::UNHURRIED).unwrap();
        assert_eq!((frame.width, frame.height, frame.region), (200, 100, part));
        assert_eq!(&frame.bgra[..4], &[255, 0, 0, 255]);
        // The flag follows the frame, shortly after it is sent.
        let deadline = Instant::now() + crate::style::UNHURRIED;
        while !worker.frame_waiting.load(Ordering::Acquire) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(1));
        }
        assert!(worker.frame_waiting.load(Ordering::Acquire));
        let Worker { requests, frames, .. } = worker;
        drop(requests);
        assert!(frames.recv_timeout(Duration::from_secs(10)).is_err());
    }

    /// The start-up flag is process-wide, so the tests that start workers or hold it run one at a time.
    static START_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    #[test]
    fn an_open_preview_does_not_block_the_next_one() {
        let _serial = START_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!("peep-svg-chain-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let svg = br#"<svg xmlns="http://www.w3.org/2000/svg" width="40" height="40"><rect width="40" height="40"/></svg>"#;
        let (a, b) = (dir.join("a.svg"), dir.join("b.svg"));
        std::fs::write(&a, svg).unwrap();
        std::fs::write(&b, svg).unwrap();
        // Hosts open the next preview while the old one is alive, then drop the old one.
        let first = Svg::start(&a, crate::style::UNHURRIED).expect("first SVG");
        let second = Svg::start(&b, crate::style::UNHURRIED).expect("second SVG while the first is open");
        // The same file again, as a reload after an edit does.
        let third = Svg::start(&b, crate::style::UNHURRIED).expect("a reload while the old preview is open");
        drop((first, second, third));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_requested_size_makes_the_preview_due_once_its_frame_lands() {
        let _serial = START_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!("peep-svg-due-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("a.svg");
        std::fs::write(
            &file,
            br#"<svg xmlns="http://www.w3.org/2000/svg" width="40" height="40"><rect width="40" height="40"/></svg>"#,
        )
        .unwrap();
        let mut svg = Svg::start(&file, crate::style::UNHURRIED).expect("SVG");
        assert!(svg.due().is_none(), "nothing is on its way");
        svg.request(Region::whole((50, 50)));
        // A rolling deadline (always a poll interval ahead) would never reach `now`, and the host would never draw.
        let deadline = Instant::now() + crate::style::UNHURRIED;
        while svg.due().is_some_and(|due| due > Instant::now()) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(1));
        }
        assert!(svg.due().is_some_and(|due| due <= Instant::now()), "a landed frame must read as due now");
        svg.receive();
        assert!(svg.due().is_none() && svg.arrived.is_some());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_stuck_start_up_refuses_the_next_open_until_it_ends() {
        let _serial = START_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        // Another worker is parsing: a new open is refused rather than starting a second slow worker.
        assert!(STARTING.compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire).is_ok());
        let result = Svg::start(Path::new("whatever.svg"), crate::style::UNHURRIED);
        assert!(matches!(result, Err(crate::PreviewError::SvgBusy)));
        drop(StartingGuard);
        assert!(!STARTING.load(Ordering::Acquire));
    }

    #[test]
    fn worker_reports_a_document_that_does_not_parse() {
        let (_dir, ready, _worker) = start_worker(b"not svg");
        assert!(ready.is_err());
    }

    #[test]
    fn art_within_the_caps_is_drawn_whole_and_past_them_only_the_part_in_view() {
        // Fit: the whole art, at its size on screen.
        assert_eq!(wanted_region((10.0, 20.0, 800.0, 600.0), (820.0, 640.0)), Region::whole((800, 600)));
        // Zoomed to 8000 x 6000 pixels (over the area cap) and panned: the 1000 x 800 view's worth, at full sharpness.
        let part = wanted_region((-3000.0, -2000.0, 8000.0, 6000.0), (1000.0, 800.0));
        assert_eq!(part, Region { full: (8000, 6000), origin: (3000, 2000), size: (1000, 800) });
        assert!(!part.is_whole());
        // The part lands where the view is, whatever size the art is drawn at by then.
        assert_eq!(part.on((-300.0, -200.0, 800.0, 600.0)), (0.0, 0.0, 100.0, 80.0));
        // A view too big for one bitmap gets the part at a lower sharpness, inside the caps.
        let big = wanted_region((-1000.0, -1000.0, 20000.0, 20000.0), (4000.0, 3000.0));
        assert!(u64::from(big.size.0) * u64::from(big.size.1) <= MAX_PIXELS && big.full.0 < 20000);
        assert!(big.origin.0 + big.size.0 <= big.full.0 && big.origin.1 + big.size.1 <= big.full.1);
    }

    #[test]
    fn zoom_reaches_eight_times_the_larger_of_fit_and_natural_size() {
        // A 24-unit icon shown 256 wide zooms to 8 times that; art shrunk to a quarter zooms to 8 times its own size.
        assert_eq!(zoom_limit(256.0, 24.0), style::IMAGE_MAX_ZOOM);
        assert_eq!(zoom_limit(500.0, 2000.0), style::IMAGE_MAX_ZOOM * 4.0);
    }

    #[test]
    fn art_is_centered_in_its_area() {
        let (x, y, w, h) = place(200.0, 100.0, Size { w: 400.0, h: 400.0 });
        assert_eq!((x, y, w, h), (0.0, 100.0, 400.0, 200.0));
    }

    #[test]
    fn art_whose_layers_take_too_much_memory_is_drawn_smaller_or_refused() {
        let layers = |count: usize| {
            let (open, close) = ("<g opacity=\"0.9\">".repeat(count), "</g>".repeat(count));
            let xml = format!(
                "<svg xmlns=\"http://www.w3.org/2000/svg\" width=\"100\" height=\"100\">{open}<rect width=\"100\" height=\"100\"/>{close}</svg>"
            );
            parse_svg(xml.as_bytes(), None).unwrap()
        };
        // Zoomed in 100 times, where each layer is as large as resvg lets it be.
        let region = Region { full: (10_000, 10_000), origin: (0, 0), size: (2048, 2048) };
        let drawn = |count: usize| render_frame(&layers(count), (100.0, 100.0), region);
        let sharp = drawn(2).unwrap();
        assert_eq!((sharp.width, sharp.height), region.size);
        let softer = drawn(4).unwrap();
        assert_eq!((softer.width, softer.height), (1024, 1024));
        assert_eq!(softer.region, region, "the card stretches it over the part it asked for");
        assert!(softer.bgra.iter().skip(3).step_by(4).all(|alpha| *alpha > 0), "the art fills it");
        // Deeper than a test thread's own stack takes.
        let refused = move || render_frame(&layers(800), (100.0, 100.0), region).is_none();
        let worker = std::thread::Builder::new().stack_size(source::WORKER_STACK_BYTES).spawn(refused).unwrap();
        assert!(worker.join().unwrap());
    }
}
