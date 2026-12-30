//! A still picture's pixels are decoded on a worker thread, so the card's thread never waits for a decoder. The
//! WebP and HEIF decoders hand over full resolution with no shrink-on-decode, so a 12 MP WebP or a phone HEIC kept
//! the card's first draw busy for 228 to 419 ms, and the first wheel notch on a 20 MP photo decoded it whole inside
//! one 82 to 109 ms frame (real photos on a desktop PC, 2026-11-16). The worker opens the file with its
//! own WIC factory and decoder (the card's frame lives in the card thread's apartment), runs the same chain the
//! card used (Fant shrink, buffered turn, embedded profile to sRGB, premultiplied BGRA), and sends plain pixels back;
//! the card makes its Direct2D bitmap from them on its next draw. One decode runs per picture at a time, and at
//! most `MAX_DECODES` in the process: stepping quickly through photos drops each card's picture before its decode
//! ends, and a decode can't be stopped partway, so the next card waits for a free worker instead of piling more on.
//! A picture decoded ahead of an arrow (`Image::open_ahead`) decodes at below-normal priority, so it yields to the
//! foreground under load, until the card takes it into use (`Pending::hurry`).

use super::{
    BGRA_BYTES_PER_PIXEL, apply_profile, color_profile, open_decoder, pick_frame, properties, rotate_buffered, to_pbgra,
    turns_sideways,
};
use crate::backing;
use std::{
    os::windows::io::AsRawHandle,
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
        mpsc::{self, Receiver, RecvTimeoutError, TryRecvError},
    },
    thread::JoinHandle,
    time::{Duration, Instant},
};
use windows::{
    Win32::{
        Foundation::{E_FAIL, HANDLE, LPARAM, WPARAM},
        Graphics::{
            Direct2D::{Common::D2D_SIZE_U, ID2D1Bitmap1, ID2D1DeviceContext},
            Imaging::*,
        },
        System::{
            Com::{CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoUninitialize},
            Threading::{
                GetCurrentThread, GetCurrentThreadId, SetThreadPriority, THREAD_PRIORITY, THREAD_PRIORITY_BELOW_NORMAL,
                THREAD_PRIORITY_NORMAL,
            },
        },
        UI::WindowsAndMessaging::{PostThreadMessageW, WM_NULL},
    },
    core::{Interface, Result},
};

/// Decode workers running at once in the process. Two lets a card's bigger decode (the first zoom) start while the
/// last step's decode finishes, and keeps a burst of quick steps to two decodes' memory and cores.
const MAX_DECODES: usize = 2;
/// Of those, how many a decode ahead of an arrow may leave taken: one, so a picture a card waits for always finds
/// a worker free, even while a read-ahead decode its card dropped still runs (it can't be stopped partway).
const MAX_DECODES_WITH_AHEAD: usize = MAX_DECODES - 1;
static RUNNING: AtomicUsize = AtomicUsize::new(0);

/// A running worker's place in `RUNNING`, given back when the worker ends, however it ends.
struct Slot;

impl Slot {
    /// A place for a decode, if one is free: for a decode ahead of an arrow (`ahead`), only while another stays free.
    fn take(ahead: bool) -> Option<Slot> {
        let limit = if ahead { MAX_DECODES_WITH_AHEAD } else { MAX_DECODES };
        RUNNING.try_update(Ordering::AcqRel, Ordering::Acquire, |n| (n < limit).then_some(n + 1)).ok()?;
        Some(Slot)
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        RUNNING.fetch_sub(1, Ordering::AcqRel);
    }
}

/// What the card asks for: the picture at `path` decoded `width` pixels wide, upright through `orient`.
pub(crate) struct Request {
    pub path: PathBuf,
    /// Upright size of the whole picture in pixels, after `orient`.
    pub upright: (u32, u32),
    pub orient: WICBitmapTransformOptions,
    pub width: u32,
    /// Also judge the backing from the pixels (`backing::wants`).
    pub judge: bool,
    /// Decoded ahead of an arrow: below-normal priority until `Pending::hurry`.
    pub ahead: bool,
}

/// Decoded premultiplied BGRA pixels, rows `size.0 * 4` bytes apart.
pub(crate) struct Pixels {
    pub size: (u32, u32),
    pub data: Vec<u8>,
    pub backing: Option<bool>,
    /// How long the worker took, for the log.
    pub took: Duration,
}

impl Pixels {
    pub fn stride(&self) -> u32 {
        self.size.0 * BGRA_BYTES_PER_PIXEL as u32
    }

    /// The pixels as a bitmap of `dc`'s device.
    pub fn bitmap(&self, dc: &ID2D1DeviceContext) -> Result<ID2D1Bitmap1> {
        let size = D2D_SIZE_U { width: self.size.0, height: self.size.1 };
        // SAFETY: `data` holds `size` rows `stride` bytes apart, premultiplied BGRA as `properties` says.
        unsafe { dc.CreateBitmap(size, Some(self.data.as_ptr().cast()), self.stride(), &properties()) }
    }
}

/// A decode under way on its worker.
pub(crate) struct Pending {
    /// The width asked for.
    pub width: u32,
    /// The orientation asked for: a decode that lands after Rotate turned the picture is for the old one.
    pub orient: WICBitmapTransformOptions,
    reply: Receiver<Result<Pixels>>,
    done: Arc<AtomicBool>,
    /// Set once the card wants this decode now: the worker no longer runs below normal priority.
    hurried: Arc<AtomicBool>,
    /// The worker, for raising its priority; never joined (a dropped picture leaves it to finish alone).
    worker: JoinHandle<()>,
}

impl Pending {
    /// Starts the decode; None while `MAX_DECODES` are running (ask again shortly). Err when the thread couldn't start.
    pub fn start(request: Request) -> std::io::Result<Option<Pending>> {
        let Some(slot) = Slot::take(request.ahead) else { return Ok(None) };
        let (width, orient) = (request.width, request.orient);
        let (send, reply) = mpsc::channel();
        let done = Arc::new(AtomicBool::new(false));
        let worker_done = Arc::clone(&done);
        // SAFETY: a plain query of the calling (card's) thread.
        let card_thread = unsafe { GetCurrentThreadId() };
        let hurried = Arc::new(AtomicBool::new(!request.ahead));
        let worker_hurried = Arc::clone(&hurried);
        let worker = std::thread::Builder::new().name("peep-image-decode".into()).spawn(move || {
            if !worker_hurried.load(Ordering::Acquire) {
                set_priority(None, THREAD_PRIORITY_BELOW_NORMAL);
                // `hurry` may have run before the line above: its raise must not be undone.
                if worker_hurried.load(Ordering::Acquire) {
                    set_priority(None, THREAD_PRIORITY_NORMAL);
                }
            }
            // A decoder that panics on a hostile file counts as a failed decode.
            let pixels = sill::supervise::catch_panic(|| in_own_apartment(|| decode(&request)))
                .unwrap_or_else(|_| Err(windows::core::Error::new(E_FAIL, "the decoder panicked")));
            // A closed preview dropped the receiver; its pixels go with the thread.
            let _ = send.send(pixels);
            worker_done.store(true, Ordering::Release);
            drop(slot);
            wake(card_thread);
        })?;
        Ok(Some(Pending { width, orient, reply, done, hurried, worker }))
    }

    /// The card now waits for this decode (it was started ahead of an arrow): it runs at normal priority from here.
    pub fn hurry(&self) {
        if !self.hurried.swap(true, Ordering::AcqRel) && !self.finished() {
            set_priority(Some(HANDLE(self.worker.as_raw_handle())), THREAD_PRIORITY_NORMAL);
        }
    }

    /// Whether the worker has answered, so the card should draw now.
    pub fn finished(&self) -> bool {
        self.done.load(Ordering::Acquire)
    }

    /// The answer, if the worker gives it within `wait`.
    pub fn wait(&self, wait: Duration) -> Option<Result<Pixels>> {
        match self.reply.recv_timeout(wait) {
            Ok(answer) => Some(answer),
            Err(RecvTimeoutError::Timeout) => None,
            Err(RecvTimeoutError::Disconnected) => Some(Err(ended())),
        }
    }

    /// The answer once there is one.
    pub fn take(&self) -> Option<Result<Pixels>> {
        match self.reply.try_recv() {
            Ok(answer) => Some(answer),
            Err(TryRecvError::Empty) => None,
            Err(TryRecvError::Disconnected) => Some(Err(ended())),
        }
    }
}

/// Sets the priority of `thread` (None: the calling one). Best effort: a decode at the wrong priority still decodes.
fn set_priority(thread: Option<HANDLE>, priority: THREAD_PRIORITY) {
    // SAFETY: the handle is a live thread's (a JoinHandle not yet joined keeps it open), or the pseudo-handle.
    let _ = unsafe { SetThreadPriority(thread.unwrap_or_else(|| GetCurrentThread()), priority) };
}

fn ended() -> windows::core::Error {
    windows::core::Error::new(E_FAIL, "the decode worker ended")
}

/// Wakes the card's loop when a worker is done, at once rather than at its next `DECODE_POLL` look (8 ms later on
/// average). The posted WM_NULL has no window, so dispatching it does nothing; a full queue means the loop is awake.
pub(crate) fn wake(card_thread: u32) {
    // SAFETY: posting a message with no pointers to a thread's queue.
    let _ = unsafe { PostThreadMessageW(card_thread, WM_NULL, WPARAM(0), LPARAM(0)) };
}

/// Runs `work` in a COM apartment of this worker thread's own. `work` must drop every COM object it makes.
pub(crate) fn in_own_apartment<T>(work: impl FnOnce() -> T) -> T {
    // SAFETY: this thread's own apartment, entered here and left below once everything made in it is dropped.
    let com = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
    let result = work();
    if com.is_ok() {
        // SAFETY: balances the successful CoInitializeEx above; `work` dropped its COM objects when it returned.
        unsafe { CoUninitialize() };
    }
    result
}

/// The decode chain: shrink first (Fant), so a JPEG or HEIC decoder can skip work, then turn, then the profile.
fn decode(request: &Request) -> Result<Pixels> {
    let started = Instant::now();
    let (upright_w, upright_h) = request.upright;
    let w = request.width.clamp(1, upright_w.max(1));
    let h = ((f64::from(w) * f64::from(upright_h) / f64::from(upright_w.max(1))).round() as u32).max(1);
    // SAFETY: plain WIC calls on objects made here; `CopyPixels` writes into `data`, sized for the whole picture.
    unsafe {
        let wic: IWICImagingFactory = CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER)?;
        let decoder = open_decoder(&wic, &request.path)?;
        let frame = pick_frame(&decoder)?;
        let (sw, sh) = if turns_sideways(request.orient) { (h, w) } else { (w, h) };
        // The file is opened again here: one replaced since the card read its size would decode at its own size,
        // past the bounds the card checked (`AHEAD_MAX_BYTES`, `fits_whole_decode`). It fails instead, and the
        // card's file watch shows the new file.
        let stored = if turns_sideways(request.orient) { (upright_h, upright_w) } else { (upright_w, upright_h) };
        let (mut frame_w, mut frame_h) = (0, 0);
        frame.GetSize(&mut frame_w, &mut frame_h)?;
        if (frame_w, frame_h) != stored {
            return Err(windows::core::Error::new(E_FAIL, "the file changed since it was opened"));
        }
        let profile = color_profile(&wic, &frame);
        let mut source: IWICBitmapSource = frame.cast()?;
        if w < upright_w {
            let scaler = wic.CreateBitmapScaler()?;
            // Fant averages every source pixel under each output pixel, which is what a large reduction needs, in
            // half the time of WIC's cubic filter: a 20 MP JPEG fitted to 1520 pixels took 57 ms against 107 on
            // a desktop PC, 73 against 136 on a laptop (examples/decode_timing.rs).
            scaler.Initialize(&source, sw, sh, WICBitmapInterpolationModeFant)?;
            source = scaler.cast()?;
        }
        if request.orient != WICBitmapTransformRotate0 {
            source = rotate_buffered(&wic, &source, request.orient)?;
        }
        // After the scaler, so the profile's transform only touches the pixels that are kept.
        source = apply_profile(&wic, profile.as_ref(), source);
        let pbgra = to_pbgra(&wic, &source)?;
        let (mut out_w, mut out_h) = (0, 0);
        pbgra.GetSize(&mut out_w, &mut out_h)?;
        let stride = out_w as usize * BGRA_BYTES_PER_PIXEL;
        let mut data = vec![0u8; stride * out_h as usize];
        pbgra.CopyPixels(std::ptr::null(), stride as u32, &mut data)?;
        let backing = request.judge.then(|| backing::wants_buffer(&data, out_w, out_h, stride));
        Ok(Pixels { size: (out_w, out_h), data, backing, took: started.elapsed() })
    }
}
