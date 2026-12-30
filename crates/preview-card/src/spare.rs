//! A GPU device kept for a while after a card that played video goes, for hosts that open cards often (Peep keeps
//! one for 20 s after each Space). Creating a hardware device takes 60 to 145 ms; past the host's keep time it
//! goes, and idle memory drops. A software device takes 3 to 11 ms to make, so none is kept
//! (`docs/performance.md`). One per UI thread; hosts that pass no keep time never fill it.
//!
//! A large photo opened with no device kept (the first after an idle release) doesn't wait for one: the card draws it
//! in software and a worker makes the GPU device (`start_warming`), which lands here and the card moves to. Making
//! it on the card's thread cost a cold Space 250 to 310 ms, and its first frame another 130 to 150 (a desktop PC,
//! 2026-11-17, `docs/performance.md`, Interaction latency).

use peep_viewer::{Gfx, Renderer};
use std::{
    cell::RefCell,
    sync::mpsc::{self, Receiver, TryRecvError},
    thread::JoinHandle,
    time::{Duration, Instant},
};
use windows::{
    Win32::{
        Foundation::{LPARAM, WPARAM},
        Graphics::Direct3D11::ID3D11Device,
        System::{
            Com::{COINIT_MULTITHREADED, CoInitializeEx, CoUninitialize},
            Threading::GetCurrentThreadId,
        },
        UI::WindowsAndMessaging::{PostThreadMessageW, WM_NULL},
    },
    core::Result,
};

thread_local! {
    static SPARE: RefCell<Option<(ID3D11Device, Instant)>> = const { RefCell::new(None) };
    static WARMING: RefCell<Option<Warming>> = const { RefCell::new(None) };
}

/// A GPU device being made on a worker (`start_warming`).
struct Warming {
    reply: Receiver<Option<Device>>,
    /// Kept for `shutdown`, which waits for it: a process that ends with a device alive dies in DXGI.
    worker: JoinHandle<()>,
    /// How long the device stays kept once it lands, if no card takes it first.
    keep: Duration,
}

/// A Direct3D 11 device crossing from the worker that made it to the card's thread. Direct3D 11 devices are
/// free-threaded (Microsoft's "Introduction to Multithreading in Direct3D 11": the device's methods may be called
/// from any thread); after it crosses, only the card's thread uses it.
struct Device(ID3D11Device);
// SAFETY: see `Device`.
unsafe impl Send for Device {}

/// Where the GPU device stands for a card that wants one (`warm_state`, `start_warming`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Hardware {
    /// Kept and ready: `take_gfx` hands it over at once.
    Ready,
    /// A worker is making it; draw in software meanwhile.
    Warming,
    /// The worker couldn't make one. Reported once, to the first caller to look after it ended; that caller acts on
    /// it (the card makes the device on its own thread, which reports the error, or stays in software).
    Failed,
}

/// Where the GPU device stands, taking a device a worker made into the spare once it has landed; None when none is
/// kept and none is coming (`start_warming` starts one). Starts nothing.
pub(crate) fn warm_state() -> Option<Hardware> {
    match collect_warm() {
        Some(state) => Some(state),
        None => SPARE.with(|s| s.borrow().is_some()).then_some(Hardware::Ready),
    }
}

/// Starts making a GPU device on a worker; call when `warm_state` says none is kept or coming. The worker wakes this
/// thread's loop when the device lands, and it is then kept for `keep_for`, as a closed card's is. `Warming`, or
/// `Failed` when the worker couldn't start.
pub(crate) fn start_warming(keep_for: Duration) -> Hardware {
    let (send, reply) = mpsc::channel();
    // SAFETY: a plain query of the calling (card's) thread.
    let card_thread = unsafe { GetCurrentThreadId() };
    let spawned = std::thread::Builder::new().name("preview-card-gpu".into()).spawn(move || {
        // SAFETY: this worker's own apartment, left below once the device has been sent away.
        let com = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        let device = sill::supervise::catch_panic(Gfx::warm_hardware_device).ok().and_then(Result::ok);
        // A card thread that went away dropped the receiver; the device goes with this worker then.
        let _ = send.send(device.map(Device));
        if com.is_ok() {
            // SAFETY: balances the successful CoInitializeEx above.
            unsafe { CoUninitialize() };
        }
        // The posted WM_NULL has no window, so dispatching it does nothing; it only wakes the loop to move the card.
        // SAFETY: posting a message with no pointers to a thread's queue.
        let _ = unsafe { PostThreadMessageW(card_thread, WM_NULL, WPARAM(0), LPARAM(0)) };
    });
    match spawned {
        Ok(worker) => {
            WARMING.with(|w| *w.borrow_mut() = Some(Warming { reply, worker, keep: keep_for }));
            Hardware::Warming
        }
        Err(_) => Hardware::Failed,
    }
}

/// Takes the worker's device into the spare once it has landed. None when no worker was asked; otherwise where the
/// device stands now (`Failed` is reported this once).
fn collect_warm() -> Option<Hardware> {
    WARMING.with(|w| {
        let mut slot = w.borrow_mut();
        let warming = slot.as_ref()?;
        let landed = match warming.reply.try_recv() {
            Ok(device) => device,
            Err(TryRecvError::Empty) => return Some(Hardware::Warming),
            Err(TryRecvError::Disconnected) => None,
        };
        let keep_for = warming.keep;
        *slot = None;
        Some(match landed {
            Some(Device(d3d)) => {
                keep(d3d, Instant::now() + keep_for);
                Hardware::Ready
            }
            None => Hardware::Failed,
        })
    })
}

/// While a worker is making a GPU device, how soon to look for it if its wake were lost: a fallback, since the
/// worker wakes the loop itself. A chosen bound, a few frames.
const WARM_LOOK: Duration = Duration::from_millis(50);

/// When to look for a GPU device still being made, if one is.
pub(crate) fn warm_due() -> Option<Instant> {
    WARMING.with(|w| w.borrow().is_some()).then(|| Instant::now() + WARM_LOOK)
}

/// Keeps the hardware device `d3d` until `until`, replacing any device kept before.
pub(crate) fn keep(d3d: ID3D11Device, until: Instant) {
    SPARE.with(|s| *s.borrow_mut() = Some((d3d, until)));
}

/// A graphics context on `renderer`: on the kept device when it is a hardware one, or on a new device.
pub(crate) fn take_gfx(renderer: Renderer) -> Result<Gfx> {
    if renderer == Renderer::Hardware {
        collect_warm();
    }
    if renderer == Renderer::Hardware
        && let Some((d3d, _)) = SPARE.with(|s| s.borrow_mut().take())
    {
        if device_is_current(&d3d) {
            return Gfx::on(d3d, renderer).or_else(|_| Gfx::with(renderer));
        }
        // Release a removed device before asking the driver for its replacement.
        drop(d3d);
    }
    Gfx::with(renderer)
}

/// D3D11 reports S_OK while a device is usable, or its DXGI removal reason after a reset.
fn device_is_current(device: &ID3D11Device) -> bool {
    // SAFETY: a read-only status query on the spare's live COM device, on its owning UI thread.
    unsafe { device.GetDeviceRemovedReason() }.is_ok()
}

/// When the kept graphics device is due to go, if one is kept. A device a worker made after its card closed counts
/// from when it landed (`collect_warm`), so it goes on the same schedule as a closed card's.
pub fn spare_expiry() -> Option<Instant> {
    collect_warm();
    SPARE.with(|s| s.borrow().as_ref().map(|(_, at)| *at))
}

/// Drops the kept graphics device, if any. Call before the process exits: left to the thread-local destructors,
/// it was released during ExitProcess, where DXGI raised an exception and every quit ended in a crash report.
pub fn drop_spare() {
    SPARE.with(|s| *s.borrow_mut() = None);
}

/// How long a quitting host waits for a GPU device still being made. Making one took up to 12.5 s in a fresh process
/// under build load on a desktop PC (`docs/performance.md`, Peep's Space and arrows); a driver stuck past this doesn't
/// hold the quit, and the process ends with the worker still in the driver.
const WARM_QUIT_WAIT: Duration = Duration::from_secs(15);

/// How often a quitting host looks whether the GPU worker has ended.
const WARM_QUIT_LOOK: Duration = Duration::from_millis(5);

/// Waits up to `WARM_QUIT_WAIT` for a GPU device still being made (`start_warming`), which the worker then drops
/// (its reply has no receiver), before the process ends.
fn finish_warming() {
    let Some(warming) = WARMING.with(|w| w.borrow_mut().take()) else { return };
    drop(warming.reply);
    let deadline = Instant::now() + WARM_QUIT_WAIT;
    while !warming.worker.is_finished() && Instant::now() < deadline {
        std::thread::sleep(WARM_QUIT_LOOK);
    }
    if warming.worker.is_finished() {
        let _ = warming.worker.join();
    }
}

/// How long a quitting host waits for card jobs still running: a Markup save, or the copy of the marks a card
/// dropped mid-edit keeps (`Card::rescue_edit`). A 24 MP photo renders and saves in about a second on a desktop PC; the
/// rest is room for a slow disk. A job still running after it ends with the process.
const QUIT_WORK_WAIT: Duration = Duration::from_secs(20);

/// Call once as the host's process ends, after its last card is dropped: waits for card jobs still running (a
/// Markup save, or the marks a card dropped mid-edit keeps as a copy; `QUIT_WORK_WAIT`), then for the PDF workers
/// of closed cards to finish their page and release their devices (`peep_viewer::shutdown`), then for a GPU device
/// still being made (`WARM_QUIT_WAIT`), then drops the kept graphics device. A process that ends while a device is
/// still alive dies with an exception in DXGI.
pub fn shutdown() {
    crate::jobs::wait_for_work(QUIT_WORK_WAIT);
    peep_viewer::shutdown();
    finish_warming();
    drop_spare();
}

/// Drops the kept graphics device if its time is up. Returns true if it did. A device a worker made lands in the
/// spare here too (`collect_warm`), so one that arrives after its card closed doesn't outlive the spare's time.
pub fn drop_expired_spare(now: Instant) -> bool {
    collect_warm();
    SPARE.with(|s| {
        let expired = s.borrow().as_ref().is_some_and(|(_, at)| *at <= now);
        if expired {
            *s.borrow_mut() = None;
        }
        expired
    })
}
