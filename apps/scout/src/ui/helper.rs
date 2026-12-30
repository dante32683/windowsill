//! Starting and stopping the content search helper (`scout.exe grep-worker`, `src/grep_worker.rs`).
//!
//! The resident is the uiAccess copy, and a child started with plain `CreateProcess` gets a copy of its token,
//! UIAccess and High integrity included (design.md, Rights: Photos inherited it that way). The helper reads
//! untrusted files, so it starts from a duplicate of Scout's token with UIAccess cleared and the integrity lowered
//! to Medium: the user's normal rights, which it needs to read the user's files. Clearing UIAccess and lowering
//! integrity need no privilege (NtDoc, `TOKEN_INFORMATION_CLASS`); `CreateProcessAsUserW` with a duplicate of the
//! caller's own token is the pattern of Microsoft's "Designing Applications to Run at a Low Integrity Level".
//!
//! Rows come back over an anonymous pipe on the helper's stdout. Dropping a `Helper` kills the process, which is
//! the cancel: it frees every handle and buffer at once, and the reader thread then sees the pipe end.
use super::*;
use std::{
    ffi::OsString,
    fs::File,
    io::{BufRead, BufReader},
    os::windows::{
        ffi::OsStrExt,
        io::{FromRawHandle, OwnedHandle},
    },
};
use windows::{
    Win32::{
        Foundation::{HANDLE_FLAG_INHERIT, HANDLE_FLAGS, SetHandleInformation},
        Security::{
            CreateWellKnownSid, DuplicateTokenEx, GetSidSubAuthority, GetSidSubAuthorityCount,
            GetTokenInformation, PSID, SECURITY_ATTRIBUTES, SECURITY_MAX_SID_SIZE,
            SecurityImpersonation, SetTokenInformation, TOKEN_ADJUST_DEFAULT, TOKEN_ASSIGN_PRIMARY,
            TOKEN_DUPLICATE, TOKEN_MANDATORY_LABEL, TOKEN_QUERY, TokenIntegrityLevel, TokenPrimary,
            TokenUIAccess, WinMediumLabelSid,
        },
        System::{
            Pipes::CreatePipe,
            Threading::{
                CREATE_NO_WINDOW, CreateProcessAsUserW, GetCurrentProcess, OpenProcessToken,
                PROCESS_INFORMATION, STARTF_USESTDHANDLES, STARTUPINFOW, TerminateProcess,
            },
        },
    },
    core::PWSTR,
};

/// Win32's `SECURITY_MANDATORY_MEDIUM_RID`: the integrity of a normal user process.
const MEDIUM_INTEGRITY_RID: u32 = 0x2000;
/// Win32's `SE_GROUP_INTEGRITY` (winnt.h): marks a SID and attributes pair as the token's integrity label.
const SE_GROUP_INTEGRITY: u32 = 0x20;
/// The exit code a killed helper gets; nothing reads it.
const KILLED_EXIT_CODE: u32 = 1;

/// A running helper. Dropping it kills the process.
pub(super) struct Helper {
    process: OwnedHandle,
}

impl Drop for Helper {
    fn drop(&mut self) {
        use std::os::windows::io::AsRawHandle;
        // SAFETY: the handle is this struct's own process handle. A helper that already exited makes this fail,
        // which is the outcome wanted anyway.
        let _ = unsafe { TerminateProcess(HANDLE(self.process.as_raw_handle()), KILLED_EXIT_CODE) };
    }
}

/// Starts `exe` with `arguments` at the user's normal rights (see the module doc) and hands each line of its
/// stdout to `on_line` on a thread of its own; `on_end` runs there once the pipe ends (the process exited or
/// was killed).
pub(super) fn start(
    exe: &Path,
    arguments: &[OsString],
    mut on_line: impl FnMut(String) + Send + 'static,
    on_end: impl FnOnce() + Send + 'static,
) -> Result<Helper> {
    let (read, write) = pipe()?;
    let token = normal_rights_token()?;
    let mut command_line: Vec<u16> = {
        let mut all = vec![exe.as_os_str().to_owned()];
        all.extend(arguments.iter().cloned());
        wide(&sill::uiaccess::join_arguments(&all))
    };
    command_line.push(0);
    let application: Vec<u16> = exe.as_os_str().encode_wide().chain([0]).collect();
    let startup = STARTUPINFOW {
        cb: size_of::<STARTUPINFOW>() as u32,
        dwFlags: STARTF_USESTDHANDLES,
        hStdOutput: raw(&write),
        ..Default::default()
    };
    let mut info = PROCESS_INFORMATION::default();
    // SAFETY: every pointer refers to a local that outlives the call; the only inheritable handle is the pipe's
    // write end, which the child receives as its stdout.
    unsafe {
        CreateProcessAsUserW(
            Some(raw(&token)),
            PCWSTR(application.as_ptr()),
            Some(PWSTR(command_line.as_mut_ptr())),
            None,
            None,
            true,
            CREATE_NO_WINDOW,
            None,
            PCWSTR::null(),
            &startup,
            &mut info,
        )
    }
    .context("couldn't start the content search helper")?;
    // SAFETY: CreateProcessAsUserW returned these two handles for this process to own. The kill-on-drop guard
    // comes first, so any failure below still ends the process.
    let helper = Helper {
        process: unsafe { OwnedHandle::from_raw_handle(info.hProcess.0) },
    };
    drop(unsafe { OwnedHandle::from_raw_handle(info.hThread.0) });
    // The child holds its own copy of the write end; this one must go, or the reader never sees the pipe end.
    drop(write);
    let reader = BufReader::new(File::from(read));
    std::thread::Builder::new()
        .name("scout content helper reader".into())
        .spawn(move || {
            // A read error (the pipe broke when the helper was killed) ends the lines as EOF does.
            for line in reader.lines().map_while(std::result::Result::ok) {
                on_line(line);
            }
            on_end();
        })
        .context("couldn't start the helper's reader thread")?;
    Ok(helper)
}

fn raw(handle: &OwnedHandle) -> HANDLE {
    use std::os::windows::io::AsRawHandle;
    HANDLE(handle.as_raw_handle())
}

/// An anonymous pipe whose write end is inheritable and whose read end is not.
fn pipe() -> Result<(OwnedHandle, OwnedHandle)> {
    let inheritable = SECURITY_ATTRIBUTES {
        nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
        bInheritHandle: true.into(),
        ..Default::default()
    };
    let (mut read, mut write) = (HANDLE::default(), HANDLE::default());
    // SAFETY: both out-pointers are locals; the handles are owned right after.
    unsafe { CreatePipe(&mut read, &mut write, Some(&inheritable), 0) }
        .context("couldn't make the helper's pipe")?;
    // SAFETY: CreatePipe returned these handles for this process to own.
    let (read, write) = unsafe {
        (
            OwnedHandle::from_raw_handle(read.0),
            OwnedHandle::from_raw_handle(write.0),
        )
    };
    // SAFETY: a plain call on a handle this process owns.
    unsafe { SetHandleInformation(raw(&read), HANDLE_FLAG_INHERIT.0, HANDLE_FLAGS(0)) }
        .context("couldn't keep the helper's pipe private")?;
    Ok((read, write))
}

/// A primary token like this process's, without UIAccess and at no more than Medium integrity.
fn normal_rights_token() -> Result<OwnedHandle> {
    let mut own = HANDLE::default();
    // SAFETY: the out-pointer is a local; the handle is owned right after.
    unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_DUPLICATE | TOKEN_QUERY, &mut own) }
        .context("couldn't open Scout's token")?;
    let own = unsafe { OwnedHandle::from_raw_handle(own.0) };
    let mut copy = HANDLE::default();
    // SAFETY: as above.
    unsafe {
        DuplicateTokenEx(
            raw(&own),
            TOKEN_ASSIGN_PRIMARY | TOKEN_DUPLICATE | TOKEN_QUERY | TOKEN_ADJUST_DEFAULT,
            None,
            SecurityImpersonation,
            TokenPrimary,
            &mut copy,
        )
    }
    .context("couldn't copy Scout's token")?;
    let copy = unsafe { OwnedHandle::from_raw_handle(copy.0) };
    let no_ui_access = 0u32;
    // SAFETY: TokenUIAccess takes one DWORD; the pointer is to a local.
    unsafe {
        SetTokenInformation(
            raw(&copy),
            TokenUIAccess,
            (&raw const no_ui_access).cast(),
            size_of::<u32>() as u32,
        )
    }
    .context("couldn't clear UIAccess for the helper")?;
    if integrity_rid(&copy)? > MEDIUM_INTEGRITY_RID {
        set_medium_integrity(&copy)?;
    }
    Ok(copy)
}

/// The token's integrity level, as the last subauthority of its mandatory label's SID.
fn integrity_rid(token: &OwnedHandle) -> Result<u32> {
    let mut needed = 0u32;
    // SAFETY: a size query; the call fails with "insufficient buffer" and fills `needed`.
    let _ = unsafe { GetTokenInformation(raw(token), TokenIntegrityLevel, None, 0, &mut needed) };
    // u64 storage keeps the label's pointer field aligned.
    let mut buffer = vec![0u64; (needed as usize).div_ceil(size_of::<u64>())];
    // SAFETY: the buffer holds `needed` bytes; the label and its SID live inside it while read below.
    unsafe {
        GetTokenInformation(
            raw(token),
            TokenIntegrityLevel,
            Some(buffer.as_mut_ptr().cast()),
            needed,
            &mut needed,
        )
        .context("couldn't read the token's integrity")?;
        let label = &*buffer.as_ptr().cast::<TOKEN_MANDATORY_LABEL>();
        let sid = label.Label.Sid;
        let count = u32::from(*GetSidSubAuthorityCount(sid));
        Ok(*GetSidSubAuthority(sid, count.saturating_sub(1)))
    }
}

fn set_medium_integrity(token: &OwnedHandle) -> Result<()> {
    let mut sid = [0u8; SECURITY_MAX_SID_SIZE as usize];
    let mut size = sid.len() as u32;
    let psid = PSID(sid.as_mut_ptr().cast());
    // SAFETY: the buffer is SECURITY_MAX_SID_SIZE bytes, enough for any SID, and outlives both calls.
    unsafe {
        CreateWellKnownSid(WinMediumLabelSid, None, Some(psid), &mut size)
            .context("couldn't make the Medium integrity SID")?;
        let mut label = TOKEN_MANDATORY_LABEL::default();
        label.Label.Sid = psid;
        label.Label.Attributes = SE_GROUP_INTEGRITY;
        SetTokenInformation(
            raw(token),
            TokenIntegrityLevel,
            (&raw const label).cast(),
            size_of::<TOKEN_MANDATORY_LABEL>() as u32 + size,
        )
        .context("couldn't lower the helper's integrity")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    /// The launch path itself, with `cmd.exe` standing in for the helper: lines arrive, then the end.
    #[test]
    fn a_started_process_reports_its_lines_then_its_end() {
        let system = std::env::var_os("SystemRoot").unwrap();
        let cmd = Path::new(&system).join("System32").join("cmd.exe");
        let (tx, rx) = mpsc::channel();
        let end = tx.clone();
        let helper = start(
            &cmd,
            &["/d".into(), "/c".into(), "echo one& echo two".into()],
            move |line| tx.send(Some(line)).unwrap(),
            move || end.send(None).unwrap(),
        )
        .unwrap();
        let mut got = Vec::new();
        while let Some(line) = rx.recv_timeout(crate::UNHURRIED).unwrap() {
            got.push(line);
        }
        assert_eq!(got, ["one", "two"]);
        drop(helper);
    }

    #[test]
    fn dropping_a_helper_kills_it_and_ends_its_lines() {
        let system = std::env::var_os("SystemRoot").unwrap();
        let powershell = Path::new(&system).join(r"System32\WindowsPowerShell\v1.0\powershell.exe");
        let (tx, rx) = mpsc::channel();
        // One process that would hold the pipe for five minutes, well past the wait below, unless killed.
        let helper = start(
            &powershell,
            &[
                "-NoProfile".into(),
                "-Command".into(),
                "Start-Sleep 300".into(),
            ],
            |_| {},
            move || tx.send(()).unwrap(),
        )
        .unwrap();
        drop(helper);
        rx.recv_timeout(crate::UNHURRIED).unwrap();
    }

    #[test]
    fn the_helper_token_has_no_ui_access_and_at_most_medium_integrity() {
        let token = normal_rights_token().unwrap();
        assert!(integrity_rid(&token).unwrap() <= MEDIUM_INTEGRITY_RID);
        let (mut ui_access, mut needed) = (1u32, 0u32);
        // SAFETY: TokenUIAccess fills one DWORD, a local here.
        unsafe {
            GetTokenInformation(
                raw(&token),
                TokenUIAccess,
                Some((&raw mut ui_access).cast()),
                size_of::<u32>() as u32,
                &mut needed,
            )
        }
        .unwrap();
        assert_eq!(ui_access, 0);
    }
}
