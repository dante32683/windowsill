//! The tray icon and its menu.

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

pub const WM_TRAY: u32 = WM_APP + 3;
const OPEN_FOLDER: usize = 1;
const STARTUP: usize = 2;
const QUIT: usize = 3;
const EDIT_SETTINGS: usize = 4;
const OPEN_LOG: usize = 5;
const COPY_DIAGNOSTICS: usize = 6;
const SHORTCUTS: usize = 7;
const UPDATES: usize = 8;
/// The capture timer's items, one per `countdown::TRAY_SECONDS` entry, from this ID up.
const TIMER_FIRST: usize = 10;
/// Glimpse has one tray icon; this is its ID within the host window (`NOTIFYICONDATAW::uID`).
const ICON_UID: u32 = 1;
/// With the default (pre-v4) tray protocol, lParam's low word holds the mouse message.
const LOWORD_MASK: isize = 0xFFFF;

/// The tray shows the app's own logo: the icon `build.rs` embeds as resource 1, winresource's
/// default application icon ID, so the tray, Start, and Explorer all show the same picture.
const APP_ICON_ID: usize = 1;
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
    NOTIFYICONDATAW { cbSize: size_of::<NOTIFYICONDATAW>() as u32, hWnd: host, uID: ICON_UID, ..Default::default() }
}

pub fn add(host: HWND) -> Result<()> {
    sill::menu::force_dark_menus();
    let mut nid = data(host);
    nid.uFlags = NIF_ICON | NIF_MESSAGE | NIF_TIP;
    nid.uCallbackMessage = WM_TRAY;
    nid.hIcon = create_icon()?;
    for (slot, unit) in nid.szTip.iter_mut().zip("Glimpse".encode_utf16()) {
        *slot = unit;
    }
    unsafe { Shell_NotifyIconW(NIM_ADD, &nid).ok() }
}

pub fn notify(host: HWND, text: &str) {
    let mut nid = data(host);
    nid.uFlags = NIF_INFO;
    nid.dwInfoFlags = NIIF_WARNING | NIIF_NOSOUND;
    let title_len = nid.szInfoTitle.len() - 1;
    for (slot, unit) in nid.szInfoTitle.iter_mut().take(title_len).zip("Glimpse".encode_utf16()) {
        *slot = unit;
    }
    let text_len = nid.szInfo.len() - 1;
    for (slot, unit) in nid.szInfo.iter_mut().take(text_len).zip(text.encode_utf16()) {
        *slot = unit;
    }
    unsafe {
        // This is already the last-resort way to report a failure; the log line below still records it.
        let _ = Shell_NotifyIconW(NIM_MODIFY, &nid);
    }
    app::log(&format!("notice: {text}"));
}

/// What a failed `sill::launch` reports, from the launch thread: a log line and a tray balloon (`host` owns the
/// tray icon), since the launch doesn't wait and the card may be gone by then.
pub fn launch_failed(host: HWND, message: &'static str) -> impl FnOnce(windows::core::Error) + Send + 'static {
    let host = host.0 as isize;
    move |error| {
        app::log(&format!("{message}: {error}"));
        notify(HWND(host as *mut _), message);
    }
}

pub fn remove(host: HWND) {
    unsafe {
        // At exit; if Explorer already lost the icon, there's nothing left to delete.
        let _ = Shell_NotifyIconW(NIM_DELETE, &data(host));
    }
}

/// Opens `config.json` in its default app, started through Explorer so the editor doesn't get Glimpse's rights
/// (`sill::launch`).
fn edit_settings(host: HWND) {
    const FAILED: &str = sill::about::OPEN_SETTINGS_FAILED;
    let Some(path) = crate::config::settings_file() else {
        app::log("edit settings: config.json isn't there");
        notify(host, FAILED);
        return;
    };
    let host = host.0 as isize;
    sill::launch::open(&path, move |error| {
        app::log(&format!("{FAILED}: {error}"));
        notify(HWND(host as *mut _), FAILED);
    });
}

/// Glimpse's name, version, and log for the menu's About group.
/// Whether the daily update check is on (`sill::update`), stored in `config.json`.
pub fn updates_on() -> bool {
    sill::update::enabled(crate::config::path().as_deref())
}

fn about() -> About {
    About { app: "Glimpse", log: app::log_path().unwrap_or_default() }
}

pub fn handle(host: HWND, lparam: LPARAM) {
    let event = (lparam.0 & LOWORD_MASK) as u32;
    if event != WM_LBUTTONUP && event != WM_RBUTTONUP {
        return;
    }
    unsafe {
        let Ok(menu) = CreatePopupMenu() else { return };
        // The menu calls below only fail when the system is out of resources; the menu then shows with fewer
        // items (or not at all) and nothing is lost. SetForegroundWindow and the WM_NULL post are the
        // documented TrackPopupMenu workaround so the menu closes when you click away.
        // Each label stays alive until TrackPopupMenu has returned, below.
        let timer_labels: Vec<Vec<u16>> = crate::countdown::TRAY_SECONDS
            .iter()
            .map(|s| crate::countdown::action_label(*s).encode_utf16().chain([0]).collect())
            .collect();
        for (offset, label) in timer_labels.iter().enumerate() {
            let _ = AppendMenuW(menu, MF_STRING, TIMER_FIRST + offset, PCWSTR(label.as_ptr()));
        }
        let _ = AppendMenuW(menu, MF_SEPARATOR, 0, None);
        let _ = AppendMenuW(menu, MF_STRING, OPEN_FOLDER, w!("Open folder"));
        // The suite's settings rows: the two toggles, then Edit settings… (`docs/design.md`, rule 10).
        let check = if startup::enabled() { MF_CHECKED } else { MF_UNCHECKED };
        let _ = AppendMenuW(menu, MF_STRING | check, STARTUP, w!("Start with Windows"));
        let updates = if updates_on() { MF_CHECKED } else { MF_UNCHECKED };
        let _ = AppendMenuW(menu, MF_STRING | updates, UPDATES, &HSTRING::from(sill::update::MENU_ITEM));
        let _ = AppendMenuW(menu, MF_STRING, EDIT_SETTINGS, &HSTRING::from(about::EDIT_SETTINGS));
        let _ = AppendMenuW(menu, MF_STRING, SHORTCUTS, &HSTRING::from(sill::shortcuts::MENU_ITEM));
        let _ = AppendMenuW(menu, MF_STRING, OPEN_LOG, &HSTRING::from(about::OPEN_LOG));
        let _ = AppendMenuW(menu, MF_STRING, COPY_DIAGNOSTICS, &HSTRING::from(about::COPY_DIAGNOSTICS));
        let _ = AppendMenuW(menu, MF_STRING | MF_GRAYED, 0, &HSTRING::from(about().label()));
        let _ = AppendMenuW(menu, MF_SEPARATOR, 0, None);
        let _ = AppendMenuW(menu, MF_STRING, QUIT, w!("Quit Glimpse"));
        let mut pt = POINT::default();
        let _ = GetCursorPos(&mut pt);
        let _ = SetForegroundWindow(host);
        let choice = TrackPopupMenu(menu, TPM_RETURNCMD | TPM_NONOTIFY | TPM_RIGHTBUTTON, pt.x, pt.y, None, host, None);
        let _ = PostMessageW(Some(host), WM_NULL, WPARAM(0), LPARAM(0));
        let _ = DestroyMenu(menu);
        let choice = choice.0 as usize;
        let timer = (TIMER_FIRST..TIMER_FIRST + crate::countdown::TRAY_SECONDS.len()).contains(&choice);
        match choice {
            OPEN_FOLDER => app::push(Event::OpenFolder),
            EDIT_SETTINGS => edit_settings(host),
            STARTUP => {
                if let Err(e) = startup::set(!startup::enabled()) {
                    app::log(&format!("startup: {e}"));
                    notify(host, sill::startup::CHANGE_FAILED);
                }
            }
            UPDATES => {
                if let Err(e) = sill::update::toggle(crate::config::path().as_deref()) {
                    app::log(&format!("update check switch: {e}"));
                    notify(host, sill::update::TOGGLE_FAILED);
                }
            }
            SHORTCUTS => crate::hook::show_shortcuts(),
            // Both failures show in the tray balloon with sill's wording, as Stash shows them in its panel.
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
            QUIT => app::push(Event::Quit),
            id if timer => crate::countdown::toggle(host, crate::countdown::TRAY_SECONDS[id - TIMER_FIRST]),
            _ => {}
        }
        // The tray menu is a use, so its close can bring the first-use card: after the choice has run, so the card
        // never covers a box it raised, and never while a countdown (the timer items start one), the picker, or a
        // recording is under way, where the card would land in the capture.
        let capturing = crate::countdown::is_running() || crate::overlay::is_open() || app::is_recording();
        if choice != QUIT && !capturing {
            sill::shortcuts::used();
        }
    }
}
