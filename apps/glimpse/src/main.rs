#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod app;
mod capture;
mod card;
mod config;
mod countdown;
mod edit;
mod gesture;
mod hook;
mod naming;
mod outcome;
mod output;
mod overlay;
mod pill;
mod record;
mod spring;
mod startup;
mod surface;
mod theme;
mod tip;
mod tray;

use sill::single::Claim;
use std::time::Duration;
use windows::{
    Win32::{
        Foundation::{HWND, LPARAM, WPARAM},
        System::Ole::OleInitialize,
        UI::{
            HiDpi::{DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext},
            WindowsAndMessaging::{AllowSetForegroundWindow, PostMessageW, WM_CLOSE},
        },
    },
    core::{PCWSTR, Result, w},
};

/// Hands a command to the Glimpse that's already running, whose verified host window is `host` in process `pid`.
/// Exits 1 when it can't be delivered, so a script calling `glimpse quit` or `glimpse capture` learns that nothing
/// happened.
fn signal_running_instance(host: HWND, pid: u32, message: u32, wparam: usize) {
    unsafe {
        // Lets the running app's picker or editor come to the front; without it they only open behind.
        let _ = AllowSetForegroundWindow(pid);
        if let Err(e) = PostMessageW(Some(host), message, WPARAM(wparam), LPARAM(0)) {
            eprintln!("Couldn't reach the running Glimpse: {e}");
            std::process::exit(1);
        }
    }
}

const SINGLE_INSTANCE: PCWSTR = w!("Local\\GlimpseSingleInstance");

/// The arguments of `glimpse edit <saved> [--from <private copy>] [--unsaved]` for the corner card's click
/// (`edit.rs`), or None when the shot has no file to open. The saved file is the editor's subject, and the private
/// copy goes along with `--from`: the editor edits it in the subject's place when the subject isn't there to read (a
/// shot moved or deleted before the click; `edit/stand_in.rs`). Before the save lands, or when it failed, the subject
/// is the save's target with `--unsaved`, since a file of that name may be an older shot's.
pub(crate) fn edit_arguments(
    saved: Option<&std::path::Path>,
    private: Option<&std::path::Path>,
    target: Option<&std::path::Path>,
) -> Option<Vec<std::ffi::OsString>> {
    let (subject, unsaved) = match (saved, private, target) {
        (Some(saved), _, _) => (saved, false),
        (None, Some(_), Some(target)) => (target, true),
        _ => return None,
    };
    let mut arguments = vec![subject.as_os_str().to_owned()];
    if let Some(private) = private {
        arguments.extend(["--from".into(), private.as_os_str().to_owned()]);
    }
    if unsaved {
        arguments.push(crate::edit::UNSAVED.into());
    }
    Some(arguments)
}

/// The exe the editor runs: the front copy, never the resident, because CreateProcess can't start a uiAccess exe
/// (error 740); a dev build has no copy, so it starts itself. The front copy declares `uiAccess="false"`, and a
/// CreateProcess child of it was measured coming up at Medium without UIAccess (`docs/decisions.md`, 2026-11-14),
/// so the editor runs at normal rights. It is started directly rather than through Explorer like the opens in
/// `sill::launch`, since the child handle is what the card waits on. Every editor starts as a standby
/// (`edit/standby.rs`).
pub(crate) fn editor_exe() -> std::io::Result<std::path::PathBuf> {
    sill::uiaccess::front_exe()
}

/// Whether another copy has this start covered: a running one gets the pick or `quit` (a plain start asks nothing).
/// One still starting, with no window to ask, exits 1 for a command, like any other that couldn't be delivered.
fn covered_by(claim: Claim, start: Option<app::Pick>, command: &str) -> bool {
    let (host, pid) = match claim {
        Claim::Become => return false,
        Claim::Starting if start.is_some() || command == "quit" => {
            eprintln!("Glimpse is still starting. Try again in a moment.");
            std::process::exit(1);
        }
        Claim::Starting => return true,
        Claim::Running(host, pid) => (host, pid),
    };
    match start {
        Some(app::Pick::Shot) => signal_running_instance(host, pid, app::WM_CAPTURE, 0),
        Some(app::Pick::Record) => signal_running_instance(host, pid, app::WM_CAPTURE, app::RECORD),
        Some(app::Pick::Color) => signal_running_instance(host, pid, app::WM_CAPTURE, app::COLOR),
        None if command == "quit" => signal_running_instance(host, pid, WM_CLOSE, 0),
        None => {}
    }
    true
}

// A test clip; an hour is far past any smoke run.
const MAX_TEST_SECONDS: f64 = 3600.0;

fn stop_after(arg: Option<&str>) -> Option<Option<Duration>> {
    let Some(arg) = arg else { return Some(None) };
    let seconds = arg.parse::<f64>().ok()?;
    if seconds.is_finite() && (0.0..=MAX_TEST_SECONDS).contains(&seconds) {
        Some(Some(Duration::from_secs_f64(seconds)))
    } else {
        None
    }
}

/// `glimpse record-test <x> <y> <w> <h> <out.mp4> [seconds]` records that screen area with the real pill, for
/// `scripts/smoke.ps1`, until Stop is clicked or the seconds pass. It runs beside the installed app and exits 0
/// once the file is written.
fn record_test(args: &[String]) -> Result<()> {
    let number = |i: usize| args.get(i).and_then(|a| a.parse::<i32>().ok());
    let (Some(x), Some(y), Some(w), Some(h), Some(out)) = (number(0), number(1), number(2), number(3), args.get(4)) else {
        std::process::exit(2);
    };
    unsafe {
        // Fails only if awareness was already set (the manifest or an earlier call); either way it's set.
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        OleInitialize(None)?;
    }
    let Some(stop_after) = stop_after(args.get(5).map(String::as_str)) else {
        std::process::exit(2);
    };
    let ok = app::run_test_recording(capture::Rect { x, y, w, h }, out.into(), stop_after)?;
    std::process::exit(if ok { 0 } else { 1 });
}

/// `glimpse` starts the tray app; `glimpse capture` starts a capture and `glimpse record` starts or stops a
/// recording, starting the app first if needed; `glimpse quit` closes the running app; `glimpse enable-startup`
/// and `disable-startup` turn Start with Windows on and off; `glimpse edit <saved>` opens a shot in the card's editor
/// (`edit.rs`), as the corner card's click does.
fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let command = args.first().cloned().unwrap_or_default();
    if (command == "edit" || command == "record-test") && sill::uiaccess::refuse_one_shot(&command, app::log) {
        return Ok(());
    }
    ::markup::set_log(app::log);
    if command == "edit" {
        return edit::run();
    }
    if command == "record-test" {
        return record_test(&args[1..]);
    }
    let start = match command.as_str() {
        "capture" => Some(app::Pick::Shot),
        "record" => Some(app::Pick::Record),
        "color" => Some(app::Pick::Color),
        _ => None,
    };
    if command == "enable-startup" || command == "disable-startup" {
        if let Err(e) = startup::set(command == "enable-startup") {
            eprintln!("{e}");
            std::process::exit(1);
        }
        return Ok(());
    }
    unsafe {
        // Fails only if awareness was already set (the manifest or an earlier call); either way it's set.
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        // The supervisor's child skips the probe and the mutex: its supervisor holds the mutex for its whole life,
        // so a start during a crash or recycle restart finds Glimpse running instead of starting a second copy.
        if !sill::supervise::supervised() {
            // A running copy gets the command and this process ends. The probe comes before the hand-off so the
            // front copy never starts a resident just to signal one.
            if covered_by(Claim::decide(SINGLE_INSTANCE, app::HOST_CLASS, app::log), start, &command) {
                return Ok(());
            }
            // `quit` only signals a running copy.
            if command == "quit" {
                return Ok(());
            }
            if let Some(code) = sill::uiaccess::enter_resident("Glimpse", app::log).exit_code() {
                std::process::exit(code);
            }
            // Still the guard for two starts racing past the probe. Held here, before the supervisor starts.
            if covered_by(Claim::take(SINGLE_INSTANCE, app::HOST_CLASS, app::log)?, start, &command) {
                return Ok(());
            }
        }
        // `capture`, `record`, and `color` skip the supervisor: they exit 1 when the running copy can't be reached,
        // which it would take for a crash. (Started by one of them with no copy running, Glimpse runs without
        // restarts.)
        if start.is_none()
            && let sill::supervise::Role::Supervisor(code) = sill::supervise::run("Glimpse", app::log)
        {
            std::process::exit(code);
        }
        OleInitialize(None)?;
        sill::update::start(sill::update::App { name: "Glimpse", enabled: tray::updates_on, log: app::log });
        app::run(start)?;
        if sill::supervise::recycle_requested() {
            app::log("recycle: exiting");
            std::process::exit(sill::supervise::RECYCLE_EXIT_CODE);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_editor_opens_the_saved_file_or_stands_in_for_the_target() {
        use std::path::Path;
        let (saved, private, target) = (Path::new("a.webp"), Path::new("t.png"), Path::new("a-2.webp"));
        let strings = |arguments: Option<Vec<std::ffi::OsString>>| {
            arguments.map(|all| all.iter().map(|a| a.to_string_lossy().into_owned()).collect::<Vec<_>>())
        };
        assert_eq!(strings(edit_arguments(Some(saved), Some(private), Some(target))).unwrap(), ["a.webp", "--from", "t.png"]);
        assert_eq!(strings(edit_arguments(Some(saved), None, None)).unwrap(), ["a.webp"]);
        assert_eq!(
            strings(edit_arguments(None, Some(private), Some(target))).unwrap(),
            ["a-2.webp", "--from", "t.png", crate::edit::UNSAVED],
            "still saving, or the save failed"
        );
        assert_eq!(edit_arguments(None, None, Some(target)), None, "nothing to open");
    }

    #[test]
    fn test_duration_rejects_invalid_seconds() {
        // A fractional test clip checks that subsecond precision is retained.
        const TEST_SECONDS: f64 = 2.5;
        assert_eq!(stop_after(None), Some(None));
        assert_eq!(stop_after(Some("2.5")), Some(Some(Duration::from_secs_f64(TEST_SECONDS))));
        for arg in ["-1", "NaN", "inf", "abc", "3601"] {
            assert_eq!(stop_after(Some(arg)), None, "{arg}");
        }
    }
}
