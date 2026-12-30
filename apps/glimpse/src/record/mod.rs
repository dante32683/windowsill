//! Screen recording: a thread that captures part of one monitor at 60 fps into an MP4, with optional
//! system sound and microphone. The pill (`crate::pill`) drives it through `Control`.

mod audio;
mod video;

use crate::capture::Rect;
use audio::{DeviceWatch, Kind, Source};
use std::{
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc::{Receiver, RecvTimeoutError, Sender, channel},
    },
    thread::JoinHandle,
    time::{Duration, Instant},
};
use video::{Crop, FRAME_100NS};
use windows::Win32::{
    Foundation::{E_ACCESSDENIED, ERROR_NOT_FOUND, POINT},
    Graphics::Gdi::{GetMonitorInfoW, HMONITOR, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromPoint},
    Media::{
        Audio::{
            AUDCLNT_E_DEVICE_IN_USE, AUDCLNT_E_DEVICE_INVALIDATED, AUDCLNT_E_RESOURCES_INVALIDATED, AUDCLNT_E_SERVICE_NOT_RUNNING,
        },
        MediaFoundation::{MF_VERSION, MFSTARTUP_FULL, MFShutdown, MFStartup},
    },
    System::Com::{COINIT_MULTITHREADED, CoInitializeEx, CoUninitialize},
    UI::WindowsAndMessaging::GetCursorPos,
};

/// The video encoders reject tiny frames, so a smaller pick grows to this around its center.
const MIN_SIZE: i32 = 64;
const CAPTURE_POLL: Duration = Duration::from_millis(15);
/// The most audio one mix and write handles (100 ms at 48 kHz). A long gap in the clock (a stall, or a jump after
/// sleep) is then written as many small blocks, never as one allocation sized by the gap.
const MAX_AUDIO_BLOCK_FRAMES: u64 = (audio::RATE / 10) as u64;
/// How often a source that lost its device tries to open the new default. A lost Bluetooth device is replaced by
/// the next default within a moment; OBS retries every 3 s, which would leave a gap this long.
const REJOIN_RETRY: Duration = Duration::from_millis(250);
/// How long a source keeps looking for a device before it turns off with the card's note. It bounds how long the
/// toggle stays lit while it records only silence.
const REJOIN_LIMIT: Duration = Duration::from_secs(3);
/// Why a recording ended before the user stopped it, for the card (`outcome::stopped_early` trims and prefixes it).
pub const STOP_SLEEP: &str = "PC went to sleep";
pub const STOP_SHUTDOWN: &str = "Windows is shutting down";
/// The captured monitor was unplugged or its display torn down (`GraphicsCaptureItem.Closed`).
pub const STOP_SCREEN_LOST: &str = "Screen disconnected";
/// The monitor's resolution changed, so the recorded area no longer fits it.
pub const STOP_SCREEN_CHANGED: &str = "Screen resolution changed";
/// How often `Control::wait_finished` looks for the finished flag.
const FINISH_POLL: Duration = Duration::from_millis(10);
/// The card's audio note when more than one source or reason failed during a recording.
pub const MISSING_AUDIO: &str = "Couldn't record all audio";

#[derive(Clone, Copy, PartialEq)]
enum AudioFailureReason {
    AccessDenied,
    Disconnected,
    Unavailable,
    InUse,
    ServiceStopped,
    DeviceFailed,
}

impl AudioFailureReason {
    /// Whether the device went away (rather than something being wrong with it): a source that hits this looks for
    /// the new default instead of failing.
    fn is_disconnect(error: &windows::core::Error) -> bool {
        Self::from_error(error) == Self::Disconnected
    }

    fn from_error(error: &windows::core::Error) -> Self {
        match error.code() {
            E_ACCESSDENIED => Self::AccessDenied,
            AUDCLNT_E_DEVICE_INVALIDATED | AUDCLNT_E_RESOURCES_INVALIDATED => Self::Disconnected,
            AUDCLNT_E_DEVICE_IN_USE => Self::InUse,
            AUDCLNT_E_SERVICE_NOT_RUNNING => Self::ServiceStopped,
            code if code == ERROR_NOT_FOUND.to_hresult() => Self::Unavailable,
            _ => Self::DeviceFailed,
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::AccessDenied => "access denied",
            Self::Disconnected => "device disconnected",
            Self::Unavailable => "no audio device",
            Self::InUse => "device in use",
            Self::ServiceStopped => "Windows audio stopped",
            Self::DeviceFailed => "audio device failed",
        }
    }
}

/// What went wrong with a source.
#[derive(Clone, Copy, PartialEq)]
enum Fault {
    /// It never opened.
    Start(AudioFailureReason),
    /// It was recording, then stopped for good.
    Dropout(AudioFailureReason),
    /// It lost its device and then found another, or the recording ended while it looked: a stretch is silent.
    Gap,
}

#[derive(Clone, Copy, PartialEq)]
pub struct AudioFailure {
    kind: Kind,
    fault: Fault,
}

impl AudioFailure {
    pub fn message(self) -> String {
        let name = self.kind.name();
        match self.fault {
            Fault::Start(reason) => format!("Couldn't start {name}: {}", reason.label()),
            Fault::Dropout(reason) => format!("Couldn't keep recording {name}: {}", reason.label()),
            Fault::Gap => format!("Couldn't record {name} for a moment"),
        }
    }
}

#[derive(Default)]
struct AudioFailures {
    system: Option<AudioFailure>,
    mic: Option<AudioFailure>,
    /// Distinct failures persist after a successful retry: the omitted audio cannot be recovered.
    history: Vec<AudioFailure>,
}

impl AudioFailures {
    fn remember(&mut self, failure: AudioFailure) {
        // A gap is over, or the recording is, so it isn't the toggle's current state.
        if failure.fault != Fault::Gap {
            let current = if failure.kind == Kind::System { &mut self.system } else { &mut self.mic };
            *current = Some(failure);
        }
        if !self.history.contains(&failure) {
            self.history.push(failure);
        }
    }

    /// The card's one-line audio note: the failure itself when there was one, else a short summary (the log
    /// keeps every reason).
    fn summary(&self) -> Option<String> {
        match self.history.as_slice() {
            [] => None,
            [only] => Some(only.message()),
            _ => Some(MISSING_AUDIO.to_owned()),
        }
    }
}

/// Shared between the pill (main thread) and the recording thread.
#[derive(Default)]
pub struct Control {
    pub paused: AtomicBool,
    pub system: AtomicBool,
    pub mic: AtomicBool,
    pub stop: AtomicBool,
    /// Set when a source couldn't start or dropped out; its toggle is turned back off.
    pub system_failed: AtomicBool,
    pub mic_failed: AtomicBool,
    audio_failures: Mutex<AudioFailures>,
    /// Recorded time so far, not counting pauses.
    pub recorded_ms: AtomicU64,
    /// Set (before `stop`) when Windows, not the user, ended the recording: sleep or shutdown.
    stop_reason: Mutex<Option<&'static str>>,
    /// The recording thread has finished its file (or given up on it); set last.
    finished: AtomicBool,
}

impl Control {
    pub fn recorded(&self) -> Duration {
        Duration::from_millis(self.recorded_ms.load(Ordering::Relaxed))
    }

    /// Whether the recording adds nothing to its file now. Stopping doesn't end a pause: what the screen showed
    /// during it (a password, a private window) must not become the last frame.
    fn writes_nothing(&self) -> bool {
        self.paused.load(Ordering::Relaxed)
    }

    pub fn audio_failures(&self) -> (Option<AudioFailure>, Option<AudioFailure>) {
        let failures = self.audio_failures.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let system = self.system_failed.load(Ordering::Relaxed).then_some(failures.system).flatten();
        let mic = self.mic_failed.load(Ordering::Relaxed).then_some(failures.mic).flatten();
        (system, mic)
    }

    /// Stops the recording because of `reason` (one of the `STOP_` constants), keeping what was recorded.
    pub fn stop_because(&self, reason: &'static str) {
        *self.stop_reason.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(reason);
        self.stop.store(true, Ordering::Relaxed);
    }

    /// Like `stop_because`, but keeps the reason already given when the user's own stop (or a sleep) came first.
    fn stop_unless_stopping(&self, reason: &'static str) {
        if !self.stop.load(Ordering::Relaxed) {
            self.stop_because(reason);
        }
    }

    fn stop_reason(&self) -> Option<&'static str> {
        *self.stop_reason.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Waits until the recording thread has finished its file, up to `limit`. Returns whether it did.
    pub fn wait_finished(&self, limit: Duration) -> bool {
        let started = Instant::now();
        while !self.finished.load(Ordering::Acquire) {
            if started.elapsed() >= limit {
                return false;
            }
            std::thread::sleep(FINISH_POLL);
        }
        true
    }

    fn remember_audio_failure(&self, failure: AudioFailure) {
        self.audio_failures.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).remember(failure);
    }

    fn audio_failure_summary(&self) -> Option<String> {
        self.audio_failures.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).summary()
    }
}

pub struct Summary {
    pub length: Duration,
    pub frames: u64,
    pub width: i32,
    pub height: i32,
    pub audio_failure: Option<String>,
    /// Why the recording ended before the user stopped it, with its file finished and kept.
    pub stopped_early: Option<String>,
}

/// What `begin` sends the recording thread once the area is picked.
struct Start {
    monitor: isize,
    crop: Crop,
    path: PathBuf,
    at: Instant,
}

pub struct Recording {
    pub control: Arc<Control>,
    start: Option<Sender<Start>>,
    thread: Option<JoinHandle<()>>,
}

impl Drop for Recording {
    fn drop(&mut self) {
        // Never join initialization on the UI thread. The worker checks this between its expensive stages.
        self.control.stop.store(true, Ordering::Relaxed);
    }
}

impl Recording {
    /// Starts recording `crop` of `monitor` into `path`, counting from now. Returns whether the start was sent.
    pub fn begin(&mut self, monitor: HMONITOR, crop: Crop, path: PathBuf) -> bool {
        self.start
            .take()
            .is_some_and(|start| start.send(Start { monitor: monitor.0 as isize, crop, path, at: Instant::now() }).is_ok())
    }

    pub fn stop(&self) {
        self.control.stop.store(true, Ordering::Relaxed);
    }

    /// Stops after `after`, for tests.
    pub fn stop_later(&self, after: Duration) {
        let control = self.control.clone();
        std::thread::spawn(move || {
            std::thread::sleep(after);
            control.stop.store(true, Ordering::Relaxed);
        });
    }

    /// Stops and waits for the file to be finished.
    pub fn finish(mut self) {
        self.stop();
        self.start = None;
        if let Some(thread) = self.thread.take() {
            // Err means the thread panicked; its file is already lost and the panic was printed, and joining
            // here is only to wait for it.
            let _ = thread.join();
        }
    }
}

/// The monitor nearest `area`'s center, and the part of `area` on it as a crop in its pixels. The picker already
/// stops a drag at the edge of the monitor it began on, so the clamp here only guards the even-size rounding.
/// Sizes are even (the encoders need that) and at least `MIN_SIZE` where the monitor allows.
pub fn plan(area: Rect) -> (HMONITOR, Rect, Crop) {
    let (cx, cy) = area.center();
    let monitor = unsafe { MonitorFromPoint(POINT { x: cx, y: cy }, MONITOR_DEFAULTTONEAREST) };
    let mut info = MONITORINFO { cbSize: size_of::<MONITORINFO>() as u32, ..Default::default() };
    let bounds = if unsafe { GetMonitorInfoW(monitor, &mut info) }.as_bool() {
        let r = info.rcMonitor;
        Rect { x: r.left, y: r.top, w: r.right - r.left, h: r.bottom - r.top }
    } else {
        area
    };
    (monitor, bounds, crop_on(area, bounds))
}

fn crop_on(area: Rect, monitor: Rect) -> Crop {
    let local = Rect { x: area.x - monitor.x, y: area.y - monitor.y, ..area };
    let r = local.clamped(monitor.w, monitor.h).unwrap_or(Rect { x: 0, y: 0, w: monitor.w, h: monitor.h });
    let grow = |start: i32, len: i32, limit: i32| -> (i32, i32) {
        let len2 = len.max(MIN_SIZE).min(limit);
        let start = (start - (len2 - len) / 2).clamp(0, limit - len2);
        (start, len2 & !1)
    };
    let (x, w) = grow(r.x, r.w, monitor.w);
    let (y, h) = grow(r.y, r.h, monitor.h);
    Crop { x, y, w, h }
}

/// Gets a recording ready while the area is being picked: the graphics device, the capture of the monitor under
/// the pointer, and a warmed-up encoder, which together take about a second. `begin` then starts at once.
/// Dropping it before `begin` cancels it quietly. `done` runs on the recording thread once a begun recording's
/// file is finished.
pub fn prepare(most_compatible: bool, done: impl FnOnce(std::result::Result<Summary, String>) + Send + 'static) -> Recording {
    let order: &'static [video::Codec] = if most_compatible { &video::COMPATIBLE_CODECS } else { &video::CODECS };
    let control = Arc::new(Control::default());
    let shared = control.clone();
    let (start, starts) = channel::<Start>();
    let thread = std::thread::spawn(move || {
        let result = {
            let initialized = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
            if initialized.is_ok() {
                let result = match unsafe { MFStartup(MF_VERSION, MFSTARTUP_FULL) } {
                    Ok(()) => {
                        let result = run(&starts, &shared, order);
                        // The file is finished by now; a shutdown failure can't affect it, and the thread ends.
                        let _ = unsafe { MFShutdown() };
                        result
                    }
                    Err(e) => hold_until_start(&starts, e),
                };
                // This thread successfully initialized COM above and still owns its apartment.
                unsafe { CoUninitialize() };
                result
            } else {
                hold_until_start(&starts, windows::core::Error::from(initialized))
            }
        };
        // The file is finished (or lost) by now; anyone waiting for that, as a shutdown does, may go on.
        shared.finished.store(true, Ordering::Release);
        match result {
            Ok(Some(summary)) => done(Ok(summary)),
            Ok(None) => {}
            Err(e) => done(Err(e.message())),
        }
    });
    Recording { control, start: Some(start), thread: Some(thread) }
}

fn monitor_under_pointer() -> HMONITOR {
    let mut pt = POINT::default();
    // On failure the point stays (0, 0), which picks the primary monitor: a fine guess to warm up on.
    let _ = unsafe { GetCursorPos(&mut pt) };
    unsafe { MonitorFromPoint(pt, MONITOR_DEFAULTTONEAREST) }
}

fn hold_until_start<T>(starts: &Receiver<T>, error: windows::core::Error) -> windows::core::Result<Option<Summary>> {
    match starts.recv() {
        Ok(_) => Err(error),
        Err(_) => Ok(None),
    }
}

/// Prepares, waits for `begin`, and records. None when the pick was cancelled.
fn run(starts: &Receiver<Start>, control: &Control, order: &[video::Codec]) -> windows::core::Result<Option<Summary>> {
    // A cancelled native call cannot be interrupted. Serialize preparation so repeated Record/Esc never stacks
    // graphics devices and encoder probes while that call returns; waiting happens only on recorder threads.
    static PREPARING: Mutex<()> = Mutex::new(());
    let preparing = PREPARING.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    let t = Instant::now();
    if control.stop.load(Ordering::Relaxed) {
        return Ok(None);
    }
    let warm_monitor = monitor_under_pointer();
    let mut gpu = match video::Gpu::new(warm_monitor) {
        Ok(gpu) => gpu,
        Err(e) => return hold_until_start(starts, e),
    };
    if control.stop.load(Ordering::Relaxed) {
        return Ok(None);
    }
    let mut capture = match video::Capture::start(&gpu, warm_monitor) {
        Ok(capture) => capture,
        Err(e) => return hold_until_start(starts, e),
    };
    if control.stop.load(Ordering::Relaxed) {
        return Ok(None);
    }
    let mut codecs = video::warm(&gpu, capture.size_px(), order, &control.stop);
    if control.stop.load(Ordering::Relaxed) {
        return Ok(None);
    }
    crate::app::log(&format!("recorder ready in {} ms", t.elapsed().as_millis()));
    drop(preparing);
    // Keep the newest screen, so the recording can open on what was there at the pick.
    let mut held = None;
    let start = loop {
        match starts.recv_timeout(CAPTURE_POLL) {
            Ok(start) => break start,
            Err(RecvTimeoutError::Timeout) => match capture.next(&gpu) {
                Ok(Some(frame)) => held = Some(frame),
                Ok(None) => {}
                Err(e) => return hold_until_start(starts, e),
            },
            Err(RecvTimeoutError::Disconnected) => return Ok(None),
        }
    };
    if capture.monitor.0 as isize != start.monitor {
        held = None;
        let monitor = HMONITOR(start.monitor as *mut _);
        // A monitor on another GPU (hybrid laptops) gets a device on that GPU; the old capture goes first, since
        // it was made on the old device.
        drop(capture);
        if !gpu.suits(monitor) {
            gpu = video::Gpu::new(monitor)?;
        }
        capture = video::Capture::start(&gpu, monitor)?;
        // Another GPU has other encoders.
        codecs = video::warm(&gpu, capture.size_px(), order, &control.stop);
    }
    record(&gpu, &mut capture, held, start, control, codecs).map(Some)
}

/// When a source that lost its device next tries to open the new default, and when it gives up. Pure timing, so it
/// can be tested without a device.
struct Rejoin {
    since: Instant,
    next: Instant,
    /// An attempt failed while the recording was running, so at least `REJOIN_RETRY` of the source is missing. A first
    /// attempt that works leaves no more silence than an ordinary change of device, which isn't reported.
    missed: bool,
}

impl Rejoin {
    /// Starts looking at `now`; the first attempt is due at once.
    fn start(now: Instant) -> Self {
        Rejoin { since: now, next: now, missed: false }
    }

    fn due(&self, now: Instant) -> bool {
        now >= self.next
    }

    /// `recording` is false while paused, when a missing source costs nothing.
    fn failed_attempt(&mut self, now: Instant, recording: bool) {
        self.next = now + REJOIN_RETRY;
        self.missed |= recording;
    }

    /// A device change arrived: try again at once rather than waiting out the retry.
    fn poke(&mut self, now: Instant) {
        self.next = now;
    }

    fn gave_up(&self, now: Instant) -> bool {
        now.saturating_duration_since(self.since) >= REJOIN_LIMIT
    }
}

/// One audio source: its open stream, or the rejoin that is looking for a new device after the old one went away.
#[derive(Default)]
struct Slot {
    source: Option<Source>,
    rejoin: Option<Rejoin>,
}

struct Audio {
    system: Slot,
    mic: Slot,
    /// None when registering for device changes failed: the sources then keep their first device.
    watch: Option<DeviceWatch>,
}

/// Both startup and mid-stream failures close the source until the user retries its toggle.
fn fail_source<T>(slot: &mut Option<T>, on: &AtomicBool, failed: &AtomicBool) {
    *slot = None;
    on.store(false, Ordering::Relaxed);
    failed.store(true, Ordering::Relaxed);
}

impl Slot {
    /// Turns the slot off for good: the source and any search for one.
    fn fail(&mut self, on: &AtomicBool, failed: &AtomicBool) {
        self.rejoin = None;
        fail_source(&mut self.source, on, failed);
    }

    /// Moves a running source to the new default device, if the default really differs from its device. The
    /// old source stays when anything goes wrong: it still works, and the next change tries again.
    fn follow_default(&mut self, kind: Kind, keep: bool) {
        let Some(old) = &mut self.source else { return };
        match audio::default_device(kind) {
            Ok(id) if id == old.device => return,
            Ok(_) => {}
            Err(error) => return crate::app::log(&format!("{} stays on its device: no default found ({error})", kind.name())),
        }
        match Source::open(kind) {
            Ok(mut new) => {
                // One last read, so the samples the old device delivered up to now aren't lost.
                let _ = old.drain(keep);
                new.inherit(old);
                self.source = Some(new);
                crate::app::log(&format!("{} moved to the new default device", kind.name()));
            }
            Err(error) => crate::app::log(&format!("{} stays on its device: couldn't open the new one ({error})", kind.name())),
        }
    }

    /// Ends the search for a device without a failure: one was found, the toggle went off, or the recording ended. The
    /// card notes the stretch it missed, if any.
    fn end_search(&mut self, control: &Control, kind: Kind) {
        if self.rejoin.take().is_some_and(|rejoin| rejoin.missed) {
            let gap = AudioFailure { kind, fault: Fault::Gap };
            crate::app::log(&gap.message());
            control.remember_audio_failure(gap);
        }
    }

    /// Looks for a device after the old one went away. Gives up with the card's note after `REJOIN_LIMIT`.
    fn rejoin(&mut self, control: &Control, kind: Kind, now: Instant, keep: bool, on: &AtomicBool, failed: &AtomicBool) {
        let Some(rejoin) = &mut self.rejoin else { return };
        if !rejoin.due(now) {
            return;
        }
        match Source::open(kind) {
            Ok(source) => {
                self.source = Some(source);
                crate::app::log(&format!("{} found a device again", kind.name()));
                self.end_search(control, kind);
            }
            Err(error) if rejoin.gave_up(now) => {
                remember_failure(control, kind, Fault::Dropout, &error);
                self.fail(on, failed);
            }
            Err(_) => rejoin.failed_attempt(now, keep),
        }
    }
}

impl Audio {
    /// Starts or stops each source to match its toggle, follows a change of default device, and collects what the
    /// sources have delivered.
    fn update(&mut self, control: &Control, keep: bool) {
        let now = Instant::now();
        for (kind, slot, on, failed) in [
            (Kind::System, &mut self.system, &control.system, &control.system_failed),
            (Kind::Mic, &mut self.mic, &control.mic, &control.mic_failed),
        ] {
            // Always taken, so a change that arrives while the toggle is off doesn't linger.
            let changed = self.watch.as_ref().is_some_and(|watch| watch.take(kind));
            if !on.load(Ordering::Relaxed) {
                slot.end_search(control, kind);
                slot.source = None;
                continue;
            }
            if slot.source.is_none() && slot.rejoin.is_none() {
                match Source::open(kind) {
                    Ok(source) => slot.source = Some(source),
                    Err(error) => {
                        remember_failure(control, kind, Fault::Start, &error);
                        slot.fail(on, failed);
                    }
                }
            } else if changed {
                match &mut slot.rejoin {
                    Some(rejoin) => rejoin.poke(now),
                    None => slot.follow_default(kind, keep),
                }
            }
            slot.rejoin(control, kind, now, keep, on, failed);
            if let Some(source) = &mut slot.source
                && let Err(error) = source.drain(keep)
            {
                if AudioFailureReason::is_disconnect(&error) {
                    crate::app::log(&format!("{} lost its device ({error}); looking for another", kind.name()));
                    slot.source = None;
                    slot.rejoin = Some(Rejoin::start(now));
                } else {
                    remember_failure(control, kind, Fault::Dropout, &error);
                    slot.fail(on, failed);
                }
            }
        }
    }

    /// The recording is over: a source still looking for a device leaves its gap to the card.
    fn finish(mut self, control: &Control) {
        self.system.end_search(control, Kind::System);
        self.mic.end_search(control, Kind::Mic);
    }

    /// Mixes `frames` of audio from the open sources (at most `MAX_AUDIO_BLOCK_FRAMES`, which callers keep to).
    fn mix(&mut self, frames: usize) -> Vec<i16> {
        let mut queues: Vec<_> =
            [&mut self.system, &mut self.mic].into_iter().filter_map(|slot| slot.source.as_mut()).map(audio::queue).collect();
        audio::mix(&mut queues, frames)
    }
}

fn remember_failure(control: &Control, kind: Kind, fault: impl Fn(AudioFailureReason) -> Fault, error: &windows::core::Error) {
    let failure = AudioFailure { kind, fault: fault(AudioFailureReason::from_error(error)) };
    crate::app::log(&format!("{} ({error})", failure.message()));
    // Publish the reason before fail_source turns on the flag the pill observes.
    control.remember_audio_failure(failure);
}

fn record(
    gpu: &video::Gpu,
    capture: &mut video::Capture,
    mut held: Option<video::Frame>,
    start: Start,
    control: &Control,
    codecs: &[video::Codec],
) -> windows::core::Result<Summary> {
    let crop = start.crop;
    let t = Instant::now();
    let writer = video::Writer::new(gpu, &start.path, crop.w, crop.h, codecs)?;
    crate::app::log(&format!(
        "recorder ready {} ms after the pick (writer {} ms)",
        start.at.elapsed().as_millis(),
        t.elapsed().as_millis()
    ));
    // The clock starts once the encoder is ready, on the newest screen, so the video opens on what's live
    // rather than holding a picture from before the encoder was up. A still screen sends no frames, so the
    // frame held from before is used then.
    if let Some(frame) = capture.next(gpu)? {
        held = Some(frame);
    }
    let first = match &held {
        Some(frame) => gpu.crop(&frame.texture()?, crop)?,
        None => None,
    };
    drop(held);
    let watch = match DeviceWatch::start() {
        Ok(watch) => Some(watch),
        Err(error) => {
            // Not a recording failure: the sources just stay on the device they opened with.
            crate::app::log(&format!("audio can't follow default device changes: {error}"));
            None
        }
    };
    let mut sound = Audio { system: Slot::default(), mic: Slot::default(), watch };
    let period = Duration::from_nanos(1_000_000_000 / u64::from(video::FPS));

    // Without a held frame, the clock starts at the first one.
    let (mut began, mut current) = (None, None);
    let (mut slot_written, mut frames, mut audio_frames) = (None::<u64>, 0u64, 0u64);
    if let Some(texture) = first {
        writer.video(&texture, 0)?;
        (began, current, slot_written, frames) = (Some(Instant::now()), Some(texture), Some(0), 1);
    }
    let mut paused_for = Duration::ZERO;
    let mut paused_at: Option<Instant> = None;
    // Keep only the newest frame during a pause. A static screen after Resume may not deliver another one.
    let mut pending_frame = None;
    let mut tick = Instant::now();
    // The error that ended the loop early, if one did. The file is still finished and kept with what it holds.
    let mut failure: Option<windows::core::Error> = None;
    loop {
        tick += period;
        let now = Instant::now();
        if tick > now {
            std::thread::sleep(tick - now);
        } else if now - tick > period * 4 {
            tick = now;
        }
        let now = Instant::now();
        if capture.is_closed() {
            crate::app::log("the captured screen went away; finishing the recording");
            control.stop_unless_stopping(STOP_SCREEN_LOST);
        }
        let stopping = control.stop.load(Ordering::Relaxed);
        let paused = control.writes_nothing();
        match (paused, paused_at) {
            (true, None) => paused_at = Some(now),
            (false, Some(at)) => {
                paused_for += now - at;
                paused_at = None;
            }
            _ => {}
        }
        // The `?`s in this closure leave the closure only: the error is handled just below, never passed on.
        let step = (|| -> windows::core::Result<()> {
            if let Some(frame) = capture.next(gpu)? {
                pending_frame = Some(frame);
            }
            if !paused && let Some(frame) = pending_frame.take() {
                match gpu.crop(&frame.texture()?, crop)? {
                    Some(texture) => {
                        current = Some(texture);
                        began.get_or_insert(now);
                    }
                    None => {
                        crate::app::log("the screen changed size under the recorded area; finishing the recording");
                        control.stop_unless_stopping(STOP_SCREEN_CHANGED);
                    }
                }
            }
            sound.update(control, began.is_some() && !paused);
            if let (Some(t0), Some(texture), false) = (began, &current, paused) {
                let recorded = now.saturating_duration_since(t0).saturating_sub(paused_for);
                let slot = (recorded.as_nanos() / period.as_nanos()) as u64;
                if slot_written != Some(slot) {
                    writer.video(texture, slot as i64 * FRAME_100NS)?;
                    slot_written = Some(slot);
                    frames += 1;
                }
                let due = (recorded.as_nanos() * u128::from(audio::RATE) / 1_000_000_000) as u64;
                while let Some(block) = next_audio_block(audio_frames, due) {
                    writer.audio(&sound.mix(block), audio_frames)?;
                    audio_frames += block as u64;
                }
                control.recorded_ms.store(recorded.as_millis() as u64, Ordering::Relaxed);
            }
            Ok(())
        })();
        if let Err(error) = step {
            crate::app::log(&format!("recording stopped early after {frames} frames: {error}"));
            failure = Some(error);
            break;
        }
        if stopping {
            break;
        }
    }
    sound.finish(control);
    let length = slot_written.map_or(Duration::ZERO, |s| period * (s as u32 + 1));
    if let (Some(error), 0) = (&failure, frames) {
        // Nothing was written, so there is no file worth keeping: report the error that ended it.
        return Err(error.clone());
    }
    writer.finish()?;
    let stopped_early = match failure {
        Some(error) => Some(error.message()),
        None => control.stop_reason().map(str::to_owned),
    };
    Ok(Summary { length, frames, width: crop.w, height: crop.h, audio_failure: control.audio_failure_summary(), stopped_early })
}

/// How many audio frames to write next, given `written` so far and `due` by the clock: at most
/// `MAX_AUDIO_BLOCK_FRAMES`, and None once caught up.
fn next_audio_block(written: u64, due: u64) -> Option<usize> {
    let owed = due.checked_sub(written).filter(|owed| *owed > 0)?;
    Some(owed.min(MAX_AUDIO_BLOCK_FRAMES) as usize)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dropping_preparation_signals_cancellation_without_joining() {
        let control = Arc::new(Control::default());
        let (start, starts) = channel();
        let recording = Recording { control: control.clone(), start: Some(start), thread: None };
        drop(recording);
        assert!(control.stop.load(Ordering::Relaxed));
        assert!(starts.recv().is_err());
    }

    #[test]
    fn stopping_while_paused_writes_nothing_more() {
        let control = Control::default();
        assert!(!control.writes_nothing());
        control.paused.store(true, Ordering::Relaxed);
        control.stop.store(true, Ordering::Relaxed);
        assert!(control.writes_nothing(), "the screen during the pause would be the last frame");
    }

    #[test]
    fn warm_failure_waits_for_start_or_cancellation() {
        let (tx, rx) = channel();
        tx.send(()).unwrap();
        assert!(hold_until_start(&rx, windows::Win32::Foundation::E_FAIL.into()).is_err());
        let (tx, rx) = channel::<()>();
        drop(tx);
        assert!(hold_until_start(&rx, windows::Win32::Foundation::E_FAIL.into()).unwrap().is_none());
    }

    #[test]
    fn begin_reports_a_disconnected_recorder() {
        let (tx, rx) = channel();
        drop(rx);
        let mut recording = Recording { control: Default::default(), start: Some(tx), thread: None };
        let crop = Crop { x: 0, y: 0, w: MIN_SIZE, h: MIN_SIZE };
        assert!(!recording.begin(HMONITOR::default(), crop, PathBuf::new()));
    }

    #[test]
    fn audio_failure_closes_the_source_and_requires_an_explicit_retry() {
        let on = AtomicBool::new(true);
        let failed = AtomicBool::new(false);
        let mut slot = Some("opened source");
        fail_source(&mut slot, &on, &failed);
        assert!(slot.is_none());
        assert!(!on.load(Ordering::Relaxed));
        assert!(failed.load(Ordering::Relaxed));
        // Audio::update only opens a source when on is true; the pill resets failed on retry.
        failed.store(false, Ordering::Relaxed);
        on.store(true, Ordering::Relaxed);
        assert!(on.load(Ordering::Relaxed));
        assert!(!failed.load(Ordering::Relaxed));
    }

    #[test]
    fn retry_clears_current_warning_but_keeps_missing_audio_in_the_summary() {
        let control = Control::default();
        let startup = AudioFailure { kind: Kind::Mic, fault: Fault::Start(AudioFailureReason::AccessDenied) };
        control.remember_audio_failure(startup);
        control.mic_failed.store(true, Ordering::Relaxed);
        assert_eq!(control.audio_failures().1.map(AudioFailure::message), Some(startup.message()));

        // The app clears the current warning when the user explicitly retries the toggle.
        control.mic_failed.store(false, Ordering::Relaxed);
        control.mic.store(true, Ordering::Relaxed);
        assert!(control.audio_failures().1.is_none());
        assert_eq!(control.audio_failure_summary(), Some(startup.message()));

        let dropout = AudioFailure { kind: Kind::Mic, fault: Fault::Dropout(AudioFailureReason::Disconnected) };
        control.remember_audio_failure(dropout);
        control.mic_failed.store(true, Ordering::Relaxed);
        assert_eq!(control.audio_failures().1.map(AudioFailure::message), Some(dropout.message()));
        assert_eq!(control.audio_failure_summary().as_deref(), Some(MISSING_AUDIO));
    }

    #[test]
    fn failure_history_keeps_distinct_sources_and_reasons_without_duplicate_retries() {
        let mut failures = AudioFailures::default();
        assert!(failures.summary().is_none());
        let system = AudioFailure { kind: Kind::System, fault: Fault::Dropout(AudioFailureReason::Disconnected) };
        let mic = AudioFailure { kind: Kind::Mic, fault: Fault::Start(AudioFailureReason::InUse) };
        failures.remember(system);
        failures.remember(system);
        failures.remember(mic);
        assert_eq!(failures.history.len(), 2);
        assert_eq!(failures.summary().as_deref(), Some(MISSING_AUDIO));
    }

    #[test]
    fn failure_reasons_use_short_native_causes_without_error_codes() {
        for (code, expected) in [
            (E_ACCESSDENIED, "access denied"),
            (AUDCLNT_E_DEVICE_INVALIDATED, "device disconnected"),
            (AUDCLNT_E_RESOURCES_INVALIDATED, "device disconnected"),
            (AUDCLNT_E_DEVICE_IN_USE, "device in use"),
            (AUDCLNT_E_SERVICE_NOT_RUNNING, "Windows audio stopped"),
            (ERROR_NOT_FOUND.to_hresult(), "no audio device"),
            (windows::Win32::Foundation::E_FAIL, "audio device failed"),
        ] {
            let failure = AudioFailure { kind: Kind::System, fault: Fault::Start(AudioFailureReason::from_error(&code.into())) };
            assert_eq!(failure.message(), format!("Couldn't start system audio: {expected}"));
        }
    }

    #[test]
    fn a_rejoin_retries_then_gives_up() {
        let t0 = Instant::now();
        let at = |ms: u64| t0 + Duration::from_millis(ms);
        let mut rejoin = Rejoin::start(t0);
        assert!(rejoin.due(t0));
        rejoin.failed_attempt(t0, true);
        assert!(!rejoin.due(at(100)));
        assert!(rejoin.due(at(250)));
        assert!(!rejoin.gave_up(at(2900)));
        assert!(rejoin.gave_up(at(3000)));
    }

    /// A slot whose device went away, after one attempt to find another.
    fn searching(attempt_failed: bool, recording: bool) -> Slot {
        let now = Instant::now();
        let mut rejoin = Rejoin::start(now);
        if attempt_failed {
            rejoin.failed_attempt(now, recording);
        }
        Slot { source: None, rejoin: Some(rejoin) }
    }

    #[test]
    fn a_source_that_came_back_leaves_its_gap_on_the_card_but_not_on_the_pill() {
        let control = Control::default();
        searching(true, true).end_search(&control, Kind::Mic);
        assert_eq!(control.audio_failure_summary().as_deref(), Some("Couldn't record the microphone for a moment"));
        // The toggle is on and working again, so neither its glyph nor its hover text reports a failure.
        assert!(control.audio_failures().1.is_none());
        // A second gap reads the same; one on the other source too is "some audio".
        searching(true, true).end_search(&control, Kind::Mic);
        assert_eq!(control.audio_failure_summary().as_deref(), Some("Couldn't record the microphone for a moment"));
        searching(true, true).end_search(&control, Kind::System);
        assert_eq!(control.audio_failure_summary().as_deref(), Some(MISSING_AUDIO));
    }

    #[test]
    fn a_device_replaced_at_once_or_during_a_pause_is_not_reported() {
        for slot in [searching(false, true), searching(true, false), Slot::default()] {
            let mut slot = slot;
            let control = Control::default();
            slot.end_search(&control, Kind::System);
            assert!(slot.rejoin.is_none());
            assert_eq!(control.audio_failure_summary(), None);
        }
    }

    #[test]
    fn a_stop_while_a_source_looks_for_a_device_reports_the_gap() {
        let control = Control::default();
        Audio { system: searching(true, true), mic: Slot::default(), watch: None }.finish(&control);
        assert_eq!(control.audio_failure_summary().as_deref(), Some("Couldn't record system audio for a moment"));
    }

    #[test]
    fn a_device_change_during_a_rejoin_retries_at_once() {
        let t0 = Instant::now();
        let mut rejoin = Rejoin::start(t0);
        rejoin.failed_attempt(t0, true);
        let soon = t0 + Duration::from_millis(40);
        assert!(!rejoin.due(soon));
        rejoin.poke(soon);
        assert!(rejoin.due(soon));
    }

    #[test]
    fn only_a_disconnect_starts_a_rejoin() {
        for code in [AUDCLNT_E_DEVICE_INVALIDATED, AUDCLNT_E_RESOURCES_INVALIDATED] {
            assert!(AudioFailureReason::is_disconnect(&code.into()));
        }
        for code in [E_ACCESSDENIED, AUDCLNT_E_DEVICE_IN_USE, windows::Win32::Foundation::E_FAIL] {
            assert!(!AudioFailureReason::is_disconnect(&code.into()));
        }
    }

    #[test]
    fn audio_is_written_in_bounded_blocks_however_long_the_gap() {
        assert_eq!(next_audio_block(100, 100), None);
        assert_eq!(next_audio_block(100, 50), None);
        assert_eq!(next_audio_block(0, 800), Some(800));
        // Eight hours of audio after a sleep: every block stays at the cap and the blocks add up to the gap.
        let due = u64::from(audio::RATE) * 8 * 3600;
        let (mut written, mut blocks) = (0, 0u64);
        while let Some(block) = next_audio_block(written, due) {
            assert!(block as u64 <= MAX_AUDIO_BLOCK_FRAMES);
            written += block as u64;
            blocks += 1;
        }
        assert_eq!((written, blocks), (due, due / MAX_AUDIO_BLOCK_FRAMES));
    }

    #[test]
    fn a_stop_for_sleep_is_remembered_and_finishing_is_waited_for() {
        let control = Control::default();
        assert_eq!(control.stop_reason(), None);
        assert!(!control.wait_finished(Duration::from_millis(30)));
        control.stop_because(STOP_SLEEP);
        assert!(control.stop.load(Ordering::Relaxed));
        assert_eq!(control.stop_reason(), Some(STOP_SLEEP));
        control.finished.store(true, Ordering::Release);
        assert!(control.wait_finished(Duration::from_millis(30)));
    }

    const SCREEN: Rect = Rect { x: 0, y: 0, w: 1920, h: 1200 };

    #[test]
    fn crops_are_even_and_on_the_monitor() {
        assert_eq!(crop_on(Rect { x: 10, y: 21, w: 301, h: 199 }, SCREEN), Crop { x: 10, y: 21, w: 300, h: 198 });
        assert_eq!(crop_on(Rect { x: 1900, y: 0, w: 100, h: 100 }, SCREEN), Crop { x: 1856, y: 0, w: 64, h: 100 });
    }

    #[test]
    fn tiny_picks_grow_around_their_center() {
        assert_eq!(crop_on(Rect { x: 100, y: 100, w: 10, h: 10 }, SCREEN), Crop { x: 73, y: 73, w: 64, h: 64 });
        assert_eq!(crop_on(Rect { x: 0, y: 0, w: 5, h: 5 }, SCREEN), Crop { x: 0, y: 0, w: 64, h: 64 });
    }

    #[test]
    fn a_second_monitor_uses_its_own_pixels() {
        let right = Rect { x: 1920, y: -200, w: 2560, h: 1440 };
        assert_eq!(crop_on(Rect { x: 2000, y: -100, w: 400, h: 300 }, right), Crop { x: 80, y: 100, w: 400, h: 300 });
    }

    #[test]
    fn the_full_monitor_stays_whole() {
        assert_eq!(crop_on(SCREEN, SCREEN), Crop { x: 0, y: 0, w: 1920, h: 1200 });
    }
}
