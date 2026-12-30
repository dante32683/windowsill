#![cfg_attr(windows, windows_subsystem = "windows")]

#[cfg(windows)]
mod platform;

/// Every positive wait in a test takes this bound: it exists only to end a hang, so it is long enough for a loaded
/// gate machine (`docs/testing.md`, intro). The same name and value as `peep_viewer::style::UNHURRIED`.
#[cfg(all(test, windows))]
const UNHURRIED: std::time::Duration = std::time::Duration::from_secs(60);

#[cfg(windows)]
fn main() {
    if let Err(error) = run() {
        platform::paths::log(&format!("startup failed: {error}"));
        // Match Scout's native startup failure notice: rendering may be unavailable.
        // The quit command must never open a dialog.
        if !std::env::args().skip(1).any(|arg| arg == "quit") {
            sill::message::show(
                "Banners",
                "Couldn't start Banners. See the log in %LOCALAPPDATA%\\Banners.",
                sill::message::Icon::Error,
            );
        }
    }
}

/// The supervisor runs before `platform::app::run` sets up the data folder, so it does that first (what `run`
/// does too, so doing it twice is harmless), then writes through Banners' own log.
#[cfg(windows)]
fn supervisor_log(message: &str) {
    // Without the folder there is no log to write; `paths::log` then does nothing.
    let _ = platform::paths::initialize();
    platform::paths::log(message);
}

/// The supervisor's last step when Banners died and won't restart: the apps it handled get Windows' banners back.
#[cfg(windows)]
fn restore_after_death() {
    if let Err(error) = platform::paths::initialize() {
        eprintln!("Banners' data folder: {error}");
        return;
    }
    platform::app::restore_journaled("after Banners stopped");
}

/// The mutex a start creates to tell a second start a copy is running (checked with the controller window).
#[cfg(windows)]
const SINGLE_INSTANCE: windows::core::PCWSTR = windows::core::w!("Local\\DanteMartin.Banners");

#[cfg(windows)]
fn run() -> windows::core::Result<()> {
    use sill::single::Claim;
    use windows::Win32::{
        Foundation::{CloseHandle, ERROR_ALREADY_EXISTS, GetLastError, LPARAM, WPARAM},
        System::{
            Ole::{OleInitialize, OleUninitialize},
            Threading::CreateMutexW,
            WinRT::{RO_INIT_SINGLETHREADED, RoInitialize, RoUninitialize},
        },
        UI::{
            HiDpi::{DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext},
            WindowsAndMessaging::{PostMessageW, WM_CLOSE},
        },
    };
    if std::env::args().skip(1).any(|arg| arg == "quit") {
        if let Some((window, _)) = sill::single::resident(*platform::app::CONTROLLER_CLASS) {
            unsafe {
                PostMessageW(Some(window), WM_CLOSE, WPARAM(0), LPARAM(0))?;
            }
        }
        return Ok(());
    }
    if let sill::supervise::Role::Supervisor(code) =
        sill::supervise::run_with("Banners", supervisor_log, restore_after_death)
    {
        std::process::exit(code);
    }
    let single = unsafe { CreateMutexW(None, false, SINGLE_INSTANCE)? };
    // A name already taken is another start racing this one, or a squatter; `decide` tells which.
    if unsafe { GetLastError() } == ERROR_ALREADY_EXISTS
        && let Claim::Running(..) = Claim::decide(
            SINGLE_INSTANCE,
            *platform::app::CONTROLLER_CLASS,
            supervisor_log,
        )
    {
        unsafe {
            // The process exits next, which closes the handle anyway.
            let _ = CloseHandle(single);
        }
        return Ok(());
    }
    unsafe {
        // Fails only when the manifest already set the same awareness (assets/app.manifest).
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        OleInitialize(None)?;
        RoInitialize(RO_INIT_SINGLETHREADED)?;
    }
    let result = platform::app::run();
    unsafe {
        RoUninitialize();
        OleUninitialize();
        // Shutdown: the process exits next and releases the mutex either way.
        let _ = CloseHandle(single);
    }
    result
}

#[cfg(not(windows))]
fn main() {
    eprintln!("Banners runs on Windows.");
}
