//! The update balloon: a notification-area icon of its own, shown for one balloon on the check's thread and removed
//! once the balloon is clicked, dismissed, or timed out (or after `LIFETIME`), as Stash's temporary icon does
//! (`apps/stash/src/notification.rs`). A click opens the release page through the desktop Explorer. Keeping it
//! here, rather than on each app's own tray icon, needs no wiring in the apps' window procedures, and covers
//! Stash and Scout, which have no permanent icon.

use super::{App, Release};
use std::cell::RefCell;
use windows::{
    Win32::{
        Foundation::{HWND, LPARAM, LRESULT, WPARAM},
        System::LibraryLoader::GetModuleHandleW,
        UI::{
            Shell::{
                NIF_ICON, NIF_INFO, NIF_MESSAGE, NIF_TIP, NIIF_INFO, NIIF_RESPECT_QUIET_TIME,
                NIM_ADD, NIM_DELETE, NIN_BALLOONHIDE, NIN_BALLOONTIMEOUT, NIN_BALLOONUSERCLICK,
                NOTIFYICONDATAW, Shell_NotifyIconW,
            },
            WindowsAndMessaging::*,
        },
    },
    core::{PCWSTR, w},
};

const CLASS: PCWSTR = w!("SillUpdateNotice");
/// The icon's callback message.
const WM_NOTICE: u32 = WM_APP + 1;
const ICON_ID: u32 = 1;
const LIFETIME_TIMER: usize = 1;
/// The longest the icon stays when Explorer sends no dismissal (Stash's temporary icon allows 30 s; a release
/// notice may wait a little longer for a glance).
const LIFETIME_MS: u32 = 60_000;
/// winresource's default application icon ID, which every app's `build.rs` embeds.
const APP_ICON_ID: usize = 1;
/// The shell's callback protocol puts the event in lParam's low word.
const LOWORD_MASK: isize = 0xFFFF;

/// The release page the balloon opens, and the app's log, for the window procedure.
struct Open {
    url: String,
    log: fn(&str),
}

thread_local! {
    static OPEN: RefCell<Option<Open>> = const { RefCell::new(None) };
}

/// The balloon's words.
pub(super) fn text(release: &Release) -> String {
    format!(
        "windowsill {} is available. Click to open its release page.",
        release.version
    )
}

/// Shows the balloon and returns once it's gone.
pub(super) fn show(app: &App, release: &Release) {
    OPEN.with(|open| {
        *open.borrow_mut() = Some(Open {
            url: release.url.clone(),
            log: app.log,
        })
    });
    // SAFETY: a window and icon owned by this thread, created, pumped, and destroyed here; the message loop ends
    // when the window is destroyed.
    unsafe {
        let Ok(module) = GetModuleHandleW(PCWSTR::null()) else {
            return;
        };
        let class = WNDCLASSW {
            lpfnWndProc: Some(window_proc),
            hInstance: module.into(),
            lpszClassName: CLASS,
            ..Default::default()
        };
        // A second balloon in the same process finds the class already registered, which is fine.
        RegisterClassW(&class);
        let Ok(hwnd) = CreateWindowExW(
            WINDOW_EX_STYLE::default(),
            CLASS,
            w!(""),
            WINDOW_STYLE::default(),
            0,
            0,
            0,
            0,
            None,
            None,
            Some(module.into()),
            None,
        ) else {
            (app.log)("update check: couldn't create the notice window");
            return;
        };
        // A uiAccess resident is High integrity for an admin account; let Explorer's callbacks through.
        crate::uiaccess::allow_messages(hwnd, &[WM_NOTICE], app.log);
        let mut nid = data(hwnd);
        nid.uFlags = NIF_ICON | NIF_MESSAGE | NIF_TIP | NIF_INFO;
        nid.uCallbackMessage = WM_NOTICE;
        nid.hIcon = LoadImageW(
            Some(module.into()),
            PCWSTR(APP_ICON_ID as *const u16),
            IMAGE_ICON,
            GetSystemMetrics(SM_CXSMICON),
            GetSystemMetrics(SM_CYSMICON),
            LR_SHARED,
        )
        .map(|icon| HICON(icon.0))
        .or_else(|_| LoadIconW(None, IDI_APPLICATION))
        .unwrap_or_default();
        nid.dwInfoFlags = NIIF_INFO | NIIF_RESPECT_QUIET_TIME;
        write(&mut nid.szTip, app.name);
        write(&mut nid.szInfoTitle, app.name);
        write(&mut nid.szInfo, &text(release));
        if Shell_NotifyIconW(NIM_ADD, &nid).as_bool() {
            SetTimer(Some(hwnd), LIFETIME_TIMER, LIFETIME_MS, None);
            let mut msg = MSG::default();
            while GetMessageW(&mut msg, None, 0, 0).as_bool() {
                DispatchMessageW(&msg);
            }
        } else {
            (app.log)("update check: the notification area refused the notice");
            let _ = DestroyWindow(hwnd);
        }
    }
    OPEN.with(|open| *open.borrow_mut() = None);
}

fn data(hwnd: HWND) -> NOTIFYICONDATAW {
    NOTIFYICONDATAW {
        cbSize: size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: hwnd,
        uID: ICON_ID,
        ..Default::default()
    }
}

/// Copies `text` into a fixed field, cut to fit with its terminating zero.
fn write(field: &mut [u16], text: &str) {
    field.fill(0);
    let limit = field.len().saturating_sub(1);
    for (slot, unit) in field.iter_mut().take(limit).zip(text.encode_utf16()) {
        *slot = unit;
    }
}

unsafe extern "system" fn window_proc(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    // SAFETY: called by Windows on this thread for the notice window only.
    unsafe {
        match message {
            WM_NOTICE => {
                let event = (lparam.0 & LOWORD_MASK) as u32;
                if event == NIN_BALLOONUSERCLICK {
                    OPEN.with(|open| {
                        if let Some(open) = open.borrow().as_ref()
                            && let Err(error) = crate::launch::run(&open.url, "")
                        {
                            (open.log)(&format!(
                                "update check: couldn't open {}: {error}",
                                open.url
                            ));
                        }
                    });
                }
                if matches!(
                    event,
                    NIN_BALLOONUSERCLICK | NIN_BALLOONHIDE | NIN_BALLOONTIMEOUT
                ) {
                    let _ = DestroyWindow(hwnd);
                }
                LRESULT(0)
            }
            WM_TIMER => {
                let _ = DestroyWindow(hwnd);
                LRESULT(0)
            }
            WM_DESTROY => {
                let _ = KillTimer(Some(hwnd), LIFETIME_TIMER);
                let _ = Shell_NotifyIconW(NIM_DELETE, &data(hwnd));
                PostQuitMessage(0);
                LRESULT(0)
            }
            _ => DefWindowProcW(hwnd, message, wparam, lparam),
        }
    }
}
