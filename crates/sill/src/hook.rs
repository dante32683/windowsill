//! The thread that holds a low-level keyboard hook, shared by Glimpse, Peep, and Stash.
//! Each app keeps its own callback, key policy, focus checks, claimed-key state, and messages to its UI; this module
//! only runs the callback on a thread of its own and reinstalls it after that thread was paused. [`mask`] is the
//! Start-menu mask that Glimpse and Stash send after a Win chord.
//!
//! Why a thread of its own: Windows calls a low-level hook through the message loop of the thread that installed it,
//! and silently removes a hook whose calls miss `LowLevelHooksTimeout`. A hook on a UI thread that captures,
//! encodes, or reads the clipboard would miss it.
//!
//! Why reinstall only after a pause: a hook call can only time out while this thread isn't running (sleep, or the
//! laptop starved for memory). A health tick that arrives five or more seconds late shows that, and the hook is then
//! replaced in case Windows removed it.
//!
//! Don't register keyboard Raw Input to watch the hook instead (`docs/decisions.md`, 2026-11-13, measured on
//! a desktop PC): once a process has registered keyboard Raw Input, even if it removes the registration at once, then
//! while that process owns the foreground and its hook is first in the chain, Windows calls neither its hook nor
//! any hook behind it. The keys still reach the focused window.

pub mod mask;

use std::{
    sync::mpsc,
    time::{Duration, SystemTime},
};
use windows::{
    Win32::{
        Foundation::{E_FAIL, LPARAM, LRESULT, WPARAM},
        UI::WindowsAndMessaging::{
            DispatchMessageW, GetMessageW, HHOOK, MSG, SetTimer, SetWindowsHookExW,
            UnhookWindowsHookEx, WH_KEYBOARD_LL, WM_TIMER,
        },
    },
    core::{Error, Result},
};

/// How often the hook thread checks whether it was paused.
const HEALTH_INTERVAL: Duration = Duration::from_secs(5);
/// A gap between health ticks this much longer than the interval means the thread or the whole machine was paused,
/// long enough for a hook call to time out.
const PAUSE_GAP: Duration = Duration::from_secs(5);

/// A `WH_KEYBOARD_LL` callback (Win32 `LowLevelKeyboardProc`). It runs on the hook thread under
/// `LowLevelHooksTimeout`, so it must return at once: no blocking, no file writes, no `SendInput`.
pub type Callback = unsafe extern "system" fn(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT;

/// A change in whether the hook is installed, found by a reinstall after a pause.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Health {
    /// A reinstall failed, so the app's keys are gone until a later tick's retry succeeds. Sent once per outage;
    /// every failed attempt is also logged.
    Lost,
    /// A reinstall succeeded after `Lost`.
    Restored,
}

/// What [`start`] needs from the app. Everything here runs on the hook thread.
pub struct Config {
    /// The hook thread's name, seen in debuggers and crash dumps.
    pub thread_name: &'static str,
    pub callback: Callback,
    /// Runs after each install, the first and every reinstall, before the callback can see a key (Windows calls it
    /// through this thread's message loop, which isn't running yet). Reset claimed-key state here: a key claimed
    /// under a removed hook never sent its release, and would hide the next press.
    pub on_install: fn(),
    /// Where this module's log lines go (the app's log). Never called from the callback.
    pub log: fn(&str),
    /// Told when a reinstall fails or comes back (see [`Health`]). A failed first install is `start`'s error
    /// instead.
    pub on_health: Box<dyn FnMut(Health) + Send>,
}

/// Installs `config.callback` on a new thread and returns once the first install has succeeded or failed. The
/// thread lives until the process exits, which also releases the hook.
pub fn start(config: Config) -> Result<()> {
    // Only the single first-install result crosses this channel.
    const INSTALL_RESULT_CAPACITY: usize = 1;
    let (ready, first_install) = mpsc::sync_channel(INSTALL_RESULT_CAPACITY);
    let spawned = std::thread::Builder::new()
        .name(config.thread_name.into())
        .spawn(move || run(config, ready));
    if let Err(error) = spawned {
        let reason = format!("Couldn't start the keyboard hook thread: {error}");
        return Err(Error::new(E_FAIL, reason));
    }
    match first_install.recv() {
        Ok(result) => result,
        Err(error) => Err(Error::new(
            E_FAIL,
            format!("The keyboard hook thread stopped: {error}"),
        )),
    }
}

fn run(config: Config, ready: mpsc::SyncSender<Result<()>>) {
    crate::priority::input_thread();
    let Config {
        callback,
        on_install,
        log,
        mut on_health,
        ..
    } = config;
    let first = match InstalledHook::new(callback, on_install, log) {
        Ok(hook) => hook,
        Err(error) => {
            // `start` waits on the receiver until this arrives, so the send can't find it gone.
            let _ = ready.send(Err(error));
            return;
        }
    };
    let timer = start_health_timer(log);
    if ready.send(Ok(())).is_err() {
        return;
    }
    let mut watch = Watch {
        installed: Some(first),
        failed: false,
    };
    let mut last_tick = SystemTime::now();
    let mut msg = MSG::default();
    while unsafe { GetMessageW(&mut msg, None, 0, 0) }.0 > 0 {
        let health_tick = msg.message == WM_TIMER && msg.hwnd.is_invalid() && msg.wParam.0 == timer;
        if !health_tick {
            unsafe { DispatchMessageW(&msg) };
            continue;
        }
        // Wall-clock time, so a sleep counts toward the gap.
        let now = SystemTime::now();
        let gap = now.duration_since(last_tick).unwrap_or_default();
        last_tick = now;
        let install = || InstalledHook::new(callback, on_install, log);
        watch.tick(gap, install, &mut |line| log(line), &mut *on_health);
    }
}

/// Starts this thread's health tick and returns its id. Without it (0) the hook still works; only the reinstall
/// after a pause is lost.
fn start_health_timer(log: fn(&str)) -> usize {
    let timer = unsafe { SetTimer(None, 0, HEALTH_INTERVAL.as_millis() as u32, None) };
    if timer == 0 {
        log(&format!("hook health timer: {}", Error::from_thread()));
    }
    timer
}

/// Windows can drop a low-level hook whose calls time out (`LowLevelHooksTimeout`) without telling its owner, and a
/// hook call can only time out while the hook thread isn't running. A long gap between health ticks shows that.
fn was_paused(since_last_tick: Duration) -> bool {
    since_last_tick >= HEALTH_INTERVAL + PAUSE_GAP
}

/// The hook as the health tick sees it. Generic over the installed hook so the tests can install a stand-in.
struct Watch<H> {
    installed: Option<H>,
    /// The last reinstall failed and `Health::Lost` went out.
    failed: bool,
}

impl<H> Watch<H> {
    /// Reinstalls the hook after a pause, in case Windows removed it, and retries a failed reinstall on each tick.
    fn tick(
        &mut self,
        since_last_tick: Duration,
        install: impl FnOnce() -> Result<H>,
        log: &mut dyn FnMut(&str),
        on_health: &mut dyn FnMut(Health),
    ) {
        if self.installed.is_some() && was_paused(since_last_tick) {
            log(&format!(
                "reinstalling the keyboard hook after a {}-second pause, in case Windows removed it; available={} MB",
                since_last_tick.as_secs(),
                crate::memory::available_mb_label()
            ));
            // The old hook goes first, so the new one doesn't see each key twice while both are installed.
            self.installed = None;
        }
        if self.installed.is_some() {
            return;
        }
        match install() {
            Ok(hook) => {
                self.installed = Some(hook);
                if std::mem::take(&mut self.failed) {
                    on_health(Health::Restored);
                }
            }
            Err(error) => {
                log(&format!("hook reinstall: {error}"));
                if !std::mem::replace(&mut self.failed, true) {
                    on_health(Health::Lost);
                }
            }
        }
    }
}

/// An installed hook, removed when dropped.
struct InstalledHook {
    handle: HHOOK,
    log: fn(&str),
}

impl InstalledHook {
    fn new(callback: Callback, on_install: fn(), log: fn(&str)) -> Result<Self> {
        // A null module and thread 0: a low-level hook runs in this process, on this thread, for the whole desktop.
        let handle = unsafe { SetWindowsHookExW(WH_KEYBOARD_LL, Some(callback), None, 0) }?;
        on_install();
        Ok(Self { handle, log })
    }
}

impl Drop for InstalledHook {
    fn drop(&mut self) {
        // Windows may have silently removed this handle after LowLevelHooksTimeout, so an invalid-handle error here
        // is expected after a loss; there is nothing further to clean up.
        if let Err(error) = unsafe { UnhookWindowsHookEx(self.handle) } {
            (self.log)(&format!("hook removal: {error}"));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{cell::RefCell, rc::Rc};

    /// What happened, in order, across installs, removals, log lines, and health reports.
    type Events = Rc<RefCell<Vec<String>>>;

    /// Stands in for `InstalledHook`: records its removal.
    struct Stand(u32, Events);

    impl Drop for Stand {
        fn drop(&mut self) {
            self.1.borrow_mut().push(format!("removed {}", self.0));
        }
    }

    fn installs(events: &Events, id: u32) -> impl FnOnce() -> Result<Stand> {
        move || {
            events.borrow_mut().push(format!("installed {id}"));
            Ok(Stand(id, events.clone()))
        }
    }

    fn refuses(events: &Events) -> impl FnOnce() -> Result<Stand> {
        move || {
            events.borrow_mut().push("refused".into());
            Err(Error::from(E_FAIL))
        }
    }

    fn tick(
        watch: &mut Watch<Stand>,
        gap: Duration,
        events: &Events,
        install: impl FnOnce() -> Result<Stand>,
    ) {
        let mut log = |line: &str| events.borrow_mut().push(format!("log {line}"));
        let mut on_health = |health: Health| events.borrow_mut().push(format!("{health:?}"));
        watch.tick(gap, install, &mut log, &mut on_health);
    }

    fn take(events: &Events) -> Vec<String> {
        std::mem::take(&mut *events.borrow_mut())
    }

    #[test]
    fn only_a_long_gap_between_ticks_counts_as_a_pause() {
        assert!(!was_paused(HEALTH_INTERVAL));
        // WM_TIMER is a low-priority message, so a busy thread delays it a little; that isn't a pause.
        assert!(!was_paused(HEALTH_INTERVAL + Duration::from_secs(2)));
        assert!(was_paused(HEALTH_INTERVAL + PAUSE_GAP));
        assert!(was_paused(Duration::from_secs(3600)));
    }

    #[test]
    fn an_on_time_tick_leaves_the_hook_alone() {
        let events = Events::default();
        let mut watch = Watch {
            installed: Some(Stand(1, events.clone())),
            failed: false,
        };
        tick(&mut watch, HEALTH_INTERVAL, &events, installs(&events, 2));
        assert!(take(&events).is_empty());
        assert_eq!(watch.installed.as_ref().map(|hook| hook.0), Some(1));
    }

    #[test]
    fn a_pause_removes_the_old_hook_before_installing_the_new_one() {
        let events = Events::default();
        let mut watch = Watch {
            installed: Some(Stand(1, events.clone())),
            failed: false,
        };
        tick(
            &mut watch,
            HEALTH_INTERVAL + PAUSE_GAP,
            &events,
            installs(&events, 2),
        );
        let seen = take(&events);
        assert!(seen[0].starts_with("log reinstalling the keyboard hook after a 10-second pause"));
        // Removed first, so the new hook never sees each key twice; a working reinstall reports nothing.
        assert_eq!(seen[1..], ["removed 1", "installed 2"]);
        assert_eq!(watch.installed.as_ref().map(|hook| hook.0), Some(2));
    }

    #[test]
    fn a_refused_reinstall_is_reported_once_retried_each_tick_and_its_return_reported() {
        let events = Events::default();
        let mut watch = Watch {
            installed: Some(Stand(1, events.clone())),
            failed: false,
        };
        tick(
            &mut watch,
            Duration::from_secs(60),
            &events,
            refuses(&events),
        );
        let seen = take(&events);
        assert_eq!(seen[1..3], ["removed 1", "refused"]);
        assert!(seen[3].starts_with("log hook reinstall:"));
        assert_eq!(seen[4..], ["Lost"]);
        // The next on-time tick retries; the second failure is logged but not reported again.
        tick(&mut watch, HEALTH_INTERVAL, &events, refuses(&events));
        let seen = take(&events);
        assert_eq!(seen.len(), 2);
        assert!(seen[1].starts_with("log hook reinstall:"));
        tick(&mut watch, HEALTH_INTERVAL, &events, installs(&events, 2));
        assert_eq!(take(&events), ["installed 2", "Restored"]);
        tick(&mut watch, HEALTH_INTERVAL, &events, installs(&events, 3));
        assert!(take(&events).is_empty());
    }
}
