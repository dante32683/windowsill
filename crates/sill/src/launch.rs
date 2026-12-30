//! Starts programs through the desktop's Explorer, so they run with the user's normal rights. Stash, Glimpse,
//! Peep, and Scout run as uiAccess residents (`uiaccess`), and a file they opened themselves could inherit that:
//! a packaged handler (Photos for a `.png`) started by the resident's own `ShellExecuteEx` ran at High integrity
//! with UIAccess on a desktop PC. Every file, folder, and URL these
//! apps open goes through here.
//!
//! This is Raymond Chen's method ("How can I launch an unelevated process from my elevated process", Old New
//! Thing, 2013-11-18): ask the desktop's Explorer for its `IShellDispatch2` and call `ShellExecute` there. Peep
//! does the same in `apps/peep/src/explorer.rs` (`open_from_desktop`), which navigates an existing Explorer
//! window, a different job.
//!
//! Explorer starts the app, so the app may take the foreground only if Explorer may: Windows gives that right to
//! the foreground process and the processes it starts, and Explorer isn't the foreground process when one of these
//! apps asks it to open something. Every request first passes this app's right on to Explorer
//! (`allow_explorer_foreground`); without it the opened app came up behind (Scout, 2026-11-14).
//!
//! Each launch runs on a thread of its own, so the caller never waits: the call into Explorer doesn't return
//! until any dialog it shows closes (Windows' "How do you want to open this file?" picker, for a file with no
//! default app, kept Stash's UI thread blocked, 2026-11-13), and a busy Explorer stalls it too.
//!
//! Folders open in a new window on the asking window's monitor, with the file selected for Show in folder
//! (`folder.rs`).

mod folder;

pub use folder::folder_window;

use std::{
    ffi::OsStr,
    os::windows::ffi::OsStrExt,
    path::Path,
    sync::atomic::{AtomicUsize, Ordering},
};
use windows::{
    Win32::{
        Foundation::{E_FAIL, ERROR_FILE_NOT_FOUND},
        System::{
            Com::{
                CLSCTX_ALL, COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE, CoCreateInstance,
                CoInitializeEx, CoUninitialize, IDispatch, IServiceProvider,
            },
            Variant::VARIANT,
        },
        UI::{
            Shell::{
                IShellBrowser, IShellDispatch2, IShellFolderViewDual, IShellWindows,
                SID_STopLevelBrowser, SVGIO_BACKGROUND, SWC_DESKTOP, SWFO_NEEDDISPATCH,
                ShellWindows,
            },
            WindowsAndMessaging::{
                AllowSetForegroundWindow, GetShellWindow, GetWindowThreadProcessId,
            },
        },
    },
    core::{BSTR, Error, Interface, Result},
};

/// `ShellExecute`'s `vShow` for a normal window (`SW_SHOWNORMAL`).
const SHOW_NORMAL: i32 = 1;

// Four simultaneous association dialogs allow several intentional opens while bounding hung COM apartments.
// Ordinary launches finish before another gesture. No queued jobs accumulate behind a stalled Explorer.
const MAX_LAUNCH_WORKERS: usize = 4;
static LIVE_LAUNCH_WORKERS: AtomicUsize = AtomicUsize::new(0);

struct LaunchSlot<'a>(&'a AtomicUsize);
impl<'a> LaunchSlot<'a> {
    fn take(live: &'a AtomicUsize) -> Option<Self> {
        live.try_update(Ordering::AcqRel, Ordering::Acquire, |count| {
            (count < MAX_LAUNCH_WORKERS).then_some(count + 1)
        })
        .ok()
        .map(|_| Self(live))
    }
}
impl Drop for LaunchSlot<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

/// Opens a file or folder in its default app, started by Explorer. Returns at once; `failed` runs on the launch
/// thread, inside its COM apartment, if Explorer couldn't take the request. If all launch workers are occupied,
/// `failed` runs immediately on the caller, through the same visible failure path.
pub fn open(path: &Path, failed: impl FnOnce(Error) + Send + 'static) {
    in_background(path.to_string_lossy().into_owned(), String::new(), failed);
}

/// `open` for a caller that must know how it went (a card that stays up when nothing opened): `done` runs once, with
/// the error when the file is gone or Explorer couldn't take it, on the launch thread or at once as `failed` in `open`.
pub fn open_and_report(path: &Path, done: impl FnOnce(Result<()>) + Send + 'static) {
    let path = path.to_path_buf();
    run_and_report(
        move || {
            // Explorer answers for a missing file with a message of its own and reports no error.
            if matches!(path.try_exists(), Ok(false)) {
                return Err(Error::from(ERROR_FILE_NOT_FOUND.to_hresult()));
            }
            shell_execute("open", path.as_os_str(), OsStr::new(""))
        },
        done,
    );
}

/// Windows' own "Open with" dialog for `path`, started by Explorer so the app picked there never inherits the
/// caller's rights. Returns at once, like `open`.
pub fn open_with(path: &Path, failed: impl FnOnce(Error) + Send + 'static) {
    in_background(
        OPEN_WITH_PROGRAM.to_owned(),
        open_with_arguments(path),
        failed,
    );
}

/// What every app says when Explorer couldn't open a file it was handed (Scout's row actions and the preview card's
/// "Open with…"), cohesion rule 10.
pub const OPEN_FAILED: &str = "Couldn't open this file";

/// What every app says when it refuses a name `win32_unsafe_name` flags.
pub const UNSAFE_NAME_REFUSED: &str = "Windows can't open names that end in a dot or space";

/// True when some part of `path` ends in a dot or a space. Win32 strips those characters from a path before it
/// reaches the file system, so `b.txt.` beside `b.txt` opens `b.txt`: every launch that resolves the path would
/// hit the wrong file, so callers refuse it (`UNSAFE_NAME_REFUSED`). The `.` and `..` parts are not names.
pub fn win32_unsafe_name(path: &Path) -> bool {
    path.components().any(|part| match part {
        std::path::Component::Normal(name) => {
            let name = name.to_string_lossy();
            name.ends_with('.') || name.ends_with(' ')
        }
        _ => false,
    })
}

/// The program and arguments that show Windows' "Open with" dialog, for callers that start it through `run_with`.
pub const OPEN_WITH_PROGRAM: &str = "rundll32.exe";

/// `OpenAs_RunDLL` reads the rest of its command line as the path, so the path goes in unquoted: a quoted one
/// fails silently (checked on Windows 11, 2026-11-15).
pub fn open_with_arguments(path: &Path) -> String {
    format!("shell32.dll,OpenAs_RunDLL {}", path.to_string_lossy())
}

/// The suite's name for `show_in_folder` in a menu, button, or tooltip: it selects the file in its folder, where
/// "Open folder" opens a folder with nothing selected (`docs/design.md`, cohesion rule 10).
pub const SHOW_IN_FOLDER: &str = "Show in folder";

/// Opens a new Explorer window on `path`'s folder with `path` selected, on the monitor of `near` (a window handle
/// as an integer; 0 for the pointer's monitor), started by Explorer (`folder_window`). Returns at once, like `open`.
pub fn show_in_folder(path: &Path, near: isize, failed: impl FnOnce(Error) + Send + 'static) {
    let (folder, item) = (
        path.parent().unwrap_or(path).to_path_buf(),
        path.to_path_buf(),
    );
    run_in_background(move || folder_window(&folder, Some(&item), near), failed);
}

/// Opens `folder` in a new Explorer window on the monitor of `near`, as `show_in_folder` does. Returns at once.
pub fn open_folder(folder: &Path, near: isize, failed: impl FnOnce(Error) + Send + 'static) {
    let folder = folder.to_path_buf();
    run_in_background(move || folder_window(&folder, None, near), failed);
}

fn in_background(file: String, arguments: String, failed: impl FnOnce(Error) + Send + 'static) {
    run_in_background(
        move || shell_execute("open", OsStr::new(&file), OsStr::new(&arguments)),
        failed,
    );
}

/// Runs `job` on a launch thread with its own COM apartment, and `failed` there if it fails.
fn run_in_background(
    job: impl FnOnce() -> Result<()> + Send + 'static,
    failed: impl FnOnce(Error) + Send + 'static,
) {
    run_and_report(job, |result| {
        if let Err(error) = result {
            failed(error);
        }
    });
}

/// Runs `job` on a launch thread with its own COM apartment, then `done` there with the result.
fn run_and_report(
    job: impl FnOnce() -> Result<()> + Send + 'static,
    done: impl FnOnce(Result<()>) + Send + 'static,
) {
    let Some(slot) = LaunchSlot::take(&LIVE_LAUNCH_WORKERS) else {
        done(Err(Error::new(
            E_FAIL,
            "Couldn't open this item: other opens are still waiting for Explorer",
        )));
        return;
    };
    std::thread::spawn(move || {
        let _slot = slot;
        // SAFETY: this thread's own apartment, closed after the last COM call on it (`done` may make one).
        let initialized = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) }.is_ok();
        done(job());
        if initialized {
            unsafe { CoUninitialize() };
        }
    });
}

/// Runs `file` with `arguments` from the desktop's Explorer and waits for Explorer to take the request. For the
/// few callers that must know the result before going on (`uiaccess::enter_resident` from an elevated process,
/// which then exits); a UI thread uses `open` or `show_in_folder`. Initializes COM on this thread for the call
/// when no one has yet.
pub fn run(file: &str, arguments: &str) -> Result<()> {
    run_with("open", OsStr::new(file), OsStr::new(arguments))
}

/// `run` with a verb (Scout's `opennewwindow` for a folder) and wide names, so a path holding a lone surrogate
/// reaches Explorer unchanged. Waits like `run`; for a worker thread, never a UI thread.
pub fn run_with(verb: &str, file: &OsStr, arguments: &OsStr) -> Result<()> {
    // SAFETY: a successful init (S_FALSE included) is balanced below on the same thread.
    let initialized =
        unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE) }.is_ok();
    let result = shell_execute(verb, file, arguments);
    if initialized {
        unsafe { CoUninitialize() };
    }
    result
}

/// Lets the desktop's Explorer (the process owning the shell window) take the foreground, so the app it starts
/// for us, or the folder window it opens, comes to the front. Call it right before a request to Explorer, while
/// this app still holds the foreground; Windows ignores it otherwise, and nothing else depends on it.
pub fn allow_explorer_foreground() {
    // SAFETY: plain Win32 calls on a window handle Windows returned; a stale or null handle only fails the calls.
    unsafe {
        let shell = GetShellWindow();
        let mut pid = 0;
        if GetWindowThreadProcessId(shell, Some(&mut pid)) != 0 && pid != 0 {
            let _ = AllowSetForegroundWindow(pid);
        }
    }
}

/// Runs `file` with `arguments` from the desktop's Explorer. Needs COM on the calling thread (`in_background`
/// starts it). It fails when Explorer isn't running (a replacement shell, or Explorer restarting); the caller
/// decides whether to fall back to a direct launch.
fn shell_execute(verb: &str, file: &OsStr, arguments: &OsStr) -> Result<()> {
    let bstr = |text: &OsStr| BSTR::from_wide(&text.encode_wide().collect::<Vec<u16>>());
    // SAFETY: plain COM calls on interfaces this function owns; the BSTR and VARIANT arguments outlive the call.
    unsafe {
        let windows: IShellWindows = CoCreateInstance(&ShellWindows, None, CLSCTX_ALL)?;
        let mut hwnd = 0;
        let desktop = windows.FindWindowSW(
            &VARIANT::default(),
            &VARIANT::default(),
            SWC_DESKTOP,
            &mut hwnd,
            SWFO_NEEDDISPATCH,
        )?;
        let provider: IServiceProvider = desktop.cast()?;
        let browser: IShellBrowser = provider.QueryService(&SID_STopLevelBrowser)?;
        let view = browser.QueryActiveShellView()?;
        let dual: IShellFolderViewDual =
            view.GetItemObject::<IDispatch>(SVGIO_BACKGROUND)?.cast()?;
        let shell: IShellDispatch2 = dual.Application()?.cast()?;
        let empty = VARIANT::from("");
        allow_explorer_foreground();
        shell.ShellExecute(
            &bstr(file),
            &VARIANT::from(bstr(arguments)),
            &empty,
            &VARIANT::from(verb),
            &VARIANT::from(SHOW_NORMAL),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pending_launches_are_bounded_until_the_actual_worker_exits() {
        let live = AtomicUsize::new(0);
        let mut held = Vec::new();
        for _ in 0..20 {
            if let Some(slot) = LaunchSlot::take(&live) {
                held.push(slot);
            }
        }
        assert_eq!(held.len(), MAX_LAUNCH_WORKERS);
        assert_eq!(live.load(Ordering::Acquire), MAX_LAUNCH_WORKERS);
        held.pop();
        assert!(LaunchSlot::take(&live).is_some());
        drop(held);
        assert_eq!(live.load(Ordering::Acquire), 0);
    }

    #[test]
    fn opening_a_missing_file_reports_it_without_asking_explorer() {
        let (tx, rx) = std::sync::mpsc::channel();
        // A name no file has, in a folder that isn't there either.
        let gone = std::env::temp_dir().join("sill-no-such-folder\\gone.mp4");
        open_and_report(&gone, move |result| tx.send(result).unwrap());
        // The channel closes if `done` never runs, so this can't hang.
        let error = rx.recv().unwrap().unwrap_err();
        assert_eq!(error.code(), ERROR_FILE_NOT_FOUND.to_hresult());
    }

    #[test]
    fn names_ending_in_a_dot_or_space_are_unsafe() {
        for unsafe_path in [
            r"C:\x\b.txt.",
            r"C:\x\d.txt ",
            r"C:\x\dir.\x.txt",
            r"C:\x\dir \x.txt",
        ] {
            assert!(win32_unsafe_name(Path::new(unsafe_path)), "{unsafe_path}");
        }
        for fine in [
            r"C:\",
            r"\\server\share\x",
            r"C:\x\a..b.txt",
            r"C:\x\.gitignore",
            r"C:\x\nul.txt",
            r"C:\x\.\y",
            r"C:\x\..\y",
        ] {
            assert!(!win32_unsafe_name(Path::new(fine)), "{fine}");
        }
    }
}
