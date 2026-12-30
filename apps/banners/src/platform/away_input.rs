//! The hooks that notice the user coming back while Banners is away.
//!
//! Windows has no "the user touched the machine" event. A low-level hook is the closest thing, and keyboard Raw
//! Input is ruled out (`docs/decisions.md`, 2026-11-13). So while away, and only then, a thread of its own holds a
//! `WH_KEYBOARD_LL` and a `WH_MOUSE_LL` hook for one event: the first keyboard or mouse event posts
//! [`AWAY_INPUT`] to the controller with the `GetTickCount` time it was seen, and asks the thread to quit; the
//! thread then removes both hooks and ends. Banners sits in the input path for one event per away period, and its
//! controller sleeps until that event instead of polling `GetLastInputInfo`.
//!
//! The hook procedure does nothing else, so its own work is far inside `LowLevelHooksTimeout`. What can still delay
//! a call is the thread not running: a busy machine, which input priority (`sill::priority::input_thread`) guards
//! against, or the procedure's pages being out, which Banners makes less likely by skipping its own working-set
//! trim (`docs/decisions.md`, 2026-11-21) but can't rule out under memory pressure. A call that times out still
//! passes the event on; only Banners' report is late, and the away privacy check covers it.
//!
//! The tick comes from `GetTickCount` in the procedure, not the event's `time` field: for injected input that field
//! is whatever the injector passed, while `GetTickCount` is the clock `GetLastInputInfo` uses.
//!
//! What a hook can't see: Windows doesn't call a normal-rights process's low-level hook while an elevated window is
//! in front, nor for input on the secure desktop (lock screen, UAC prompt). The controller's privacy check while
//! away is the backstop for those (`app/timers.rs`, `PRIVACY_CHECK_AWAY_MS`).

use super::messages::controller::AWAY_INPUT;
use std::{
    cell::Cell,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread::JoinHandle,
};
use windows::Win32::{
    Foundation::{HWND, LPARAM, LRESULT, WPARAM},
    System::{SystemInformation::GetTickCount, Threading::GetCurrentThreadId},
    UI::WindowsAndMessaging::{
        CallNextHookEx, GetMessageW, HC_ACTION, HHOOK, MSG, PM_NOREMOVE, PeekMessageW,
        PostMessageW, PostQuitMessage, PostThreadMessageW, SetWindowsHookExW, UnhookWindowsHookEx,
        WH_KEYBOARD_LL, WH_MOUSE_LL, WM_QUIT,
    },
};

const THREAD_NAME: &str = "Banners away input";

thread_local! {
    // The hook thread's own state; Windows calls the procedure on the thread that installed the hooks.
    /// The controller window, as an `isize`.
    static CONTROLLER: Cell<isize> = const { Cell::new(0) };
    /// Set by the first event, so later events before the hooks come off only pass through.
    static REPORTED: Cell<bool> = const { Cell::new(false) };
}

/// The `WH_KEYBOARD_LL` and `WH_MOUSE_LL` procedure (Win32 `LowLevelKeyboardProc`, `LowLevelMouseProc`). Runs under
/// `LowLevelHooksTimeout`: it only posts two messages and passes the event on.
unsafe extern "system" fn on_input(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code == HC_ACTION as i32 && !REPORTED.replace(true) {
        // SAFETY: plain calls; the controller handle is the window that started this thread.
        unsafe {
            let tick = GetTickCount();
            let controller = HWND(CONTROLLER.get() as *mut _);
            // Fails only when the controller is gone (quitting) or its queue is full; the away privacy check
            // notices the user either way.
            let _ = PostMessageW(
                Some(controller),
                AWAY_INPUT,
                WPARAM(tick as usize),
                LPARAM(0),
            );
            // Ends this thread's message loop, which then removes both hooks.
            PostQuitMessage(0);
        }
    }
    // SAFETY: passes the event on unchanged, as every low-level hook must.
    unsafe { CallNextHookEx(None, code, wparam, lparam) }
}

/// Both hooks, removed when dropped (on the thread that installed them).
struct Hooks([HHOOK; 2]);

impl Hooks {
    /// Installs both hooks, or None when `stopping` was set before the first install or between the two, so a
    /// stop during startup never leaves a hook in the input path.
    fn install(stopping: &AtomicBool) -> Result<Option<Self>, String> {
        if stopping.load(Ordering::SeqCst) {
            return Ok(None);
        }
        // A null module and thread 0: a low-level hook runs in this process, on this thread, for the whole desktop.
        // SAFETY: `on_input` is a free function that lives for the whole process.
        let keyboard = unsafe { SetWindowsHookExW(WH_KEYBOARD_LL, Some(on_input), None, 0) }
            .map_err(|e| format!("keyboard hook: {e}"))?;
        let unhook_keyboard = || {
            // SAFETY: the hook installed just above, on this thread. Nothing to do if Windows already dropped it.
            let _ = unsafe { UnhookWindowsHookEx(keyboard) };
        };
        if stopping.load(Ordering::SeqCst) {
            unhook_keyboard();
            return Ok(None);
        }
        // SAFETY: as above.
        match unsafe { SetWindowsHookExW(WH_MOUSE_LL, Some(on_input), None, 0) } {
            Ok(mouse) => Ok(Some(Self([keyboard, mouse]))),
            Err(e) => {
                unhook_keyboard();
                Err(format!("mouse hook: {e}"))
            }
        }
    }
}

impl Drop for Hooks {
    fn drop(&mut self) {
        for hook in self.0 {
            // SAFETY: installed by `install` on this thread. Nothing to do if Windows already dropped it.
            let _ = unsafe { UnhookWindowsHookEx(hook) };
        }
    }
}

/// The hook thread, tracked from its start until it has ended and removed its hooks. The controller holds at most
/// one, so two pairs of hooks can never be installed at once.
///
/// Nothing here waits on the thread. `start` returns at once, and the install result comes back over a channel that
/// `install_error` reads at the controller's next privacy check, so a stalled install can't stall the controller
/// (a posted readiness message would work too, but the controller only needs the result when it next decides
/// something, and the channel needs no new message or handler).
pub struct AwayInput {
    /// Held until the thread has ended: Windows can't reuse a thread id while a handle to the thread is open, so a
    /// `WM_QUIT` posted to `id` can't reach another thread.
    thread: JoinHandle<()>,
    installed: mpsc::Receiver<Result<u32, String>>,
    /// The thread's id once it reported both hooks installed.
    id: Option<u32>,
    /// Set by `stop`; the thread checks it after reporting its id, so a stop that comes before the id is known still
    /// ends it (see `run`).
    stopping: Arc<AtomicBool>,
    /// A `WM_QUIT` reached the thread's queue.
    quit_posted: bool,
}

impl AwayInput {
    /// Starts the thread without waiting for its hooks; only a failed thread spawn is an error here.
    pub fn start(controller: HWND) -> Result<Self, String> {
        // Only the single install result crosses this channel.
        const INSTALL_RESULT_CAPACITY: usize = 1;
        let (ready, installed) = mpsc::sync_channel(INSTALL_RESULT_CAPACITY);
        let stopping = Arc::new(AtomicBool::new(false));
        let controller = controller.0 as isize;
        let thread_stopping = Arc::clone(&stopping);
        let thread = std::thread::Builder::new()
            .name(THREAD_NAME.into())
            .spawn(move || run(controller, ready, &thread_stopping))
            .map_err(|e| format!("couldn't start the thread: {e}"))?;
        Ok(Self {
            thread,
            installed,
            id: None,
            stopping,
            quit_posted: false,
        })
    }
    /// Why the hooks couldn't be installed, once, after the thread has said so; the thread has then ended.
    pub fn install_error(&mut self) -> Option<String> {
        match self.installed.try_recv() {
            Ok(Ok(id)) => {
                self.id = Some(id);
                None
            }
            Ok(Err(e)) => Some(e),
            Err(_) => None,
        }
    }
    /// Whether the thread has ended, its hooks removed: it reported input, was stopped, or failed to install.
    pub fn ended(&self) -> bool {
        self.thread.is_finished()
    }
    /// Asks the thread to remove its hooks and end, without waiting. Call it again until it returns true: false
    /// means the `WM_QUIT` couldn't be posted (its queue is full) and the hooks are still on. The caller keeps
    /// tracking the thread until `ended`. Hook calls that come before the thread reads the quit only pass through,
    /// since `REPORTED` is already set or gets set by the first of them.
    pub fn stop(&mut self) -> bool {
        // SeqCst pairs with the thread's load after it sends its id: if the id isn't in the channel yet, the thread
        // will see this flag.
        self.stopping.store(true, Ordering::SeqCst);
        if self.id.is_none() {
            // The id may have arrived since the last check; an install error needs no quit.
            let _ = self.install_error();
        }
        let Some(id) = self.id else {
            // Still installing (it sees `stopping`) or failed (it ends by itself).
            return true;
        };
        if !self.quit_posted && !self.thread.is_finished() {
            // The post fails only when the thread's queue is full (10,000 messages) or gone. Nothing else posts to
            // it, so a failure is not expected; if it happens during Quit, process exit removes the hooks.
            // SAFETY: `self.thread` keeps the id from being reused while the thread runs.
            self.quit_posted =
                unsafe { PostThreadMessageW(id, WM_QUIT, WPARAM(0), LPARAM(0)) }.is_ok();
        }
        self.quit_posted || self.thread.is_finished()
    }
}

fn run(controller: isize, ready: mpsc::SyncSender<Result<u32, String>>, stopping: &AtomicBool) {
    sill::priority::input_thread();
    CONTROLLER.set(controller);
    let mut msg = MSG::default();
    // SAFETY: plain message-queue calls on this thread's own queue.
    unsafe {
        // Creates this thread's message queue before its id is handed out, so an early `WM_QUIT` isn't lost.
        let _ = PeekMessageW(&mut msg, None, 0, 0, PM_NOREMOVE);
    }
    let hooks = match Hooks::install(stopping) {
        Ok(Some(hooks)) => hooks,
        // Stopped before the hooks were on: end without reporting; the dropped sender tells `install_error` so.
        Ok(None) => return,
        Err(e) => {
            // The receiver lives as long as the controller tracks this thread; if it's gone, nobody needs the error.
            let _ = ready.send(Err(e));
            return;
        }
    };
    // SAFETY: plain thread query.
    if ready.send(Ok(unsafe { GetCurrentThreadId() })).is_err() {
        return;
    }
    // A stop that came before the id was sent couldn't post a quit; it set this flag instead.
    if stopping.load(Ordering::SeqCst) {
        return;
    }
    // SAFETY: this thread's own queue. The hook procedure runs from inside this wait; WM_QUIT (0) or an error (-1)
    // ends it.
    while unsafe { GetMessageW(&mut msg, None, 0, 0) }.0 > 0 {}
    drop(hooks);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    fn wait_for_end(hooks: &AwayInput) -> bool {
        let start = Instant::now();
        while !hooks.ended() && start.elapsed() < crate::UNHURRIED {
            std::thread::sleep(Duration::from_millis(10));
        }
        hooks.ended()
    }

    // Low-level hooks need a signed-in desktop session, so this runs only with the gate's `--desktop`.
    #[test]
    fn desktop_a_stop_before_or_after_the_install_ends_the_thread() {
        let mut early = AwayInput::start(HWND::default()).unwrap();
        assert!(early.stop());
        assert!(
            wait_for_end(&early),
            "a stop right after start ends the thread"
        );
        assert_eq!(None, early.install_error());

        let mut late = AwayInput::start(HWND::default()).unwrap();
        let start = Instant::now();
        while late.id.is_none() && start.elapsed() < crate::UNHURRIED {
            assert_eq!(None, late.install_error());
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(late.id.is_some(), "the hooks install");
        assert!(late.stop());
        assert!(
            wait_for_end(&late),
            "a stop after the install ends the thread"
        );
    }
}
