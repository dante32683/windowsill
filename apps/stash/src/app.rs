//! The running app: a hidden host window that hears every copy, the event queue, the history, and the paste.

use crate::{
    caret, clip,
    config::{self, Config, PasteKeys},
    copy_source::CopySource,
    dismiss::Dismiss,
    extension::{Extension, Mail, Mailbox, Shared, Start, WM_EXTENSION},
    filecheck, hook, image, keys, notification,
    panel::{self, Action, Panel},
    panel_key::{self, PanelKey, Surrogates},
    paste::{self, Failure},
    paste_as::{self, Choice, Codecs, Target},
    preview,
    reader::{self, Reader},
    startup,
    store::{self, Added, Body, Entry, History, Rich},
};
use flip::batch::Cancellation;
use sill::dropdown::Row;
use std::{
    cell::RefCell,
    collections::VecDeque,
    fs,
    path::{Path, PathBuf},
    time::{Instant, SystemTime, UNIX_EPOCH},
};
use windows::{
    Win32::{
        Foundation::{HWND, LPARAM, LRESULT, RECT, WPARAM},
        Storage::FileSystem::{GetFileVersionInfoSizeW, GetFileVersionInfoW, VerQueryValueW},
        System::{
            DataExchange::{AddClipboardFormatListener, GetClipboardSequenceNumber, RemoveClipboardFormatListener},
            LibraryLoader::GetModuleHandleW,
            Performance::QueryPerformanceFrequency,
            WinRT::{CreateDispatcherQueueController, DQTAT_COM_NONE, DQTYPE_THREAD_CURRENT, DispatcherQueueOptions},
        },
        UI::{Input::KeyboardAndMouse::VK_ESCAPE, WindowsAndMessaging::*},
    },
    core::{HSTRING, PCWSTR, Result, w},
};

mod about;
mod card_turns;
mod copy_watch;
mod extension_host;
mod history_paste;
mod kept;
mod pins;
mod preview_control;
mod settings_watch;
mod shortcuts;
use history_paste::{HistoryPasteDone, HistoryPastes};
mod local_images;
mod more_menu;
mod recycle;
pub use extension_host::{PreparedImage, Stash, prepare_image};
use local_images::{ImageSource, LocalImages};

pub const WM_OPEN: u32 = WM_APP + 1;
const WM_IMAGE_DONE: u32 = WM_APP + 2;
/// The clipboard reader thread posts a finished read (a `Box<reader::Done>` in LPARAM).
const WM_COPY_READ: u32 = WM_APP + 5;
/// The Paste as worker posts which input it is starting (the job's serial in WPARAM, the 1-based position in LPARAM).
const WM_PASTE_AS_PROGRESS: u32 = WM_APP + 7;
/// The Paste as worker posts its result (a `Box<paste_as::Done>` in LPARAM).
const WM_PASTE_AS_DONE: u32 = WM_APP + 8;
pub const HOST_CLASS: PCWSTR = w!("StashHost");
const SAVE_TIMER: usize = 1;
const EXPIRE_TIMER: usize = 2;
const RETRY_TIMER: usize = 3;
const PREVIEW_TIMER: usize = 4;
/// Wakes the loop when the panel's scroll indicator starts to fade.
const PANEL_TIMER: usize = 5;
/// One-shot wake for the panel's hidden graphics grace period.
const IDLE_TIMER: usize = 6;
/// Settings edits need a restart notice within two seconds; no settings are applied live.
const SETTINGS_TIMER: usize = 7;
/// One-shot: fires when a Paste as has run long enough to deserve the "Converting" footer.
const PASTE_AS_TIMER: usize = 9;
/// One-shot wake to ask about the quiet restart again (`app/recycle.rs`).
const RECYCLE_TIMER: usize = 10;
/// Cohesion rule 1: show nothing for the first 300 ms of work, then say what is happening.
const PASTE_AS_FOOTER_DELAY_MS: u32 = 300;
/// One-shot: fires `COPY_SETTLE_MS` after the last clipboard update, and each update restarts it.
const COPY_SETTLE_TIMER: usize = 8;
/// How often the settings file is read for an outside edit while the panel is up. The edit only shows a
/// "restart to apply" line in the panel, so nothing reads the file while the panel is hidden: opening it does.
const SETTINGS_POLL_MS: u32 = 2000;
// App-private hook lifecycle message, distinct from worker and compositor messages.
const WM_HOOK_HEALTH: u32 = WM_APP + 13;
/// The keyboard hook posts each key typed while the panel is open (it never has focus): see `hook::set_panel_keys`.
const WM_PANEL_KEY: u32 = WM_APP + 14;
const SETTINGS_CHANGED: &str = "Restart Stash to apply your settings";
/// What Stash says when the panel itself won't open, so it can't show its own failure.
const PANEL_FAILED: &str = "Couldn't open Stash. Try stash open again.";
// Existing expiry scheduling policy: check at least once a second and at most once an hour.
const MIN_EXPIRY_MS: u64 = 1000;
const MAX_EXPIRY_MS: u64 = 60 * 60 * 1000;
/// Changes are saved this long after the last one, so a burst of copies writes once.
const SAVE_DELAY_MS: u32 = 400;
/// Existing source-label policy: prefer the executable name over an unusually long version description.
const MAX_APP_LABEL_BYTES: usize = 40;

/// Input to the panel, queued by its window procedure.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Input {
    Key {
        vk: u16,
        ctrl: bool,
        shift: bool,
    },
    Char(char),
    /// Client point, and whether the pointer really moved (see `sill::pointer`).
    Move(f32, f32, bool),
    Leave,
    /// The pointer rested on More for Windows' hover time: its tooltip shows.
    MoreRest,
    Click {
        x: f32,
        y: f32,
    },
    Release {
        x: f32,
        y: f32,
        shift: bool,
    },
    CancelPress,
    RightClick(f32, f32),
    Wheel(f32),
    Deactivated,
}

pub struct ImageDone {
    history_generation: u64,
    clipboard_sequence: u32,
    /// The copy's app marked it as not for other devices: kept in history, never shared.
    local_only: bool,
    time: u64,
    app: String,
    /// Hash, width, and height, or why it couldn't be kept.
    result: std::result::Result<(u64, u32, u32), String>,
}

pub enum Event {
    Open {
        pressed: i64,
    },
    /// The clipboard changed; the read waits for the writer to settle.
    Copied,
    CopySettled,
    CopyRead(Box<reader::Done>),
    /// A background check of copied files' existence finished.
    FilesChecked(Box<filecheck::Checked>),
    /// Thumbnails or icons finished loading off the window thread.
    PanelLoaded,
    RetryCopy,
    ImageDone(Box<ImageDone>),
    HistoryPasteDone(Box<HistoryPasteDone>),
    /// A Paste as conversion started its nth input.
    PasteAsProgress {
        serial: u64,
        position: usize,
    },
    PasteAsSlow,
    PasteAsDone(Box<paste_as::Done>),
    /// An extension's thread posted this (`extension::Mailbox`).
    Extension(Mail),
    Reveal(u64),
    Panel(Input),
    /// A key the keyboard hook took for the panel.
    PanelKey(PanelKey),
    PreviewReveal(u64),
    /// Input from the preview card's window (pointer positions in screen pixels).
    Card(preview_card::CardInput),
    /// The same from a card kept on top, with its id (`kept.rs`).
    Kept(u64, preview_card::CardInput),
    /// The user resized the card (its content's kind and the new size in DIPs) or reset its size (None), for the
    /// settings file.
    CardSized(preview_card::sizes::SizeSlot, Option<(f32, f32)>),
    PreviewTick,
    PanelTick,
    SettingsChanged,
    HookHealth,
    Notification(LPARAM),
    NotificationExpired,
    /// A failure to show in the tray balloon (`notification::late_failure`).
    LateFailure(&'static str),
    Save,
    Expire,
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
        WM_OPEN => push(Event::Open { pressed: lparam.0 as i64 }),
        WM_CLIPBOARDUPDATE => push(Event::Copied),
        WM_HOOK_HEALTH => push(Event::HookHealth),
        WM_PANEL_KEY => push(Event::PanelKey(PanelKey::from_message(wparam.0, lparam.0))),
        notification::WM_NOTIFICATION => push(Event::Notification(lparam)),
        // SAFETY: only `notification::late_failure` posts this message, transferring one Box to this thread.
        notification::WM_LATE_FAILURE => push(Event::LateFailure(*unsafe { Box::from_raw(lparam.0 as *mut &'static str) })),
        // SAFETY: only start_local_image posts this private message, transferring one Box to this thread.
        WM_IMAGE_DONE => push(Event::ImageDone(unsafe { Box::from_raw(lparam.0 as *mut ImageDone) })),
        // SAFETY: only history_paste's worker posts this message, transferring one Box to this thread.
        history_paste::WM_HISTORY_PASTE_DONE => {
            push(Event::HistoryPasteDone(unsafe { Box::from_raw(lparam.0 as *mut HistoryPasteDone) }))
        }
        WM_PASTE_AS_PROGRESS => push(Event::PasteAsProgress { serial: wparam.0 as u64, position: lparam.0 as usize }),
        // SAFETY: only `App::start_paste_as` posts this message, transferring one Box to this thread.
        WM_PASTE_AS_DONE => push(Event::PasteAsDone(unsafe { Box::from_raw(lparam.0 as *mut paste_as::Done) })),
        // SAFETY: only `filecheck::check_later` posts this message, transferring one Box to this thread.
        filecheck::WM_FILES_CHECKED => push(Event::FilesChecked(unsafe { Box::from_raw(lparam.0 as *mut filecheck::Checked) })),
        // SAFETY: only the clipboard reader thread posts this message, transferring one Box to this thread.
        WM_COPY_READ => push(Event::CopyRead(unsafe { Box::from_raw(lparam.0 as *mut reader::Done) })),
        // SAFETY: only `extension::Mailbox::post` posts this message, transferring one Box to this thread.
        WM_EXTENSION => push(Event::Extension(*unsafe { Box::from_raw(lparam.0 as *mut Mail) })),
        panel::WM_REVEAL => push(Event::Reveal(wparam.0 as u64)),
        panel::loader::WM_LOADED => push(Event::PanelLoaded),
        preview::WM_PREVIEW_REVEAL => push(Event::PreviewReveal(wparam.0 as u64)),
        WM_TIMER => {
            unsafe {
                // Timers are one-shot at this host; an already cancelled timer needs no recovery.
                let _ = KillTimer(Some(hwnd), wparam.0);
            }
            match wparam.0 {
                SAVE_TIMER => push(Event::Save),
                EXPIRE_TIMER => push(Event::Expire),
                RETRY_TIMER => push(Event::RetryCopy),
                COPY_SETTLE_TIMER => push(Event::CopySettled),
                PREVIEW_TIMER => push(Event::PreviewTick),
                PANEL_TIMER | IDLE_TIMER => push(Event::PanelTick),
                SETTINGS_TIMER => push(Event::SettingsChanged),
                PASTE_AS_TIMER => push(Event::PasteAsSlow),
                notification::TIMER_ID => push(Event::NotificationExpired),
                _ => {}
            }
        }
        WM_CLOSE => push(Event::Quit),
        _ => return unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
    LRESULT(0)
}

/// Appends a line to `stash.log` (`sill::log`: stamped, rotating). Best effort. Unit tests don't write it: they
/// would fill the real user's log.
pub fn log(line: &str) {
    if cfg!(test) {
        return;
    }
    sill::log::append(&about::log_path(), line);
}

/// Now, in milliseconds since 1970 (history's timestamps).
pub fn now_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64)
}

/// The message box, for failures with nowhere else to show: start-up (no host window yet), quitting (the balloon's
/// icon goes with the process), and a balloon that wouldn't show. Everything else shows in the panel or, when no
/// window is up, the tray balloon (`App::balloon`, cohesion rule 7).
pub fn show_message(text: &str) {
    sill::message::show("Stash", text, sill::message::Icon::Warning);
}

/// What Stash says when Explorer couldn't open a file it handed over.
const OPEN_FILE_FAILED: &str = "Couldn't open this file. Check that it is still available, and that Explorer is running.";

/// Opens a file in its default app through the desktop's Explorer, without waiting (`sill::launch` says why).
/// There is no direct fallback: a file the uiAccess resident opened itself could start its handler with UIAccess
/// (a packaged app such as Photos did on a desktop PC). If Explorer can't take it, the tray balloon says so, since by
/// then the panel may have closed.
fn open_file(path: &Path) {
    sill::launch::open(path, move |error| {
        log(&format!("couldn't open through Explorer: {error}"));
        notification::late_failure(OPEN_FILE_FAILED);
    });
}

fn ticks_to_ms(from: i64, to: i64) -> f64 {
    let mut freq = 0;
    unsafe {
        // Timing is diagnostic only; the zero-frequency fallback below omits unavailable timing.
        let _ = QueryPerformanceFrequency(&mut freq);
    }
    if freq == 0 { 0.0 } else { (to - from) as f64 * 1000.0 / freq as f64 }
}

/// A program's own name for itself ("Microsoft Word"), from its version info, else its file name.
fn friendly_name(exe: &str) -> String {
    file_description(exe)
        .unwrap_or_else(|| Path::new(exe).file_stem().map_or_else(|| "the app".to_owned(), |s| s.to_string_lossy().into_owned()))
}

/// The FileDescription in a program's version info ("Microsoft Edge" for msedge.exe), or None when it has none, it
/// is empty or too long, or the file can't be read. It reads the file, so callers that ask often cache it
/// (`search::app_matches`).
pub(crate) fn file_description(exe: &str) -> Option<String> {
    // SAFETY: version-query pointers borrow `data`, which stays alive and unchanged through both queries.
    // Each returned length is checked before reading the translation pair or UTF-16 description.
    unsafe {
        let path = HSTRING::from(exe);
        let size = GetFileVersionInfoSizeW(&path, None);
        if size == 0 {
            return None;
        }
        let mut data = vec![0u8; size as usize];
        if GetFileVersionInfoW(&path, None, size, data.as_mut_ptr() as *mut _).is_err() {
            return None;
        }
        let mut ptr = std::ptr::null_mut();
        let mut len = 0u32;
        if !VerQueryValueW(data.as_ptr() as *const _, w!("\\VarFileInfo\\Translation"), &mut ptr, &mut len).as_bool() || len < 4 {
            return None;
        }
        let pair = std::slice::from_raw_parts(ptr as *const u16, 2);
        let key = HSTRING::from(format!("\\StringFileInfo\\{:04x}{:04x}\\FileDescription", pair[0], pair[1]));
        if !VerQueryValueW(data.as_ptr() as *const _, &key, &mut ptr, &mut len).as_bool() || len == 0 {
            return None;
        }
        let text = String::from_utf16_lossy(std::slice::from_raw_parts(ptr as *const u16, len as usize));
        let text = text.trim_end_matches('\0').trim();
        if text.is_empty() || text.len() > MAX_APP_LABEL_BYTES { None } else { Some(text.to_owned()) }
    }
}

/// Keep payload failures structured until the panel chooses its short, user-facing reason.
#[derive(Debug, PartialEq)]
enum PayloadFailure {
    MissingImage,
    LargeImage,
    UnreadableImage,
    DamagedImage,
    MissingFiles { missing: usize, total: usize },
}

impl PayloadFailure {
    fn notice(&self) -> String {
        match self {
            Self::MissingImage => "Couldn't paste this image. The image is missing.".into(),
            Self::LargeImage => "Couldn't paste this image. It is too large.".into(),
            Self::UnreadableImage => "Couldn't read this image.".into(),
            Self::DamagedImage => "Couldn't read this image. It is too large or damaged.".into(),
            Self::MissingFiles { missing, total } => format!("Couldn't paste. {}", crate::rows::missing_files(*missing, *total)),
        }
    }
}

struct App {
    host: HWND,
    config: Config,
    settings_watch: config::SettingsWatch,
    notification: notification::Notification,
    /// A private build's added feature (`crate::extension`); None in the public build.
    extension: Option<Box<dyn Extension>>,
    dir: PathBuf,
    history: History,
    /// Includes completed workers until their result is committed on the window thread.
    pending_images: usize,
    local_images: LocalImages,
    history_pastes: HistoryPastes,
    panel: Panel,
    /// Where the expanded preview of the selected entry (`Deck::current`) goes (`place::Beside::avoiding`).
    preview_choice: Option<preview_card::place::Choice>,
    finder: caret::Finder,
    /// The window Win+V was pressed in, which a paste goes back to.
    target: HWND,
    anchor: RECT,
    /// When Win+V was pressed, until the panel's first frame is measured.
    measuring: Option<(i64, caret::Source)>,
    save_error: Option<String>,
    pending_notice: Option<String>,
    /// The expanded preview of the selected entry while it's open (`Deck::current`), the cards kept on top
    /// (`kept.rs`), and the cards playing their close motion.
    deck: preview_card::Deck<preview::Shown>,
    /// When the preview card's next turn runs: once per display refresh while its content is moving (a wheel glide,
    /// a zoom, a video; `frames`), else on `PREVIEW_TIMER`.
    pacer: preview_card::Pacer,
    hook_failed: bool,
    /// Watches for the user leaving the target while the panel is open (it never has focus to lose).
    dismiss: Option<Dismiss>,
    /// Joins `VK_PACKET` surrogate halves arriving as separate keys.
    surrogates: Surrogates,
    /// The spelling of the key that opens the panel (Win+V by default), for messages.
    hotkey: String,
    /// The key's listener, or None when Windows refused the hook at startup or the key is "none".
    keyboard_hook: Option<hook::Hook>,
    /// The failed read to retry once, so a newer copy isn't read twice.
    retry: Option<copy_watch::RetryCopy>,
    /// Who owned the clipboard last, for the update that comes when that app closes.
    copy_source: CopySource,
    paste_as: Option<RunningPasteAs>,
    /// Counts Paste as jobs, so a canceled job's late messages can't be mistaken for the next one's.
    paste_as_serial: u64,
    /// The latest clipboard update, until its settle timer (or Win+V) sends it to the reader.
    settle: reader::Settle,
    reader: Reader,
    recycle: sill::recycle::Recycle,
}

/// The Paste as conversion in flight; there is at most one.
struct RunningPasteAs {
    /// Tells this job's messages from those of a canceled one.
    serial: u64,
    entry_id: u64,
    cancellation: Cancellation,
    total: usize,
    /// The 1-based input being converted.
    position: usize,
    /// The 300 ms delay has passed, so the footer shows the progress.
    footer_shown: bool,
}

impl App {
    fn schedule_save(&self) {
        unsafe {
            SetTimer(Some(self.host), SAVE_TIMER, SAVE_DELAY_MS, None);
        }
    }

    fn schedule_expiry(&self) {
        if let Some(at) = self.history.next_expiry() {
            let wait = at.saturating_sub(now_ms()).clamp(MIN_EXPIRY_MS, MAX_EXPIRY_MS) as u32;
            unsafe {
                SetTimer(Some(self.host), EXPIRE_TIMER, wait, None);
            }
        }
    }

    fn changed(&mut self) {
        if self.panel.is_visible() {
            self.panel.refresh(&self.history);
        }
    }

    fn save(&mut self) {
        match store::save(&self.dir, &mut self.history, self.pending_images != 0) {
            Ok(()) => self.save_error = None,
            Err(e) => {
                log(&format!("save failed: {e}"));
                const SAVE_FAILED: &str = "Couldn't save history. Check available disk space.";
                self.save_error = Some(SAVE_FAILED.into());
                self.remember_failure(SAVE_FAILED);
            }
        }
    }

    /// The reader's result. A newer request supersedes it, like the image queue's newest-wins slot.
    /// Win+V toggles: a second press while the panel is open closes it (and its preview) instead of reopening.
    fn open(&mut self, pressed: i64) -> Result<()> {
        self.history_pastes.cancel();
        if self.panel.is_open() {
            self.close_preview();
            self.panel.leave();
            return Ok(());
        }
        self.deck.drop_current();
        let front = unsafe { GetForegroundWindow() };
        if front != self.panel.hwnd {
            // A foreground that is invisible or cloaked (a flyout the panel is about to dismiss) can't take a
            // paste, so record no target and let Enter only set the clipboard.
            self.target = if paste::usable_target(front) { front } else { HWND::default() };
        }
        let found = Instant::now();
        let anchor = self.finder.find(if self.target.is_invalid() { front } else { self.target });
        let caret_ms = found.elapsed().as_millis();
        self.anchor = anchor.rect;
        if self.history.expire(now_ms()) {
            self.schedule_expiry();
        }
        self.check_settings_file();
        let notice = self
            .pending_notice
            .take()
            .or_else(|| self.save_error.clone())
            .or_else(|| self.history.recovered.then(|| "Couldn't load all history. The original will be backed up.".into()))
            .or_else(|| self.config.load_failed.then(|| "Couldn't read settings. Edit settings, then restart Stash.".into()))
            .or_else(|| self.extension_notice())
            .or_else(|| self.hook_failed.then(|| sill::hotkey::hook_refused_notice(&self.hotkey, "Stash")));
        if let Some(failure) = &notice {
            self.panel.set_notice(Some(failure.clone()));
        } else if self.settings_watch.changed {
            self.panel.set_info(SETTINGS_CHANGED.into());
        } else {
            self.panel.set_notice(None);
        }
        let drawn = Instant::now();
        if let Err(e) = self.panel.open(&self.history, anchor.rect) {
            self.panel.discard_failed_graphics();
            self.pending_notice = notice;
            self.balloon(PANEL_FAILED);
            return Err(e);
        }
        log(&format!(
            "open: queued {:.0} ms, caret {caret_ms} ms, drawn {} ms",
            ticks_to_ms(pressed, hook::now_ticks()) - (caret_ms + drawn.elapsed().as_millis()) as f64,
            drawn.elapsed().as_millis()
        ));
        self.measuring = Some((pressed, anchor.source));
        Ok(())
    }

    /// Shows a failure in the panel, which opens again at the same place so it can't be missed.
    fn fail(&mut self, notice: String) {
        self.show_notice(notice, false);
    }

    /// Shows `notice` in the panel (opening it at the same place if needed): as an alert, or as plain info for what
    /// went as designed.
    fn show_notice(&mut self, notice: String, info: bool) {
        log(&notice);
        if info {
            self.panel.set_info(notice.clone());
        } else {
            self.panel.set_notice(Some(notice.clone()));
        }
        if !self.panel.is_open()
            && let Err(e) = self.panel.open(&self.history, self.anchor)
        {
            log(&format!("failure panel couldn't open: {e}"));
            self.panel.discard_failed_graphics();
            // Keep the failure for the next successful open, since this one never showed it.
            self.pending_notice = Some(notice);
            self.balloon(PANEL_FAILED);
        }
    }

    /// Shows `text` in the temporary tray balloon (`notification`), for a failure when no Stash window is up
    /// (cohesion rule 7). If the balloon can't show, the message box says it.
    fn balloon(&mut self, text: &str) {
        if let Err(error) = self.notification.notify("Stash", text) {
            log(&format!("failure balloon unavailable: {error}"));
            show_message(text);
        }
    }

    /// Background failures show in an open panel, or wait for the next open rather than stealing focus.
    /// A notice already shown isn't kept, so it doesn't come back on a later open.
    fn remember_failure(&mut self, notice: &str) {
        if self.panel.is_open() {
            self.panel.set_notice(Some(notice.to_owned()));
        } else {
            self.pending_notice = Some(notice.to_owned());
        }
    }

    fn hook_failure(&mut self, reason: &str) {
        self.hook_failed = true;
        // hook_failed supplies the next open's notice. Do not queue a second copy that could
        // outlive an automatic recovery while the panel is hidden.
        if self.panel.is_open() {
            // Without the hook the open panel can't hear keys (they would land in the target), so close it.
            self.panel.leave();
        }
        if let Err(error) = self.notification.notify(&format!("Couldn't take over {}", self.hotkey), reason) {
            log(&format!("hook failure balloon unavailable: {error}"));
        }
    }

    /// Runs a menu or dialog, which need real keyboard focus (the menu reads its keys from the panel's messages and
    /// closes when another window takes the foreground): the panel takes focus from the target for the duration, so
    /// a rename open in the target ends. The hook stops swallowing keys meanwhile, and the panel's keys come from the
    /// hook again afterward.
    fn with_real_focus<T>(&mut self, run: impl FnOnce(&mut Self) -> T) -> T {
        hook::set_panel_keys(false);
        if !paste::bring_forward(self.panel.hwnd) {
            log("menu: the panel couldn't take the foreground");
        }
        let result = run(self);
        hook::set_panel_keys(self.panel.is_open());
        result
    }

    fn menu(&mut self, items: &[(usize, &str, bool)], x: i32, y: i32) -> usize {
        self.with_real_focus(|app| app.track_menu(items, x, y))
    }

    /// The suite's menu (`sill::dropdown`) of `items` (command, label, checked) at the screen pixel (x, y): the
    /// command picked, or zero. A zero command is a disabled line, and an empty label a separator.
    fn track_menu(&mut self, items: &[(usize, &str, bool)], x: i32, y: i32) -> usize {
        let rows: Vec<Row> = items
            .iter()
            .map(|&(id, label, checked)| match label {
                "" => Row::Separator,
                _ if id == 0 => Row::disabled(label),
                _ => Row::item(label).checked(checked),
            })
            .collect();
        match self.panel.menu(&self.history, (x, y), &rows) {
            Ok(picked) => picked.map_or(0, |index| items[index].0),
            Err(e) => {
                log(&format!("menu: couldn't open: {e}"));
                self.fail("Couldn't open this menu. Try again.".into());
                0
            }
        }
    }

    /// Shift+Enter on an entry: the Paste as menu at (x, y). An entry with nothing to pick (a key, plain text with no
    /// Markdown) just pastes. While a conversion runs, a second one doesn't start.
    fn paste_as_menu(&mut self, id: u64, x: i32, y: i32) {
        self.history_pastes.cancel();
        if self.paste_as.is_some() {
            return;
        }
        let Some(entry) = self.history.get(id).cloned() else { return };
        let items = paste_as::menu(&entry.body, entry.secret, Codecs::known());
        if items.is_empty() {
            return self.paste(id, false);
        }
        // A separator sets the text results (plain text, paths) apart from the formats.
        let mut rows: Vec<(usize, &str, bool)> = Vec::new();
        for (index, item) in items.iter().enumerate() {
            let converts = |i: usize| matches!(items[i].choice, Choice::Convert(_));
            if index > 0 && converts(index) && !converts(index - 1) {
                rows.push((0, "", false));
            }
            rows.push((index + 1, &item.label, false));
        }
        let chosen = self.menu(&rows, x, y);
        let Some(item) = chosen.checked_sub(1).and_then(|index| items.get(index)) else { return };
        match item.choice {
            Choice::PlainText => self.paste(id, true),
            Choice::MarkdownAsText => self.paste_markdown_as_text(&entry),
            Choice::Convert(target) => self.start_paste_as(&entry, target),
        }
    }

    /// Strips a Markdown entry's markup with Flip's text conversion and pastes the result as text.
    fn paste_markdown_as_text(&mut self, entry: &Entry) {
        let Body::Text { text, .. } = &entry.body else { return };
        let started = Instant::now();
        match flip::text::convert(text, flip::plan::Format::Txt) {
            Ok(plain) => {
                // The conversion ends every block with a newline; the copied text didn't necessarily.
                let plain = plain.trim_end_matches('\n');
                let payload = clip::Payload::Text { text: plain, html: None, rtf: None, secret: false };
                self.finish_paste(entry.id, entry.secret, started, clip::write(self.host, &payload));
            }
            Err(error) => {
                log(&format!("paste as: Markdown conversion failed: {error:#}"));
                self.fail("Couldn't convert this text.".into());
            }
        }
    }

    /// Starts converting a copy of the entry on a worker thread (`paste_as::run`). The panel stays open; after 300 ms
    /// the footer says "Converting". The result arrives as `Event::PasteAsDone`.
    fn start_paste_as(&mut self, entry: &Entry, target: Target) {
        let (inputs, image_stamp) = match &entry.body {
            Body::Files { paths } => (paths.clone(), None),
            Body::Image { hash, .. } => {
                let stamp = paste_as::local_stamp(entry.time).unwrap_or_else(|| entry.time.to_string());
                (vec![store::image_path(&self.dir, *hash)], Some(stamp))
            }
            Body::Text { .. } => return,
        };
        let root = paste_as::root(&self.dir);
        let folder = match paste_as::new_folder(&root, entry.id) {
            Ok(folder) => folder,
            Err(error) => {
                log(&format!("paste as: couldn't make an output folder in {}: {error}", root.display()));
                return self.fail("Couldn't convert. Check available disk space.".into());
            }
        };
        self.paste_as_serial += 1;
        let serial = self.paste_as_serial;
        let job = paste_as::Job { inputs, target, folder, image_stamp, cancellation: Cancellation::default() };
        self.paste_as = Some(RunningPasteAs {
            serial,
            entry_id: entry.id,
            cancellation: job.cancellation.clone(),
            total: job.inputs.len(),
            position: 1,
            footer_shown: false,
        });
        unsafe {
            SetTimer(Some(self.host), PASTE_AS_TIMER, PASTE_AS_FOOTER_DELAY_MS, None);
        }
        let host = self.host.0 as isize;
        std::thread::spawn(move || {
            paste_as::remove_old(&root, SystemTime::now(), paste_as::MAX_FOLDER_AGE);
            let hwnd = HWND(host as *mut _);
            let result = paste_as::run(&job, |position| {
                // A lost progress message only leaves the footer one input behind.
                unsafe {
                    let _ = PostMessageW(Some(hwnd), WM_PASTE_AS_PROGRESS, WPARAM(serial as usize), LPARAM(position as isize));
                }
            });
            let folder = job.folder.clone();
            let done = Box::into_raw(Box::new(paste_as::Done { serial, folder, result }));
            unsafe {
                if PostMessageW(Some(hwnd), WM_PASTE_AS_DONE, WPARAM(0), LPARAM(done as isize)).is_err() {
                    // Nobody will paste it: the window is gone (Stash is quitting).
                    let done = Box::from_raw(done);
                    let _ = fs::remove_dir_all(&done.folder);
                }
            }
        });
    }

    /// Stops the running conversion, if any; its late messages are ignored.
    fn cancel_paste_as(&mut self) {
        if let Some(running) = self.paste_as.take() {
            running.cancellation.cancel();
            unsafe {
                // The timer may have fired already.
                let _ = KillTimer(Some(self.host), PASTE_AS_TIMER);
            }
        }
    }

    /// Hiding the panel (Esc handled elsewhere, a click away, Win+V again, another paste) cancels a conversion nobody
    /// is waiting for.
    fn cancel_paste_as_if_hidden(&mut self) {
        if !self.panel.is_open() {
            self.history_pastes.cancel();
        }
        if self.paste_as.is_some() && !self.panel.is_open() {
            self.cancel_paste_as();
        }
    }

    fn paste_as_footer(&mut self) {
        if let Some(running) = self.paste_as.as_ref().filter(|r| r.footer_shown) {
            self.panel.set_info(paste_as::converting_notice(running.position, running.total));
        }
    }

    fn on_paste_as_done(&mut self, done: paste_as::Done) {
        let Some(running) = self.paste_as.take_if(|r| r.serial == done.serial) else {
            // Canceled after the worker finished: its files will never be pasted. Best effort, like the age sweep.
            let _ = fs::remove_dir_all(&done.folder);
            return;
        };
        unsafe {
            let _ = KillTimer(Some(self.host), PASTE_AS_TIMER);
        }
        match done.result {
            Ok(paths) => {
                log(&format!("paste as: converted {} file(s)", paths.len()));
                let written = clip::write(self.host, &clip::Payload::Files(&paths));
                if written.is_err() {
                    let _ = fs::remove_dir_all(&done.folder);
                }
                self.finish_paste(running.entry_id, false, Instant::now(), written);
            }
            Err(paste_as::Failure::Canceled) => self.panel.set_info("Canceled".into()),
            Err(paste_as::Failure::Failed { notice, detail }) => {
                log(&format!("paste as: {detail}"));
                self.fail(notice);
            }
        }
    }

    fn row_menu(&mut self, id: u64, x: i32, y: i32) {
        const PASTE: usize = 1;
        const PASTE_AS: usize = 2;
        const PIN: usize = 3;
        const DELETE: usize = 4;
        const PREVIEW: usize = 5;
        let Some(e) = self.history.get(id) else { return };
        let (pinned, secret) = (e.pinned, e.secret);
        let can_paste_as = !paste_as::menu(&e.body, secret, Codecs::known()).is_empty();
        let mut items = vec![(PASTE, "Paste\tEnter", false)];
        if can_paste_as {
            items.push((PASTE_AS, "Paste as…\tShift+Enter", false));
        }
        if !secret {
            items.push((PIN, if pinned { "Unpin\tCtrl+P" } else { "Pin\tCtrl+P" }, false));
            items.push((PREVIEW, "Preview\tTab", false));
        }
        items.push((DELETE, "Delete\tCtrl+Delete", false));
        match self.menu(&items, x, y) {
            PASTE => self.paste(id, false),
            PASTE_AS => self.paste_as_menu(id, x, y),
            PREVIEW => self.show_preview(id),
            PIN => {
                self.act(Action::TogglePin(id));
            }
            DELETE => {
                self.act(Action::Delete(id));
            }
            _ => {}
        }
    }

    /// Commit local image results with queue accounting and generation rejection together.
    fn on_local_image_done(&mut self, done: ImageDone) {
        self.pending_images -= 1;
        if let Some(job) = self.local_images.complete() {
            self.start_local_image(job);
        }
        // Retry any sweep deferred while the worker owned uncommitted files, even on failure.
        self.schedule_save();
        if done.history_generation != self.history.generation() {
            // Clear history invalidated the worker result; its files will be swept on save.
            return;
        }
        let can_share = done.can_share(unsafe { GetClipboardSequenceNumber() });
        match done.result {
            Ok((hash, width, height)) => {
                self.history.add(Body::Image { hash, width, height }, done.app, done.time, false);
                if can_share && let Some(extension) = self.extension.as_mut() {
                    let png = store::image_path(&self.dir, hash);
                    extension.shared(Shared::Image { png: &png, width, height, time: done.time });
                }
                self.schedule_save();
                self.changed();
            }
            Err(e) => {
                log(&format!("image not kept: {e}"));
                self.remember_failure("Couldn't keep this image. Copy it again or check available disk space.");
            }
        }
    }

    /// Returns false to quit.
    fn act(&mut self, action: Action) -> bool {
        match action {
            Action::None => {}
            Action::Paste { id, plain } => self.paste(id, plain),
            Action::PasteAs(id, x, y) => self.paste_as_menu(id, x, y),
            Action::Hide => self.panel.leave(),
            Action::ClosePreview => self.close_preview(),
            Action::Expand(id) => self.toggle_preview(id),
            Action::Delete(id) => {
                if let Some(e) = self.history.remove(id) {
                    if !e.secret {
                        self.schedule_save();
                    }
                    self.panel.removed(e);
                    self.changed();
                }
            }
            Action::TogglePin(id) => self.toggle_pin(id),
            Action::More(x, y) => return self.more_menu(x, y),
            Action::RowMenu(id, x, y) => self.row_menu(id, x, y),
            Action::PasteIntoSearch => {
                match clip::read_text(self.host) {
                    Ok(Some(text)) => {
                        let line = text.lines().next().unwrap_or("").to_owned();
                        self.panel.paste_into_search(&line, &self.history);
                    }
                    Ok(_) => {} // Nontext clipboard data cannot be inserted into the search field.
                    Err(e) => {
                        log(&format!("search clipboard read failed: {e}"));
                        self.fail("Couldn't read the clipboard. Try pasting again.".into());
                    }
                }
            }
        }
        true
    }

    /// One input to the open panel. Returns false to quit.
    fn panel_input(&mut self, input: Input) -> bool {
        if !self.panel.is_open() {
            return true;
        }
        // While converting, Esc cancels the conversion first (before the preview or its find box takes it)
        // and keeps the panel, so the user can pick again.
        if self.paste_as.is_some() && matches!(input, Input::Key { vk, .. } if vk == VK_ESCAPE.0) {
            self.cancel_paste_as();
            self.panel.set_info("Canceled".into());
            return true;
        }
        if self.preview_takes(&input) {
            return true;
        }
        let preview_open = self.deck.has_current();
        let action = self.panel.input(input, &self.history, preview_open);
        let keep_going = self.act(action);
        self.sync_preview();
        keep_going
    }

    /// Watches for the user leaving the target exactly while the panel is open, and makes sure the hook never keeps
    /// routing keys to a panel that isn't open.
    fn sync_dismiss(&mut self) {
        match (self.panel.is_open(), self.dismiss.is_some()) {
            (true, false) => self.dismiss = Some(Dismiss::start(self.target)),
            (false, true) => self.dismiss = None,
            _ => {}
        }
        // The hook turns routing on itself when the key fires, before this thread opens the panel. If the open then
        // fails (or any path skips the panel's own hide), every key on the machine would vanish into Stash. Turning it
        // off here can only lose keys typed in the microseconds between the press and its open message.
        if !self.panel.is_open() {
            hook::set_panel_keys(false);
        }
    }

    /// Returns false to quit.
    fn handle(&mut self, event: Event) -> bool {
        let result = match event {
            Event::Open { pressed } => {
                self.read_pending_early();
                self.open(pressed)
            }
            Event::Reveal(token) => {
                if self.panel.on_reveal(token)
                    && let Some((pressed, source)) = self.measuring
                {
                    log(&format!("Win+V to shown: {:.0} ms (caret from {source:?})", ticks_to_ms(pressed, hook::now_ticks())));
                }
                Ok(())
            }
            Event::Copied => {
                self.on_copy_update();
                Ok(())
            }
            Event::CopySettled => {
                self.read_pending();
                Ok(())
            }
            Event::CopyRead(done) => {
                self.on_copy_read(*done);
                Ok(())
            }
            Event::FilesChecked(checked) => {
                self.panel.files_checked(&checked);
                Ok(())
            }
            Event::PanelLoaded => {
                self.panel.loaded();
                Ok(())
            }
            Event::RetryCopy => {
                self.retry_read();
                Ok(())
            }
            Event::HistoryPasteDone(done) => {
                self.on_history_paste_done(*done);
                Ok(())
            }
            Event::ImageDone(done) => {
                self.on_local_image_done(*done);
                Ok(())
            }
            Event::Extension(mail) => {
                self.deliver(mail);
                Ok(())
            }
            Event::Panel(input) => return self.panel_input(input),
            Event::PanelKey(key) => {
                let target = self.target;
                let inputs = panel_key::inputs(key, &mut self.surrogates, |key| panel_key::translate(key, target));
                for input in inputs {
                    if !self.panel_input(input) {
                        return false;
                    }
                }
                return true;
            }
            Event::PasteAsProgress { serial, position } => {
                if let Some(running) = self.paste_as.as_mut().filter(|r| r.serial == serial) {
                    running.position = position;
                    self.paste_as_footer();
                }
                Ok(())
            }
            Event::PasteAsSlow => {
                if let Some(running) = self.paste_as.as_mut() {
                    running.footer_shown = true;
                    self.paste_as_footer();
                }
                Ok(())
            }
            Event::PasteAsDone(done) => {
                self.on_paste_as_done(*done);
                Ok(())
            }
            Event::PreviewReveal(token) => {
                match self.deck.reveal(token) {
                    Ok(false) => {}
                    revealed => self.preview_redrawn(revealed.map(|_| ())),
                }
                Ok(())
            }
            Event::CardSized(slot, size) => {
                match preview::save_size(slot, size) {
                    // Stash's own write isn't an edit that needs a restart.
                    Ok(()) => self.settings_watch.accept_own_write(),
                    Err(error) => log(&format!("settings: couldn't save the card size: {error}")),
                }
                Ok(())
            }
            Event::Card(input) => {
                preview_card::deck::input(self, preview_card::Slot::Current, input);
                Ok(())
            }
            Event::Kept(id, input) => {
                preview_card::deck::input(self, preview_card::Slot::Kept(id), input);
                Ok(())
            }
            Event::PreviewTick => {
                self.arm_preview();
                Ok(())
            }
            // The loop only needs to wake; the panel sees the indicator is due when it ticks.
            Event::PanelTick => Ok(()),
            Event::SettingsChanged => {
                self.on_settings_timer();
                Ok(())
            }
            Event::HookHealth => {
                while let Some(change) = self.keyboard_hook.as_ref().and_then(hook::Hook::take_health_change) {
                    match change {
                        Some(reason) => self.hook_failure(reason),
                        None => {
                            self.hook_failed = false;
                            self.notification.clear();
                            if self.panel.is_open() {
                                self.panel.set_info(format!("{} is available again.", self.hotkey));
                            }
                        }
                    }
                }
                Ok(())
            }
            Event::Notification(lparam) => {
                self.notification.handle(lparam);
                Ok(())
            }
            Event::NotificationExpired => {
                self.notification.expire();
                Ok(())
            }
            Event::LateFailure(text) => {
                self.balloon(text);
                Ok(())
            }
            Event::Save => {
                self.save();
                Ok(())
            }
            Event::Expire => {
                if self.history.expire(now_ms()) {
                    self.changed();
                }
                self.schedule_expiry();
                Ok(())
            }
            Event::Quit => return false,
        };
        if let Err(e) = result {
            log(&format!("error: {e}"));
        }
        true
    }
}

fn create_host() -> Result<HWND> {
    unsafe {
        let module = GetModuleHandleW(None)?;
        let wc =
            WNDCLASSW { lpfnWndProc: Some(host_proc), hInstance: module.into(), lpszClassName: HOST_CLASS, ..Default::default() };
        RegisterClassW(&wc);
        let host = CreateWindowExW(
            WS_EX_TOOLWINDOW,
            HOST_CLASS,
            w!("Stash"),
            WS_POPUP,
            0,
            0,
            0,
            0,
            None,
            None,
            Some(module.into()),
            None,
        )?;
        // The uiAccess resident is High integrity for an admin, so `stash open`, `stash quit`, and a second start
        // from a normal-rights process need these let through.
        sill::uiaccess::allow_messages(host, &[WM_OPEN, WM_CLOSE], log);
        Ok(host)
    }
}

/// The hook taps an unassigned key so Win doesn't open Start; it must not type into the search box.
fn dispatch(msg: &MSG) {
    unsafe {
        if !(msg.message == WM_KEYDOWN && msg.wParam.0 == usize::from(sill::hook::mask::MENU_MASK_KEY)) {
            // TranslateMessage returns whether a character was posted, not a failure status.
            let _ = TranslateMessage(msg);
        }
        DispatchMessageW(msg);
    }
}

/// Runs until Quit. `open_now` opens the panel as soon as the app is up.
pub fn run(open_now: bool, mut extension: Option<Box<dyn Extension>>) -> Result<()> {
    let dir = config::data_dir();
    // History loading/saving surfaces directory failures; logging itself stays best effort.
    let _ = fs::create_dir_all(&dir);
    preview_card::start_upkeep(log);
    paste_as::start(&dir);
    unsafe {
        let options = DispatcherQueueOptions {
            dwSize: size_of::<DispatcherQueueOptions>() as u32,
            threadType: DQTYPE_THREAD_CURRENT,
            apartmentType: DQTAT_COM_NONE,
        };
        let _queue = CreateDispatcherQueueController(options)?;
        let host = create_host()?;
        let config = config::load(extension.as_deref());
        let (hotkey, hotkey_problem) = (config.hotkey, config.hotkey_problem.clone());
        let started = Instant::now();
        let history = store::load(&dir, config.max_entries, config.key_minutes * 60 * 1000)
            .map_err(|e| windows::core::Error::new(windows::Win32::Foundation::E_FAIL, format!("Couldn't load history: {e}")))?;
        if history.recovered {
            log("History was damaged; loaded valid entries, disabled asset sweeping, and will back up before saving.");
        }
        let mut panel = Panel::new(host, dir.clone())?;
        panel.warm(&history);
        log(&format!("loaded {} entries and warmed the panel in {} ms", history.entries().len(), started.elapsed().as_millis()));
        if let Some(extension) = extension.as_mut() {
            let start = Start { settings: config.settings.as_ref(), data_dir: &dir, mailbox: Mailbox::new(host) };
            extension.start(start).map_err(|e| {
                windows::core::Error::new(windows::Win32::Foundation::E_FAIL, format!("Couldn't start the extension: {e}"))
            })?;
        }
        sill::update::start(sill::update::App { name: "Stash", enabled: more_menu::updates_on, log });
        let mut app = App {
            host,
            config,
            settings_watch: config::SettingsWatch::new(config::settings_path()),
            notification: notification::Notification::new(host),
            extension,
            dir,
            history,
            pending_images: 0,
            local_images: LocalImages::default(),
            history_pastes: HistoryPastes::default(),
            panel,
            preview_choice: None,
            finder: caret::Finder::start(),
            target: GetForegroundWindow(),
            anchor: RECT::default(),
            measuring: None,
            save_error: None,
            pending_notice: None,
            deck: preview_card::Deck::new(log),
            pacer: preview_card::Pacer::new(host, PREVIEW_TIMER),
            hook_failed: false,
            dismiss: None,
            surrogates: Surrogates::default(),
            hotkey: sill::hotkey::setting_label(hotkey.as_ref()),
            keyboard_hook: None,
            retry: None,
            copy_source: CopySource::at_start(),
            paste_as: None,
            paste_as_serial: 0,
            settle: reader::Settle::default(),
            reader: Reader::start(host, WM_COPY_READ)?,
            recycle: sill::recycle::Recycle::new(),
        };
        notification::set_host(host);
        app.save();
        AddClipboardFormatListener(host)?;
        if let Some(problem) = hotkey_problem {
            log(&problem);
            app.remember_failure(&problem);
        }
        match hotkey {
            Some(chord) => match hook::start(host, WM_OPEN, WM_HOOK_HEALTH, WM_PANEL_KEY, chord) {
                Ok(hook) => app.keyboard_hook = Some(hook),
                Err(error) => {
                    log(&format!("keyboard hook failed, so {} won't open Stash: {error}", app.hotkey));
                    let reason = sill::hotkey::hook_refused_notice(&app.hotkey, "Stash");
                    app.hook_failure(&reason);
                }
            },
            None => log("hotkey is none: only stash open opens the panel"),
        }
        app.arm_shortcuts_first_use();
        if open_now {
            push(Event::Open { pressed: hook::now_ticks() });
        }

        let mut msg = MSG::default();
        'outer: loop {
            while let Some(event) = next_event() {
                if !app.handle(event) {
                    break 'outer;
                }
                app.cancel_paste_as_if_hidden();
                app.sync_dismiss();
                app.free_kept_if_hidden();
            }
            if app.panel.is_visible() && (app.panel.is_moving() || app.panel.needs_draw()) {
                while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                    dispatch(&msg);
                }
                if let Err(e) = app.panel.tick(&app.history) {
                    log(&format!("draw failed: {e}"));
                    app.deck.drop_current();
                    app.panel.discard_failed_graphics();
                    app.free_kept_if_hidden();
                    app.remember_failure("Couldn't draw Stash. Open Stash again to retry.");
                }
                if app.pacer.frames() {
                    app.arm_preview();
                }
                if app.panel.is_moving() || app.pacer.frames() {
                    sill::motion::wait_for_refresh(); // right after the frame
                }
                continue;
            }
            if app.pacer.frames() {
                app.preview_frame(&mut msg);
                continue;
            }
            if app.panel.release_idle_graphics() {
                // A preview normally closes with the panel; release it on error/hide paths too, cutting a close short.
                app.deck.drop_current();
                app.deck.drop_closing_current();
                app.note_card_on_screen();
                // No working-set trim: see `sill::memory::trim_working_set` for why hook-holding apps skip it.
                log(&sill::memory::finish_idle_release());
            }
            if let Some(due) = app.panel.idle_due() {
                let wait = due.saturating_duration_since(Instant::now()).as_millis().max(1) as u32;
                SetTimer(Some(host), IDLE_TIMER, wait, None);
            } else {
                // There may be no idle timer after the one-shot fired.
                let _ = KillTimer(Some(host), IDLE_TIMER);
            }
            if let Some(due) = app.panel.bar_due() {
                let wait = due.saturating_duration_since(Instant::now()).as_millis().max(1) as u32;
                SetTimer(Some(host), PANEL_TIMER, wait, None);
            }
            if let Some((pressed, _)) = app.measuring.take_if(|_| app.panel.is_shown() && !app.panel.is_moving()) {
                log(&format!("Win+V to settled: {:.0} ms", ticks_to_ms(pressed, hook::now_ticks())));
            }
            app.recycle_turn();
            if !GetMessageW(&mut msg, None, 0, 0).as_bool() {
                break;
            }
            dispatch(&msg);
        }
        app.stop_extension();
        let _ = RemoveClipboardFormatListener(host);
        app.finish_local_images();
        app.save();
    }
    // After the card is gone: destroys a menu still fading out (Quit Stash, picked from More), waits for the PDF
    // render workers of closed previews, and frees the kept device.
    sill::dropdown::shutdown();
    preview_card::shutdown();
    Ok(())
}

#[cfg(test)]
mod tests;
