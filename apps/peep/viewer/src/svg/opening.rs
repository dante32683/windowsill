//! An SVG between its open and its first bitmap. One document at a time is parsed and first drawn in the process (the
//! start-up slot), so a hostile file can't stack workers; a document opened meanwhile waits in line for the slot on
//! its own idle thread. A document that isn't drawn within `WORKER_WAIT` shows the icon card saying "Loading…"
//! (`Opening`), which the host swaps for the art when its worker reports (`Content::take_loaded`).

use super::{GIVE_UP, Ready, Svg, WAKE_MISSED_LOOK, WORKER_WAIT, Worker, run_worker, source::WORKER_STACK_BYTES};
use crate::{Click, Content, Gfx, PreviewError, Size, fallback::Fallback};
use std::{
    path::{Path, PathBuf},
    sync::{
        Arc, Condvar, Mutex, MutexGuard, PoisonError,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver, RecvTimeoutError, SyncSender, TryRecvError},
    },
    time::{Duration, Instant},
};
use windows::{Win32::Graphics::Direct2D::ID2D1DeviceContext, core::Error};

type Wake = Box<dyn FnOnce() + Send>;

/// Whether a worker is parsing a document or drawing its first bitmap: the work that can run away on a hostile file.
/// A worker waiting for requests, or drawing a later size, doesn't count: arrowing from one SVG to the next (or a
/// reload after an edit) opens the new one while the old preview is still alive.
static STARTING: Mutex<bool> = Mutex::new(false);
/// Told when `STARTING` clears, and when a document waiting for it is closed.
static SLOT_CHANGED: Condvar = Condvar::new();

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Holds the start-up slot and gives it to the next document when dropped, even on a panic.
pub(super) struct StartingGuard(());

impl StartingGuard {
    /// Waits for the slot. None once `document` was closed, which leaves the line.
    fn wait(document: &Document) -> Option<StartingGuard> {
        let mut starting = lock(&STARTING);
        while *starting && !document.closed.load(Ordering::Acquire) {
            starting = SLOT_CHANGED.wait(starting).unwrap_or_else(PoisonError::into_inner);
        }
        if document.closed.load(Ordering::Acquire) {
            return None;
        }
        *starting = true;
        Some(StartingGuard(()))
    }
}

impl Drop for StartingGuard {
    fn drop(&mut self) {
        *lock(&STARTING) = false;
        SLOT_CHANGED.notify_all();
    }
}

/// What the preview and its worker both see of one document's start-up.
#[derive(Default)]
struct Document {
    /// Its worker has the slot (it isn't waiting behind another document).
    begun: AtomicBool,
    /// Its preview is gone.
    closed: AtomicBool,
    report: Mutex<Report>,
}

#[derive(Default)]
struct Report {
    /// The worker has reported, or ended without a word.
    landed: bool,
    /// Wakes the host when the worker reports.
    wake: Option<Wake>,
}

/// The worker's end of the report. Dropping it, sent or not, wakes the host.
pub(super) struct Reply {
    ready: SyncSender<Result<Ready, PreviewError>>,
    document: Arc<Document>,
}

impl Reply {
    /// Sends the first bitmap, or why there is none. False when the preview is gone.
    pub(super) fn send(self, result: Result<Ready, PreviewError>) -> bool {
        self.ready.send(result).is_ok()
    }
}

impl Drop for Reply {
    fn drop(&mut self) {
        let wake = {
            let mut report = lock(&self.document.report);
            report.landed = true;
            report.wake.take()
        };
        if let Some(wake) = wake {
            wake();
        }
    }
}

/// The preview's end: a document whose worker hasn't reported yet.
pub(super) struct Start {
    ready: Receiver<Result<Ready, PreviewError>>,
    /// The art's end of the worker, handed to the `Svg` with the first bitmap.
    worker: Option<Worker>,
    document: Arc<Document>,
}

impl Start {
    /// Starts the worker, which waits its turn if another document is starting up.
    pub(super) fn new(path: PathBuf) -> Start {
        // Room for the one report, so the worker never waits for the preview to take it.
        let (ready_tx, ready) = mpsc::sync_channel(1);
        let (requests, requests_rx) = mpsc::channel();
        let (frames_tx, frames) = mpsc::channel();
        let frame_waiting = Arc::new(AtomicBool::new(false));
        let worker_waiting = Arc::clone(&frame_waiting);
        let document = Arc::new(Document::default());
        let reply = Reply { ready: ready_tx, document: Arc::clone(&document) };
        // The stack holds the deepest document `parse_svg` admits; Windows only reserves it until it is used.
        let thread = std::thread::Builder::new().name("preview-svg".into()).stack_size(WORKER_STACK_BYTES);
        let worker = thread.spawn(move || {
            let Some(slot) = StartingGuard::wait(&reply.document) else { return };
            reply.document.begun.store(true, Ordering::Release);
            run_worker(&path, reply, requests_rx, frames_tx, &worker_waiting, slot);
        });
        // A failed spawn drops the reply, and the preview then says it couldn't be shown.
        drop(worker);
        Start { ready, worker: Some(Worker { requests, frames, frame_waiting }), document }
    }

    /// The art, or why there is none, if the worker reports within `wait`.
    pub(super) fn wait(&mut self, wait: Duration) -> Option<Result<Svg, PreviewError>> {
        match self.ready.recv_timeout(wait) {
            Ok(result) => self.finish(result),
            Err(RecvTimeoutError::Timeout) => None,
            Err(RecvTimeoutError::Disconnected) => Some(Err(Error::empty().into())),
        }
    }

    /// The art, or why there is none, if the worker has reported.
    fn take(&mut self) -> Option<Result<Svg, PreviewError>> {
        match self.ready.try_recv() {
            Ok(result) => self.finish(result),
            Err(TryRecvError::Empty) => None,
            Err(TryRecvError::Disconnected) => Some(Err(Error::empty().into())),
        }
    }

    fn finish(&mut self, result: Result<Ready, PreviewError>) -> Option<Result<Svg, PreviewError>> {
        Some(result.and_then(|ready| {
            let worker = self.worker.take().ok_or_else(Error::empty)?;
            Ok(Svg::new(ready, worker))
        }))
    }

    /// Why a document that never reported can't be shown: its own work ran on, or another's kept it from starting.
    fn overdue(&self) -> PreviewError {
        if self.document.begun.load(Ordering::Acquire) { PreviewError::SvgTimeout } else { PreviewError::SvgBusy }
    }

    fn landed(&self) -> bool {
        lock(&self.document.report).landed
    }

    /// Has `wake` called once the worker reports, at once if it has.
    fn on_report(&self, wake: Wake) {
        let mut report = lock(&self.document.report);
        if report.landed {
            drop(report);
            wake();
        } else {
            report.wake = Some(wake);
        }
    }
}

impl Drop for Start {
    fn drop(&mut self) {
        // Under the slot's lock, so a worker between its check and its wait can't miss the news.
        let slot = lock(&STARTING);
        self.document.closed.store(true, Ordering::Release);
        drop(slot);
        SLOT_CHANGED.notify_all();
    }
}

/// Opens an SVG: the art when its first bitmap is drawn within `WORKER_WAIT`, else the icon card that fills in. A
/// document that has to wait for another's start-up gets the card at once: the other has already overrun its own wait.
pub(super) fn open(gfx: &Gfx, path: &Path) -> Result<Box<dyn Content>, PreviewError> {
    let wait = if *lock(&STARTING) { Duration::ZERO } else { WORKER_WAIT };
    let mut start = Start::new(path.to_path_buf());
    match start.wait(wait) {
        Some(art) => art.map(|svg| Box::new(svg) as Box<dyn Content>),
        None => Ok(Box::new(Opening {
            card: Fallback::with_reason(gfx, path, Some(crate::waiting::LOADING)),
            path: path.to_path_buf(),
            name: None,
            start,
            give_up: Instant::now() + GIVE_UP,
        })),
    }
}

/// The icon card of a document still starting up. Open works on it meanwhile.
struct Opening {
    card: Fallback,
    path: PathBuf,
    name: Option<String>,
    start: Start,
    give_up: Instant,
}

impl Content for Opening {
    fn start_loading(&mut self, wake: Wake) {
        self.start.on_report(wake);
    }

    fn take_loaded(&mut self, gfx: &Gfx) -> Option<Box<dyn Content>> {
        let art = match self.start.take() {
            Some(art) => art,
            None if Instant::now() >= self.give_up => Err(self.start.overdue()),
            None => return None,
        };
        let mut content = match art {
            Ok(svg) => Box::new(svg) as Box<dyn Content>,
            Err(error) => crate::failed(gfx, &self.path, error.reason(crate::Kind::Svg)),
        };
        if let Some(name) = &self.name {
            content.set_name(name);
        }
        Some(content)
    }

    fn due(&self) -> Option<Instant> {
        let now = Instant::now();
        // The worker's wake brings the host back; the later look covers a wake the host's queue refused.
        Some(if self.start.landed() { now } else { self.give_up.min(now + WAKE_MISSED_LOOK) })
    }

    fn set_name(&mut self, name: &str) {
        self.name = Some(name.to_owned());
        self.card.set_name(name);
    }

    fn fit(&self, room: Size, scale: f32) -> Size {
        self.card.fit(room, scale)
    }

    fn draw(&mut self, gfx: &Gfx, dc: &ID2D1DeviceContext, size: Size) -> windows::core::Result<()> {
        self.card.draw(gfx, dc, size)
    }

    fn click(&mut self, x: f32, y: f32, size: Size) -> Click {
        self.card.click(x, y, size)
    }

    fn pointer_down(&mut self, x: f32, y: f32, size: Size) -> bool {
        self.card.pointer_down(x, y, size)
    }

    fn pointer_up(&mut self, x: f32, y: f32, size: Size) -> Click {
        self.card.pointer_up(x, y, size)
    }

    fn cancel_pointer(&mut self) -> bool {
        self.card.cancel_pointer()
    }

    fn double_click(&self, x: f32, y: f32, size: Size) -> bool {
        self.card.double_click(x, y, size)
    }

    fn hover(&mut self, at: Option<(f32, f32)>, size: Size) -> bool {
        self.card.hover(at, size)
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use crate::style::UNHURRIED;

    /// The slot is process-wide, so the tests that start workers or hold it run one at a time.
    static ONE_AT_A_TIME: Mutex<()> = Mutex::new(());

    pub(in crate::svg) fn serial() -> MutexGuard<'static, ()> {
        lock(&ONE_AT_A_TIME)
    }

    const SQUARE: &[u8] =
        br#"<svg xmlns="http://www.w3.org/2000/svg" width="40" height="40"><rect width="40" height="40"/></svg>"#;

    /// A folder (gone when dropped) with `a.svg` holding `svg`.
    fn sample(svg: &[u8]) -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("a.svg");
        std::fs::write(&file, svg).unwrap();
        (dir, file)
    }

    /// Takes the slot as a document that never finishes parsing holds it.
    fn stuck() -> StartingGuard {
        StartingGuard::wait(&Document::default()).unwrap()
    }

    #[test]
    fn an_svg_opened_while_another_parses_fills_in_when_that_ends() {
        let _serial = serial();
        let (_dir, file) = sample(SQUARE);
        let slow = stuck();
        let mut start = Start::new(file);
        let (woken, wakes) = mpsc::channel();
        start.on_report(Box::new(move || woken.send(()).unwrap()));
        assert!(start.take().is_none() && !start.landed());
        assert!(matches!(start.overdue(), PreviewError::SvgBusy));
        drop(slow);
        wakes.recv_timeout(UNHURRIED).expect("the host is woken");
        assert!(start.landed());
        let svg = start.take().expect("reported").expect("drawn");
        assert_eq!((svg.width, svg.height), (40.0, 40.0));
        assert!(matches!(start.overdue(), PreviewError::SvgTimeout), "its own turn came");
    }

    #[test]
    fn a_host_that_asks_after_the_report_is_woken_at_once() {
        let _serial = serial();
        let (_dir, file) = sample(b"not svg");
        let mut start = Start::new(file);
        assert!(start.wait(UNHURRIED).expect("reported").is_err());
        let (woken, wakes) = mpsc::channel();
        start.on_report(Box::new(move || woken.send(()).unwrap()));
        wakes.recv_timeout(UNHURRIED).expect("woken");
    }

    #[test]
    fn a_closed_svg_leaves_the_line() {
        let _serial = serial();
        let (_dir, file) = sample(SQUARE);
        let slow = stuck();
        let start = Start::new(file);
        let document = Arc::downgrade(&start.document);
        drop(start);
        // Its worker ends while the slot is still held, and lets go of the document.
        let deadline = Instant::now() + UNHURRIED;
        while document.strong_count() > 0 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(document.strong_count(), 0);
        assert!(*lock(&STARTING), "it never took the slot");
        drop(slow);
        assert!(!*lock(&STARTING));
    }
}
