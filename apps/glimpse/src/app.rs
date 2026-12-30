//! The running app: a hidden host window, the event queue, and what happens after a capture.

use crate::{
    capture::{self, Rect, Win},
    card::{Card, Hit},
    config::{self, Config},
    edit::standby::{Editor, Standby},
    hook, outcome, output, overlay, pill, record, tray,
};
use std::{
    cell::RefCell,
    collections::VecDeque,
    env, fs,
    path::{Path, PathBuf},
    sync::atomic::{AtomicU32, Ordering},
    time::{Duration, Instant},
};
use windows::{
    UI::ViewManagement::{UIColorType, UISettings},
    Win32::{
        Foundation::{COLORREF, HWND, LPARAM, LRESULT, WPARAM},
        System::{
            Com::IDataObject,
            LibraryLoader::GetModuleHandleW,
            WinRT::{CreateDispatcherQueueController, DQTAT_COM_NONE, DQTYPE_THREAD_CURRENT, DispatcherQueueOptions},
        },
        UI::{
            Input::KeyboardAndMouse::{MOD_NOREPEAT, RegisterHotKey, UnregisterHotKey, VK_ESCAPE, VK_RETURN},
            Shell::{BHID_DataObject, IShellItem, SHCreateItemFromParsingName, SHDoDragDrop},
            WindowsAndMessaging::*,
        },
    },
    core::{HSTRING, PCWSTR, Result, w},
};

mod clipboard;
mod editor;
mod event_loop;
mod flyout;
mod live_recording;

use clipboard::{Copied, CopyJob};
use event_loop::run_loop;
pub(crate) use live_recording::is_recording;
use live_recording::{finalize_live_recording, set_live_recording};
mod shot_budget;
mod workers;
use workers::{Worker, send_or_restart, start_output};

/// Starts a capture; with `RECORD` in wParam, starts or stops a recording instead, and with `COLOR`, opens the
/// color picker.
pub const WM_CAPTURE: u32 = WM_APP + 1;
pub const RECORD: usize = 1;
pub const COLOR: usize = 2;
const WM_OCR_DONE: u32 = WM_APP + 2;
// WM_APP + 3 is tray::WM_TRAY.
const WM_EDITOR_READY: u32 = WM_APP + 4;
const WM_WRITTEN: u32 = WM_APP + 5;
const WM_RECORDED: u32 = WM_APP + 6;
const WM_SAVED: u32 = WM_APP + 7;
const WM_COPIED: u32 = WM_APP + 8;
pub const HOST_CLASS: PCWSTR = w!("GlimpseHost");

static TASKBAR_CREATED: AtomicU32 = AtomicU32::new(0);
const HOTKEY_ESC: i32 = 2;
const HOTKEY_ENTER: i32 = 3;
/// The overlay's outline color when Windows has no accent to give (no `UISettings`): plain white.
const FALLBACK_OUTLINE: COLORREF = COLORREF(0x00FF_FFFF);
/// One opaque black pixel (0xAARRGGBB), the card's stand-in when a recording has no frozen frame.
const BLACK_PIXEL: u32 = 0xFF00_0000;

pub enum Event {
    Capture,
    Record,
    Color,
    Selected(Rect),
    /// The color picker's pick, one 0xAARRGGBB pixel of the frozen frame.
    ColorPicked(u32),
    Copied(Box<Copied>),
    Enter,
    Cancel,
    CardClick(i32, i32, i32, i32),
    CardDrag,
    OcrDone(u64, std::result::Result<String, String>),
    EditorReady(u64, bool),
    /// A capture's clipboard and private copy are done (the first result).
    Written(Box<output::Written>),
    /// A capture's WebP is saved or failed (the second result).
    Saved(Box<output::Saved>),
    Pill(pill::Button),
    Recorded(Box<(u64, std::result::Result<record::Summary, String>)>),
    OpenFolder,
    Quit,
}

thread_local! {
    static EVENTS: RefCell<VecDeque<Event>> = const { RefCell::new(VecDeque::new()) };
}

/// Window procedures only queue events, so nothing runs while a window message is half handled.
/// Queues `event` for the run loop, waking it when the queue was empty (`sill::event_loop` says why).
pub fn push(event: Event) {
    let was_empty = EVENTS.with(|q| {
        let mut q = q.borrow_mut();
        q.push_back(event);
        q.len() == 1
    });
    if was_empty {
        sill::event_loop::wake();
    }
}

fn next_event() -> Option<Event> {
    EVENTS.with(|q| q.borrow_mut().pop_front())
}

unsafe extern "system" fn host_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    match msg {
        WM_CAPTURE if wparam.0 == RECORD => push(Event::Record),
        WM_CAPTURE if wparam.0 == COLOR => push(Event::Color),
        WM_CAPTURE if wparam.0 == crate::countdown::TIMER => crate::countdown::toggle(hwnd, crate::countdown::KEY_SECONDS),
        WM_CAPTURE => push(Event::Capture),
        WM_RECORDED => push(Event::Recorded(unsafe { Box::from_raw(lparam.0 as *mut _) })),
        WM_CLOSE => push(Event::Quit),
        // The recording stops here, before Windows sleeps, rather than spanning the sleep. TRUE lets it go on.
        WM_POWERBROADCAST if wparam.0 as u32 == PBT_APMSUSPEND => {
            finalize_live_recording(record::STOP_SLEEP);
            return LRESULT(1);
        }
        // Never blocks a shutdown; the recording is finished when the session really ends (below).
        WM_QUERYENDSESSION => return LRESULT(1),
        WM_ENDSESSION if wparam.0 != 0 => {
            finalize_live_recording(record::STOP_SHUTDOWN);
            // Screenshots still waiting for their WebP would stay as empty files.
            output::remove_empty_reservations();
        }
        WM_HOTKEY => match wparam.0 as i32 {
            HOTKEY_ESC => push(Event::Cancel),
            HOTKEY_ENTER => push(Event::Enter),
            _ => {}
        },
        WM_OCR_DONE => {
            let done = unsafe { Box::from_raw(lparam.0 as *mut (u64, std::result::Result<String, String>)) };
            push(Event::OcrDone(done.0, done.1));
        }
        WM_EDITOR_READY => push(Event::EditorReady(wparam.0 as u64, lparam.0 != 0)),
        WM_WRITTEN => push(Event::Written(unsafe { Box::from_raw(lparam.0 as *mut output::Written) })),
        WM_COPIED => push(Event::Copied(unsafe { Box::from_raw(lparam.0 as *mut Copied) })),
        WM_SAVED => push(Event::Saved(unsafe { Box::from_raw(lparam.0 as *mut output::Saved) })),
        tray::WM_TRAY => tray::handle(hwnd, lparam),
        // Explorer restarted and forgot the icon.
        _ if msg == TASKBAR_CREATED.load(Ordering::Relaxed) && msg != 0 => {
            if let Err(e) = tray::add(hwnd) {
                // There's no icon to carry a notice; the hotkeys still work, so the log is the honest place.
                log(&format!("tray re-registration failed: {e}"));
            }
        }
        _ => return unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
    LRESULT(0)
}

/// Appends a line to `%LOCALAPPDATA%\Glimpse\glimpse.log` (`sill::log`: stamped, rotating). Best effort: a log that
/// can't be written must never stop a capture. Unit tests don't write it: they would fill the real user's log.
pub fn log(line: &str) {
    if let Some(path) = log_path().filter(|_| !cfg!(test)) {
        sill::log::append(&path, line);
    }
}

/// The log file `log` appends to; None when `LOCALAPPDATA` isn't set.
pub fn log_path() -> Option<PathBuf> {
    env::var_os("LOCALAPPDATA").map(|dir| PathBuf::from(dir).join("Glimpse").join("glimpse.log"))
}

struct App {
    host: HWND,
    config: Config,
    card: Option<Card>,
    last_saved: Option<PathBuf>,
    last_temp: Option<PathBuf>,
    /// Where markup writes edits: the saved file, or the name it would have had if the save failed.
    last_target: Option<PathBuf>,
    /// Identifies the current capture, so a slow Copy text can't act for an older one.
    capture_id: u64,
    /// The editor has started but hasn't shown its first frame, so the card stays up.
    opening: Option<u64>,
    /// The card is leaving for the editor: the use goes on there, so its leaving isn't the end of a use
    /// (`sill::shortcuts::used`, `event_loop.rs`).
    to_editor: bool,
    /// The editor started ahead of the click for this capture's card (`edit/standby.rs`), on a thread so the card's
    /// first frames don't wait for CreateProcess. It goes with the card (`event_loop.rs`).
    standby: Option<(u64, editor::Slot)>,
    /// When the last selection ended, until its card is on screen.
    released: Option<Instant>,
    /// The output thread, which encodes the PNG and copies each capture, in order.
    output: Worker<workers::OutputJob>,
    shot_budget: shot_budget::ShotBudget,
    /// The current capture's first result hasn't landed yet, so card actions wait in `deferred`.
    writing: bool,
    /// The first result is in but the WebP isn't saved yet: markup opens on the private copy (`app/editor.rs`).
    saving: bool,
    /// The editor the click opened on the private copy while that capture's WebP saved, told where it lands.
    landing: Option<(u64, crate::edit::standby::Landing)>,
    /// The current capture's clipboard failure, kept to combine with a later save failure on the card.
    copy_error: Option<String>,
    deferred: Vec<Event>,
    /// What the open picker is for.
    picking: Pick,
    picker_id: u64,
    color_copy: bool,
    recording: Option<Active>,
    /// A recorder warming up while the area is picked; `begin_recording` starts it.
    prepared: Option<record::Recording>,
    recording_id: u64,
    /// The card is for a recording: a click plays it instead of opening markup.
    video: bool,
    /// `glimpse record-test`: quit once the recording is written, with this result.
    test: Option<bool>,
    /// Quit waits for the recording completion event while the pill keeps painting.
    quitting: bool,
}

#[derive(Clone, Copy, PartialEq)]
pub enum Pick {
    Shot,
    Record,
    Color,
}

/// A recording in progress, and what its card will need.
struct Active {
    recording: record::Recording,
    thumb: Option<capture::Shot>,
    path: PathBuf,
    save_error: Option<String>,
}

fn accent() -> COLORREF {
    let c = UISettings::new().and_then(|ui| ui.GetColorValue(UIColorType::AccentLight2));
    c.map_or(FALLBACK_OUTLINE, |c| COLORREF(u32::from(c.R) | (u32::from(c.G) << 8) | (u32::from(c.B) << 16)))
}

impl App {
    fn folder(&self) -> PathBuf {
        output::screenshots_folder(&self.config.save_folder)
    }

    fn start_capture(&mut self, pick: Pick) -> Result<()> {
        if pick == Pick::Record && self.recording.is_some() {
            self.stop_recording();
            return Ok(());
        }
        if overlay::is_open() {
            return Ok(());
        }
        crate::countdown::cancel();
        self.picking = pick;
        self.picker_id += 1;
        self.color_copy = false;
        self.prepared = None;
        if pick == Pick::Record {
            self.prepared = Some(self.prepare_recording());
        }
        let result = self.open_picker(pick);
        if result.is_err() {
            self.release_picker_keys();
            self.prepared = None;
            tray::notify(self.host, "Couldn't open the picker");
        }
        result
    }

    fn open_picker(&mut self, pick: Pick) -> Result<()> {
        let started = Instant::now();
        let frame = capture::grab()?;
        let grabbed = started.elapsed();
        let windows = capture::windows_on_screen(frame.origin);
        let listed = started.elapsed();
        // The color picker leaves the last capture's card up. The card is excluded from capture (`card.rs`), so it is
        // never in the frozen frame: its pixels can't be picked, and it doesn't cover what can.
        if pick != Pick::Color {
            self.card = None;
            self.opening = None;
            self.to_editor = false;
            self.capture_id += 1;
        }
        flyout::dismiss_shell_flyout();
        unsafe {
            for (id, key) in [(HOTKEY_ESC, VK_ESCAPE), (HOTKEY_ENTER, VK_RETURN)] {
                if let Err(e) = RegisterHotKey(Some(self.host), id, MOD_NOREPEAT, u32::from(key.0)) {
                    log(&format!("hotkey {id} not registered: {e}"));
                }
            }
        }
        let cleared = started.elapsed();
        overlay::open(frame, windows, accent(), pick)?;
        log(&format!(
            "overlay up in {} ms (grab {} ms, window list {} ms, the last card and hotkeys {} ms)",
            started.elapsed().as_millis(),
            grabbed.as_millis(),
            (listed - grabbed).as_millis(),
            (cleared - listed).as_millis()
        ));
        Ok(())
    }

    /// Gives Esc and Enter back to the rest of the PC.
    fn release_picker_keys(&self) {
        unsafe {
            // Fails only when the key was never registered (registration failure is logged in `open_picker`).
            let _ = UnregisterHotKey(Some(self.host), HOTKEY_ESC);
            let _ = UnregisterHotKey(Some(self.host), HOTKEY_ENTER);
        }
    }

    fn end_overlay(&self) -> Option<(capture::Frame, Vec<Win>)> {
        self.release_picker_keys();
        overlay::close()
    }

    /// Shows the card at once, then encodes, copies, and saves on the output thread. Until that lands,
    /// the card's actions wait, and a failure line appears on the card if saving or copying failed.
    fn finish(&mut self, rect: Rect) -> Result<()> {
        let started = Instant::now();
        let Some((frame, windows)) = self.end_overlay() else { return Ok(()) };
        let Some(shot) = frame.crop(rect) else {
            // The picker clamps selections to the frame, so this means the capture itself went wrong. No card exists yet.
            log("capture: the selection is outside the frozen frame");
            tray::notify(self.host, "Couldn't capture the screen");
            return Ok(());
        };
        let (cx, cy) = rect.center();
        let app = capture::app_at(&windows, cx, cy);
        drop(frame);
        let Some(permit) = self.shot_budget.reserve(shot.pixels.len() * size_of::<u32>()) else {
            log("capture refused: pending screenshot budget is full");
            tray::notify(self.host, "Couldn't capture: previous screenshots are still saving");
            return Ok(());
        };
        self.capture_id += 1;
        self.opening = None;
        self.video = false;
        self.last_saved = None;
        self.last_temp = None;
        self.last_target = None;
        self.deferred.clear();
        self.writing = true;
        self.saving = false;
        self.copy_error = None;
        let card = Card::new(&shot, self.config.preview, false, None);
        let job = output::Job { id: self.capture_id, shot, folder: self.folder(), stem: output::stem_now(app.as_deref()) };
        // The work is durable even if the card failed, so it always goes out.
        let sent = send_or_restart(&mut self.output, workers::OutputJob::Shot(job, permit), || {
            log("output worker disconnected; restarting");
            start_output(self.host)
        });
        self.writing = sent.is_ok();
        match card {
            Ok(card) => {
                self.card = Some(card);
                self.standby = Some((self.capture_id, editor::start_standby()));
            }
            Err(e) => {
                log(&format!("card failed: {e}"));
                self.card = None;
                tray::notify(self.host, "Couldn't show the preview");
            }
        }
        if sent.is_err() {
            log("output worker unavailable after restart");
            if let Some(card) = &mut self.card {
                card.show_failure("Couldn't save or copy");
            } else {
                tray::notify(self.host, "Couldn't save or copy");
            }
        }
        self.released = Some(started);
        Ok(())
    }

    /// The first result: the clipboard and private copy are done. Releases the actions that waited for them.
    fn written(&mut self, done: output::Written) {
        if done.id != self.capture_id {
            return;
        }
        self.writing = false;
        self.saving = done.saving;
        self.last_target = Some(done.target);
        self.last_temp = done.temp;
        self.copy_error = done.copy_error;
        // Drag, markup, and Copy text read the private copy. With neither it nor a saved file to fall back on (no
        // `Saved` follows), they have nothing to work on; with a save still coming, `saved` supplies the file.
        if self.last_temp.is_none()
            && done.save_error.is_some()
            && let Some(card) = &mut self.card
        {
            card.hide_file_actions();
        }
        self.show_outcome(done.save_error.as_deref());
        if !self.video {
            self.prepare_standby();
        }
        self.release_deferred();
    }

    /// The second result: the WebP is saved, or the save failed and the card's failure line is updated.
    fn saved(&mut self, saved: output::Saved) {
        if saved.id != self.capture_id {
            // An older shot's editor may still be on its private copy.
            return self.save_landed(saved.id, saved.result.as_deref().ok());
        }
        self.saving = false;
        self.last_target = Some(saved.target);
        match saved.result {
            Ok(path) => {
                // Without the private copy, the saved file still lets drag, markup, and Copy text work.
                self.last_temp.get_or_insert_with(|| path.clone());
                self.last_saved = Some(path.clone());
                if !self.video {
                    self.save_landed(saved.id, Some(&path));
                }
            }
            Err(e) => {
                self.save_landed(saved.id, None);
                if self.last_temp.is_none()
                    && let Some(card) = &mut self.card
                {
                    card.hide_file_actions();
                }
                self.show_outcome(Some(&e));
            }
        }
        self.release_deferred();
    }

    /// Shows the combined save and copy failure on the card (or a tray notice with no card), if there is one.
    fn show_outcome(&mut self, save_error: Option<&str>) {
        let Some(line) = outcome::failure_line(save_error, self.copy_error.as_deref()) else { return };
        if let Some(card) = &mut self.card {
            card.show_failure(&line);
        } else {
            tray::notify(self.host, &line);
        }
    }

    fn release_deferred(&mut self) {
        for event in self.deferred.drain(..) {
            push(event);
        }
    }

    fn picked(&mut self, rect: Rect) -> Result<()> {
        match self.picking {
            Pick::Shot => self.finish(rect),
            Pick::Record => self.start_recording(rect),
            // The color overlay reports `ColorPicked`, never an area.
            Pick::Color => Ok(()),
        }
    }

    /// Starts recording the picked area right away. The frozen frame of that area becomes the card's thumbnail.
    fn start_recording(&mut self, rect: Rect) -> Result<()> {
        let Some((frame, windows)) = self.end_overlay() else { return Ok(()) };
        let screen = Rect { x: rect.x + frame.origin.0, y: rect.y + frame.origin.1, ..rect };
        let (cx, cy) = rect.center();
        let app = capture::app_at(&windows, cx, cy);
        let folder = output::recordings_folder(&self.config.recording_folder);
        let stem = output::stem_now(app.as_deref());
        let (path, save_error) = match output::reserve(&folder, &stem, "mp4") {
            Ok(path) => (path, None),
            Err(e) => {
                log(&format!("recording folder failed: {e}"));
                match output::reserve(&output::fallback_recordings(), &stem, "mp4") {
                    Ok(path) => (path, Some(outcome::io_reason(&e))),
                    Err(fallback) => {
                        log(&format!("recording fallback failed: {fallback}"));
                        self.prepared = None;
                        tray::notify(self.host, "Couldn't save the recording");
                        return Ok(());
                    }
                }
            }
        };
        self.begin_recording(screen, Some(&frame), path, save_error);
        Ok(())
    }

    /// Starts getting a recorder ready (device, capture, encoder), which takes about a second.
    fn prepare_recording(&mut self) -> record::Recording {
        sill::gfx::note_hardware_used();
        self.recording_id += 1;
        let (id, host) = (self.recording_id, self.host.0 as isize);
        record::prepare(self.config.most_compatible_recording, move |result| {
            let boxed = Box::into_raw(Box::new((id, result)));
            unsafe {
                if PostMessageW(Some(HWND(host as *mut _)), WM_RECORDED, WPARAM(0), LPARAM(boxed as isize)).is_err() {
                    drop(Box::from_raw(boxed));
                }
            }
        })
    }

    fn abandon_recording(&mut self, path: &Path, notice: &str) {
        // The reserved file is empty; if it can't be removed, a zero-byte MP4 is left behind and nothing else.
        let _ = fs::remove_file(path);
        tray::notify(self.host, notice);
        if self.test.is_some() {
            self.test = Some(false);
            push(Event::Quit);
        }
    }

    fn begin_recording(&mut self, screen: Rect, frame: Option<&capture::Frame>, path: PathBuf, save_error: Option<String>) {
        let (monitor, bounds, crop) = record::plan(screen);
        let shown = Rect { x: bounds.x + crop.x, y: bounds.y + crop.y, w: crop.w, h: crop.h };
        let thumb = frame.and_then(|f| f.crop(Rect { x: shown.x - f.origin.0, y: shown.y - f.origin.1, ..shown }));
        let mut recording = self.prepared.take().unwrap_or_else(|| self.prepare_recording());
        if let Err(e) = pill::open(shown, recording.control.clone()) {
            log(&format!("pill failed: {e}"));
            drop(recording);
            self.abandon_recording(&path, "Couldn't show the recording controls, so the recording didn't start");
            return;
        }
        if !recording.begin(monitor, crop, path.clone()) {
            pill::close();
            self.abandon_recording(&path, &outcome::record_failure("The recorder stopped"));
            return;
        }
        log(&format!("recording {}x{} to {}", crop.w, crop.h, path.display()));
        set_live_recording(Some(recording.control.clone()));
        self.recording = Some(Active { recording, thumb, path, save_error });
    }

    fn stop_recording(&mut self) {
        if let Some(active) = &self.recording {
            active.recording.stop();
            pill::saving();
        }
    }

    fn pill_button(&mut self, button: pill::Button) {
        let Some(active) = &self.recording else { return };
        let control = &active.recording.control;
        let flip = |flag: &std::sync::atomic::AtomicBool| {
            flag.fetch_xor(true, Ordering::Relaxed);
        };
        match button {
            pill::Button::Pause => flip(&control.paused),
            pill::Button::Stop => {
                self.stop_recording();
                return;
            }
            pill::Button::System => {
                control.system_failed.store(false, Ordering::Relaxed);
                flip(&control.system);
            }
            pill::Button::Mic => {
                control.mic_failed.store(false, Ordering::Relaxed);
                flip(&control.mic);
            }
        }
        log(&format!(
            "pill: pause {} system {} mic {}",
            control.paused.load(Ordering::Relaxed),
            control.system.load(Ordering::Relaxed),
            control.mic.load(Ordering::Relaxed)
        ));
        pill::refresh();
    }

    /// The recording thread finished the file: copy it and show the card, or say why it failed.
    fn recorded(&mut self, id: u64, result: std::result::Result<record::Summary, String>) -> Result<()> {
        if id != self.recording_id {
            return Ok(());
        }
        pill::close();
        set_live_recording(None);
        let Some(active) = self.recording.take() else { return Ok(()) };
        active.recording.finish();
        if let Some(ok) = &mut self.test {
            *ok = result.is_ok();
            if let Err(e) = &result {
                log(&format!("recording failed: {e}"));
            }
            push(Event::Quit);
            return Ok(());
        }
        self.capture_id += 1;
        self.opening = None;
        self.writing = false;
        self.saving = false;
        self.deferred.clear();
        self.last_target = None;
        let (length, failure) = match result {
            Ok(summary) => {
                log(&format!(
                    "recorded {} s, {} frames at {}x{}",
                    summary.length.as_secs_f64(),
                    summary.frames,
                    summary.width,
                    summary.height
                ));
                let stopped = summary.stopped_early.as_deref().map(outcome::stopped_early);
                self.queue_copy(CopyJob::Recording {
                    id: self.capture_id,
                    path: active.path.clone(),
                    save_error: active.save_error.clone(),
                    stopped: stopped.clone(),
                    audio_failure: summary.audio_failure.clone(),
                });
                self.last_saved = Some(active.path.clone());
                self.last_temp = Some(active.path);
                let output_failure = outcome::failure_line(active.save_error.as_deref(), None);
                let failure = outcome::recording_line(output_failure, stopped, summary.audio_failure);
                (Some(summary.length), failure)
            }
            Err(e) => {
                log(&format!("recording failed: {e}"));
                // A partial file the writer couldn't finish isn't playable; the card already reports the failure.
                let _ = fs::remove_file(&active.path);
                self.last_saved = None;
                self.last_temp = None;
                (None, Some(outcome::record_failure(&e)))
            }
        };
        self.video = true;
        let thumb = active.thumb.unwrap_or(capture::Shot { width: 1, height: 1, pixels: vec![BLACK_PIXEL] });
        let mut card = match Card::new(&thumb, self.config.recording_preview, true, length) {
            Ok(card) => card,
            Err(e) => {
                log(&format!("card failed: {e}"));
                tray::notify(self.host, failure.as_deref().unwrap_or("Couldn't show the preview"));
                return Ok(());
            }
        };
        if let Some(line) = &failure {
            card.show_failure(line);
        }
        self.card = Some(card);
        Ok(())
    }

    fn open_folder(&self) {
        // Before the saver reserves the name, this is the intended name, which may be an older file's; showing
        // that file in the folder is harmless.
        // Through Explorer, so the window isn't started with Glimpse's admin rights, and in a new window on the
        // corner card's monitor (`sill::launch`).
        let failed = tray::launch_failed(self.host, "Couldn't open the folder");
        let near = self.card.as_ref().map_or(0, |card| card.hwnd().0 as isize);
        match self.last_saved.as_ref().or(self.last_target.as_ref()).filter(|p| p.exists()) {
            Some(path) => sill::launch::show_in_folder(path, near, failed),
            None => sill::launch::open_folder(
                &if self.video { output::recordings_folder(&self.config.recording_folder) } else { self.folder() },
                near,
                failed,
            ),
        }
    }

    fn read_text(&self) {
        let Some(path) = self.last_temp.clone() else {
            push(Event::OcrDone(self.capture_id, Err("Image unavailable".into())));
            return;
        };
        let id = self.capture_id;
        let host = self.host.0 as isize;
        std::thread::spawn(move || {
            let text = ::markup::ocr::read_text(&path.to_string_lossy());
            if let Err(e) = &text {
                log(&format!("ocr failed: {e}"));
            }
            let boxed = Box::into_raw(Box::new((id, text.map_err(|e| e.message()))));
            unsafe {
                if PostMessageW(Some(HWND(host as *mut _)), WM_OCR_DONE, WPARAM(0), LPARAM(boxed as isize)).is_err() {
                    drop(Box::from_raw(boxed));
                }
            }
        });
    }

    fn drag_out(&mut self) -> Result<()> {
        let Some(path) = self.last_temp.clone() else { return Ok(()) };
        let result = drag_file(&path);
        match result {
            Ok(true) => {
                if let Some(card) = &mut self.card {
                    card.dismiss();
                }
            }
            Ok(false) => {} // A cancelled drag leaves the original object available.
            Err(e) => {
                log(&format!("drag failed: {e}"));
                if let Some(card) = &mut self.card {
                    card.show_failure(&outcome::failure("drag this file", &e.message()));
                }
            }
        }
        Ok(())
    }

    fn click(&mut self, sx: i32, sy: i32, x: i32, y: i32) {
        if self.opening.is_some() || self.card.as_ref().is_some_and(Card::leaving) {
            return;
        }
        let Some(card) = &self.card else { return };
        if !card.activates((sx, sy), (x, y)) {
            return;
        }
        let hit = card.hit(x, y);
        match hit {
            Hit::Body if self.video => {
                if let Some(path) = &self.last_temp {
                    // Started by Explorer so the player doesn't inherit Glimpse's admin rights.
                    sill::launch::open(path, tray::launch_failed(self.host, "Couldn't open this recording"));
                    if let Some(card) = &mut self.card {
                        card.dismiss();
                    }
                }
            }
            Hit::Body | Hit::CopyText if self.saving && self.last_temp.is_none() => {
                self.deferred.push(Event::CardClick(sx, sy, x, y));
            }
            Hit::Body => self.open_editor(),
            Hit::CopyText => {
                if self.card.as_mut().is_some_and(Card::show_busy) {
                    self.read_text();
                }
            }
            Hit::Folder => {
                self.open_folder();
                if let Some(card) = &mut self.card {
                    card.dismiss();
                }
            }
        }
    }

    /// Returns false when the app should quit.
    fn handle(&mut self, event: Event) -> bool {
        if self.quitting && !matches!(&event, Event::Recorded(_) | Event::Quit) {
            return true;
        }
        let result = match event {
            Event::Capture => self.start_capture(Pick::Shot),
            Event::Record => self.start_capture(Pick::Record),
            Event::Color => self.start_capture(Pick::Color),
            Event::Selected(rect) => self.picked(rect),
            Event::ColorPicked(pixel) => self.color_picked(pixel),
            Event::Enter if self.picking == Pick::Color => match overlay::color_under_cursor() {
                Some(pixel) => self.color_picked(pixel),
                None => Ok(()),
            },
            Event::Enter => match overlay::monitor_under_cursor() {
                Some(rect) => self.picked(rect),
                None => Ok(()),
            },
            Event::Cancel => {
                self.prepared = None;
                // Esc in the picker, or the color picker closing after its copy: a use that ends with no card.
                if self.end_overlay().is_some() {
                    sill::shortcuts::used();
                }
                Ok(())
            }
            Event::EditorReady(id, ready) => {
                if outcome::editor_is_current(self.opening, id, self.capture_id) {
                    self.opening = None;
                    if let Some(card) = &mut self.card {
                        card.set_opening(false);
                    }
                    if ready {
                        if let Some(card) = &mut self.card {
                            card.dismiss();
                            self.to_editor = true;
                        }
                    } else {
                        log("markup did not open");
                        if let Some(card) = &mut self.card {
                            card.show_failure("Couldn't open markup");
                        }
                    }
                }
                Ok(())
            }
            Event::CardClick(..) | Event::CardDrag if self.writing => {
                self.deferred.push(event);
                Ok(())
            }
            Event::CardClick(sx, sy, x, y) => {
                self.click(sx, sy, x, y);
                Ok(())
            }
            Event::CardDrag => self.drag_out(),
            Event::Written(done) => {
                self.written(*done);
                Ok(())
            }
            Event::Saved(saved) => {
                self.saved(*saved);
                Ok(())
            }
            Event::Pill(button) => {
                self.pill_button(button);
                Ok(())
            }
            Event::Recorded(done) => {
                let (id, result) = *done;
                if self.quitting && id == self.recording_id {
                    pill::close();
                    set_live_recording(None);
                    if let Some(active) = self.recording.take() {
                        active.recording.finish();
                    }
                    if let Err(e) = result {
                        log(&format!("recording failed while quitting: {e}"));
                    }
                    return false;
                }
                self.recorded(id, result)
            }
            // A result for an earlier capture is dropped; it must never act on a newer card.
            Event::OcrDone(id, _) if !outcome::is_current(id, self.capture_id) => Ok(()),
            Event::OcrDone(id, text) => {
                self.queue_copy(CopyJob::Text(id, text));
                Ok(())
            }
            Event::Copied(done) => {
                self.copied(*done);
                Ok(())
            }
            Event::OpenFolder => {
                self.open_folder();
                Ok(())
            }
            Event::Quit => {
                self.prepared = None;
                self.end_overlay();
                if self.recording.is_some() {
                    self.quitting = true;
                    self.card = None;
                    // Reuse Stop's status and keep processing messages until Recorded arrives.
                    self.stop_recording();
                    return true;
                }
                return false;
            }
        };
        if let Err(e) = result {
            log(&format!("error: {e}"));
        }
        true
    }
}

/// Native shell calls borrow the file path and keep COM objects alive for the synchronous drag.
fn drag_file(path: &Path) -> Result<bool> {
    use windows::Win32::System::Ole::{DROPEFFECT_COPY, DROPEFFECT_LINK, DROPEFFECT_MOVE, DROPEFFECT_NONE};
    let item: IShellItem = unsafe { SHCreateItemFromParsingName(&HSTRING::from(path.as_os_str()), None)? };
    let data: IDataObject = unsafe { item.BindToHandler(None, &BHID_DataObject)? };
    let effect = unsafe { SHDoDragDrop(None, &data, None, DROPEFFECT_COPY | DROPEFFECT_MOVE | DROPEFFECT_LINK)? };
    Ok(effect != DROPEFFECT_NONE)
}

fn create_host() -> Result<HWND> {
    unsafe {
        let module = GetModuleHandleW(None)?;
        let wc =
            WNDCLASSW { lpfnWndProc: Some(host_proc), hInstance: module.into(), lpszClassName: HOST_CLASS, ..Default::default() };
        RegisterClassW(&wc);
        CreateWindowExW(WS_EX_TOOLWINDOW, HOST_CLASS, w!("Glimpse"), WS_POPUP, 0, 0, 0, 0, None, None, Some(module.into()), None)
            .inspect(|&host| sill::uiaccess::allow_messages(host, &[WM_CAPTURE, WM_CLOSE], log))
    }
}

fn new_app(host: HWND, config: Config, test: Option<bool>) -> App {
    App {
        host,
        config,
        card: None,
        last_saved: None,
        last_temp: None,
        last_target: None,
        capture_id: 0,
        opening: None,
        to_editor: false,
        standby: None,
        landing: None,
        released: None,
        output: start_output(host),
        shot_budget: shot_budget::ShotBudget::default(),
        writing: false,
        saving: false,
        copy_error: None,
        deferred: Vec::new(),
        picking: Pick::Shot,
        picker_id: 0,
        color_copy: false,
        recording: None,
        prepared: None,
        recording_id: 0,
        video: false,
        test,
        quitting: false,
    }
}

fn start_dispatcher() -> Result<windows::System::DispatcherQueueController> {
    let options = DispatcherQueueOptions {
        dwSize: size_of::<DispatcherQueueOptions>() as u32,
        threadType: DQTYPE_THREAD_CURRENT,
        apartmentType: DQTAT_COM_NONE,
    };
    unsafe { CreateDispatcherQueueController(options) }
}

/// `glimpse record-test`: records `area` (screen pixels) to `path` with the real pill, without the tray or hotkeys,
/// and quits once the file is written. Returns whether the recording succeeded.
pub fn run_test_recording(area: Rect, path: PathBuf, stop_after: Option<Duration>) -> Result<bool> {
    let _queue = start_dispatcher()?;
    let host = create_host()?;
    let mut app = new_app(host, config::load(), Some(false));
    app.begin_recording(area, None, path, None);
    if let (Some(after), Some(active)) = (stop_after, &app.recording) {
        active.recording.stop_later(after);
    }
    run_loop(&mut app);
    Ok(app.test == Some(true))
}

/// Runs until Quit. `start` begins a capture or recording as soon as the app is up.
pub fn run(start: Option<Pick>) -> Result<()> {
    unsafe {
        let _queue = start_dispatcher()?;
        let taskbar_created = RegisterWindowMessageW(w!("TaskbarCreated"));
        TASKBAR_CREATED.store(taskbar_created, Ordering::Relaxed);
        let host = create_host()?;
        // Explorer runs at normal rights and this resident at High (uiAccess), so Windows drops its TaskbarCreated
        // broadcast unless the window lets it through; without it the icon never comes back after a restart.
        sill::uiaccess::allow_messages(host, &[taskbar_created], log);
        let config = config::load();
        let keys = hook::Keys {
            screenshot: config.screenshot_key,
            print_screen: config.print_screen.then_some(hook::PRINT_SCREEN),
            record: config.record_key,
            color: config.color_picker_key,
            timer: config.timer_key,
        };
        let any_key = [keys.screenshot, keys.print_screen, keys.record, keys.color, keys.timer].iter().any(Option::is_some);
        let hooked = if any_key { hook::start(host, WM_CAPTURE, keys) } else { Ok(()) };
        // Right after an Explorer restart the taskbar may not exist yet, so the add fails. That isn't fatal: the
        // hotkeys work without the icon, and Explorer broadcasts TaskbarCreated once the taskbar is up, when the
        // handler adds the icon.
        if let Err(e) = tray::add(host) {
            log(&format!("tray registration failed, waiting for the taskbar: {e}"));
        }
        if let Err(e) = hooked {
            log(&format!("hook failed: {e}"));
            tray::notify(host, &keys.refused_notice());
        } else if !config.problems.is_empty() && !sill::supervise::recycled() {
            // One balloon for all of them: a second would replace the first.
            for problem in &config.problems {
                log(problem);
            }
            tray::notify(host, &config.problems.join(" "));
        }
        let mut app = new_app(host, config, None);
        hook::arm_shortcuts_first_use();
        match start {
            Some(Pick::Shot) => push(Event::Capture),
            Some(Pick::Record) => push(Event::Record),
            Some(Pick::Color) => push(Event::Color),
            None => {}
        }
        run_loop(&mut app);
        // Hide the card first, since finishing a full-screen save can take about a second.
        let App { output, card, .. } = app;
        drop(card);
        output.finish();
        tray::remove(host);
    }
    Ok(())
}
