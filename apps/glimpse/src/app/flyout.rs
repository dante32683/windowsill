//! Start, Search, the notification center, and Quick settings: closing one that is open when the picker starts.

use super::log;
use crate::capture;
use std::time::Duration;
use windows::Win32::UI::{
    Input::KeyboardAndMouse::{
        INPUT, INPUT_0, INPUT_KEYBOARD, KEYBD_EVENT_FLAGS, KEYBDINPUT, KEYEVENTF_KEYUP, SendInput, VK_ESCAPE,
    },
    WindowsAndMessaging::GetForegroundWindow,
};

/// The shell processes that draw Start and Search, the notification center, and Quick settings. Their windows sit in
/// z-order bands above every normal window, so the picker can't cover them; they close on Esc.
const SHELL_FLYOUT_HOSTS: [&str; 4] =
    ["searchhost.exe", "startmenuexperiencehost.exe", "shellexperiencehost.exe", "shellhost.exe"];
/// How long to wait after sending Esc, so the key has been delivered before the picker registers its own Esc hotkey.
/// A margin, not a measurement: with it Start, the notification center, and Quick settings all closed on a desktop PC.
const FLYOUT_DISMISS_WAIT: Duration = Duration::from_millis(150);

fn is_shell_flyout_host(exe: &str) -> bool {
    let name = exe.rsplit(['\\', '/']).next().unwrap_or(exe);
    SHELL_FLYOUT_HOSTS.iter().any(|host| name.eq_ignore_ascii_case(host))
}

/// Closes an open Start, Search, notification center, or Quick settings flyout, after the screen has been grabbed
/// (so the frozen picture still shows it). Those flyouts stay above the picker and keep taking the mouse, and
/// Windows won't give the picker the foreground from them, so the way to get rid of them is the key that dismisses
/// them. Esc goes only when one of their hosts owns the foreground window, never into another program, and it has
/// to be sent before the picker registers its Esc hotkey (`open_picker`), or the picker would cancel itself.
pub(super) fn dismiss_shell_flyout() {
    let Some(exe) = capture::exe_of(unsafe { GetForegroundWindow() }) else { return };
    if !is_shell_flyout_host(&exe) {
        return;
    }
    let esc = |flags| INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 { ki: KEYBDINPUT { wVk: VK_ESCAPE, dwFlags: flags, ..Default::default() } },
    };
    // SAFETY: SendInput only reads the two events passed in.
    unsafe { SendInput(&[esc(KEYBD_EVENT_FLAGS(0)), esc(KEYEVENTF_KEYUP)], size_of::<INPUT>() as i32) };
    log(&format!("closed an open flyout ({exe}) before the picker"));
    std::thread::sleep(FLYOUT_DISMISS_WAIT);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shell_flyouts_are_recognised_by_their_host_exe_only() {
        assert!(is_shell_flyout_host(r"C:\Windows\SystemApps\MicrosoftWindows.Client.CBS_cw5n1h2txyewy\SearchHost.exe"));
        assert!(is_shell_flyout_host(r"C:\Windows\System32\ShellHost.exe"));
        assert!(!is_shell_flyout_host(r"C:\Windows\explorer.exe"));
        assert!(!is_shell_flyout_host(r"C:\Program Files\App\notshellhost.exe"));
    }
}
