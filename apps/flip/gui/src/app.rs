use std::cell::RefCell;
#[derive(Clone, Copy)]
pub enum Event {
    CardClick(crate::view::Hit),
    Dismiss,
}
thread_local! { static EVENTS: RefCell<Vec<Event>> = const { RefCell::new(Vec::new()) }; }
pub fn push(event: Event) {
    EVENTS.with(|v| v.borrow_mut().push(event));
}
pub fn take() -> Vec<Event> {
    EVENTS.with(|v| std::mem::take(&mut *v.borrow_mut()))
}
/// Set by the About card, whose lines go after the last conversion's instead of replacing them: that run is what
/// its Open log and Copy diagnostics are for.
static APPEND: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
pub fn append_to_log() {
    APPEND.store(true, std::sync::atomic::Ordering::Relaxed);
}

/// `%LOCALAPPDATA%\Flip\last-run.log`, the latest conversion's diagnostics.
pub fn log_path() -> Option<std::path::PathBuf> {
    Some(
        std::path::PathBuf::from(std::env::var_os("LOCALAPPDATA")?)
            .join("Flip")
            .join("last-run.log"),
    )
}

// Diagnostics contain engine details; card text is mapped separately. Keep only the latest
// process log so repeated Explorer batches cannot grow an unbounded log. Unit tests don't write it: their
// made-up failures would replace the real user's last run (found 2026-11-15 in a laptop's log).
pub fn log(line: &str) {
    use std::io::Write;
    if cfg!(test) {
        return;
    }
    use std::sync::{Mutex, OnceLock};
    static LOG: OnceLock<Mutex<Option<std::fs::File>>> = OnceLock::new();
    let file = LOG.get_or_init(|| {
        Mutex::new(log_path().and_then(|path| {
            std::fs::create_dir_all(path.parent()?).ok()?;
            let append = APPEND.load(std::sync::atomic::Ordering::Relaxed);
            std::fs::OpenOptions::new()
                .create(true)
                .write(true)
                .append(append)
                .truncate(!append)
                .open(path)
                .ok()
        }))
    });
    if let Ok(mut file) = file.lock()
        && let Some(file) = file.as_mut()
    {
        // Logging is best effort; a disk error must not replace the conversion result. Stamped like every app's log
        // (`sill::log::stamp`); this file holds one run, so it is recreated instead of rotated.
        let _ = writeln!(file, "{} {line}", sill::log::stamp());
    }
}

// Worker state is published before this message; waking the GUI removes frame polling during encodes.
static UI_THREAD: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
pub fn register_ui_thread() {
    use windows::Win32::{System::Threading::GetCurrentThreadId, UI::WindowsAndMessaging::*};
    unsafe {
        // PostThreadMessage requires an existing message queue, initialized before any worker starts:
        // https://learn.microsoft.com/en-us/windows/win32/api/winuser/nf-winuser-postthreadmessagew
        let mut message = MSG::default();
        let _ = PeekMessageW(&mut message, None, 0, 0, PM_NOREMOVE);
        UI_THREAD.store(GetCurrentThreadId(), std::sync::atomic::Ordering::Release);
    }
}
pub fn wake() {
    use windows::Win32::{
        Foundation::{LPARAM, WPARAM},
        UI::WindowsAndMessaging::*,
    };
    let thread = UI_THREAD.load(std::sync::atomic::Ordering::Acquire);
    if thread != 0 {
        unsafe {
            let _ = PostThreadMessageW(thread, WM_APP, WPARAM(0), LPARAM(0));
        }
    }
}

/// A message box titled "Flip" with Windows' error icon, for the failures that have no card to show them on
/// (start-up, `flipw settings`). Blocks until dismissed.
pub fn error_box(text: &str) {
    sill::message::show("Flip", text, sill::message::Icon::Error);
}
