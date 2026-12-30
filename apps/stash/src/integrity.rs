//! Process integrity levels, to tell before pasting whether the target is more privileged than Stash. Windows'
//! UIPI drops injected keys sent to a higher level without reporting it, unless Stash's token has UIAccess (the
//! installed resident copy, `sill::uiaccess`), so `paste.rs` asks only without it. Raw FFI stays in this file.

use windows::Win32::{
    Foundation::{CloseHandle, ERROR_ACCESS_DENIED, HANDLE, HWND},
    Security::{
        GetSidSubAuthority, GetSidSubAuthorityCount, GetTokenInformation, TOKEN_MANDATORY_LABEL, TOKEN_QUERY, TokenIntegrityLevel,
    },
    System::{
        SystemServices::SECURITY_MANDATORY_HIGH_RID,
        Threading::{GetCurrentProcess, OpenProcess, OpenProcessToken, PROCESS_QUERY_LIMITED_INFORMATION},
    },
    UI::WindowsAndMessaging::GetWindowThreadProcessId,
};

/// Closes a process or token handle when it goes out of scope.
struct Handle(HANDLE);

impl Drop for Handle {
    fn drop(&mut self) {
        // Nothing to recover if closing fails.
        let _ = unsafe { CloseHandle(self.0) };
    }
}

/// The integrity level (the last RID of the token's integrity SID) of the process behind `process`, or None
/// when it can't be read. A token that can't be opened because access is denied belongs to a more privileged
/// process (the same measurement Peep's `elevation.rs` relies on), so it counts as High: the least it can be.
fn level_of(process: HANDLE) -> Option<u32> {
    let mut token = HANDLE::default();
    if let Err(error) = unsafe { OpenProcessToken(process, TOKEN_QUERY, &mut token) } {
        return (error.code() == ERROR_ACCESS_DENIED.to_hresult()).then_some(SECURITY_MANDATORY_HIGH_RID as u32);
    }
    let token = Handle(token);
    let mut needed = 0;
    // The first call only reports the size; it fails with "buffer too small" by design.
    let _ = unsafe { GetTokenInformation(token.0, TokenIntegrityLevel, None, 0, &mut needed) };
    if needed == 0 {
        return None;
    }
    // u64 units keep the buffer aligned for the pointer inside TOKEN_MANDATORY_LABEL.
    let mut buffer = vec![0u64; (needed as usize).div_ceil(size_of::<u64>())];
    unsafe {
        GetTokenInformation(token.0, TokenIntegrityLevel, Some(buffer.as_mut_ptr().cast()), needed, &mut needed).ok()?;
        // SAFETY: the call filled the buffer with a TOKEN_MANDATORY_LABEL whose SID points inside the same buffer.
        let label = std::ptr::read(buffer.as_ptr().cast::<TOKEN_MANDATORY_LABEL>());
        let count = *GetSidSubAuthorityCount(label.Label.Sid);
        let last = u32::from(count.checked_sub(1)?);
        Some(*GetSidSubAuthority(label.Label.Sid, last))
    }
}

/// Stash's own integrity level.
pub fn own() -> Option<u32> {
    level_of(unsafe { GetCurrentProcess() })
}

/// The integrity level of the process that owns `window`. A process that can't be opened (a protected one)
/// gives None, which never blocks a paste.
pub fn of_window(window: HWND) -> Option<u32> {
    let mut pid = 0;
    unsafe { GetWindowThreadProcessId(window, Some(&mut pid)) };
    if pid == 0 {
        return None;
    }
    let process = Handle(unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) }.ok()?);
    level_of(process.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn this_process_has_a_known_integrity_level() {
        let level = own().expect("the test process's token is readable");
        assert!(level >= 0x1000, "integrity RIDs start at Low (0x1000), got {level:#x}");
    }
}
