//! The running app: a hidden host window, the event queue, and the preview's life from Space to close.

use crate::{explorer::Locator, focus, hook, source::Source, tray};
use preview_card::{Card, CardInput, Deck, Subject, name_of, place};
use std::{
    cell::RefCell,
    collections::{BTreeMap, VecDeque},
    env,
    path::{Path, PathBuf},
    sync::atomic::{AtomicIsize, AtomicU32, Ordering},
    time::{Duration, Instant},
};
use windows::{
    Win32::{
        Foundation::{HWND, LPARAM, LRESULT, WPARAM},
        System::{
            LibraryLoader::GetModuleHandleW,
            WinRT::{CreateDispatcherQueueController, DQTAT_COM_NONE, DQTYPE_THREAD_CURRENT, DispatcherQueueOptions},
        },
        UI::{
            Accessibility::{HWINEVENTHOOK, SetWinEventHook, UnhookWinEvent},
            Input::KeyboardAndMouse::*,
            WindowsAndMessaging::*,
        },
    },
    core::{PCWSTR, Result, w},
};

// Private host message slots 1 and 4 carry hook input and hook startup failure, respectively.
pub const WM_HOOK: u32 = WM_APP + 1;
pub const WM_HOOK_FAILED: u32 = WM_APP + 4;
/// The hook claimed Enter in a file dialog's list during its preview (wParam is the dialog).
pub const WM_HOOK_ENTER: u32 = WM_APP + 5;
/// A key went through to a file dialog during its preview, so its selection may have moved.
pub const WM_HOOK_KEY: u32 = WM_APP + 6;
// WM_APP + 3 is tray::WM_TRAY.
/// The last card job running in the process ended (`preview_card::on_work_done`): a `peep view` run may quit.
const WM_WORK_DONE: u32 = WM_APP + 7;
mod arrows;
mod backlog;
mod card_actions;
mod card_config;
mod idle;
mod kept;
mod open_request;
mod selection;
mod sheet;

use card_config::card_config;
pub use open_request::COPYDATA_OPEN;
use open_request::copydata_path;
use selection::selection_for_preview;
pub const HOST_CLASS: PCWSTR = w!("PeepHost");
// The host owns one selection debounce timer, with this local ID.
const SELECTION_TIMER: usize = 1;
/// Explorer fires several selection events per move; one look after they settle is enough.
const SELECTION_SETTLE_MS: u32 = 30;
/// Over a file dialog the look follows keys, and a held arrow repeats about every 33 ms (the default 30 per
/// second); waiting more than two repeats makes one look per burst. Each key or event restarts the timer.
const DIALOG_SETTLE_MS: u32 = 80;
/// After a preview that played video closes, its GPU device stays this long so the next video opens faster; then
/// it goes, so an idle Peep holds no graphics device. (Other previews draw in software and keep nothing.)
const SPARE_GFX: Duration = Duration::from_secs(20);
/// This long after the last preview closes, Peep hands back the memory previews left in its heaps. It is past
/// `SPARE_GFX`, so the kept GPU device is gone by then and its memory is returned too.
const IDLE_RELEASE: Duration = Duration::from_secs(21);
/// How often the loop looks at the foreground window while a card is open (`App::poll_foreground`): well under the
/// ~200 ms at which a lagging hide reads as the card staying behind, and one cheap call per wake.
const FOREGROUND_POLL: Duration = Duration::from_millis(100);
/// Showing a card slower than this logs where the time went (opening the card, showing it, the focus hand-off). A
/// warm show takes 30 to 45 ms and a cold one on the GPU about 300 (docs/performance.md, Interaction latency).
const SLOW_SHOW: Duration = Duration::from_millis(500);

static HOST: AtomicIsize = AtomicIsize::new(0);
static LIST: AtomicIsize = AtomicIsize::new(0);
static TASKBAR_CREATED: AtomicU32 = AtomicU32::new(0);

pub enum Event {
    Space {
        window: HWND,
        list: HWND,
    },
    Escape,
    /// Enter in a file dialog's list while its preview is up; the dialog is the front window.
    Enter(HWND),
    /// Input from the card's window: keys and typed text when it has the keyboard, and the pointer.
    Card(CardInput),
    /// The same from a card kept on top, with its id (`preview_card::deck::input`, `kept.rs`).
    Kept(u64, CardInput),
    HookUnavailable,
    Foreground(HWND),
    SelectionChanged,
    /// Another process (`peep open <path>`) asked for a preview of this file.
    Open(PathBuf, Option<HWND>),
    /// The last card job ended (a Markup editor closed, its save landed).
    WorkDone,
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
    EVENTS.with(|q| backlog::pop(&mut q.borrow_mut()))
}

/// Appends a line to `%LOCALAPPDATA%\Peep\peep.log` (`sill::log`: stamped, rotating). Best effort. Unit tests
/// don't write it: they would fill the real user's log.
pub fn log(line: &str) {
    if cfg!(test) {
        return;
    }
    if let Some(path) = log_path() {
        sill::log::append(&path, line);
    }
}

/// The log file `log` appends to; None when `LOCALAPPDATA` isn't set.
pub fn log_path() -> Option<PathBuf> {
    env::var_os("LOCALAPPDATA").map(|dir| PathBuf::from(dir).join("Peep").join("peep.log"))
}

unsafe extern "system" fn host_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    match msg {
        WM_HOOK_FAILED => push(Event::HookUnavailable),
        WM_HOOK => {
            push(backlog::hook_event(wparam, lparam));
            backlog::take_waiting(hwnd);
        }
        WM_HOOK_ENTER => push(Event::Enter(HWND(wparam.0 as *mut _))),
        WM_HOOK_KEY => unsafe { restart_selection_timer(hwnd) },
        WM_WORK_DONE => push(Event::WorkDone),
        WM_TIMER if wparam.0 == SELECTION_TIMER => {
            unsafe {
                if let Err(error) = KillTimer(Some(hwnd), SELECTION_TIMER) {
                    log(&format!("selection timer: {error}"));
                }
            }
            push(Event::SelectionChanged);
        }
        WM_COPYDATA => {
            if let Some(path) = unsafe { copydata_path(lparam) } {
                let return_to = HWND(wparam.0 as *mut _);
                let return_to = unsafe { IsWindow(Some(return_to)) }.as_bool().then_some(return_to);
                push(Event::Open(path, return_to));
                // Sent messages run inside GetMessage; post once so the event queue gets a turn.
                unsafe {
                    if let Err(error) = PostMessageW(Some(hwnd), WM_NULL, WPARAM(0), LPARAM(0)) {
                        log(&format!("preview request: couldn't wake the event loop: {error}"));
                    }
                }
                return LRESULT(1);
            }
            return LRESULT(0);
        }
        WM_CLOSE => push(Event::Quit),
        WM_POWERBROADCAST if wparam.0 == PBT_APMRESUMEAUTOMATIC as usize => {
            preview_card::drop_spare();
            return LRESULT(1);
        }
        tray::WM_TRAY => tray::handle(hwnd, lparam),
        // Explorer restarted and forgot the icon.
        _ if msg == TASKBAR_CREATED.load(Ordering::Relaxed) && msg != 0 => {
            if let Err(error) = tray::add(hwnd) {
                log(&format!("tray: couldn't restore icon after Explorer restarted: {error}"));
            }
        }
        _ => return unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
    LRESULT(0)
}

unsafe extern "system" fn on_foreground(_: HWINEVENTHOOK, _: u32, hwnd: HWND, _: i32, _: i32, _: u32, _: u32) {
    push(Event::Foreground(hwnd));
}

/// Tells the host window, from a card job's worker, that the last job ended (`WM_WORK_DONE`).
fn post_work_done() {
    let host = HWND(HOST.load(Ordering::Relaxed) as *mut _);
    // SAFETY: no pointers cross threads; a host already gone just misses a wake it no longer needs.
    let _ = unsafe { PostMessageW(Some(host), WM_WORK_DONE, WPARAM(0), LPARAM(0)) };
}

/// Whether `hwnd` belongs to this process (an invalid window doesn't).
fn is_own_process_window(hwnd: HWND) -> bool {
    let mut pid = 0;
    // SAFETY: a plain query; a stale handle yields 0, which no process has.
    unsafe { GetWindowThreadProcessId(hwnd, Some(&mut pid)) };
    pid != 0 && pid == std::process::id()
}

/// (Re)starts the one-shot timer after which the selection is read again.
/// Safety: `host` must be Peep's host window, whose thread this runs on or posts to.
unsafe fn restart_selection_timer(host: HWND) {
    let settle = if hook::dialog_preview() { DIALOG_SETTLE_MS } else { SELECTION_SETTLE_MS };
    unsafe { SetTimer(Some(host), SELECTION_TIMER, settle, None) };
}

/// Focus and selection events from Explorer: the selection may have moved, so look once it settles.
unsafe extern "system" fn on_selection(_: HWINEVENTHOOK, _: u32, hwnd: HWND, _: i32, _: i32, _: u32, _: u32) {
    if hwnd.0 as isize == LIST.load(Ordering::Relaxed) {
        unsafe { restart_selection_timer(HWND(HOST.load(Ordering::Relaxed) as *mut _)) };
    }
}

/// What the open preview steps through.
struct Session {
    view: Option<Source>,
    return_to: Option<HWND>,
    items: Vec<PathBuf>,
    names: BTreeMap<PathBuf, String>,
    index: usize,
    /// Explorer dropped its selection because the previewed file went away; the card keeps showing it until the
    /// user selects something (`keeps_preview_without_selection`).
    subject_lost: bool,
    /// The card wrote a file of its own (Rotate, Markup, Convert, or an Undo): Explorer drops a replaced file from
    /// its selection, so the session selects the result again and keeps the card through empty selections until
    /// then (`Reselect`).
    reselect: Option<card_actions::Reselect>,
    /// The thumbnails of the files, loaded in the background for the index sheet and kept until the session ends or
    /// its kept card takes them (`sheet::preload`, `Session::thumbs`). None until a preview of several files starts.
    thumbs: Option<peep_viewer::SheetThumbs>,
}

impl Session {
    /// Explorer's selection went empty. Explorer clears it when the previewed file is deleted or moved away, and the
    /// design keeps the last content with a "Couldn't find this file" notice (the card's watcher) and reloads it if
    /// the file returns, so that subject stays, through later empty events too (the refresh when it returns), until
    /// the user selects something. Any other empty selection (a click on empty space) closes the preview, as a
    /// dialog's always does: its native file list owns the preview's lifetime.
    fn keeps_preview_without_selection(&mut self, in_dialog: bool) -> bool {
        // The card's own write emptied the selection; it is being put back (`Session::reselect`).
        if !in_dialog && self.reselect.as_ref().is_some_and(|reselect| Instant::now() < reselect.deadline) {
            return true;
        }
        self.subject_lost = !in_dialog && (self.subject_lost || !self.current().exists());
        self.subject_lost
    }

    fn return_window(&self) -> Option<HWND> {
        self.return_to.or_else(|| self.view.as_ref().map(Source::window))
    }

    /// The source is a file dialog, which keeps the keyboard for the whole preview.
    fn in_dialog(&self) -> bool {
        self.view.as_ref().is_some_and(Source::is_dialog)
    }

    /// Gives the keyboard back to the source window, unless it never left: a dialog keeps it for the whole
    /// preview, and a request to focus the dialog window itself would only disturb the focus inside it.
    fn return_focus(&self) {
        if !self.in_dialog()
            && let Some(window) = self.return_window()
        {
            focus::bring_to_front(window);
        }
    }

    fn subject(&self) -> Subject {
        sheet::file_subject(&self.items, &self.names, self.index)
    }

    fn current(&self) -> &Path {
        &self.items[self.index]
    }
}

struct App {
    host: HWND,
    /// The card on the preview session's file (`Deck::current`), the cards kept on top, each with its own input id
    /// (`kept.rs`), and every card playing its close motion.
    deck: Deck<()>,
    session: Option<Session>,
    /// When to run the idle release (`IDLE_RELEASE` after the last card went); `None` while a card is open or once
    /// the release has run.
    idle_release: Option<Instant>,
    /// A card has been open since the last idle release, so there is something to release.
    used_since_release: bool,
    locator: Option<Locator>,
    selection_hook: Option<HWINEVENTHOOK>,
    view_cache: Option<Source>,
    /// `peep view <file>` quits when its preview closes.
    quit_after_close: bool,
    copy_epoch: u64,
    copy_pending: bool,
    copy_tx: std::sync::mpsc::Sender<(u64, Result<()>)>,
    copy_rx: std::sync::mpsc::Receiver<(u64, Result<()>)>,
    /// The foreground window the last `poll_foreground` saw.
    foreground_seen: HWND,
    /// The card showed without the keyboard and asks once more (`focus::Retry`).
    focus_retry: focus::Retry,
    /// The current card's index sheet: its button's cells, and the sheet's while it shows (`app/sheet.rs`).
    links: sheet::SheetLinks,
    /// The files of each kept card that came from a selection of several, by its id, so its sheet keeps working.
    kept_sets: std::collections::HashMap<u64, sheet::KeptSet>,
    recycle: sill::recycle::Recycle,
    /// An arrow moved Explorer's selection and the card hasn't followed it yet: the next look at the selection
    /// answers that arrow's step measure, or cancels it if nothing changed (`selection.rs`).
    arrow_pending: bool,
    /// The folder-view index an arrow is stepping the card to, set while the card steps and before Explorer's
    /// selection moves there, so `read_ahead` reads the neighbors around it rather than around Explorer's focus.
    arrow_target: Option<i32>,
}

fn ctrl_held() -> bool {
    unsafe { GetKeyState(i32::from(VK_CONTROL.0)) < 0 }
}

impl App {
    fn locator(&mut self) -> Option<&Locator> {
        if self.locator.is_none() {
            self.locator = Locator::new().ok();
        }
        self.locator.as_ref()
    }

    fn item_rect(&mut self) -> Option<windows::Win32::Foundation::RECT> {
        let list = self.session.as_ref()?.view.as_ref()?.list();
        self.locator()?.selected_item(list)
    }

    /// Opens the preview for the front Explorer window or file dialog, `list` being its focused file list.
    fn open_from_list(&mut self, window: HWND, list: HWND) -> Result<()> {
        let pressed = hook::take_pressed().unwrap_or_else(Instant::now);
        // The focus may have moved between the hook's lookup and now; check again before acting.
        if hook::file_list() != Some((window, list)) {
            log("space: the focus left the file list before the preview could open; Space goes back to it");
            hook::replay(VK_SPACE);
            return Ok(());
        }
        let cached = self.view_cache.as_ref().filter(|view| view.window() == window && view.list() == list).cloned();
        let found = match cached {
            Some(view) => Ok(view),
            None => Source::find(window, list),
        };
        let view = match found {
            Ok(view) => view,
            Err(e) => {
                self.view_cache = None;
                log(&format!("no folder view for this window: {e}"));
                hook::replay(VK_SPACE);
                return Ok(());
            }
        };
        let selection = view.selection();
        if let Err(e) = &selection {
            log(&format!("selection: {e}"));
        }
        let Some((selection, index)) = selection_for_preview(selection, || hook::replay(VK_SPACE)) else {
            self.view_cache = None;
            return Ok(());
        };
        self.view_cache = view.reusable().then(|| view.clone());
        let via = view.via();
        let found = Instant::now();
        LIST.store(list.0 as isize, Ordering::Relaxed);
        self.session = Some(Session {
            view: Some(view),
            return_to: None,
            items: selection.items,
            names: selection.names,
            index,
            subject_lost: false,
            reselect: None,
            thumbs: None,
        });
        let from = self.item_rect();
        let located = Instant::now();
        if let Err(error) = self.show(Some(window), from) {
            if let Some(session) = self.session.as_ref() {
                session.return_focus();
            }
            self.hide();
            hook::replay(VK_SPACE);
            self.preview_failed();
            return Err(error);
        }
        let shown = Instant::now();
        // The open's latency line (key to first frame, `timed::OPEN`) adds `shown_ms`: the card shown and asked to take
        // the keyboard (a `focus:` log line says when it couldn't). What follows it is the wait for the content's first
        // frame (a picture still decoding).
        sill::latency::mark(preview_card::timed::OPEN, "shown");
        let ms = |a: Instant, b: Instant| (b - a).as_secs_f64() * 1000.0;
        log(&format!(
            "open {} via {via} from {}: {:.0} ms (selection {:.0}, icon {:.0}, card {:.0})",
            self.session.as_ref().map(|s| name_of(s.current())).unwrap_or_default(),
            from.map_or("none".into(), |r| format!("{},{} {}x{}", r.left, r.top, r.right - r.left, r.bottom - r.top)),
            ms(pressed, shown),
            ms(pressed, found),
            ms(found, located),
            ms(located, shown),
        ));
        let pid = {
            let mut pid = 0;
            unsafe { GetWindowThreadProcessId(window, Some(&mut pid)) };
            pid
        };
        self.read_ahead();
        self.selection_hook = Some(unsafe {
            SetWinEventHook(
                EVENT_OBJECT_FOCUS,
                EVENT_OBJECT_SELECTIONWITHIN,
                None,
                Some(on_selection),
                pid,
                0,
                WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS,
            )
        });
        Ok(())
    }

    fn show(&mut self, near: Option<HWND>, from: Option<windows::Win32::Foundation::RECT>) -> Result<()> {
        let Some(session) = self.session.as_mut() else { return Ok(()) };
        let activates = !session.in_dialog();
        let path = session.current().to_path_buf();
        let subject = Subject { index: sheet::index_button(session, &self.links), ..session.subject() };
        // Beside the most recent kept card, so the two can be compared (`place::free_beside`).
        let monitor = place::Monitor::near(near);
        let layout = match self.deck.last_kept_rect() {
            Some(kept) => place::free_beside(monitor, kept),
            None => place::free(monitor),
        };
        // Before the card opens, so the thumbnails load while it does.
        sheet::preload(session, &layout);
        let started = Instant::now();
        let mut card = Card::open(card_config(activates), layout, subject, (), |gfx| peep_viewer::open(gfx, &path))?;
        if let Some(owner) = session.return_to {
            card.set_owner(owner)?;
        }
        card.grow_from(from);
        let opened = Instant::now();
        card.show()?;
        let shown = Instant::now();
        let has_keyboard = !activates || focus::bring_to_front(card.hwnd());
        if started.elapsed() >= SLOW_SHOW {
            let ms = |a: Instant, b: Instant| (b - a).as_millis();
            log(&format!(
                "show: open {} ms, show {} ms, focus {} ms",
                ms(started, opened),
                ms(opened, shown),
                ms(shown, Instant::now())
            ));
        }
        self.foreground_seen = unsafe { GetForegroundWindow() };
        self.focus_retry = focus::Retry::after_show(has_keyboard, self.foreground_seen);
        self.deck.set_current(card);
        hook::set_showing(true, self.in_dialog());
        Ok(())
    }

    /// `EVENT_SYSTEM_FOREGROUND` doesn't always come when the user leaves the card: on a desktop PC (2026-11-15) a switch
    /// from the card back to another app raised no event, in Peep or in a separate observer process, although
    /// `GetForegroundWindow` had moved (a focus probe). So while a card is open the loop also looks at
    /// the foreground window and treats a change like the event. Returns when to look again.
    fn poll_foreground(&mut self) -> Option<Instant> {
        let card = self.deck.current()?.hwnd();
        self.focus_retry.run(card);
        let front = unsafe { GetForegroundWindow() };
        if front != self.foreground_seen {
            self.foreground_seen = front;
            self.handle(Event::Foreground(front));
        }
        self.deck.has_current().then(|| Instant::now() + FOREGROUND_POLL)
    }

    /// The preview is of a file dialog's selection: the card never takes the keyboard there.
    fn in_dialog(&self) -> bool {
        self.session.as_ref().is_some_and(Session::in_dialog)
    }

    /// Closes the preview the user dismissed (Space, Esc) and hands the keyboard straight back to the
    /// source window it came from. Without this, Windows picks the next window in z-order when the
    /// card is destroyed at the end of the motion, and that is sometimes another app.
    fn dismiss(&mut self) {
        if self.deck.has_current()
            && let Some(session) = self.session.as_ref()
        {
            session.return_focus();
        }
        self.close();
    }

    /// Closes with the shrinking motion, toward the selected item's icon.
    fn close(&mut self) {
        let to = self.item_rect();
        let in_dialog = self.in_dialog();
        self.deck.retire_current(to);
        self.end_session();
        self.use_ended(in_dialog);
    }

    /// Hides at once: another app came to the front, or a new preview replaces this one.
    fn hide(&mut self) {
        self.deck.drop_current();
        self.end_session();
    }

    /// A preview the person closed, or left for another app: the end of a use, which can bring the first-use
    /// shortcut card (`sill::shortcuts::used`). Not from a file dialog, which still has the keyboard: the card
    /// would take the Esc meant for it.
    fn use_ended(&self, in_dialog: bool) {
        if !in_dialog {
            sill::shortcuts::used();
        }
    }

    fn end_session(&mut self) {
        self.copy_epoch = self.copy_epoch.wrapping_add(1);
        hook::set_showing(false, false);
        self.session = None;
        self.links = sheet::SheetLinks::default();
        self.arrow_pending = false;
        LIST.store(0, Ordering::Relaxed);
        if let Some(h) = self.selection_hook.take()
            && !unsafe { UnhookWinEvent(h) }.as_bool()
        {
            log("selection hook: couldn't unhook during preview close");
        }
        self.quit_if_done();
    }

    /// A `peep view` run ends with its last card (the current one and every kept one, `kept.rs`), once no card job
    /// is still running: a Markup editor outlives its card, and its save must land (`Event::WorkDone` looks again).
    pub(super) fn quit_if_done(&self) {
        if self.quit_after_close && !self.deck.has_current() && !self.deck.has_kept() && !preview_card::work_running() {
            push(Event::Quit);
        }
    }

    fn open_current(&mut self) {
        let Some(session) = self.session.as_ref() else { return };
        let path = session.current().to_path_buf();
        let opened = match session.view.as_ref() {
            Some(source) => source.open(&path),
            None => crate::explorer::open_from_desktop(&path),
        };
        match opened {
            Ok(()) => self.close(),
            Err(e) => {
                log(&format!("open {}: {e}", path.display()));
                self.notice("Couldn't open");
            }
        }
    }

    fn preview_failed(&self) {
        if self.quit_after_close {
            // Standalone previews have no tray icon, and a broken renderer cannot draw an inline notice.
            sill::message::show("Peep", "Couldn't show this preview", sill::message::Icon::Warning);
        } else {
            tray::notify(self.host, "Couldn't show this preview");
        }
    }

    fn notice(&mut self, text: &str) {
        if let Some(card) = self.deck.current_mut()
            && let Err(error) = card.set_notice(text)
        {
            log(&format!("notice: {error}"));
        }
    }

    /// Returns false to quit.
    fn handle(&mut self, event: Event) -> bool {
        let result = match event {
            Event::Space { window, list } => {
                if self.deck.has_current() {
                    // Space closed the card: no frame to time.
                    sill::latency::cancel(preview_card::timed::OPEN);
                    self.dismiss();
                    Ok(())
                } else {
                    self.open_from_list(window, list)
                }
            }
            Event::Enter(window) => {
                let ours = self.deck.has_current()
                    && self.session.as_ref().and_then(|s| s.view.as_ref()).is_some_and(|v| v.is_dialog() && v.window() == window);
                if ours {
                    self.open_current();
                } else {
                    // The preview went away before this arrived; the dialog gets the key it would have had.
                    hook::replay(VK_RETURN);
                }
                Ok(())
            }
            Event::Escape => {
                if hook::file_list().is_some() {
                    self.dismiss();
                } else {
                    hook::replay(VK_ESCAPE);
                }
                Ok(())
            }
            // The deck routes both: the card's strip, find box, and editor first, then Peep's keys
            // (`DeckHost::key`, `kept.rs`), then the shared map; the sheet then does what its grid asked for.
            Event::Card(input) => {
                preview_card::deck::input(self, preview_card::Slot::Current, input);
                self.follow_sheet()
            }
            Event::Kept(id, input) => {
                preview_card::deck::input(self, preview_card::Slot::Kept(id), input);
                self.follow_kept_sheet(id)
            }
            Event::HookUnavailable => {
                tray::unavailable(self.host);
                Ok(())
            }
            Event::Foreground(reported) => {
                // The event can name a child window (a file dialog's list did); compare top-level windows.
                let root = unsafe { GetAncestor(reported, GA_ROOT) };
                let hwnd = if root.is_invalid() { reported } else { root };
                // A window of Peep's own process (the markup editor a card opened) counts as ours too.
                let ours =
                    self.deck.current().is_some_and(|c| c.hwnd() == hwnd) || self.deck.owns(hwnd) || is_own_process_window(hwnd);
                let source = self.session.as_ref().and_then(|s| s.view.as_ref()).is_some_and(|v| v.window() == hwnd);
                if !ours && !hwnd.is_invalid() && self.view_cache.as_ref().is_some_and(|view| view.window() != hwnd) {
                    self.view_cache = None;
                }
                if self.deck.has_current() && !ours && !source && !hwnd.is_invalid() {
                    log(&format!("hidden: {} came to the front", hook::class_of(hwnd)));
                    let in_dialog = self.in_dialog();
                    self.hide();
                    self.use_ended(in_dialog);
                }
                Ok(())
            }
            Event::SelectionChanged => self.follow_selection(),
            Event::Open(path, return_to) => {
                self.hide();
                self.session = Some(Session {
                    view: None,
                    return_to,
                    items: vec![path],
                    names: BTreeMap::new(),
                    index: 0,
                    subject_lost: false,
                    reselect: None,
                    thumbs: None,
                });
                match self.show(return_to, None) {
                    Ok(()) => Ok(()),
                    Err(error) => {
                        self.hide();
                        self.preview_failed();
                        Err(error)
                    }
                }
            }
            Event::WorkDone => {
                self.quit_if_done();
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
        CreateWindowExW(WS_EX_TOOLWINDOW, HOST_CLASS, w!("Peep"), WS_POPUP, 0, 0, 0, 0, None, None, Some(module.into()), None)
            .inspect(|&host| sill::uiaccess::allow_messages(host, &[WM_COPYDATA, WM_CLOSE], log))
    }
}

/// Runs until Quit. With `preview`, shows that file at once (no Explorer) and quits when it closes.
/// Runs Peep: the resident app when `preview` is empty, or a standalone preview of those files, stepping through
/// them like a multi-file selection, that exits when its card closes.
pub fn run(preview: Vec<PathBuf>, return_to: Option<HWND>) -> Result<()> {
    sill::latency::init(log);
    preview_card::start_upkeep(log);
    peep_viewer::sweep_stale_aliases();
    peep_viewer::warm_up();
    unsafe {
        let options = DispatcherQueueOptions {
            dwSize: size_of::<DispatcherQueueOptions>() as u32,
            threadType: DQTYPE_THREAD_CURRENT,
            apartmentType: DQTAT_COM_NONE,
        };
        let _queue = CreateDispatcherQueueController(options)?;
        let host = create_host()?;
        // The first ShowWindow in a process takes the launcher's show command instead of its own (a
        // scheduled task or a hidden start would hide the first preview), so spend it on the host.
        // ShowWindow returns the prior visibility state, which is intentionally unused.
        let _ = ShowWindow(host, SW_HIDE);
        HOST.store(host.0 as isize, Ordering::Relaxed);
        preview_card::on_work_done(post_work_done);
        let (copy_tx, copy_rx) = std::sync::mpsc::channel();
        let mut app = App {
            host,
            deck: Deck::new(log),
            session: None,
            idle_release: None,
            used_since_release: false,
            locator: None,
            selection_hook: None,
            arrow_pending: false,
            arrow_target: None,
            view_cache: None,
            quit_after_close: !preview.is_empty(),
            copy_tx,
            copy_rx,
            copy_epoch: 0,
            copy_pending: false,
            foreground_seen: HWND::default(),
            focus_retry: focus::Retry::default(),
            links: sheet::SheetLinks::default(),
            kept_sets: std::collections::HashMap::new(),
            recycle: sill::recycle::Recycle::new(),
        };
        let _foreground = SetWinEventHook(
            EVENT_SYSTEM_FOREGROUND,
            EVENT_SYSTEM_FOREGROUND,
            None,
            Some(on_foreground),
            0,
            0,
            WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS,
        );
        if !preview.is_empty() {
            app.session = Some(Session {
                view: None,
                return_to,
                items: preview,
                names: BTreeMap::new(),
                index: 0,
                subject_lost: false,
                reselect: None,
                thumbs: None,
            });
            if let Err(error) = app.show(return_to, None) {
                app.preview_failed();
                return Err(error);
            }
        } else {
            let taskbar_created = RegisterWindowMessageW(w!("TaskbarCreated"));
            TASKBAR_CREATED.store(taskbar_created, Ordering::Relaxed);
            // UIPI drops Explorer's TaskbarCreated for this High (uiAccess) window unless it's let through.
            sill::uiaccess::allow_messages(host, &[taskbar_created], log);
            hook::start(host, WM_HOOK);
            // Right after an Explorer restart the taskbar may not exist yet; TaskbarCreated adds the icon later.
            if let Err(error) = tray::add(host) {
                log(&format!("tray registration failed, waiting for the taskbar: {error}"));
            }
            crate::shortcuts::arm_first_use();
            sill::update::start(sill::update::App { name: "Peep", enabled: crate::tray::updates_on, log });
        }

        let mut msg = MSG::default();
        'outer: loop {
            app.finish_copy();
            while let Some(event) = next_event() {
                if !app.handle(event) {
                    break 'outer;
                }
            }
            let now = Instant::now();
            // The deck runs the current card's turn and every kept card's, drops the cards whose close motion has
            // ended, and wakes for the next to end.
            let tick = app.deck.tick();
            if tick.current_failed {
                app.hide();
                app.preview_failed();
            }
            app.follow_renames();
            app.follow_written();
            if tick.dropped {
                app.quit_if_done();
            }
            let mut next = [tick.next, app.poll_foreground()].into_iter().flatten().min();
            // Dropping the spare frees its commit; it expires with a card open too, since a software card never takes
            // it and a stale deadline would zero every wait. No working-set trim: see `sill::memory::trim_working_set`.
            preview_card::drop_expired_spare(now);
            let idle = app.idle_turn(now);
            next = next.into_iter().chain(preview_card::spare_expiry()).chain(idle).min();
            let wait = next.map(|t| t.saturating_duration_since(Instant::now()));
            match wait {
                // A frame due now is moving content's next frame: wait for the display's refresh, then tick.
                Some(_) if preview_card::frame_due(next) => sill::motion::wait_for_refresh(),
                Some(d) => {
                    MsgWaitForMultipleObjects(None, false, d.as_millis() as u32, QS_ALLINPUT);
                }
                None => {
                    if !GetMessageW(&mut msg, None, 0, 0).as_bool() {
                        break;
                    }
                    // TranslateMessage is false for messages that do not produce a character; dispatch still applies.
                    let _ = TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
            }
            while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                if msg.message == WM_QUIT {
                    break 'outer;
                }
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
        if app.quit_after_close {
            // Let the close motion finish before the window goes.
            if let Some(done) = app.deck.closed_by() {
                std::thread::sleep(done.saturating_duration_since(Instant::now()));
            }
        } else {
            tray::remove(host);
        }
    }
    // Release the kept graphics device now: left to the thread-local destructors, it was released during
    // ExitProcess, where DXGI raised an exception and every quit ended in a crash report. This also waits for
    // the PDF render workers of closed previews. A card menu still fading out goes first, for the same reason
    // (`sill::dropdown::shutdown`).
    sill::dropdown::shutdown();
    preview_card::shutdown();
    Ok(())
}

#[cfg(test)]
mod tests;
