//! A temporary notification-area icon for failures when no Stash window is up: the hook can't take over Stash's key
//! (Win+V by default), or Explorer failed to open a file or the log after the panel closed. Stash has no permanent
//! tray icon.

use std::sync::atomic::{AtomicIsize, Ordering};
use windows::{
    Win32::{
        Foundation::{HWND, LPARAM, WPARAM},
        System::LibraryLoader::GetModuleHandleW,
        UI::{
            Shell::{
                NIF_ICON, NIF_INFO, NIF_MESSAGE, NIF_TIP, NIIF_NOSOUND, NIIF_WARNING, NIM_ADD, NIM_DELETE, NIM_MODIFY,
                NIN_BALLOONHIDE, NIN_BALLOONTIMEOUT, NIN_BALLOONUSERCLICK, NOTIFYICONDATAW, Shell_NotifyIconW,
            },
            WindowsAndMessaging::{
                GetSystemMetrics, HICON, IMAGE_ICON, KillTimer, LR_SHARED, LoadImageW, PostMessageW, SM_CXSMICON, SetTimer,
                WM_APP,
            },
        },
    },
    core::{PCWSTR, Result},
};

/// Beside the panel/preview host messages at WM_APP + 10 and + 11.
pub const WM_NOTIFICATION: u32 = WM_APP + 12;
/// A launch thread posts a failure that came after the panel may have closed (a `Box<&'static str>` in LPARAM):
/// see `late_failure`.
pub const WM_LATE_FAILURE: u32 = WM_APP + 17;
/// The host window, for `late_failure` on another thread; 0 until the app has started.
static HOST: AtomicIsize = AtomicIsize::new(0);
/// The app's ordinary host timers occupy the low IDs. This private timer only limits icon lifetime.
pub const TIMER_ID: usize = 100;
/// Stash policy: remove even a suppressed balloon after 30 seconds if Explorer sends no dismissal.
const MAX_LIFETIME_MS: u32 = 30_000;
/// winresource's default application-icon resource ID, also used by Glimpse's tray.
const APP_ICON_ID: usize = 1;
/// Stash owns one temporary notification-area icon per host HWND.
const ICON_ID: u32 = 1;

/// Records the host window once the app is up, so `late_failure` can reach it.
pub fn set_host(host: HWND) {
    HOST.store(host.0 as isize, Ordering::Release);
}

/// Reports a failure from any thread that comes once the panel may have closed (Explorer failing to open a file or
/// the log): the host shows it in this balloon (`App::balloon`). Before the host exists, or if the post fails, the
/// message box says it instead, so it never goes unsaid.
pub fn late_failure(text: &'static str) {
    let host = HOST.load(Ordering::Acquire);
    if host == 0 {
        crate::app::show_message(text);
        return;
    }
    let boxed = Box::into_raw(Box::new(text));
    // SAFETY: on success the host's procedure takes the Box back; on failure nothing else saw it.
    if unsafe { PostMessageW(Some(HWND(host as *mut _)), WM_LATE_FAILURE, WPARAM(0), LPARAM(boxed as isize)) }.is_err() {
        drop(unsafe { Box::from_raw(boxed) });
        crate::app::show_message(text);
    }
}

fn data(host: HWND) -> NOTIFYICONDATAW {
    NOTIFYICONDATAW { cbSize: size_of::<NOTIFYICONDATAW>() as u32, hWnd: host, uID: ICON_ID, ..Default::default() }
}

fn icon() -> Result<HICON> {
    unsafe {
        let size = GetSystemMetrics(SM_CXSMICON);
        let module = GetModuleHandleW(PCWSTR::null())?;
        // LR_SHARED makes the resource icon system-owned; deleting our tray entry needs no DestroyIcon.
        let icon = LoadImageW(Some(module.into()), PCWSTR(APP_ICON_ID as *const u16), IMAGE_ICON, size, size, LR_SHARED)?;
        Ok(HICON(icon.0))
    }
}

fn write_text(destination: &mut [u16], text: &str) {
    destination.fill(0);
    let limit = destination.len().saturating_sub(1);
    for (slot, unit) in destination.iter_mut().take(limit).zip(text.encode_utf16()) {
        *slot = unit;
    }
}

pub struct Notification {
    host: HWND,
    added: bool,
    timer: bool,
}

impl Notification {
    pub fn new(host: HWND) -> Self {
        Self { host, added: false, timer: false }
    }

    /// Shows `title` and `text` in the icon's balloon, adding the icon first; a second notice replaces the first.
    /// A failed add, modify, or timer creation cleans up the temporary icon before returning.
    pub fn notify(&mut self, title: &str, text: &str) -> Result<()> {
        if !self.added {
            let mut nid = data(self.host);
            nid.uFlags = NIF_ICON | NIF_MESSAGE | NIF_TIP;
            nid.uCallbackMessage = WM_NOTIFICATION;
            nid.hIcon = icon()?;
            write_text(&mut nid.szTip, "Stash");
            unsafe { Shell_NotifyIconW(NIM_ADD, &nid).ok() }?;
            self.added = true;
        }
        let mut nid = data(self.host);
        nid.uFlags = NIF_INFO;
        nid.dwInfoFlags = NIIF_WARNING | NIIF_NOSOUND;
        write_text(&mut nid.szInfoTitle, title);
        write_text(&mut nid.szInfo, text);
        if let Err(error) = unsafe { Shell_NotifyIconW(NIM_MODIFY, &nid).ok() } {
            self.clear();
            return Err(error);
        }
        let timer = unsafe { SetTimer(Some(self.host), TIMER_ID, MAX_LIFETIME_MS, None) };
        if timer == 0 {
            let error = windows::core::Error::from_thread();
            self.clear();
            return Err(error);
        }
        self.timer = true;
        Ok(())
    }

    /// Route WM_NOTIFICATION's lparam here on the host thread, outside its window procedure.
    pub fn handle(&mut self, lparam: LPARAM) {
        // NOTIFYICON_VERSION_4 packs the event in LOWORD(lParam); older versions use all of it.
        let event = u32::from(lparam.0 as u16);
        if matches!(event, NIN_BALLOONHIDE | NIN_BALLOONTIMEOUT | NIN_BALLOONUSERCLICK) {
            self.clear();
        }
    }

    /// The host kills its one-shot timer before draining events, so no second KillTimer is needed.
    pub fn expire(&mut self) {
        self.timer = false;
        self.clear();
    }

    /// Call on recovery and before destroying the host. Drop is the final cleanup fallback.
    /// The notice's tray icon is up, so its message may still be on screen.
    pub fn is_up(&self) -> bool {
        self.added
    }

    pub fn clear(&mut self) {
        if self.timer {
            if let Err(error) = unsafe { KillTimer(Some(self.host), TIMER_ID) } {
                crate::app::log(&format!("notification timer cleanup: {error}"));
            }
            self.timer = false;
        }
        if self.added {
            if unsafe { Shell_NotifyIconW(NIM_DELETE, &data(self.host)) }.as_bool() {
                self.added = false;
            } else {
                // Retain ownership so a later clear/Drop can retry. Explorer may already be gone.
                crate::app::log("couldn't remove the temporary notification icon");
            }
        }
    }
}

impl Drop for Notification {
    fn drop(&mut self) {
        self.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn balloon_text_is_terminated_and_replacement_clears_the_old_tail() {
        let mut text = [0u16; 6];
        write_text(&mut text, "abcdefg");
        assert_eq!(text, [97, 98, 99, 100, 101, 0]);
        write_text(&mut text, "hi");
        assert_eq!(text, [104, 105, 0, 0, 0, 0]);
    }
}
