//! A Windows Job Object around child processes: `Job::spawn` creates each child inside the job
//! (`PROC_THREAD_ATTRIBUTE_JOB_LIST`), so there is no moment when it runs, or sits suspended, outside it, and it dies
//! with the job. `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE` ends the job's processes when its last handle closes, so a host
//! that crashes or quits leaves none running, and an optional memory limit makes a child that allocates past it fail
//! instead of the host. Peep's PDF outline reads and Trim's ffmpeg runs (`trim-win`'s `job.rs`) start in it
//! (`Job::spawn`); Flip's media child (`apps/flip/src/media/child.rs`) starts suspended through std's `Command` and
//! joins it (`Job::assign`).
//!
//! std's `Command` can't take process attributes on stable Rust (`raw_attribute` is unstable), so `spawn` calls
//! `CreateProcessW` itself (`CreateProcessAsUserW` on a `low_rights::Token`) and returns a `Spawned` in place of std's
//! `Child`.

use std::ffi::OsStr;
use std::fs::File;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::path::Path;
use std::process::{Child, Command};
use std::time::Duration;
use windows::Win32::Foundation::{
    HANDLE, HANDLE_FLAG_INHERIT, SetHandleInformation, WAIT_OBJECT_0, WAIT_TIMEOUT,
};
use windows::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    JOB_OBJECT_LIMIT_PROCESS_MEMORY, JOB_OBJECT_UILIMIT, JOB_OBJECT_UILIMIT_DESKTOP,
    JOB_OBJECT_UILIMIT_DISPLAYSETTINGS, JOB_OBJECT_UILIMIT_EXITWINDOWS,
    JOB_OBJECT_UILIMIT_GLOBALATOMS, JOB_OBJECT_UILIMIT_HANDLES, JOB_OBJECT_UILIMIT_READCLIPBOARD,
    JOB_OBJECT_UILIMIT_SYSTEMPARAMETERS, JOB_OBJECT_UILIMIT_WRITECLIPBOARD,
    JOBOBJECT_BASIC_UI_RESTRICTIONS, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
    JobObjectBasicUIRestrictions, JobObjectExtendedLimitInformation, QueryInformationJobObject,
    SetInformationJobObject, TerminateJobObject,
};
use windows::Win32::System::Pipes::CreatePipe;
use windows::Win32::System::Threading::{
    CREATE_NO_WINDOW, CreateProcessAsUserW, CreateProcessW, DeleteProcThreadAttributeList,
    EXTENDED_STARTUPINFO_PRESENT, GetExitCodeProcess, InitializeProcThreadAttributeList,
    LPPROC_THREAD_ATTRIBUTE_LIST, PROC_THREAD_ATTRIBUTE_HANDLE_LIST,
    PROC_THREAD_ATTRIBUTE_JOB_LIST, PROCESS_INFORMATION, STARTF_USESTDHANDLES, STARTUPINFOEXW,
    STARTUPINFOW, TerminateProcess, WaitForSingleObject,
};
use windows::core::{PCWSTR, PWSTR};

/// The exit code `Job::terminate` and `Spawned::kill` give the processes they end: 1, what Task Manager's End task
/// gives too.
const TERMINATED_EXIT_CODE: u32 = 1;

/// Every UI limit a job can set (`Job::restrict_ui`; JOBOBJECT_BASIC_UI_RESTRICTIONS, Microsoft Learn).
pub const UI_RESTRICTIONS: JOB_OBJECT_UILIMIT = JOB_OBJECT_UILIMIT(
    JOB_OBJECT_UILIMIT_HANDLES.0
        | JOB_OBJECT_UILIMIT_DESKTOP.0
        | JOB_OBJECT_UILIMIT_GLOBALATOMS.0
        | JOB_OBJECT_UILIMIT_READCLIPBOARD.0
        | JOB_OBJECT_UILIMIT_WRITECLIPBOARD.0
        | JOB_OBJECT_UILIMIT_SYSTEMPARAMETERS.0
        | JOB_OBJECT_UILIMIT_EXITWINDOWS.0
        | JOB_OBJECT_UILIMIT_DISPLAYSETTINGS.0,
);

/// A job object. Dropping the last handle ends every process in it.
pub struct Job(OwnedHandle);

/// Which of a child's output streams the caller reads. An unpiped stream is the null device.
#[derive(Clone, Copy, Default)]
pub struct Pipes {
    pub stdout: bool,
    pub stderr: bool,
}

/// How `Job::spawn` starts a child, beyond its `Command`.
#[derive(Clone, Copy, Default)]
pub struct Start<'a> {
    pub pipes: Pipes,
    /// A file the child reads as its stdin, through a copy of this handle with the access it was opened with, so a
    /// child on a lowered token reads it whatever its token may open. None gives the null device.
    pub stdin: Option<&'a File>,
    /// The token the child runs on; None runs it on a copy of this process's (`low_rights` says what a lowered one
    /// stops).
    pub token: Option<&'a crate::low_rights::Token>,
}

/// A child `Job::spawn` started, with the read ends of the pipes asked for. Dropping it leaves the child running
/// (until it exits or the job ends), as std's `Child` does.
pub struct Spawned {
    process: OwnedHandle,
    id: u32,
    pub stdout: Option<File>,
    pub stderr: Option<File>,
}

impl Job {
    /// A new, unnamed job whose processes end when it is dropped, each limited to `memory_limit` bytes of committed
    /// memory when one is given (`JOB_OBJECT_LIMIT_PROCESS_MEMORY`: an allocation past it fails in the child).
    pub fn new(memory_limit: Option<usize>) -> std::io::Result<Job> {
        // SAFETY: CreateJobObjectW with no attributes and no name returns an owned handle or an error, owned at once.
        let job = unsafe {
            OwnedHandle::from_raw_handle(
                CreateJobObjectW(None, None)
                    .map_err(std::io::Error::other)?
                    .0,
            )
        };
        let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        if let Some(bytes) = memory_limit {
            limits.BasicLimitInformation.LimitFlags |= JOB_OBJECT_LIMIT_PROCESS_MEMORY;
            limits.ProcessMemoryLimit = bytes;
        }
        // SAFETY: the job handle is live; the limit struct is a plain C struct passed with its own size.
        unsafe {
            SetInformationJobObject(
                HANDLE(job.as_raw_handle()),
                JobObjectExtendedLimitInformation,
                (&raw const limits).cast(),
                size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            )
        }
        .map_err(std::io::Error::other)?;
        Ok(Job(job))
    }

    fn handle(&self) -> HANDLE {
        HANDLE(self.0.as_raw_handle())
    }

    /// Puts `child` in this job. A child started suspended (`CREATE_SUSPENDED`) and resumed after this runs nothing
    /// outside it.
    pub fn assign(&self, child: &Child) -> std::io::Result<()> {
        // SAFETY: both handles are live: the job's while `self` is, the child's while `child` is.
        unsafe { AssignProcessToJobObject(self.handle(), HANDLE(child.as_raw_handle())) }
            .map_err(std::io::Error::other)
    }

    /// Starts `command`'s program, which must be a full path, with its arguments and working folder inside this job,
    /// with no console window. Environment changes on `command` aren't supported and are refused. Either the child
    /// exists in the job or no child exists.
    ///
    /// The program goes to `CreateProcessW` (or `CreateProcessAsUserW`) as `lpApplicationName`, so Windows runs exactly that file: no search (the
    /// current folder first for a bare name) and no `MAX_PATH` limit on it.
    ///
    /// The child inherits only its three standard handles (stdin from `start.stdin`, the output as `start.pipes` says) (`PROC_THREAD_ATTRIBUTE_HANDLE_LIST`), so it can't keep
    /// another child's pipe open. A child std's `Command` starts at the same moment on another thread may still
    /// inherit a pipe's write end while it is briefly inheritable (this runs outside std's spawn lock); such a pipe
    /// then closes only when that child exits, so callers bound how long they wait on a pipe.
    pub fn spawn(&self, command: &Command, start: Start<'_>) -> std::io::Result<Spawned> {
        let pipes = start.pipes;
        if command.get_envs().next().is_some() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::Unsupported,
                "a contained child takes no env changes",
            ));
        }
        let program = command.get_program();
        if !Path::new(program).is_absolute() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "a contained child's program must be a full path",
            ));
        }
        let program_name = wide(program)?;
        let mut line = command_line(program, command.get_args())?;
        let folder = command
            .get_current_dir()
            .map(|dir| wide(dir.as_os_str()))
            .transpose()?;
        let null = File::options().read(true).write(true).open("NUL")?;
        inheritable(&null)?;
        // A copy, made inheritable, so the caller's handle stays as it was; it closes with the other child-side handles.
        let stdin = start.stdin.map(File::try_clone).transpose()?;
        if let Some(stdin) = &stdin {
            inheritable(stdin)?;
        }
        let (stdout, child_stdout) = if pipes.stdout {
            pipe().map(|(read, write)| (Some(read), Some(write)))?
        } else {
            (None, None)
        };
        let (stderr, child_stderr) = if pipes.stderr {
            pipe().map(|(read, write)| (Some(read), Some(write)))?
        } else {
            (None, None)
        };
        let raw = |handle: &Option<OwnedHandle>| {
            HANDLE(
                handle
                    .as_ref()
                    .map_or(null.as_raw_handle(), |h| h.as_raw_handle()),
            )
        };
        let (child_in, child_out, child_err) = (
            HANDLE(stdin.as_ref().unwrap_or(&null).as_raw_handle()),
            raw(&child_stdout),
            raw(&child_stderr),
        );
        // The handle list may not name a handle twice.
        let mut inherited = vec![child_in];
        for handle in [child_out, child_err] {
            if !inherited.contains(&handle) {
                inherited.push(handle);
            }
        }
        let jobs = [self.handle()];
        let mut attributes = Attributes::new(&jobs, &inherited)?;
        let mut startup = STARTUPINFOEXW::default();
        startup.StartupInfo.cb = size_of::<STARTUPINFOEXW>() as u32;
        startup.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
        (
            startup.StartupInfo.hStdInput,
            startup.StartupInfo.hStdOutput,
            startup.StartupInfo.hStdError,
        ) = (child_in, child_out, child_err);
        startup.lpAttributeList = attributes.list();
        let mut created = PROCESS_INFORMATION::default();
        // Windows reads the whole STARTUPINFOEXW through this pointer (`EXTENDED_STARTUPINFO_PRESENT`), so it comes
        // from the whole struct, not its first field, as std's spawn does.
        let startup_ptr: *const STARTUPINFOW = (&raw const startup).cast();
        let program_name = PCWSTR(program_name.as_ptr());
        let line = Some(PWSTR(line.as_mut_ptr()));
        let flags = EXTENDED_STARTUPINFO_PRESENT | CREATE_NO_WINDOW;
        let folder = folder
            .as_ref()
            .map_or(PCWSTR::null(), |folder| PCWSTR(folder.as_ptr()));
        // SAFETY: every pointer (the program, command line, folder, startup info, and the attribute list's values)
        // lives past the call, and the token's handle while `start` borrows it; the two handles it returns are owned
        // at once below.
        unsafe {
            match start.token {
                Some(token) => CreateProcessAsUserW(
                    Some(token.handle()),
                    program_name,
                    line,
                    None,
                    None,
                    true,
                    flags,
                    None,
                    folder,
                    startup_ptr,
                    &mut created,
                ),
                None => CreateProcessW(
                    program_name,
                    line,
                    None,
                    None,
                    true,
                    flags,
                    None,
                    folder,
                    startup_ptr,
                    &mut created,
                ),
            }
        }
        .map_err(std::io::Error::other)?;
        // SAFETY: CreateProcessW returned both handles to us; the thread's isn't needed.
        let process = unsafe {
            drop(OwnedHandle::from_raw_handle(created.hThread.0));
            OwnedHandle::from_raw_handle(created.hProcess.0)
        };
        // The child-side handles (`null`, `stdin`, `child_stdout`, `child_stderr`) close here, so each pipe ends with the child.
        Ok(Spawned {
            process,
            id: created.dwProcessId,
            stdout,
            stderr,
        })
    }

    /// Ends every process in the job now. Ending an empty job, or one whose processes have exited, does nothing.
    pub fn terminate(&self) {
        // SAFETY: the job handle is live. A failure leaves the processes to end when the job is dropped.
        let _ = unsafe { TerminateJobObject(self.handle(), TERMINATED_EXIT_CODE) };
    }

    /// Keeps the job's processes off everything they share with the desktop's other programs (`UI_RESTRICTIONS`):
    /// they can't use a window or other USER handle that a process outside the job made, so a hostile child can't
    /// send `WM_COPYDATA` or `WM_CLOSE` to its host's window even where the host lets lower-integrity senders through
    /// (`uiaccess::allow_messages`), and they can't touch the clipboard, global atoms, system settings, the display,
    /// other desktops, or sign-out. For children that never show a window. Set before the first child starts.
    pub fn restrict_ui(&self) -> std::io::Result<()> {
        let limits = JOBOBJECT_BASIC_UI_RESTRICTIONS {
            UIRestrictionsClass: UI_RESTRICTIONS,
        };
        // SAFETY: the job handle is live; the struct is a plain C struct passed with its own size.
        unsafe {
            SetInformationJobObject(
                self.handle(),
                JobObjectBasicUIRestrictions,
                (&raw const limits).cast(),
                size_of::<JOBOBJECT_BASIC_UI_RESTRICTIONS>() as u32,
            )
        }
        .map_err(std::io::Error::other)
    }

    /// The job's UI restrictions (`restrict_ui`), as `JOB_OBJECT_UILIMIT_*` flags.
    pub fn ui_restrictions(&self) -> std::io::Result<u32> {
        let mut limits = JOBOBJECT_BASIC_UI_RESTRICTIONS::default();
        // SAFETY: the job handle is live; the call fills the struct, passed with its own size.
        unsafe {
            QueryInformationJobObject(
                Some(self.handle()),
                JobObjectBasicUIRestrictions,
                (&raw mut limits).cast(),
                size_of::<JOBOBJECT_BASIC_UI_RESTRICTIONS>() as u32,
                None,
            )
        }
        .map_err(std::io::Error::other)?;
        Ok(limits.UIRestrictionsClass.0)
    }

    /// The most committed memory any one process in the job has used, in bytes.
    pub fn peak_process_memory(&self) -> Option<usize> {
        let mut info = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        // SAFETY: the job handle is live; the call fills the struct, passed with its own size.
        unsafe {
            QueryInformationJobObject(
                Some(self.handle()),
                JobObjectExtendedLimitInformation,
                (&raw mut info).cast(),
                size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
                None,
            )
        }
        .ok()?;
        Some(info.PeakProcessMemoryUsed)
    }
}

impl Spawned {
    pub fn id(&self) -> u32 {
        self.id
    }

    /// Waits up to `timeout` for the child to exit: its exit code once it has, None while it runs.
    pub fn wait_for(&self, timeout: Duration) -> std::io::Result<Option<u32>> {
        let ms = u32::try_from(timeout.as_millis()).unwrap_or(u32::MAX);
        let handle = HANDLE(self.process.as_raw_handle());
        // SAFETY: the process handle is live while `self` is.
        match unsafe { WaitForSingleObject(handle, ms) } {
            WAIT_OBJECT_0 => {
                let mut code = 0u32;
                // SAFETY: as above; the code is written to a local.
                unsafe { GetExitCodeProcess(handle, &mut code) }.map_err(std::io::Error::other)?;
                Ok(Some(code))
            }
            WAIT_TIMEOUT => Ok(None),
            _ => Err(std::io::Error::last_os_error()),
        }
    }

    /// Ends the child, not the rest of its job, as std's `Child::kill` does.
    pub fn kill(&self) -> std::io::Result<()> {
        // SAFETY: the process handle is live while `self` is.
        unsafe { TerminateProcess(HANDLE(self.process.as_raw_handle()), TERMINATED_EXIT_CODE) }
            .map_err(std::io::Error::other)
    }
}

/// A process attribute list naming the job the child starts in and the handles it inherits. The arrays it points to
/// must outlive it, which the borrow ensures.
struct Attributes<'a> {
    /// The list's storage, in `usize`s for its alignment.
    storage: Vec<usize>,
    /// Whether the list initialized, so `drop` deletes it.
    initialized: bool,
    values: std::marker::PhantomData<&'a [HANDLE]>,
}

impl<'a> Attributes<'a> {
    fn new(jobs: &'a [HANDLE], inherited: &'a [HANDLE]) -> std::io::Result<Attributes<'a>> {
        use windows::Win32::System::Threading::UpdateProcThreadAttribute;
        /// The job and the handle list.
        const COUNT: u32 = 2;
        let mut bytes = 0usize;
        // SAFETY: a null list asks only for the size, which the call fails while reporting (Win32 contract).
        let _ = unsafe { InitializeProcThreadAttributeList(None, COUNT, None, &mut bytes) };
        let storage = vec![0; bytes.div_ceil(size_of::<usize>())];
        let mut list = Attributes {
            storage,
            initialized: false,
            values: std::marker::PhantomData,
        };
        let other = std::io::Error::other;
        // SAFETY: the storage holds `bytes`.
        unsafe { InitializeProcThreadAttributeList(Some(list.list()), COUNT, None, &mut bytes) }
            .map_err(other)?;
        list.initialized = true;
        for (attribute, values) in [
            (PROC_THREAD_ATTRIBUTE_JOB_LIST, jobs),
            (PROC_THREAD_ATTRIBUTE_HANDLE_LIST, inherited),
        ] {
            // SAFETY: the list initialized; each value is an array of handles that outlives it (`'a`), passed with its
            // size in bytes.
            unsafe {
                UpdateProcThreadAttribute(
                    list.list(),
                    0,
                    attribute as usize,
                    Some(values.as_ptr().cast()),
                    size_of_val(values),
                    None,
                    None,
                )
            }
            .map_err(other)?;
        }
        Ok(list)
    }

    fn list(&mut self) -> LPPROC_THREAD_ATTRIBUTE_LIST {
        LPPROC_THREAD_ATTRIBUTE_LIST(self.storage.as_mut_ptr().cast())
    }
}

impl Drop for Attributes<'_> {
    fn drop(&mut self) {
        if self.initialized {
            // SAFETY: the list initialized and is deleted once, here.
            unsafe { DeleteProcThreadAttributeList(self.list()) };
        }
    }
}

/// A pipe for one of the child's output streams: the parent's read end, and the child's write end, made inheritable.
fn pipe() -> std::io::Result<(File, OwnedHandle)> {
    let (mut read, mut write) = (HANDLE::default(), HANDLE::default());
    // SAFETY: CreatePipe fills both handles or fails; they are owned at once.
    let (read, write) = unsafe {
        CreatePipe(&mut read, &mut write, None, 0).map_err(std::io::Error::other)?;
        (
            OwnedHandle::from_raw_handle(read.0),
            OwnedHandle::from_raw_handle(write.0),
        )
    };
    inheritable(&write)?;
    Ok((File::from(read), write))
}

/// Lets a child inherit `handle`. The handle list (`Attributes`) still decides which child does.
fn inheritable(handle: &impl AsRawHandle) -> std::io::Result<()> {
    // SAFETY: the handle is live for the call.
    unsafe {
        SetHandleInformation(
            HANDLE(handle.as_raw_handle()),
            HANDLE_FLAG_INHERIT.0,
            HANDLE_FLAG_INHERIT,
        )
    }
    .map_err(std::io::Error::other)
}

/// `text` as a NUL-terminated wide string; an error when it holds a NUL.
fn wide(text: &OsStr) -> std::io::Result<Vec<u16>> {
    let mut wide: Vec<u16> = text.encode_wide().collect();
    if wide.contains(&0) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "a NUL in a child's command",
        ));
    }
    wide.push(0);
    Ok(wide)
}

/// The command line for `program` and `args`, quoted as std's `Command` quotes it (the MSVC runtime's rules, which
/// `CommandLineToArgvW` and Rust programs read back): the program always in quotes, an argument only when it is
/// empty or holds a space or tab, with backslashes doubled before a quote and each quote escaped.
fn command_line<'a>(
    program: &OsStr,
    args: impl Iterator<Item = &'a OsStr>,
) -> std::io::Result<Vec<u16>> {
    const QUOTE: u16 = b'"' as u16;
    const BACKSLASH: u16 = b'\\' as u16;
    let program = wide(program)?;
    let program = &program[..program.len() - 1];
    if program.contains(&QUOTE) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "a quote in a child's program name",
        ));
    }
    let mut line = vec![QUOTE];
    line.extend_from_slice(program);
    line.push(QUOTE);
    for arg in args {
        let arg = wide(arg)?;
        let arg = &arg[..arg.len() - 1];
        let quoted = arg.is_empty()
            || arg
                .iter()
                .any(|&c| c == u16::from(b' ') || c == u16::from(b'\t'));
        line.push(u16::from(b' '));
        if quoted {
            line.push(QUOTE);
        }
        let mut backslashes = 0;
        for &c in arg {
            if c == BACKSLASH {
                backslashes += 1;
            } else {
                if c == QUOTE {
                    line.extend(std::iter::repeat_n(BACKSLASH, backslashes + 1));
                }
                backslashes = 0;
            }
            line.push(c);
        }
        if quoted {
            line.extend(std::iter::repeat_n(BACKSLASH, backslashes));
            line.push(QUOTE);
        }
    }
    line.push(0);
    Ok(line)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;

    /// A Windows tool's full path (`Job::spawn` takes no bare names).
    fn system32(name: &str) -> std::path::PathBuf {
        let root = std::env::var_os("SystemRoot").unwrap_or_else(|| "C:\\Windows".into());
        Path::new(&root).join("System32").join(name)
    }

    fn line(args: &[&str]) -> String {
        let line = command_line(OsStr::new("C:\\a b\\x.exe"), args.iter().map(OsStr::new)).unwrap();
        String::from_utf16(&line[..line.len() - 1]).unwrap()
    }

    #[test]
    fn arguments_are_quoted_as_std_quotes_them() {
        assert_eq!(line(&[]), r#""C:\a b\x.exe""#);
        assert_eq!(
            line(&["plain", "", "two words"]),
            r#""C:\a b\x.exe" plain "" "two words""#
        );
        assert_eq!(
            line(&[r#"say "hi""#, r"dir\", r"dir\ x\"]),
            r#""C:\a b\x.exe" "say \"hi\"" dir\ "dir\ x\\""#
        );
    }

    #[test]
    fn a_child_starts_in_the_job_with_its_output_piped() {
        let job = Job::new(None).unwrap();
        let mut command = Command::new(system32("cmd.exe"));
        command.args(["/c", "echo", "in-the-job"]);
        let mut child = job
            .spawn(
                &command,
                Start {
                    pipes: Pipes {
                        stdout: true,
                        stderr: false,
                    },
                    ..Start::default()
                },
            )
            .unwrap();
        let mut out = String::new();
        child
            .stdout
            .take()
            .unwrap()
            .read_to_string(&mut out)
            .unwrap();
        assert_eq!(out.trim(), "in-the-job");
        assert_eq!(child.wait_for(crate::UNHURRIED).unwrap(), Some(0));
        let mut inside = windows::core::BOOL(0);
        // SAFETY: both handles are live; the answer goes to a local.
        unsafe {
            windows::Win32::System::JobObjects::IsProcessInJob(
                HANDLE(child.process.as_raw_handle()),
                Some(job.handle()),
                &mut inside,
            )
        }
        .unwrap();
        assert!(inside.as_bool(), "the child isn't in the job");
    }

    #[test]
    fn terminating_the_job_ends_its_child_and_closes_its_pipe() {
        let job = Job::new(None).unwrap();
        let mut command = Command::new(system32("PING.EXE"));
        // About a minute: far longer than the test.
        command.args(["-n", "60", "127.0.0.1"]);
        let mut child = job
            .spawn(
                &command,
                Start {
                    pipes: Pipes {
                        stdout: true,
                        stderr: false,
                    },
                    ..Start::default()
                },
            )
            .unwrap();
        // clock: a wait that must time out: the child is still running.
        assert_eq!(child.wait_for(Duration::from_millis(200)).unwrap(), None);
        job.terminate();
        assert_eq!(
            child.wait_for(crate::UNHURRIED).unwrap(),
            Some(TERMINATED_EXIT_CODE)
        );
        let mut out = Vec::new();
        // Ends: the only write end was the child's.
        let _ = child.stdout.take().unwrap().read_to_end(&mut out);
    }

    #[test]
    fn a_ui_restricted_job_has_every_limit_and_still_runs_a_child() {
        let job = Job::new(None).unwrap();
        assert_eq!(job.ui_restrictions().unwrap(), 0);
        job.restrict_ui().unwrap();
        assert_eq!(job.ui_restrictions().unwrap(), UI_RESTRICTIONS.0);
        let mut command = Command::new(system32("cmd.exe"));
        command.args(["/c", "exit", "7"]);
        let child = job.spawn(&command, Start::default()).unwrap();
        assert_eq!(child.wait_for(crate::UNHURRIED).unwrap(), Some(7));
    }

    #[test]
    fn env_changes_are_refused() {
        let job = Job::new(None).unwrap();
        let mut command = Command::new(system32("cmd.exe"));
        command.env("X", "1");
        assert!(job.spawn(&command, Start::default()).is_err());
    }

    #[test]
    fn a_bare_program_name_is_refused() {
        let job = Job::new(None).unwrap();
        let error = job
            .spawn(&Command::new("cmd.exe"), Start::default())
            .err()
            .unwrap();
        assert_eq!(error.kind(), std::io::ErrorKind::InvalidInput);
    }

    #[test]
    fn a_child_on_the_low_token_runs_low_and_reads_its_stdin_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("in.txt");
        std::fs::write(&path, "from-the-parent").unwrap();
        let file = File::open(&path).unwrap();
        let token = crate::low_rights::Token::new().unwrap();
        let job = Job::new(None).unwrap();
        let mut command = Command::new(system32("cmd.exe"));
        // `more` copies stdin; `whoami /groups` lists the integrity label by SID, whatever the display language. Both by
        // full path, so a PATH with Git's tools first doesn't pick theirs.
        let (more, whoami) = (system32("more.com"), system32("whoami.exe"));
        command
            .arg("/c")
            .arg(&more)
            .arg("&")
            .arg(&whoami)
            .args(["/groups", "/fo", "csv"]);
        let start = Start {
            pipes: Pipes {
                stdout: true,
                stderr: false,
            },
            stdin: Some(&file),
            token: Some(&token),
        };
        let mut child = job.spawn(&command, start).unwrap();
        let mut out = String::new();
        let _ = child.stdout.take().unwrap().read_to_string(&mut out);
        let code = child.wait_for(crate::UNHURRIED).unwrap();
        if !crate::low_rights::interactive_window_station() {
            // The gate's SSH session: a Low-integrity child can't start here (`interactive_window_station`).
            assert_eq!(
                code,
                Some(crate::low_rights::STATUS_DLL_INIT_FAILED),
                "{out}"
            );
            return;
        }
        assert_eq!(code, Some(0));
        assert!(out.contains("from-the-parent"), "{out}");
        assert!(out.contains("S-1-16-4096"), "not Low integrity: {out}");
    }
}
