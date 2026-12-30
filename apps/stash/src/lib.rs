//! Stash, the clipboard history app, as a library: `src/main.rs` runs it as is, and a private build runs it with an
//! [`extension::Extension`] that adds its own features through that seam.

mod app;
mod caret;
mod clip;
mod config;
mod copy_source;
mod dismiss;
pub mod extension;
mod filecheck;
mod hook;
mod icons;
mod image;
mod integrity;
mod keys;
mod notification;
mod panel;
mod panel_key;
mod paste;
mod paste_as;
mod preview;
mod reader;
mod rows;
mod search;
mod spring;
mod startup;
mod store;
mod style;
mod surface;

/// Every positive wait in a test takes this bound: it exists only to end a hang, so it is long enough for a loaded
/// gate machine (`docs/testing.md`, intro). The same name and value as `peep_viewer::style::UNHURRIED`.
#[cfg(test)]
pub(crate) const UNHURRIED: std::time::Duration = std::time::Duration::from_secs(60);

use sill::single::Claim;
use windows::{
    Win32::{
        Foundation::{ERROR_ALREADY_EXISTS, GetLastError, HWND, LPARAM, WPARAM},
        System::{Ole::OleInitialize, Threading::CreateMutexW},
        UI::{
            HiDpi::{DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext},
            WindowsAndMessaging::{AllowSetForegroundWindow, PostMessageW, WM_CLOSE},
        },
    },
    core::{PCWSTR, Result, w},
};

const SINGLE_INSTANCE: PCWSTR = w!("Local\\StashSingleInstance");

/// What a start does when a copy is already running, whose verified host window is `host` in process `pid`:
/// `open` and `quit` signal it, anything else does nothing.
fn signal_for(host: HWND, pid: u32, command: &str) -> Result<()> {
    match command {
        "open" => signal_running_instance(host, pid, app::WM_OPEN, hook::now_ticks() as isize),
        "quit" => signal_running_instance(host, pid, WM_CLOSE, 0),
        _ => Ok(()),
    }
}

fn signal_running_instance(host: HWND, pid: u32, message: u32, lparam: isize) -> Result<()> {
    unsafe {
        // Windows can deny the foreground grant; the existing instance checks focus before showing.
        let _ = AllowSetForegroundWindow(pid);
        PostMessageW(Some(host), message, WPARAM(0), LPARAM(lparam))?;
    }
    Ok(())
}

/// `stash` starts the app; `stash open` opens the panel, starting the app first if needed;
/// `stash quit` closes the running app. Other commands go to the extension, if there is one.
pub fn main(extension: Option<Box<dyn extension::Extension>>) {
    if let Err(e) = run(extension) {
        app::log(&format!("startup failed: {e}"));
        app::show_message("Couldn't start Stash. Try restarting Stash.");
        // Not 1: the supervisor restarts a crash, and would repeat this message.
        std::process::exit(sill::supervise::NO_RESTART_EXIT_CODE);
    }
}

fn run(mut extension: Option<Box<dyn extension::Extension>>) -> Result<()> {
    let command = std::env::args().nth(1).unwrap_or_default();
    match command.as_str() {
        "enable-startup" | "disable-startup" => {
            const RETIRED: &str =
                "Start with Windows is now set in Windows Settings > Apps > Startup (Stash's More menu opens it).";
            app::log(RETIRED);
            app::show_message(RETIRED);
            std::process::exit(1);
        }
        // Flags (the supervisor's `--supervised` child) are Stash's own runs, not commands.
        verb if verb.is_empty() || verb.starts_with('-') || verb == "open" || verb == "quit" => {}
        verb => {
            if let Some(extension) = extension.as_mut() {
                let settings = config::load(Some(extension.as_ref())).settings;
                if let Some(code) = extension.command(verb, settings.as_ref()) {
                    std::process::exit(code);
                }
            }
        }
    }
    unsafe {
        // A manifest or earlier initialization may already have set awareness; that denial is harmless.
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        // The supervisor's child skips the probe, the hand-off, and the mutex: its supervisor holds the mutex for its
        // whole life, so a start during a crash or recycle restart finds Stash running instead of starting a second
        // copy.
        let mut _single = None;
        if !sill::supervise::supervised() {
            // A running copy gets `open` or `quit` and this process ends. The probe comes before the hand-off so the
            // front copy never starts a resident just to signal one.
            if let Claim::Running(host, pid) = Claim::decide(SINGLE_INSTANCE, app::HOST_CLASS, app::log) {
                return signal_for(host, pid, &command);
            }
            // `quit` only signals a running copy.
            if command == "quit" {
                return Ok(());
            }
            if let Some(code) = sill::uiaccess::enter_resident("Stash", app::log).exit_code() {
                std::process::exit(code);
            }
            // Still the guard for two starts racing past the probe. Held here, before the supervisor starts.
            _single = Some(CreateMutexW(None, false, SINGLE_INSTANCE)?);
            // A name already taken is another start racing this one, or a squatter; `decide` tells which.
            if GetLastError() == ERROR_ALREADY_EXISTS
                && let Claim::Running(host, pid) = Claim::decide(SINGLE_INSTANCE, app::HOST_CLASS, app::log)
            {
                return signal_for(host, pid, &command);
            }
        }
        if sill::uiaccess::active() {
            flip::heif::beside_exe_only();
        }
        // A startup failure exits 2 (see `main`) so it isn't restarted.
        if let sill::supervise::Role::Supervisor(code) = sill::supervise::run("Stash", app::log) {
            std::process::exit(code);
        }
        OleInitialize(None)?;
        sill::log::set_app_log(app::log);
        // A restart comes back closed, whatever the first start asked (`stash open` passes `open` on).
        app::run(command == "open" && !sill::supervise::restarted(), extension)?;
        if sill::supervise::recycle_requested() {
            app::log("recycle: exiting");
            std::process::exit(sill::supervise::RECYCLE_EXIT_CODE);
        }
        Ok(())
    }
}
