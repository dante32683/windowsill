//! The UI-thread composition root. Worker callbacks only enqueue controller messages.
use super::{
    activate,
    away_input::AwayInput,
    cards::{self, Host},
    icons::{self, Catalog},
    listener::{self, Event, Source},
    native::RegistryStore,
    paths::{self, log},
    quiet::{self, Capture, Presence, Resume},
    registry, surface,
    tray::{self, Tray},
    watcher::Watcher,
};
use banners::{
    engine::{BannerEngine, Card, EngineOptions, hold_tray},
    lease::{BannerLease, JsonLeaseJournal},
    notices::{self, GroupKey, Notice},
    rules::{AppMode, AppRule, RuleBook, SeenApp, SeenApps},
    settings::{self, AppSettings},
    themes::{self, ResolvedTheme, ThemeSpec, ThemeStore},
};
use std::{
    cell::{Cell, RefCell},
    collections::{BTreeMap, VecDeque},
    fs,
    sync::mpsc,
};
use windows::{
    System::DispatcherQueueController,
    Win32::{
        Foundation::{HWND, LPARAM, LRESULT, WPARAM},
        System::{
            LibraryLoader::GetModuleHandleW,
            WinRT::{
                CreateDispatcherQueueController, DQTAT_COM_STA, DQTYPE_THREAD_CURRENT,
                DispatcherQueueOptions,
            },
        },
        UI::{Shell::NIN_BALLOONUSERCLICK, WindowsAndMessaging::*},
    },
    core::{Result, w},
};
mod config;
mod presentation;
mod source;
mod timers;
mod tray_commands;
use config::{apply_startup, engine_options, load_seen, save_seen, theme_failure};

const TIMER: usize = 1; // Private ID: the controller owns exactly one Win32 wake timer.
// Match the source SettingsStore/ThemeStore watcher debounce.
const RELOAD_DEBOUNCE_MS: i64 = 200;
/// The notice a refused Quit shows (`App::quit`): what happened, then what to do.
const QUIT_REFUSED_TITLE: &str = "Banners is still running";
const QUIT_REFUSED_TEXT: &str =
    "Couldn't restore your apps' notification settings. Try Quit again.";
use super::messages::controller::{
    ACTIONS, AWAY_INPUT, FRAME, HOVER, PRESENCE, PUMP, RESUMED, WATCH,
};
pub const CONTROLLER_CLASS: &windows::core::PCWSTR = &w!("DanteMartin.Banners.Controller");
thread_local! {
    // Only the controller's UI thread reads this state. Worker callbacks post messages.
    static APP: RefCell<Option<App>> = const { RefCell::new(None) };
    // Native menu tracking can reenter window_proc; queue messages until the current
    // App borrow ends, then drain them on this same thread.
    static QUEUE: RefCell<VecDeque<(u32, WPARAM, LPARAM)>> = const { RefCell::new(VecDeque::new()) };
    static DISPATCHING: Cell<bool> = const { Cell::new(false) };
    // App-level routing guard; tray::MENU_OPEN separately tracks native menu lifetime.
    static MENU_OPEN: Cell<bool> = const { Cell::new(false) };
    // Set at WM_ENDSESSION: from then on nothing may silence an app again.
    static SESSION_ENDED: Cell<bool> = const { Cell::new(false) };
}

/// Gives Windows' own banners back to every app the recovery journal lists, without the running `App`.
pub fn restore_journaled(when: &str) {
    let restored = BannerLease::restore(&mut RegistryStore, &mut journal());
    log(&match restored {
        Ok(()) => format!("native notifications restored {when}"),
        Err(error) => format!("restore native notifications {when}: {error}"),
    });
}
fn journal() -> JsonLeaseJournal {
    JsonLeaseJournal::new(paths::data().join("leases.json"))
}

pub fn run() -> Result<()> {
    paths::initialize().map_err(|e| {
        windows::core::Error::new(windows::Win32::Foundation::E_FAIL, e.to_string())
    })?;
    // sill's own lines (its menus' and tooltips' late commits, the priority mode) go to Banners' log.
    sill::log::set_app_log(log);
    log("start");
    let _dispatcher: DispatcherQueueController = unsafe {
        CreateDispatcherQueueController(DispatcherQueueOptions {
            dwSize: std::mem::size_of::<DispatcherQueueOptions>() as u32,
            threadType: DQTYPE_THREAD_CURRENT,
            apartmentType: DQTAT_COM_STA,
        })?
    };
    let instance = unsafe { GetModuleHandleW(None)? };
    let class = WNDCLASSW {
        lpfnWndProc: Some(window_proc),
        hInstance: instance.into(),
        lpszClassName: *CONTROLLER_CLASS,
        ..Default::default()
    };
    unsafe {
        RegisterClassW(&class);
    }
    DISPATCHING.with(|busy| busy.set(true));
    let hwnd = unsafe {
        CreateWindowExW(
            WINDOW_EX_STYLE::default(),
            *CONTROLLER_CLASS,
            w!("Banners"),
            WS_OVERLAPPED,
            0,
            0,
            0,
            0,
            None,
            None,
            Some(instance.into()),
            None,
        )?
    };
    let app = App::new(hwnd)?;
    APP.with(|state| *state.borrow_mut() = Some(app));
    DISPATCHING.with(|busy| busy.set(false));
    unsafe {
        PostMessageW(Some(hwnd), PUMP, WPARAM(0), LPARAM(0))?;
    }
    let mut message = MSG::default();
    unsafe {
        loop {
            let result = GetMessageW(&mut message, None, 0, 0);
            if result.0 == 0 {
                break;
            }
            if result.0 < 0 {
                return Err(windows::core::Error::from_thread());
            }
            // Returns whether a character message was produced, not an error.
            let _ = TranslateMessage(&message);
            DispatchMessageW(&message);
        }
    }
    APP.with(|state| state.borrow_mut().take());
    Ok(())
}
unsafe extern "system" fn window_proc(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    // Handled here and from the journal on disk, not through the queue: Windows may end the process as soon as this
    // returns, and an open menu holds the queue and the App.
    if message == WM_ENDSESSION && wparam.0 != 0 {
        SESSION_ENDED.with(|ended| ended.set(true));
        restore_journaled("at sign-out");
        return LRESULT(0);
    }
    if message == tray::MESSAGE && MENU_OPEN.with(Cell::get) {
        if is_tray_open_event(lparam) {
            Tray::close_if_open();
        }
        return LRESULT(0);
    }
    if message == WM_CLOSE && MENU_OPEN.with(Cell::get) {
        unsafe {
            // Fails only when no menu is tracking, which is the state we want.
            let _ = EndMenu();
        }
    }
    if matches!(
        message,
        PUMP | WM_TIMER
            | WM_CLOSE
            | WM_DISPLAYCHANGE
            | WM_SETTINGCHANGE
            | WM_THEMECHANGED
            | WM_DWMCOLORIZATIONCOLORCHANGED
            | ACTIONS
            | FRAME
            | HOVER
            | PRESENCE
            | AWAY_INPUT
            | WATCH
            | RESUMED
            | listener::MESSAGE
            | icons::READY_MESSAGE
    ) || message == tray::MESSAGE
        || message == Tray::taskbar_created_message()
    {
        QUEUE.with(|queue| queue.borrow_mut().push_back((message, wparam, lparam)));
        if DISPATCHING.with(|busy| busy.replace(true)) {
            return LRESULT(0);
        }
        while let Some((message, wparam, lparam)) =
            QUEUE.with(|queue| queue.borrow_mut().pop_front())
        {
            APP.with(|state| {
                if let Some(app) = state.borrow_mut().as_mut()
                    && let Err(e) = app.message(message, wparam, lparam)
                {
                    log(&format!("controller message {message}: {e}"));
                    app.schedule(paths::now());
                }
            });
        }
        DISPATCHING.with(|busy| busy.set(false));
        return LRESULT(0);
    }
    unsafe { DefWindowProcW(hwnd, message, wparam, lparam) }
}
struct PendingActivation {
    card: Card,
    rule: Option<AppRule>,
    at: i64,
}
// Coalesce discovery timestamp writes for at most one minute; a crash loses only this freshness window.
const SEEN_SAVE_DELAY_MS: i64 = 60_000;

struct App {
    hwnd: HWND,
    settings: AppSettings,
    settings_content: Option<String>,
    rules: RuleBook,
    engine: BannerEngine,
    themes: ThemeStore,
    theme: ResolvedTheme,
    host: Host,
    catalog: Catalog,
    tray: Tray,
    source: Option<Source>,
    events: mpsc::Receiver<Event>,
    sender: mpsc::Sender<Event>,
    source_ready: bool,
    source_failed: bool,
    lease: Option<BannerLease>,
    journal: JsonLeaseJournal,
    native: RegistryStore,
    _watchers: Vec<Watcher>,
    presence: Presence,
    _resume: Resume,
    _accent: surface::AccentSource,
    capture: Capture,
    quiet: bool,
    quiet_reason: Option<String>,
    /// Quiet holds only apps that aren't allowed important notifications
    /// (`banners::rules::quiet_lets_important`); their cards show and tick as usual.
    quiet_lets_important: bool,
    settings_problem: Option<String>,
    settings_save_problem: Option<String>,
    startup_problem: Option<String>,
    theme_problem: Option<String>,
    source_problem: Option<String>,
    action_problem: Option<String>,
    presentation_problem: Option<String>,
    native_lease_problem: Option<String>,
    /// When to retry a reconcile that failed (`source.rs`, `reconcile_native`); None after one succeeds.
    native_retry: Option<banners::lease::Retry>,
    shown_version: Option<u64>,
    reload_at: Option<i64>,
    seen_save_at: Option<i64>,
    privacy_at: i64,
    pending_activation: Vec<PendingActivation>,
    quitting: bool,
    /// The away hooks' thread while the user is away (`away_input.rs`, `timers.rs` `track_away_input`).
    away_input: Option<AwayInput>,
    /// The tick of the latest input the away hooks reported, kept until `GetLastInputInfo` catches up with it or it
    /// is older than the shortest away threshold. Idle counts from the newer of it and `GetLastInputInfo`, and an
    /// expired tick is dropped first (`quiet::InputSnapshot::idle_seconds`).
    away_input_tick: Option<u32>,
    /// The away hooks couldn't be installed this away period (logged once); the away privacy check stands in.
    away_input_failed: bool,
    idle_since: Option<i64>,
    trimmed: bool,
    timer_failed: bool,
}
impl App {
    fn new(hwnd: HWND) -> Result<Self> {
        let now = paths::now();
        let settings_path = paths::data().join("settings.json");
        let (mut settings, settings_problem) = match settings::load(&settings_path) {
            Ok(s) => (s, None),
            Err(e) => {
                log(&format!(
                    "settings unreadable; using defaults and preserving the file: {e}"
                ));
                (
                    AppSettings::default(),
                    Some("Couldn't load settings, so the defaults are in use".into()),
                )
            }
        };
        let mut settings_content = if settings_problem.is_none() {
            fs::read_to_string(&settings_path).ok()
        } else {
            None
        };
        // Rules and seen apps saved while Edge toasts were keyed by their first line (often the sender) move to
        // their site (`rekey_edge_sites`, `fold_edge_senders`).
        let moved = settings.rekey_edge_sites();
        moved.iter().for_each(|note| log(note));
        if !moved.is_empty() && settings_problem.is_none() {
            match settings::save(&settings_path, &settings) {
                Ok(content) => settings_content = Some(content),
                Err(e) => log(&format!("save settings after moving Edge rules: {e}")),
            }
        }
        let mut seen = load_seen();
        seen.prune(now);
        let folded = seen.fold_edge_senders();
        folded.iter().for_each(|note| log(note));
        if !folded.is_empty() {
            save_seen(&seen, now);
        }
        let rules = RuleBook::with_seen(settings.clone(), seen);
        let engine = BannerEngine::new(engine_options(&settings));
        let presets = std::env::current_exe()
            .ok()
            .and_then(|p| p.parent().map(|p| p.join("themes")))
            .unwrap_or_else(|| "themes".into());
        let themes = ThemeStore::new(vec![presets.clone(), paths::data().join("themes")]);
        let palette = surface::accents().unwrap_or_default();
        let (theme, theme_problem) = match themes.try_resolve(&settings.theme, &palette) {
            Ok(theme) => (theme, None),
            Err(e) => {
                log(&format!("theme: {e}"));
                (
                    themes::resolve("built-in", &ThemeSpec::default(), &palette)
                        .expect("built-in theme valid"),
                    Some(theme_failure(&e, true)),
                )
            }
        };
        let host = Host::new(hwnd, &theme, &settings.placement, settings.max_cards)?;
        let catalog = Catalog::new(hwnd);
        let tray = Tray::new(hwnd)?;
        let mut journal = journal();
        let (lease, native_lease_problem) = match BannerLease::load(&mut journal) {
            Ok(lease) => (Some(lease), None),
            Err(e) => {
                log(&format!(
                    "lease journal unavailable; native settings remain untouched: {e}"
                ));
                (None, Some("Couldn't read which apps' Windows banners are off, so Banners left Windows' settings alone".into()))
            }
        };
        let startup_problem = apply_startup(settings.start_at_sign_in);
        sill::update::start(sill::update::App {
            name: "Banners",
            enabled: updates_on,
            log,
        });
        let mut watchers = vec![];
        for path in [paths::data().clone(), presets] {
            if path.is_dir() {
                match Watcher::settings(&path, hwnd) {
                    Ok(w) => watchers.push(w),
                    Err(e) => log(&format!("watch {}: {e}", path.display())),
                }
            }
        }
        let mut presence = Presence::new(hwnd);
        if let Err(e) = presence.start() {
            log(&format!("presence sensor unavailable: {e}"));
        }
        let (sender, events) = mpsc::channel();
        let resume = Resume::new(hwnd);
        let accent = surface::AccentSource::new(hwnd)?;
        let mut app = Self {
            hwnd,
            settings,
            settings_content,
            rules,
            engine,
            themes,
            theme,
            host,
            catalog,
            tray,
            source: None,
            events,
            sender,
            source_ready: false,
            source_failed: false,
            lease,
            journal,
            native: RegistryStore,
            _watchers: watchers,
            presence,
            _resume: resume,
            _accent: accent,
            capture: Capture::default(),
            quiet: false,
            quiet_reason: None,
            quiet_lets_important: false,
            settings_problem,
            settings_save_problem: None,
            startup_problem,
            theme_problem,
            source_problem: None,
            action_problem: None,
            presentation_problem: None,
            native_lease_problem,
            native_retry: None,
            shown_version: None,
            reload_at: None,
            seen_save_at: None,
            privacy_at: now,
            pending_activation: vec![],
            quitting: false,
            away_input: None,
            away_input_tick: None,
            away_input_failed: false,
            idle_since: None,
            trimmed: false,
            timer_failed: false,
        };
        app.tray.set_paused(app.settings.paused);
        app.refresh_privacy(now, false);
        app.sync(true, false)?;
        app.update_status(now);
        app.schedule(now);
        Ok(app)
    }
    fn message(&mut self, message: u32, wparam: WPARAM, lparam: LPARAM) -> Result<()> {
        if self.quitting || SESSION_ENDED.with(Cell::get) {
            return Ok(());
        }
        let now = paths::now();
        match message {
            WM_CLOSE => {
                self.quit();
                return Ok(());
            }
            PUMP => {}
            PRESENCE => {
                self.refresh_privacy(now, false);
                self.sync(false, false)?;
            }
            WM_TIMER => {
                unsafe {
                    // Fails only when no timer is set, which is the state we want.
                    let _ = KillTimer(Some(self.hwnd), TIMER);
                }
                self.tick(now)?;
            }
            AWAY_INPUT => self.away_input(wparam.0 as u32, now)?,
            listener::MESSAGE => {
                while let Ok(event) = self.events.try_recv() {
                    self.source_event(event)?;
                }
            }
            WATCH => self.reload_at = Some(now + RELOAD_DEBOUNCE_MS),
            RESUMED => self.engine.resumed(now),
            FRAME => {
                match self.host.frame(wparam.0) {
                    Ok(true) => {
                        if !self.host.has_frame_problem() {
                            self.presentation_problem = None;
                        }
                        self.activate_pending(now, true);
                    }
                    Ok(false) => {}
                    Err(error) => {
                        log(&format!("card frame: {error}"));
                        self.presentation_problem = Some(
                            "Couldn't show some notifications. They're still in Notification Center".into(),
                        );
                    }
                }
                if !self.cards_held() && !self.engine.is_away {
                    self.engine
                        .set_presented_cards(&self.host.presented_card_ids(), now);
                }
                self.update_status(now);
            }
            icons::READY_MESSAGE => {}
            ACTIONS => {
                // A click, swipe, close chip, or card menu: what it changes moves in the user tier.
                self.host.user_input();
                let result = self
                    .host
                    .take_actions()
                    .into_iter()
                    .try_for_each(|action| self.card_action(action, now));
                self.host.end_user_input();
                result?;
            }
            HOVER => {
                let hovering = self.host.is_hovering();
                self.engine.set_hover(hovering, now);
                if !hovering {
                    self.sync(true, false)?;
                }
            }
            WM_DISPLAYCHANGE => {
                self.host.refresh_display();
                self.sync(true, false)?;
            }
            WM_SETTINGCHANGE | WM_THEMECHANGED | WM_DWMCOLORIZATIONCOLORCHANGED => {
                self.tray.refresh_appearance();
                self.reload_theme();
                self.sync(true, false)?;
            }
            _ if message == tray::MESSAGE => {
                self.open_tray(wparam, lparam)?;
            }
            _ => {
                self.tray.readd();
            }
        }
        if self.host.is_ready()
            && self.catalog.is_ready()
            && self.source.is_none()
            && !self.source_failed
        {
            match Source::start(self.hwnd, self.sender.clone()) {
                Ok(source) => self.source = Some(source),
                Err(e) => {
                    log(&format!("notification reader: {e}"));
                    self.source_problem = Some(
                        "Couldn't start reading notifications. Restart Banners to try again".into(),
                    );
                    self.source_failed = true;
                    // What a crashed run left silenced: no card will come for it now.
                    self.release_native();
                    self.update_status(now);
                }
            }
        }
        self.schedule(now);
        Ok(())
    }

    fn quit(&mut self) {
        if self.seen_save_at.take().is_some() {
            save_seen(&self.rules.seen, paths::now());
        }
        if !self.release_native() {
            self.update_status(paths::now());
            // Quit was asked for and didn't happen: say so now, not only in the tray tooltip. A tray notice, not a
            // message box: `banners quit` never opens a dialog.
            self.tray.notice(QUIT_REFUSED_TITLE, QUIT_REFUSED_TEXT);
            return;
        }
        self.quitting = true;
        unsafe {
            // Fails only when no timer is set, which is the state we want.
            let _ = KillTimer(Some(self.hwnd), TIMER);
        }
        // The hooks first: joining the notification reader can wait on a WinRT call.
        self.stop_away_input();
        self.source.take();
        self.host.hide();
        log("quit");
        unsafe {
            PostQuitMessage(0);
        }
    }
}
impl Drop for App {
    fn drop(&mut self) {
        // Before the fields drop, so the notification reader's join can't hold the hooks on.
        self.stop_away_input();
        if self.seen_save_at.take().is_some() {
            save_seen(&self.rules.seen, paths::now());
        }
        if !self.quitting {
            self.release_native();
        }
    }
}
// A successful show accepts the snapshot, including deliberate hover deferral.
// On failure, leave the previous version so the next sync retries the same snapshot.

/// Whether the daily update check is on, read from the settings file on the check's thread (`sill::update`).
/// Reads only: a missing or unreadable file leaves the check on and is the UI thread's to report.
fn updates_on() -> bool {
    fs::read_to_string(paths::data().join("settings.json"))
        .ok()
        .and_then(|content| settings::parse(&content).ok())
        .is_none_or(|settings| settings.check_for_updates)
}

fn is_tray_open_event(lparam: LPARAM) -> bool {
    matches!(
        (lparam.0 as u32) & 0xffff,
        WM_LBUTTONUP | WM_RBUTTONUP | WM_CONTEXTMENU | NIN_BALLOONUSERCLICK
    )
}

#[cfg(test)]
mod tests {
    use super::presentation::present_if_changed;
    use std::cell::Cell;
    use windows::{Win32::Foundation::E_FAIL, core::Error};

    #[test]
    fn failed_presentation_retries_the_same_version_until_accepted() {
        let attempts = Cell::new(0);
        let show = || {
            attempts.set(attempts.get() + 1);
            if attempts.get() == 1 {
                Err(Error::from(E_FAIL))
            } else {
                Ok(())
            }
        };
        let mut shown = Some(1);
        assert!(present_if_changed(&mut shown, 2, false, show).is_err());
        assert_eq!(shown, Some(1));
        present_if_changed(&mut shown, 2, false, show).unwrap();
        assert_eq!(shown, Some(2));
        assert_eq!(attempts.get(), 2);
        // Once accepted, even a deferred snapshot should not be submitted repeatedly.
        present_if_changed(&mut shown, 2, false, show).unwrap();
        assert_eq!(attempts.get(), 2);
        present_if_changed(&mut shown, 2, true, show).unwrap();
        assert_eq!(attempts.get(), 3);
        present_if_changed(&mut shown, 3, false, show).unwrap();
        assert_eq!(shown, Some(3));
        assert_eq!(attempts.get(), 4);
    }
}
