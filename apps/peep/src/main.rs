#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod app;
mod clipboard;
mod dialog;
mod explorer;
mod focus;
mod hook;
mod settings;
mod shortcuts;
mod source;
mod startup;
mod tray;

use sill::single::Claim;
use std::{ffi::OsString, os::windows::ffi::OsStrExt, path::PathBuf};
use windows::{
    Win32::{
        Foundation::{ERROR_ALREADY_EXISTS, GetLastError, HWND, LPARAM, WPARAM},
        System::DataExchange::COPYDATASTRUCT,
        System::{Ole::OleInitialize, Threading::CreateMutexW},
        UI::{
            HiDpi::{DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext},
            WindowsAndMessaging::{
                AllowSetForegroundWindow, IsWindow, PostMessageW, SMTO_ABORTIFHUNG, SendMessageTimeoutW, WM_CLOSE, WM_COPYDATA,
            },
        },
    },
    core::{PCWSTR, Result, w},
};

// The resident reads messages between previews; a slow first frame (a large PDF) can hold its thread for a few seconds.
const OPEN_TIMEOUT_MS: u32 = 5_000;

const SINGLE_INSTANCE: PCWSTR = w!("Local\\PeepSingleInstance");

/// What a start does when a copy is already running (`host` is its verified window): `quit` closes it, anything
/// else does nothing.
fn signal_quit(command: &OsString, host: HWND) -> Result<()> {
    // SAFETY: a plain call on another process's window.
    unsafe {
        if command == "quit"
            && let Err(error) = PostMessageW(Some(host), WM_CLOSE, WPARAM(0), LPARAM(0))
        {
            app::log(&format!("peep quit: couldn't close the running instance: {error}"));
            return Err(error);
        }
    }
    Ok(())
}

fn path_argument(argument: Option<OsString>) -> Option<PathBuf> {
    argument.filter(|path| !path.is_empty()).map(PathBuf::from)
}

/// `peep` starts the app; `peep quit` closes the running one; `peep enable-startup` and `peep disable-startup`
/// turn Start with Windows on and off; `peep view <file>...` previews files without Explorer (several step like a
/// multi-file selection) and exits;
/// `peep open <path>` asks the running Peep to preview a path (for other apps, such as Scout). The hidden
/// `peep read-pdf-outline <page count>` (the file on stdin) is the child that reads a PDF's Contents for Peep
/// (`peep_viewer::pdf_outline`), started before anything else so it costs only its own work.
fn main() -> Result<()> {
    let mut args = std::env::args_os().skip(1);
    let command = args.next().unwrap_or_default();
    if command == peep_viewer::pdf_outline::CHILD_COMMAND {
        std::process::exit(peep_viewer::pdf_outline::child_main(args));
    }
    // The front copy reads outlines: the resident copy (peep-uia.exe) can't be started with CreateProcess, and the
    // child needs no UIAccess.
    match sill::uiaccess::front_exe() {
        Ok(exe) => peep_viewer::pdf_outline::enable(exe, app::log),
        Err(error) => app::log(&format!("pdf contents: off, couldn't find Peep's exe ({error})")),
    }
    // Every Peep process remembers pins, `peep view` too; each write merges into the file as it is then (`pdf_pins`).
    if let Some(file) = settings::pinned_contents_path() {
        peep_viewer::pdf_pins::enable(file);
    }
    if let Some("enable-startup" | "disable-startup") = command.to_str() {
        return startup::set(command == "enable-startup");
    }
    if let Some(one_shot @ ("view" | "open")) = command.to_str()
        && sill::uiaccess::refuse_one_shot(one_shot, app::log)
    {
        return Ok(());
    }
    unsafe {
        if let Err(error) = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) {
            // Windows may already have fixed the process DPI context through its manifest or host.
            app::log(&format!("DPI awareness: {error}"));
        }
        OleInitialize(None)?;
        if command == "view" {
            let paths: Vec<_> =
                args.filter_map(|arg| path_argument(Some(arg))).map(|path| std::path::absolute(&path).unwrap_or(path)).collect();
            if paths.is_empty() {
                app::log("peep view: no path given");
                return Ok(());
            }
            return app::run(paths, None);
        }
        if command == "open" {
            let Some(path) = path_argument(args.next()) else {
                app::log("peep open: no path given");
                return Ok(());
            };
            let path = std::path::absolute(&path).unwrap_or(path);
            // An explicit return window avoids guessing from foreground state after process startup.
            let return_to = if args.next().as_deref() == Some(std::ffi::OsStr::new("--return-to")) {
                args.next()
                    .and_then(|v| v.to_str()?.parse::<isize>().ok())
                    .map(|v| HWND(v as *mut _))
                    .filter(|h| IsWindow(Some(*h)).as_bool())
            } else {
                None
            };
            // Ask the running Peep to preview it; with none running, preview it alone like `peep view`.
            if let Some((host, pid)) = sill::single::resident(app::HOST_CLASS) {
                // The caller is usually in front (Scout started this process), and Peep can only take the keyboard
                // from a background process if the sender allows it first.
                if let Err(error) = AllowSetForegroundWindow(pid) {
                    app::log(&format!("peep open: couldn't grant foreground permission: {error}"));
                }
                let wide: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
                let data = COPYDATASTRUCT {
                    dwData: app::COPYDATA_OPEN,
                    cbData: wide.len() as u32 * size_of::<u16>() as u32,
                    lpData: wide.as_ptr() as *mut _,
                };
                let mut result = 0;
                let sent = SendMessageTimeoutW(
                    host,
                    WM_COPYDATA,
                    WPARAM(return_to.map_or(0, |h| h.0 as usize)),
                    LPARAM(&data as *const _ as isize),
                    SMTO_ABORTIFHUNG,
                    OPEN_TIMEOUT_MS,
                    Some(&mut result),
                );
                if sent.0 != 0 && result == 1 {
                    return Ok(());
                }
                app::log("peep open: resident did not accept the preview request (send failed, timed out, or was rejected)");
                return Err(windows::core::Error::new(windows::Win32::Foundation::E_FAIL, "Couldn't open this file"));
            }
            return app::run(vec![path], return_to);
        }
        // The resident path (a start or `quit`); `view`, `open`, and the startup commands returned above. The
        // supervisor's child skips the probe and the mutex: its supervisor holds the mutex for its whole life, so a
        // start during a crash or recycle restart finds Peep running instead of starting a second copy.
        let mut _single = None;
        if !sill::supervise::supervised() {
            // The probe for a running copy comes before the hand-off so the front copy never starts a resident just
            // to quit one.
            if let Claim::Running(host, _) = Claim::decide(SINGLE_INSTANCE, app::HOST_CLASS, app::log) {
                return signal_quit(&command, host);
            }
            if command == "quit" {
                return Ok(());
            }
            if let Some(code) = sill::uiaccess::enter_resident("Peep", app::log).exit_code() {
                std::process::exit(code);
            }
            // Still the guard for two starts racing past the probe. Held here, before the supervisor starts.
            _single = Some(CreateMutexW(None, false, SINGLE_INSTANCE)?);
            // A name already taken is another start racing this one, or a squatter; `decide` tells which.
            if GetLastError() == ERROR_ALREADY_EXISTS
                && let Claim::Running(host, _) = Claim::decide(SINGLE_INSTANCE, app::HOST_CLASS, app::log)
            {
                return signal_quit(&command, host);
            }
        }
        if let sill::supervise::Role::Supervisor(code) = sill::supervise::run("Peep", app::log) {
            std::process::exit(code);
        }
        app::run(Vec::new(), None)?;
        if sill::supervise::recycle_requested() {
            app::log("recycle: exiting");
            std::process::exit(sill::supervise::RECYCLE_EXIT_CODE);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::{OsString, PathBuf, path_argument};
    use std::os::windows::ffi::{OsStrExt, OsStringExt};

    #[test]
    fn path_argument_preserves_windows_paths_and_uses_only_the_first_argument() {
        assert_eq!(path_argument(None), None);
        assert_eq!(path_argument(Some(OsString::new())), None);

        let path = PathBuf::from(r"folder\relative.txt");
        let mut args = [OsString::from(r"folder\relative.txt"), OsString::from("ignored")].into_iter();
        assert_eq!(path_argument(args.next()), Some(path.clone()));
        assert_eq!(args.count(), 1);

        let unicode = path_argument(Some(OsString::from("café.txt"))).unwrap();
        assert_eq!(unicode.to_str(), Some("café.txt"));

        let non_unicode = OsString::from_wide(&[0xD800]);
        let path = path_argument(Some(non_unicode)).unwrap();
        assert!(path.to_str().is_none());
        assert_eq!(path.as_os_str().encode_wide().collect::<Vec<_>>(), vec![0xD800_u16]);
    }
}
