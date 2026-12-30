//! Rendering PDF pages on a worker thread, so a heavy page never freezes the card. The worker has Windows draw a
//! page into a Direct2D bitmap of its own (`IPdfRendererNative::RenderPageToDeviceContext`), reads the
//! premultiplied BGRA pixels back, and hands those to the UI thread, which makes the card's Direct2D bitmap.
//!
//! The worker draws on a device of its own (`Canvas`), made with the software renderer like the card's
//! (`sill::gfx::Renderer::for_popup`) from a multithreaded Direct2D factory, since the renderer draws parts of some
//! pages on its own threads, and released when the worker ends. Two other ways were measured and dropped:
//! - `PdfPage::RenderWithOptionsToStreamAsync` (used until 2026-11): Windows makes a GPU device of its own for it
//!   and keeps it for the life of the process, with whatever the page needed, so the GPU driver stayed loaded
//!   after the preview closed (`docs/performance.md`). It also encodes each page as a PNG that the worker then
//!   decoded.
//! - Rendering on a context of the host's own device: the factory lock and the device's immediate context are
//!   shared, so while a heavy page flushed on the worker the UI thread's own draw blocked on them for most of the
//!   render (measured with a page that takes 3.8 s: the card's first frame came after 3.8 s, not 30 ms). So the
//!   worker shares no Direct2D or Direct3D object with the host.
//!
//! Requests carry a cancel flag; a result is tagged with the page and size it was asked for, so one that outlives
//! its request is dropped by the caller.

mod limit;
use std::{
    collections::VecDeque,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
        mpsc,
    },
    thread::JoinHandle,
    time::{Duration, Instant},
};
use windows::{
    Data::Pdf::PdfDocument,
    Win32::{
        Graphics::{
            Direct2D::{
                Common::{D2D_COLOR_F, D2D_RECT_F, D2D_SIZE_U, D2D1_ALPHA_MODE_PREMULTIPLIED, D2D1_COLOR_F, D2D1_PIXEL_FORMAT},
                D2D1_BITMAP_OPTIONS, D2D1_BITMAP_OPTIONS_CANNOT_DRAW, D2D1_BITMAP_OPTIONS_CPU_READ, D2D1_BITMAP_OPTIONS_TARGET,
                D2D1_BITMAP_PROPERTIES1, D2D1_DEVICE_CONTEXT_OPTIONS_NONE, D2D1_MAP_OPTIONS_READ, ID2D1Bitmap1,
                ID2D1DeviceContext,
            },
            Direct3D11::D3D11_CREATE_DEVICE_FLAG,
            Dxgi::{Common::DXGI_FORMAT_B8G8R8A8_UNORM, IDXGIDevice},
        },
        System::{
            Com::{COINIT_MULTITHREADED, CoInitializeEx, CoUninitialize},
            WinRT::Pdf::{IPdfRendererNative, PDF_RENDER_PARAMS, PdfCreateRenderer},
        },
    },
    core::{Error, Interface, Result},
};

/// Pages are sized in pixels, so the worker's context draws at one pixel per DIP.
const PIXELS_PER_INCH: f32 = 96.0;

/// Bytes per pixel of premultiplied BGRA.
const BGRA_BYTES_PER_PIXEL: u32 = 4;

/// A page to render `width` by `height` pixels. The worker skips it if `cancelled` is set before it starts.
pub(crate) struct Request {
    pub thumbnail: bool,
    pub page: usize,
    pub width: u32,
    pub height: u32,
    pub cancelled: Arc<AtomicBool>,
    /// Draw the page's own colors even under a high-contrast theme: a render that goes into a file, not on screen.
    pub page_colors: bool,
}

/// A rendered page: `width * height` premultiplied BGRA pixels, rows packed.
pub struct PageImage {
    pub width: u32,
    pub height: u32,
    pub bgra: Vec<u8>,
}

/// A finished (or failed) request.
pub(crate) struct Finished {
    pub thumbnail: bool,
    pub page: usize,
    pub width: u32,
    pub height: u32,
    pub image: Result<PageImage>,
}

/// The worker thread and its queues.
pub(crate) struct Renderer {
    requests: Option<mpsc::Sender<Queued>>,
    results: mpsc::Receiver<Finished>,
    /// Results sent so far, so `has_news` is cheap to read from `due`.
    sent: Arc<AtomicUsize>,
    received: usize,
    /// A result `wait` took off the channel, handed out by the next `take`.
    held: Option<Finished>,
    thread: Option<JoinHandle<()>>,
}

/// Workers whose preview is gone and that may still be finishing a page. `shutdown` joins them before the
/// process exits. This is a queue of leavers, not state of any one preview.
static DRAINING: Mutex<Vec<JoinHandle<()>>> = Mutex::new(Vec::new());

struct Queued {
    request: Request,
    ticket: limit::Ticket,
}

impl Renderer {
    /// Starts the worker for `doc`.
    pub fn spawn(doc: PdfDocument) -> std::io::Result<Renderer> {
        let (request_tx, request_rx) = mpsc::channel();
        let (result_tx, results) = mpsc::channel();
        let sent = Arc::new(AtomicUsize::new(0));
        let worker_sent = Arc::clone(&sent);
        let thread = std::thread::Builder::new()
            .name("peep-pdf-render".into())
            .spawn(move || work(&doc, request_rx, result_tx, &worker_sent))?;
        Ok(Renderer { requests: Some(request_tx), results, sent, received: 0, held: None, thread: Some(thread) })
    }

    /// Queues a page. False if the worker is gone.
    pub fn request(&self, request: Request) -> bool {
        let ticket = limit::Ticket::new(request.thumbnail);
        self.requests.as_ref().is_some_and(|requests| requests.send(Queued { request, ticket }).is_ok())
    }

    /// True when results are waiting to be taken.
    pub fn has_news(&self) -> bool {
        self.sent.load(Ordering::Acquire) > self.received
    }

    /// Waits up to `timeout` for a result, keeping it for the next `take`. Returns at once if one is waiting.
    pub fn wait(&mut self, timeout: Duration) {
        if self.held.is_none() {
            self.held = self.results.recv_timeout(timeout).ok();
        }
    }

    /// The next finished page, if any.
    pub fn take(&mut self) -> Option<Finished> {
        let finished = self.held.take().or_else(|| self.results.try_recv().ok())?;
        self.received += 1;
        Some(finished)
    }
}

impl Drop for Renderer {
    /// Never waits: the worker finishes the page it is on by itself (a result nobody reads is dropped), and its
    /// handle goes to `DRAINING` so `shutdown` can wait for it at process exit.
    fn drop(&mut self) {
        self.requests = None;
        let Some(thread) = self.thread.take() else { return };
        let Ok(mut draining) = DRAINING.lock() else { return };
        // Handles of workers that already ended are dropped here, so a long session doesn't pile them up.
        draining.retain(|worker| !worker.is_finished());
        draining.push(thread);
    }
}

/// Waits up to `timeout` for the PDF workers of closed previews to finish their page. A host calls this once
/// before it exits, after its last preview is gone: a process that ends under a renderer mid-page died with
/// exception 0x87A in DXGI (seen with the renderer on the host's devices; kept as a precaution). A worker still
/// busy at the deadline is left to the process exit.
pub fn shutdown(timeout: Duration) {
    let workers = DRAINING.lock().map(|mut draining| std::mem::take(&mut *draining)).unwrap_or_default();
    let deadline = Instant::now() + timeout;
    for worker in workers {
        while !worker.is_finished() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(1));
        }
        if worker.is_finished() {
            let _ = worker.join();
        }
    }
}

/// Renders page `index` (from 0) of the PDF at `path`, `width` pixels wide and as tall as the page's shape makes it,
/// on the calling thread through the same renderer and kind of device the card's pages use, annotations included.
/// The caller has COM initialized. For checks of saved markup (`crates/markup`'s PDF writer) and a Black out's page
/// picture, which goes into the file, so a high-contrast theme doesn't recolor it.
pub fn render_page(path: &std::path::Path, index: u32, width: u32) -> Result<PageImage> {
    let doc = crate::pdf::load_document(path)?;
    let size = doc.GetPage(index)?.Size()?;
    if !(size.Width > 0.0 && size.Height > 0.0) || width == 0 {
        return Err(Error::empty());
    }
    let height = ((width as f32) * size.Height / size.Width).round().max(1.0) as u32;
    let request = Request { thumbnail: false, page: index as usize, width, height, cancelled: Arc::default(), page_colors: true };
    Canvas::new()?.render(&doc, &request)
}

fn work(doc: &PdfDocument, requests: mpsc::Receiver<Queued>, results: mpsc::Sender<Finished>, sent: &AtomicUsize) {
    // SAFETY: initializes COM for this thread only, ended below if it succeeded. A new thread has no apartment
    // yet, so this succeeds.
    let com = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
    // Made for the first page that is really rendered, so a preview closed at once makes no device. Only a working
    // canvas is kept: a failed creation is tried again at the next request (the view retries failed pages), and a
    // failed page drops the canvas, so a lost device is rebuilt rather than reused. A software device takes a few
    // milliseconds to make (`docs/performance.md`), so rebuilding after a page that was merely bad costs little.
    let mut canvas: Option<Canvas> = None;
    let mut pending: VecDeque<Queued> = VecDeque::new();
    let mut connected = true;
    loop {
        pending.extend(requests.try_iter());
        pending.retain(|queued| !queued.request.cancelled.load(Ordering::Relaxed));
        // No queued work needs admission polling. Sleep until the next request or the preview closes.
        if pending.is_empty() {
            if !connected {
                break;
            }
            match requests.recv() {
                Ok(queued) => pending.push_back(queued),
                Err(_) => break,
            }
            continue;
        }
        let next = pending.iter().position(|queued| !queued.request.thumbnail).unwrap_or(0);
        let permit = pending.get_mut(next).and_then(|queued| queued.ticket.try_start());
        let Some(_permit) = permit else {
            match requests.recv_timeout(Duration::from_millis(crate::style::PDF_SLOT_POLL_MS)) {
                Ok(queued) => pending.push_back(queued),
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    connected = false;
                    if !pending.is_empty() {
                        std::thread::sleep(Duration::from_millis(crate::style::PDF_SLOT_POLL_MS));
                    }
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {}
            }
            continue;
        };
        let Some(queued) = pending.remove(next) else { continue };
        let request = queued.request;
        let made = match canvas.take() {
            Some(ready) => Ok(ready),
            None => Canvas::new(),
        };
        let image = match made {
            Ok(ready) => {
                let image = ready.render(doc, &request);
                if image.is_ok() {
                    canvas = Some(ready);
                }
                image
            }
            Err(error) => Err(error),
        };
        let finished =
            Finished { thumbnail: request.thumbnail, page: request.page, width: request.width, height: request.height, image };
        if results.send(finished).is_err() {
            break;
        }
        sent.fetch_add(1, Ordering::Release);
    }
    // The devices go before COM does, here on the thread that made them.
    drop(canvas);
    if com.is_ok() {
        // SAFETY: balances the successful CoInitializeEx above.
        unsafe { CoUninitialize() };
    }
}

/// The worker's own devices: Windows' PDF renderer and the Direct2D context it draws pages on. Used on the worker
/// thread only.
struct Canvas {
    renderer: IPdfRendererNative,
    dc: ID2D1DeviceContext,
}

impl Canvas {
    fn new() -> Result<Canvas> {
        let d3d = sill::gfx::d3d_device(sill::gfx::Renderer::for_popup(), D3D11_CREATE_DEVICE_FLAG(0))?;
        // Multithreaded: the PDF renderer draws on its own threads too (`sill::gfx::d2d_device_multithreaded`).
        let d2d = sill::gfx::d2d_device_multithreaded(&d3d)?;
        // SAFETY: plain creation calls over live devices this thread made.
        unsafe {
            let renderer = PdfCreateRenderer(&d3d.cast::<IDXGIDevice>()?)?;
            let dc = d2d.CreateDeviceContext(D2D1_DEVICE_CONTEXT_OPTIONS_NONE)?;
            dc.SetDpi(PIXELS_PER_INCH, PIXELS_PER_INCH);
            Ok(Canvas { renderer, dc })
        }
    }

    /// A bitmap of the context's device, `size` pixels of premultiplied BGRA.
    fn bitmap(&self, size: D2D_SIZE_U, options: D2D1_BITMAP_OPTIONS) -> Result<ID2D1Bitmap1> {
        let properties = D2D1_BITMAP_PROPERTIES1 {
            pixelFormat: D2D1_PIXEL_FORMAT { format: DXGI_FORMAT_B8G8R8A8_UNORM, alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED },
            dpiX: PIXELS_PER_INCH,
            dpiY: PIXELS_PER_INCH,
            bitmapOptions: options,
            ..Default::default()
        };
        // SAFETY: plain call; no source pixels are given, so the pitch is unused.
        unsafe { self.dc.CreateBitmap(size, None, 0, &properties) }
    }

    /// Renders one page to pixels of the request's size, on a white page.
    fn render(&self, doc: &PdfDocument, request: &Request) -> Result<PageImage> {
        let page = doc.GetPage(request.page as u32)?;
        let size = D2D_SIZE_U { width: request.width, height: request.height };
        let target = self.bitmap(size, D2D1_BITMAP_OPTIONS_TARGET)?;
        let paper = D2D_COLOR_F { r: 1.0, g: 1.0, b: 1.0, a: 1.0 };
        let params = PDF_RENDER_PARAMS {
            // An empty source rectangle is the whole page.
            SourceRect: D2D_RECT_F::default(),
            DestinationWidth: request.width,
            DestinationHeight: request.height,
            BackgroundColor: paper,
            // On screen, as `PdfPageRenderOptions` defaults: a high-contrast theme recolors the page.
            IgnoreHighContrast: request.page_colors,
        };
        // SAFETY: BeginDraw and EndDraw bracket the drawing on this thread, and EndDraw runs even when the page
        // fails. `Map` gives `pitch * height` readable bytes until `Unmap`, and each row read is `width * 4` of them.
        unsafe {
            self.dc.SetTarget(&target);
            self.dc.BeginDraw();
            // The renderer paints `BackgroundColor` only behind what the page draws (measured: a page of text
            // came out as black text on a clear bitmap), so the paper is painted here first.
            self.dc.Clear(Some(&D2D1_COLOR_F { r: paper.r, g: paper.g, b: paper.b, a: paper.a }));
            let drawn = self.renderer.RenderPageToDeviceContext(&page, &self.dc, Some(&params));
            let ended = self.dc.EndDraw(None, None);
            self.dc.SetTarget(None);
            drawn?;
            ended?;
            // A target bitmap can't be read, so the pixels go through one that can.
            let readable = self.bitmap(size, D2D1_BITMAP_OPTIONS_CPU_READ | D2D1_BITMAP_OPTIONS_CANNOT_DRAW)?;
            readable.CopyFromBitmap(None, &target, None)?;
            let mapped = readable.Map(D2D1_MAP_OPTIONS_READ)?;
            let row_bytes = (request.width * BGRA_BYTES_PER_PIXEL) as usize;
            if mapped.bits.is_null() || (mapped.pitch as usize) < row_bytes {
                let _ = readable.Unmap();
                return Err(Error::empty());
            }
            let mut bgra = Vec::with_capacity(row_bytes * request.height as usize);
            for row in 0..request.height as usize {
                bgra.extend_from_slice(std::slice::from_raw_parts(mapped.bits.add(row * mapped.pitch as usize), row_bytes));
            }
            readable.Unmap()?;
            Ok(PageImage { width: request.width, height: request.height, bgra })
        }
    }
}

#[cfg(test)]
mod tests;
