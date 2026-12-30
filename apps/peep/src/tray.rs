//! The tray icon and its menu: Start with Windows, the About group (log, diagnostics, version, undo history), and Quit Peep. Copied from Glimpse's tray.

use crate::app::{self, Event};
use crate::startup;
use sill::about::{self, About};
use windows::{
    Win32::{
        Foundation::{HWND, LPARAM, POINT, WPARAM},
        System::LibraryLoader::GetModuleHandleW,
        UI::{
            Shell::{
                NIF_ICON, NIF_INFO, NIF_MESSAGE, NIF_TIP, NIIF_NOSOUND, NIIF_WARNING, NIM_ADD, NIM_DELETE, NIM_MODIFY,
                NOTIFYICONDATAW, Shell_NotifyIconW,
            },
            WindowsAndMessaging::*,
        },
    },
    core::{HSTRING, PCWSTR, Result, w},
};

// Private host message slot 3 is reserved for shell tray callbacks.
pub const WM_TRAY: u32 = WM_APP + 3;
/// Set once the keyboard hook fails; the tooltip and menu then say previews are off.
static UNAVAILABLE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
/// The key Peep's hook claims, named in the notice when Windows refuses the hook.
const PREVIEW_KEY: &str = "Space";
const UNAVAILABLE_TIP: &str = "Peep - preview unavailable";
// Local popup command IDs; zero means that TrackPopupMenu was cancelled.
const STARTUP: usize = 1;
const QUIT: usize = 2;
const OPEN_LOG: usize = 3;
const COPY_DIAGNOSTICS: usize = 4;
const SHORTCUTS: usize = 5;
const CLEAR_UNDO_HISTORY: usize = 6;
const UPDATES: usize = 7;

/// The tray shows the app's own logo: the icon `build.rs` embeds as resource 1, winresource's
/// default application icon ID, so the tray, Start, and Explorer all show the same picture.
const APP_ICON_ID: usize = 1;
// Stable Shell_NotifyIcon identity within Peep's host window.
const TRAY_ICON_ID: u32 = 1;
// Shell tray callback protocol stores the mouse message in lParam's low word.
const LOWORD_MASK: isize = 0xFFFF;
// LR_SHARED: the system owns the loaded icon, so re-adding it after an Explorer restart leaks nothing.

fn create_icon() -> Result<HICON> {
    unsafe {
        let size = GetSystemMetrics(SM_CXSMICON);
        let module = GetModuleHandleW(PCWSTR::null())?;
        let icon = LoadImageW(Some(module.into()), PCWSTR(APP_ICON_ID as *const u16), IMAGE_ICON, size, size, LR_SHARED)?;
        Ok(HICON(icon.0))
    }
}

fn data(host: HWND) -> NOTIFYICONDATAW {
    NOTIFYICONDATAW { cbSize: size_of::<NOTIFYICONDATAW>() as u32, hWnd: host, uID: TRAY_ICON_ID, ..Default::default() }
}

pub fn add(host: HWND) -> Result<()> {
    // Windows has no public switch for dark popup menus, and the rest of Peep is always dark.
    sill::menu::force_dark_menus();
    let mut nid = data(host);
    nid.uFlags = NIF_ICON | NIF_MESSAGE | NIF_TIP;
    nid.uCallbackMessage = WM_TRAY;
    nid.hIcon = create_icon()?;
    for (slot, unit) in nid
        .szTip
        .iter_mut()
        .zip(if UNAVAILABLE.load(std::sync::atomic::Ordering::Relaxed) { UNAVAILABLE_TIP } else { "Peep" }.encode_utf16())
    {
        *slot = unit;
    }
    unsafe { Shell_NotifyIconW(NIM_ADD, &nid).ok() }
}

pub fn remove(host: HWND) {
    unsafe {
        // The shell may already have removed the icon during Explorer shutdown.
        let _ = Shell_NotifyIconW(NIM_DELETE, &data(host));
    }
}

pub fn handle(host: HWND, lparam: LPARAM) {
    let event = (lparam.0 & LOWORD_MASK) as u32;
    if event != WM_LBUTTONUP && event != WM_RBUTTONUP {
        return;
    }
    // Read before the menu opens, so its line is the store as it is now.
    let undo_history = preview_card::undo_history::row(app::log);
    unsafe {
        let Ok(menu) = CreatePopupMenu() else { return };
        let choice = (|| -> Result<_> {
            if UNAVAILABLE.load(std::sync::atomic::Ordering::Relaxed) {
                AppendMenuW(menu, MF_STRING | MF_GRAYED, 0, w!("Preview unavailable"))?;
            }
            let check = if startup::enabled() { MF_CHECKED } else { MF_UNCHECKED };
            AppendMenuW(menu, MF_STRING | check, STARTUP, w!("Start with Windows"))?;
            let updates = if updates_on() { MF_CHECKED } else { MF_UNCHECKED };
            AppendMenuW(menu, MF_STRING | updates, UPDATES, &HSTRING::from(sill::update::MENU_ITEM))?;
            AppendMenuW(menu, MF_STRING, SHORTCUTS, &HSTRING::from(sill::shortcuts::MENU_ITEM))?;
            AppendMenuW(menu, MF_STRING, OPEN_LOG, &HSTRING::from(about::OPEN_LOG))?;
            AppendMenuW(menu, MF_STRING, COPY_DIAGNOSTICS, &HSTRING::from(about::COPY_DIAGNOSTICS))?;
            AppendMenuW(menu, MF_STRING | MF_GRAYED, 0, &HSTRING::from(about().label()))?;
            AppendMenuW(menu, MF_STRING | MF_GRAYED, 0, &HSTRING::from(undo_history.line.as_str()))?;
            let clear = if undo_history.enabled { MF_STRING } else { MF_STRING | MF_GRAYED };
            AppendMenuW(menu, clear, CLEAR_UNDO_HISTORY, &HSTRING::from(undo_history.item))?;
            AppendMenuW(menu, MF_SEPARATOR, 0, None)?;
            AppendMenuW(menu, MF_STRING, QUIT, w!("Quit Peep"))?;
            let mut pt = POINT::default();
            GetCursorPos(&mut pt)?;
            // Foreground activation is best effort; Windows may deny it under its focus policy.
            let _ = SetForegroundWindow(host);
            let choice = TrackPopupMenu(menu, TPM_RETURNCMD | TPM_NONOTIFY | TPM_RIGHTBUTTON, pt.x, pt.y, None, host, None);
            // Shell menu dismissal workaround; failure only omits this redundant wake-up.
            let _ = PostMessageW(Some(host), WM_NULL, WPARAM(0), LPARAM(0));
            Ok(choice)
        })();
        if let Err(error) = DestroyMenu(menu) {
            app::log(&format!("tray menu cleanup: {error}"));
        }
        let choice = match choice {
            Ok(choice) => choice,
            Err(error) => {
                app::log(&format!("tray menu: {error}"));
                return;
            }
        };
        let choice = choice.0 as usize;
        match choice {
            STARTUP => {
                let on = !startup::enabled();
                // `startup::set` has logged why.
                if startup::set(on).is_err() {
                    notify(host, sill::startup::CHANGE_FAILED);
                }
            }
            UPDATES => {
                if let Err(error) = sill::update::toggle(crate::settings::path().as_deref()) {
                    app::log(&format!("update check switch: {error}"));
                    notify(host, sill::update::TOGGLE_FAILED);
                }
            }
            SHORTCUTS => crate::shortcuts::show(),
            // The About group's failures show in the tray balloon in the suite's words, as Stash shows them in its
            // panel; the log keeps the error.
            OPEN_LOG => {
                if let Err(error) = about().open_log(launch_failed(host, about::OPEN_LOG_FAILED)) {
                    app::log(&format!("{}: {error}", about::OPEN_LOG_FAILED));
                    notify(host, about::OPEN_LOG_FAILED);
                }
            }
            COPY_DIAGNOSTICS => {
                if let Err(error) = about::copy_text(host, &about().diagnostics()) {
                    app::log(&format!("{}: {error}", about::COPY_DIAGNOSTICS_FAILED));
                    notify(host, about::COPY_DIAGNOSTICS_FAILED);
                }
            }
            CLEAR_UNDO_HISTORY => {
                if let Some(Err(error)) = undo_history.ask_and_run(host, "Peep") {
                    app::log(&format!("clear undo history: {error}"));
                    notify(host, undo_history.failed);
                }
            }
            QUIT => app::push(Event::Quit),
            _ => {}
        }
        // The tray menu is a use, so its close can bring the first-use card: after the choice has run, so the card
        // never covers the question Clear undo history raised.
        if choice != QUIT {
            sill::shortcuts::used();
        }
    }
}

/// Whether the daily update check is on (`sill::update`), stored in Peep's settings file.
pub fn updates_on() -> bool {
    sill::update::enabled(crate::settings::path().as_deref())
}

/// Peep's name, version, and log for the menu's About group.
fn about() -> About {
    About { app: "Peep", log: app::log_path().unwrap_or_default() }
}

/// Reuse the native tray balloon, as Glimpse does for a startup-toggle failure.
pub fn notify(host: HWND, message: &str) {
    let mut nid = data(host);
    nid.uFlags = NIF_INFO;
    nid.dwInfoFlags = NIIF_WARNING | NIIF_NOSOUND;
    // The last slot of each buffer stays the terminating zero, however long the text.
    let title_len = nid.szInfoTitle.len() - 1;
    for (slot, unit) in nid.szInfoTitle.iter_mut().take(title_len).zip("Peep".encode_utf16()) {
        *slot = unit;
    }
    let text_len = nid.szInfo.len() - 1;
    for (slot, unit) in nid.szInfo.iter_mut().take(text_len).zip(message.encode_utf16()) {
        *slot = unit;
    }
    unsafe {
        // Best-effort shell notification: failure leaves the checked task state authoritative.
        let _ = Shell_NotifyIconW(NIM_MODIFY, &nid);
    }
}

/// What a failed `sill::launch` reports, from the launch thread: a log line and a tray balloon (`host` owns the
/// tray icon), since the launch doesn't wait for Explorer.
fn launch_failed(host: HWND, message: &'static str) -> impl FnOnce(windows::core::Error) + Send + 'static {
    let host = host.0 as isize;
    move |error| {
        app::log(&format!("{message}: {error}"));
        notify(HWND(host as *mut _), message);
    }
}

/// The tray balloon for a failure the preview card reports after it closed (`Card::menu_picked`'s Open with),
/// callable from the launch thread; the card has logged the details.
pub fn late_failure(host: HWND) -> impl FnOnce(&'static str) + Send + 'static {
    let host = host.0 as isize;
    move |message| notify(HWND(host as *mut _), message)
}

pub fn unavailable(host: HWND) {
    if !UNAVAILABLE.swap(true, std::sync::atomic::Ordering::Relaxed) {
        let mut nid = data(host);
        nid.uFlags = NIF_TIP;
        for (slot, unit) in nid.szTip.iter_mut().zip(UNAVAILABLE_TIP.encode_utf16()) {
            *slot = unit;
        }
        unsafe {
            // The tooltip is a secondary cue; the balloon below and the menu's grayed item still say previews are off.
            let _ = Shell_NotifyIconW(NIM_MODIFY, &nid);
        }
        notify(host, &sill::hotkey::hook_refused_notice(PREVIEW_KEY, "Peep"));
    }
}
