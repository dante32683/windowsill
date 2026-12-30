//! "Start with Windows" as a value under the current user's Run key. Each app's own `startup.rs` supplies the
//! value's name and arguments, except Stash, whose value comes from setup (`scripts/uiaccess-install.psm1`);
//! every app shows the one failure wording, `CHANGE_FAILED`, and logs the details.
//!
//! Stash, Glimpse, Peep, and Scout used sign-in tasks until they moved to uiAccess residents: Windows refuses to
//! start a uiAccess exe from a task (0x800702E4, "requires elevation"), and
//! Explorer, which runs the Run key at sign-in, starts it fine. The value names the front copy
//! (`uiaccess::front_exe`), which hands off to the resident, so the start works however Explorer launches it.
//!
//! Settings > Apps > Startup and Task Manager keep their own switch beside the Run value (`APPROVED_KEY`). `enabled`
//! reads both, and turning Start with Windows on clears that switch.

use std::path::Path;
use windows::{
    Win32::{
        Foundation::{ERROR_FILE_NOT_FOUND, WIN32_ERROR},
        System::Registry::{
            HKEY, HKEY_CURRENT_USER, REG_SZ, RRF_RT_REG_BINARY, RRF_RT_REG_SZ, RegDeleteKeyValueW,
            RegGetValueW, RegSetKeyValueW,
        },
    },
    core::{HSTRING, Result},
};

/// What every app shows when "Start with Windows" couldn't be turned on or off (cohesion rule 10: one failure, one
/// wording, in either direction); the log keeps why.
pub const CHANGE_FAILED: &str = "Couldn't change Start with Windows";

/// The per-user Run key, under `HKEY_CURRENT_USER`.
pub const RUN_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";

/// Where Settings > Apps > Startup and Task Manager keep an entry's switch: a REG_BINARY named like the Run value, whose
/// first byte is odd when the entry is off. No value means on. Microsoft doesn't document it; the bytes were read from
/// a laptop's entries (`scripts/uiaccess-install.psm1`, `$StartupDisabledBytes`).
const APPROVED_KEY: &str =
    r"Software\Microsoft\Windows\CurrentVersion\Explorer\StartupApproved\Run";

/// Whether Windows starts the Run value `name`: it exists, and it isn't switched off in Settings or Task Manager.
pub fn enabled(name: &str) -> bool {
    value_in(HKEY_CURRENT_USER, RUN_KEY, name).is_some() && !switched_off(name)
}

/// Whether the entry `name` is off in Settings > Apps > Startup or Task Manager.
pub fn switched_off(name: &str) -> bool {
    switched_off_in(HKEY_CURRENT_USER, APPROVED_KEY, name)
}

/// Clears that switch, so Windows starts the entry `name` again.
pub fn switch_on(name: &str) -> Result<()> {
    remove_in(HKEY_CURRENT_USER, APPROVED_KEY, name)
}

fn switched_off_in(root: HKEY, key: &str, name: &str) -> bool {
    // Longer than the 12 bytes Windows writes, so a longer value still reads.
    let mut bytes = [0u8; 64];
    let mut length = bytes.len() as u32;
    // SAFETY: the buffer outlives the call and `length` is its size.
    let read = unsafe {
        RegGetValueW(
            root,
            &HSTRING::from(key),
            &HSTRING::from(name),
            RRF_RT_REG_BINARY,
            None,
            Some(bytes.as_mut_ptr().cast()),
            Some(&mut length),
        )
    };
    read.is_ok() && length > 0 && bytes[0] & 1 == 1
}

/// The Run value `name`'s command line, if it exists.
pub fn value(name: &str) -> Option<String> {
    value_in(HKEY_CURRENT_USER, RUN_KEY, name)
}

/// Writes the Run value `name` (a `REG_SZ`), replacing any value with that name, and clears its switch in Settings.
pub fn set(name: &str, command_line: &str) -> Result<()> {
    set_in(HKEY_CURRENT_USER, RUN_KEY, name, command_line)?;
    switch_on(name)
}

/// Removes the Run value `name`. Succeeds when there is none.
pub fn remove(name: &str) -> Result<()> {
    remove_in(HKEY_CURRENT_USER, RUN_KEY, name)
}

/// Turns Start with Windows on for the running app: the Run value `name` starts the front copy
/// (`uiaccess::front_exe`, never `current_exe`, which is the resident copy in the resident) with `arguments`.
pub fn enable_front(name: &str, arguments: &[&str]) -> std::result::Result<(), String> {
    let exe =
        crate::uiaccess::front_exe().map_err(|e| format!("couldn't find the program file: {e}"))?;
    set(name, &command_line(&exe, arguments))
        .map_err(|e| format!("couldn't write the Run value: {}", e.message()))
}

/// `exe` quoted, then `arguments`, each quoted only where `CommandLineToArgvW` needs it.
pub fn command_line(exe: &Path, arguments: &[&str]) -> String {
    let mut line = format!("\"{}\"", exe.display());
    for argument in arguments {
        line.push(' ');
        line.push_str(&crate::uiaccess::quote_argument(argument));
    }
    line
}

pub(crate) fn value_in(root: HKEY, key: &str, name: &str) -> Option<String> {
    let (key, name) = (HSTRING::from(key), HSTRING::from(name));
    let mut bytes = 0u32;
    // SAFETY: the first call only measures; the second fills a buffer of the measured size.
    unsafe {
        RegGetValueW(
            root,
            &key,
            &name,
            RRF_RT_REG_SZ,
            None,
            None,
            Some(&mut bytes),
        )
        .ok()
        .ok()?;
        let mut buffer = vec![0u16; (bytes as usize).div_ceil(2)];
        RegGetValueW(
            root,
            &key,
            &name,
            RRF_RT_REG_SZ,
            None,
            Some(buffer.as_mut_ptr().cast()),
            Some(&mut bytes),
        )
        .ok()
        .ok()?;
        // `bytes` counts the terminating NUL, which RegGetValueW guarantees.
        buffer.truncate((bytes as usize / 2).saturating_sub(1));
        Some(String::from_utf16_lossy(&buffer))
    }
}

fn set_in(root: HKEY, key: &str, name: &str, command_line: &str) -> Result<()> {
    let data: Vec<u16> = command_line.encode_utf16().chain([0]).collect();
    // SAFETY: `data` outlives the call; the size is its length in bytes, NUL included, as REG_SZ wants.
    unsafe {
        RegSetKeyValueW(
            root,
            &HSTRING::from(key),
            &HSTRING::from(name),
            REG_SZ.0,
            Some(data.as_ptr().cast()),
            (data.len() * size_of::<u16>()) as u32,
        )
        .ok()
    }
}

fn remove_in(root: HKEY, key: &str, name: &str) -> Result<()> {
    // SAFETY: a plain call with strings that outlive it.
    let status: WIN32_ERROR =
        unsafe { RegDeleteKeyValueW(root, &HSTRING::from(key), &HSTRING::from(name)) };
    if status == ERROR_FILE_NOT_FOUND {
        return Ok(());
    }
    status.ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;
    use windows::Win32::System::Registry::RegDeleteTreeW;

    /// A scratch key, so the tests never touch the real Run key.
    const SCRATCH: &str = r"Software\windowsill-test";

    #[test]
    fn the_settings_switch_is_read_as_windows_writes_it() {
        let key = format!(r"{SCRATCH}-approved-{}", std::process::id());
        let write = |bytes: &[u8]| {
            // SAFETY: `bytes` outlives the call and its length is passed.
            unsafe {
                RegSetKeyValueW(
                    HKEY_CURRENT_USER,
                    &HSTRING::from(&key),
                    &HSTRING::from("App"),
                    windows::Win32::System::Registry::REG_BINARY.0,
                    Some(bytes.as_ptr().cast()),
                    bytes.len() as u32,
                )
                .ok()
                .unwrap()
            }
        };
        let off = || switched_off_in(HKEY_CURRENT_USER, &key, "App");
        assert!(!off(), "no value means on");
        // Off with the time it was turned off, on, and the other two values Windows writes.
        write(&[3, 0, 0, 0, 0x10, 0x20, 0x30, 0x40, 0x50, 0x60, 0xdc, 1]);
        assert!(off());
        write(&[2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
        assert!(!off());
        write(&[1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
        assert!(off());
        write(&[6, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
        assert!(!off());
        // SAFETY: deletes only this test's scratch key.
        unsafe {
            let _ = RegDeleteTreeW(HKEY_CURRENT_USER, &HSTRING::from(&key));
        }
    }

    #[test]
    fn run_values_are_set_read_and_removed() {
        let key = format!(r"{SCRATCH}\startup-{}", std::process::id());
        let line = command_line(Path::new(r"C:\Program Files\Scout\scout.exe"), &["daemon"]);
        assert_eq!(line, r#""C:\Program Files\Scout\scout.exe" daemon"#);
        assert_eq!(value_in(HKEY_CURRENT_USER, &key, "App"), None);
        set_in(HKEY_CURRENT_USER, &key, "App", &line).unwrap();
        assert_eq!(
            value_in(HKEY_CURRENT_USER, &key, "App").as_deref(),
            Some(line.as_str())
        );
        set_in(HKEY_CURRENT_USER, &key, "App", "other").unwrap();
        assert_eq!(
            value_in(HKEY_CURRENT_USER, &key, "App").as_deref(),
            Some("other")
        );
        remove_in(HKEY_CURRENT_USER, &key, "App").unwrap();
        assert_eq!(value_in(HKEY_CURRENT_USER, &key, "App"), None);
        // Removing what isn't there is not an error.
        remove_in(HKEY_CURRENT_USER, &key, "App").unwrap();
        // SAFETY: deletes only this test's scratch key.
        unsafe {
            let _ = RegDeleteTreeW(HKEY_CURRENT_USER, &HSTRING::from(SCRATCH));
        }
    }

    #[test]
    fn command_line_quotes_arguments_only_when_needed() {
        let exe = Path::new(r"C:\Program Files\Stash\stash.exe");
        assert_eq!(
            command_line(exe, &[]),
            r#""C:\Program Files\Stash\stash.exe""#
        );
        assert_eq!(
            command_line(exe, &["a b", "c"]),
            r#""C:\Program Files\Stash\stash.exe" "a b" c"#
        );
    }
}
