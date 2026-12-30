//! Hidden, cancellable media subprocesses. File-backed output cannot block a
//! worker in a pipe read while a stopped encoder produces no progress.
use crate::batch::Cancellation;
use anyhow::{Context, Result};
use std::{
    io::{Read, Seek, SeekFrom},
    path::Path,
    process::{Child, Command, ExitStatus},
    time::{Duration, Instant},
};

// Polling bounds stop latency without a busy loop or another thread per child.
const POLL_INTERVAL: Duration = Duration::from_millis(20);
// Keep the same diagnostic bound as Flip's original ffmpeg runner.
const MAX_STDERR_BYTES: u64 = 64 * 1024;
// Local I/O budget: a 16 KiB stack buffer bounds each polling read without
// retaining a growing ffmpeg progress history in memory.
const OUTPUT_CHUNK_BYTES: usize = 16 * 1024;
/// How long `Job::stop` waits for terminated media processes to exit and close their files. Termination waits for
/// pending I/O (TerminateProcess docs), so a stalled disk or network write can hold it; past this, run reports an
/// error instead of hanging the worker. Normal teardown takes well under a second.
/// One deadline covers the whole stop, the explicit one and the one `Drop` repeats, so a caller never waits longer.
const JOB_STOP_TIMEOUT: Duration = Duration::from_secs(30);
/// Room for the first job member list: ffmpeg runs alone, and the tests add one PowerShell grandchild.
#[cfg(windows)]
const JOB_MEMBERS_FIRST_GUESS: usize = 8;
/// A sanity bound on the member list, far past anything ffmpeg or ffprobe starts.
#[cfg(windows)]
const JOB_MEMBERS_MAX: usize = 4096;

struct Running {
    child: Child,
    #[cfg(windows)]
    job: Option<Job>,
    reaped: bool,
    /// Set by the first stop (`stop_deadline`); `Drop`'s stop reuses it instead of starting a new 30 s.
    stop_deadline: Option<Instant>,
}

impl Running {
    fn spawn(command: &mut Command, memory_limit: Option<usize>) -> Result<Self> {
        #[cfg(windows)]
        let job = Job::new(memory_limit)?;
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            use windows::Win32::System::Threading::{CREATE_NO_WINDOW, CREATE_SUSPENDED};
            // Suspend before its first instruction so no descendant can escape
            // the job between process creation and assignment.
            command.creation_flags((CREATE_NO_WINDOW | CREATE_SUSPENDED).0);
        }
        let spawned = command.spawn();
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            use windows::Win32::System::Threading::CREATE_NO_WINDOW;
            // CREATE_SUSPENDED belongs to this spawn only; a reused Command must not strand its next child.
            command.creation_flags(CREATE_NO_WINDOW.0);
        }
        let running = Self {
            child: spawned?,
            #[cfg(windows)]
            job: Some(job),
            reaped: false,
            stop_deadline: None,
        };
        #[cfg(windows)]
        {
            running
                .job
                .as_ref()
                .context("media job missing")?
                .assign(&running.child)?;
            resume(&running.child)?;
        }
        Ok(running)
    }

    fn stop_deadline(&mut self) -> Instant {
        *self
            .stop_deadline
            .get_or_insert_with(|| Instant::now() + JOB_STOP_TIMEOUT)
    }

    fn stop(&mut self) -> Result<()> {
        let deadline = self.stop_deadline();
        #[cfg(windows)]
        if let Some(job) = &self.job {
            job.stop(self.child.id(), deadline)?;
        }
        if !self.reaped {
            // Also covers assignment failure: that child is still suspended
            // outside the job and must be killed before it can be waited on.
            if self.child.try_wait()?.is_none() {
                self.child.kill()?;
            }
            self.reap_by(deadline)?;
        }
        Ok(())
    }

    /// Waits for the root process to exit, until `deadline`; past it, an error, and the process is left to the job's
    /// kill-on-close (std's `Child` doesn't wait when dropped).
    fn reap_by(&mut self, deadline: Instant) -> Result<()> {
        loop {
            if self.child.try_wait()?.is_some() {
                self.reaped = true;
                return Ok(());
            }
            anyhow::ensure!(
                Instant::now() < deadline,
                "a media process was still running {} s after it was stopped",
                JOB_STOP_TIMEOUT.as_secs()
            );
            std::thread::sleep(POLL_INTERVAL);
        }
    }
}

/// std::process closes the primary thread handle on stable Rust. Locate that
/// thread while the new process is suspended, then resume it inside its job.
#[cfg(windows)]
fn resume(child: &Child) -> Result<()> {
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
    use windows::Win32::{
        Foundation::HANDLE,
        System::{
            Diagnostics::ToolHelp::{
                CreateToolhelp32Snapshot, TH32CS_SNAPTHREAD, THREADENTRY32, Thread32First,
                Thread32Next,
            },
            Threading::{OpenThread, ResumeThread, THREAD_SUSPEND_RESUME},
        },
    };
    // SAFETY: snapshot and thread handles are immediately owned and closed once.
    // THREADENTRY32 carries its documented byte size. Only our suspended child's
    // primary thread is resumed, after assignment to the kill-on-close job.
    unsafe {
        let snapshot =
            OwnedHandle::from_raw_handle(CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0)?.0);
        let mut entry = THREADENTRY32 {
            dwSize: std::mem::size_of::<THREADENTRY32>() as u32,
            ..Default::default()
        };
        Thread32First(HANDLE(snapshot.as_raw_handle()), &mut entry)?;
        loop {
            if entry.th32OwnerProcessID == child.id() {
                let thread = OwnedHandle::from_raw_handle(
                    OpenThread(THREAD_SUSPEND_RESUME, false, entry.th32ThreadID)?.0,
                );
                // ResumeThread returns DWORD(-1) on failure (Win32 contract).
                if ResumeThread(HANDLE(thread.as_raw_handle())) == u32::MAX {
                    return Err(windows::core::Error::from_thread().into());
                }
                return Ok(());
            }
            Thread32Next(HANDLE(snapshot.as_raw_handle()), &mut entry)
                .context("locating suspended media thread")?;
        }
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        // run reports cleanup failures explicitly. Drop also covers unwinding
        // from a caller's progress callback; it cannot return that error.
        let _ = self.stop();
        // Closing the job also stops descendants, including after a successful
        // root exit. Do this before waiting so inherited handles cannot hang us.
        #[cfg(windows)]
        drop(self.job.take());
        if !self.reaped {
            // Drop cannot report cleanup errors. kill may race a natural exit;
            // the bounded wait still tries to reap the child on every error path.
            let _ = self.child.kill();
            let deadline = self.stop_deadline();
            let _ = self.reap_by(deadline);
        }
    }
}

pub(crate) fn run(
    command: &mut Command,
    cancellation: &Cancellation,
    stdout: impl FnMut(&[u8]),
) -> Result<(ExitStatus, String)> {
    run_limited(command, cancellation, stdout, None, None)
}

/// A subprocess deadline is distinct from the caller's cancellation: a failed
/// encoder can be recorded without cancelling the rest of calibration.
#[derive(Debug)]
pub(crate) struct TimedOut;

impl std::fmt::Display for TimedOut {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("timed out")
    }
}
impl std::error::Error for TimedOut {}

/// Calibration supplies a scratch directory so USB runs never write to the
/// machine's default temporary directory. All output remains file-backed.
pub(crate) fn run_limited(
    command: &mut Command,
    cancellation: &Cancellation,
    stdout: impl FnMut(&[u8]),
    timeout: Option<Duration>,
    temp_dir: Option<&Path>,
) -> Result<(ExitStatus, String)> {
    run_with_limits(command, cancellation, stdout, timeout, temp_dir, None)
}

/// The Windows job caps committed memory across the child process tree. The caller also reserves
/// the shared admission budget so concurrent image work cannot consume that same allowance.
pub(crate) fn run_with_memory_budget(
    command: &mut Command,
    cancellation: &Cancellation,
    stdout: impl FnMut(&[u8]),
    budget: u64,
) -> Result<(ExitStatus, String)> {
    run_with_limits(
        command,
        cancellation,
        stdout,
        None,
        None,
        Some(usize::try_from(budget)?),
    )
}

fn run_with_limits(
    command: &mut Command,
    cancellation: &Cancellation,
    mut stdout: impl FnMut(&[u8]),
    timeout: Option<Duration>,
    temp_dir: Option<&Path>,
    memory_limit: Option<usize>,
) -> Result<(ExitStatus, String)> {
    cancellation.check()?;
    let output = match temp_dir {
        Some(dir) => tempfile::NamedTempFile::new_in(dir)?,
        None => tempfile::NamedTempFile::new()?,
    };
    // reopen gives the reader its own offset; try_clone would share the child's
    // file position, allowing reads to overwrite or skip subprocess output.
    let mut reader = output.reopen()?;
    let mut errors = match temp_dir {
        Some(dir) => tempfile::tempfile_in(dir)?,
        None => tempfile::tempfile()?,
    };
    command.stdout(output.reopen()?).stderr(errors.try_clone()?);
    let started = Instant::now();
    let spawned = Running::spawn(command, memory_limit);
    // Command retains its configured Stdio handles after spawning. Release
    // those parent handles before the named output is deleted on Windows,
    // including when spawning fails or a progress callback unwinds.
    command
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    let mut running = spawned.context("starting media subprocess")?;
    let result = (|| {
        let mut buffer = [0; OUTPUT_CHUNK_BYTES];
        let status = loop {
            cancellation.check()?;
            let bytes = reader.read(&mut buffer)?;
            if bytes != 0 {
                stdout(&buffer[..bytes]);
            }
            if let Some(status) = running.child.try_wait()? {
                running.reaped = true;
                break status;
            }
            if timeout.is_some_and(|limit| started.elapsed() >= limit) {
                return Err(TimedOut.into());
            }
            std::thread::sleep(POLL_INTERVAL);
        };
        // The process exited, so drain the remaining output without a pipe wait.
        loop {
            cancellation.check()?;
            let bytes = reader.read(&mut buffer)?;
            if bytes == 0 {
                break;
            }
            stdout(&buffer[..bytes]);
        }
        errors.seek(SeekFrom::Start(0))?;
        let mut stderr = String::new();
        errors.take(MAX_STDERR_BYTES).read_to_string(&mut stderr)?;
        cancellation.check()?;
        Ok((status, stderr))
    })();
    // Terminate and await the whole tree before Engine drops its temporary
    // output: Windows process termination alone is asynchronous.
    running.stop().context("stopping media process tree")?;
    result
}

/// What `Job::open_members` does after one `JobObjectBasicProcessIdList` query.
#[cfg(windows)]
#[derive(Debug, PartialEq, Eq)]
enum ListStep {
    /// The list is complete: use this many PIDs from the buffer.
    Done(usize),
    /// The buffer was too small: retry with room for this many PIDs.
    Grow(usize),
}

/// Decides from one query's result (`overflowed`: it failed with ERROR_MORE_DATA) and header whether the PID list is
/// complete. Only a full buffer means members were left out. A success with fewer PIDs than
/// `NumberOfAssignedProcesses` and room to spare is a member mid-exit: Windows still counts it but no longer lists it
/// (seen on Windows 11, 2026-11-26: `assigned=2 listed=1` as a process was signaled). Treating that as a short buffer
/// doubled the capacity past `JOB_MEMBERS_MAX` within microseconds and failed the stop.
#[cfg(windows)]
fn member_list_step(overflowed: bool, assigned: usize, listed: usize, capacity: usize) -> ListStep {
    let listed = listed.min(capacity);
    if overflowed || (listed == capacity && assigned > listed) {
        // Room for every counted member plus headroom for any starting meanwhile. The count may be unfilled on
        // failure (a pywin32 report saw 0), so the capacity at least doubles.
        ListStep::Grow(assigned.max(capacity) * 2)
    } else {
        ListStep::Done(listed)
    }
}

#[cfg(windows)]
struct Job(windows::Win32::Foundation::HANDLE);

#[cfg(windows)]
impl Job {
    /// Ends every process in the job and returns once each one's handles are closed, so the caller can delete a
    /// file a descendant had open; past `deadline` (`Running`'s one stop deadline), an error.
    ///
    /// The wait is on the process objects, not the job's `ActiveProcesses` count: Microsoft documents the process
    /// object as signaled after "All kernel objects are closed" (learn.microsoft.com "Terminating a Process"), and
    /// says to wait on the process handle because termination "is asynchronous" (`TerminateProcess`;
    /// `TerminateJobObject` acts as if it were called for each process). No ordering is documented between the count
    /// and handle rundown, and a gate on a desktop PC (2026-11-23) saw the count reach 0 while a terminated grandchild
    /// still held its output open (OS error 32 on delete). Handles are opened before terminating, while every member
    /// is still alive and its PID can't have been reused.
    ///
    /// The root process (`root`, std's `Child`) is waited on through the handle std already holds (`Running::reap_by`,
    /// right after this), never reopened by PID; this waits for its descendants. A descendant that starts after
    /// the first list and has left the job by every later one is not waited on; if it still held the output, the
    /// engine's delete fails and the output keeps its ownership record for the sweep (`encoding_temp::Output`'s
    /// `Drop`), so nothing is lost track of.
    fn stop(&self, root: u32, deadline: Instant) -> Result<()> {
        use std::os::windows::io::AsRawHandle;
        use windows::Win32::{
            Foundation::{HANDLE, WAIT_OBJECT_0},
            System::{
                JobObjects::{
                    JOBOBJECT_BASIC_ACCOUNTING_INFORMATION, JobObjectBasicAccountingInformation,
                    QueryInformationJobObject, TerminateJobObject,
                },
                Threading::WaitForSingleObject,
            },
        };
        let mut members = Vec::new();
        self.open_members(root, &mut members)?;
        // SAFETY: this owned job handle stays valid throughout termination and
        // queries. The accounting buffer matches the requested information class.
        unsafe {
            TerminateJobObject(self.0, windows::Win32::Foundation::ERROR_CANCELLED.0)?;
            loop {
                // A member that started between the first list and the terminate is picked up here.
                self.open_members(root, &mut members)?;
                let mut accounting = JOBOBJECT_BASIC_ACCOUNTING_INFORMATION::default();
                QueryInformationJobObject(
                    Some(self.0),
                    JobObjectBasicAccountingInformation,
                    (&mut accounting as *mut JOBOBJECT_BASIC_ACCOUNTING_INFORMATION).cast(),
                    std::mem::size_of_val(&accounting) as u32,
                    None,
                )?;
                if accounting.ActiveProcesses == 0 {
                    break;
                }
                anyhow::ensure!(
                    Instant::now() < deadline,
                    "media processes still running {} s after termination",
                    JOB_STOP_TIMEOUT.as_secs()
                );
                std::thread::sleep(POLL_INTERVAL);
            }
        }
        for (_, process) in &members {
            let left = deadline.saturating_duration_since(Instant::now());
            let millis = u32::try_from(left.as_millis()).unwrap_or(u32::MAX);
            // SAFETY: the owned SYNCHRONIZE handle stays open across this wait.
            let status = unsafe { WaitForSingleObject(HANDLE(process.as_raw_handle()), millis) };
            anyhow::ensure!(
                status == WAIT_OBJECT_0,
                "a media process had not closed its files {} s after termination",
                JOB_STOP_TIMEOUT.as_secs()
            );
        }
        Ok(())
    }

    /// Adds a waitable handle for each job member other than `root` not yet in `members` (keyed by PID). A PID
    /// whose process is gone entirely (OpenProcess's ERROR_INVALID_PARAMETER: its object, and so its handle table, no
    /// longer exists) or that left the job before the open (the ID may already name another process) is skipped;
    /// any other open failure is an error, since that process might still hold the output.
    fn open_members(
        &self,
        root: u32,
        members: &mut Vec<(u32, std::os::windows::io::OwnedHandle)>,
    ) -> Result<()> {
        use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
        use windows::{
            Win32::{
                Foundation::{ERROR_INVALID_PARAMETER, ERROR_MORE_DATA, HANDLE},
                System::{
                    JobObjects::{
                        IsProcessInJob, JOBOBJECT_BASIC_PROCESS_ID_LIST,
                        JobObjectBasicProcessIdList, QueryInformationJobObject,
                    },
                    Threading::{
                        OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE,
                    },
                },
            },
            core::BOOL,
        };
        // The list is a two-DWORD header and then one usize per PID (JOBOBJECT_BASIC_PROCESS_ID_LIST). A usize
        // buffer keeps the PID array aligned; it grows to the reported count when the job holds more members.
        let header = std::mem::offset_of!(JOBOBJECT_BASIC_PROCESS_ID_LIST, ProcessIdList)
            / std::mem::size_of::<usize>();
        let mut capacity = JOB_MEMBERS_FIRST_GUESS;
        let ids = loop {
            let mut buffer = vec![0usize; header + capacity];
            // SAFETY: the buffer is writable for its full byte length, aligned for the struct, and outlives the call.
            let queried = unsafe {
                QueryInformationJobObject(
                    Some(self.0),
                    JobObjectBasicProcessIdList,
                    buffer.as_mut_ptr().cast(),
                    std::mem::size_of_val(buffer.as_slice()) as u32,
                    None,
                )
            };
            // SAFETY: the buffer starts with the header, written by the call (or zeroed on failure).
            let list = unsafe { &*buffer.as_ptr().cast::<JOBOBJECT_BASIC_PROCESS_ID_LIST>() };
            let assigned = list.NumberOfAssignedProcesses as usize;
            let listed = list.NumberOfProcessIdsInList as usize;
            let overflowed = match queried {
                Ok(()) => false,
                Err(error) if error.code() == ERROR_MORE_DATA.to_hresult() => true,
                Err(error) => return Err(error.into()),
            };
            match member_list_step(overflowed, assigned, listed, capacity) {
                ListStep::Done(listed) => break buffer[header..header + listed].to_vec(),
                ListStep::Grow(next) => capacity = next,
            }
            anyhow::ensure!(
                capacity <= JOB_MEMBERS_MAX,
                "media job lists over {JOB_MEMBERS_MAX} processes \
                 (last list: {listed} of {assigned} assigned)"
            );
        };
        for id in ids {
            let Ok(id) = u32::try_from(id) else { continue };
            if id == root || members.iter().any(|(known, _)| *known == id) {
                continue;
            }
            // SAFETY: an opened handle is owned at once and closed by OwnedHandle; IsProcessInJob writes one BOOL.
            unsafe {
                // IsProcessInJob needs query rights; the wait needs SYNCHRONIZE.
                let rights = PROCESS_SYNCHRONIZE | PROCESS_QUERY_LIMITED_INFORMATION;
                let raw = match OpenProcess(rights, false, id) {
                    Ok(raw) => raw,
                    Err(error) if error.code() == ERROR_INVALID_PARAMETER.to_hresult() => continue,
                    Err(error) => {
                        return Err(anyhow::Error::from(error)
                            .context(format!("opening media process {id} to wait for it")));
                    }
                };
                let process = OwnedHandle::from_raw_handle(raw.0);
                let mut inside = BOOL(0);
                IsProcessInJob(HANDLE(process.as_raw_handle()), Some(self.0), &mut inside)?;
                if inside.as_bool() {
                    members.push((id, process));
                }
            }
        }
        Ok(())
    }

    fn new(memory_limit: Option<usize>) -> Result<Self> {
        use windows::{
            Win32::System::JobObjects::{
                CreateJobObjectW, JOB_OBJECT_LIMIT_JOB_MEMORY, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
                JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
                SetInformationJobObject,
            },
            core::PCWSTR,
        };
        // The owned handle stays valid until Drop. The information buffer has
        // the documented structure and byte length for this information class.
        unsafe {
            let job = Self(CreateJobObjectW(None, PCWSTR::null())?);
            let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
            limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            // JobMemoryLimit caps aggregate committed memory; Windows refuses allocations beyond it:
            // https://learn.microsoft.com/windows/win32/api/winnt/ns-winnt-jobobject_extended_limit_information
            if let Some(bytes) = memory_limit {
                limits.BasicLimitInformation.LimitFlags |= JOB_OBJECT_LIMIT_JOB_MEMORY;
                limits.JobMemoryLimit = bytes;
            }
            SetInformationJobObject(
                job.0,
                JobObjectExtendedLimitInformation,
                (&limits as *const JOBOBJECT_EXTENDED_LIMIT_INFORMATION).cast(),
                std::mem::size_of_val(&limits) as u32,
            )?;
            Ok(job)
        }
    }

    fn assign(&self, child: &Child) -> Result<()> {
        use std::os::windows::io::AsRawHandle;
        use windows::Win32::{Foundation::HANDLE, System::JobObjects::AssignProcessToJobObject};
        // Child owns the process handle for this call. The child stays suspended
        // until assignment succeeds, so its descendants inherit job membership.
        unsafe {
            AssignProcessToJobObject(self.0, HANDLE(child.as_raw_handle()))?;
        }
        Ok(())
    }
}

#[cfg(windows)]
impl Drop for Job {
    fn drop(&mut self) {
        // This exclusively owned, valid handle is closed once. Drop cannot
        // report CloseHandle errors; the job enforces kill-on-close itself.
        unsafe {
            let _ = windows::Win32::Foundation::CloseHandle(self.0);
        }
    }
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;
    use crate::batch::Canceled;
    use std::{os::windows::process::CommandExt, time::Instant};
    use windows::Win32::{
        Foundation::{CloseHandle, WAIT_OBJECT_0, WAIT_TIMEOUT},
        System::Threading::{
            CREATE_NO_WINDOW, OpenProcess, PROCESS_SYNCHRONIZE, WaitForSingleObject,
        },
    };

    // The PowerShell parent and child in the cancellation test sleep 300 s, well past `UNHURRIED`, so each of its
    // waits (their start, the cancel, the job teardown) can only end early by the event it waits for.

    #[test]
    fn a_member_mid_exit_completes_the_list_and_only_a_full_buffer_grows_it() {
        // Counted but no longer listed while it exits: the list is done, not short.
        assert_eq!(member_list_step(false, 2, 1, 8), ListStep::Done(1));
        assert_eq!(member_list_step(false, 1, 0, 8), ListStep::Done(0));
        assert_eq!(member_list_step(false, 3, 3, 8), ListStep::Done(3));
        // ERROR_MORE_DATA grows to twice the count, or twice the capacity when the count is missing.
        assert_eq!(member_list_step(true, 9, 1, 1), ListStep::Grow(18));
        assert_eq!(member_list_step(true, 0, 0, 8), ListStep::Grow(16));
        // A full buffer with more members counted grows too; a count past the buffer is never read.
        assert_eq!(member_list_step(false, 12, 8, 8), ListStep::Grow(24));
        assert_eq!(member_list_step(false, 8, 8, 8), ListStep::Done(8));
        assert_eq!(member_list_step(false, 20, 30, 8), ListStep::Grow(40));
    }

    #[test]
    fn failed_spawn_releases_command_output_handles_and_removes_scratch() {
        let temp = tempfile::tempdir().unwrap();
        let mut command = Command::new(temp.path().join("missing-encoder.exe"));
        let result = run_limited(
            &mut command,
            &Cancellation::default(),
            |_| panic!("missing child wrote stdout"),
            Some(Duration::from_millis(80)),
            Some(temp.path()),
        );
        assert!(result.is_err());
        // Keep Command alive across this check: retained Stdio handles caused
        // the Windows named capture file to survive after timeout or failure.
        assert_eq!(std::fs::read_dir(temp.path()).unwrap().count(), 0);
        drop(command);
    }

    #[test]
    fn cancellation_reaps_a_silent_parent_and_terminates_its_descendant() {
        let temp = tempfile::tempdir().unwrap();
        let pids = temp.path().join("pids.txt");
        let locked_output = temp.path().join("partial-output.webm");
        let cancellation = Cancellation::default();
        let worker = {
            let cancellation = cancellation.clone();
            let pids = pids.clone();
            let locked_output = locked_output.clone();
            std::thread::spawn(move || {
                let mut command = Command::new("powershell.exe");
                command.creation_flags(CREATE_NO_WINDOW.0)
                    .env("FLIP_TEST_PIDS", &pids)
                    .env("FLIP_TEST_OUTPUT", locked_output)
                    .env("FLIP_TEST_READY", pids.with_extension("ready"))
                    .args(["-NoProfile", "-NonInteractive", "-Command", r#"
                        $child = Start-Process -FilePath (Join-Path $PSHOME 'powershell.exe') -ArgumentList @('-NoProfile', '-NonInteractive', '-Command', '$file = [IO.File]::Open($env:FLIP_TEST_OUTPUT, [IO.FileMode]::Create, [IO.FileAccess]::Write, [IO.FileShare]::Read); [IO.File]::WriteAllText($env:FLIP_TEST_READY, ''ready''); Start-Sleep -Seconds 300; $file.Dispose()') -WindowStyle Hidden -PassThru
                        while (!(Test-Path -LiteralPath $env:FLIP_TEST_READY)) { Start-Sleep -Milliseconds 20 }
                        [IO.File]::WriteAllText($env:FLIP_TEST_PIDS, "$PID`n$($child.Id)")
                        Start-Sleep -Seconds 300
                    "#]);
                run(&mut command, &cancellation, |_| {
                    panic!("silent child wrote stdout")
                })
            })
        };
        // Two Windows PowerShell starts take under half a second when the machine is quiet, but took over 10 s on
        // a desktop PC during a parallel release build (2026-11-15), failing the gate.
        let deadline = Instant::now() + crate::UNHURRIED;
        let ids = loop {
            if let Ok(contents) = std::fs::read_to_string(&pids) {
                let ids: Vec<u32> = contents
                    .lines()
                    .filter_map(|line| line.parse().ok())
                    .collect();
                if ids.len() == 2 {
                    break ids;
                }
            }
            if Instant::now() >= deadline {
                cancellation.cancel();
                // Join before reporting failure so a failed setup leaves no child.
                let result = worker.join().unwrap();
                panic!("PowerShell did not record parent and child IDs: {result:?}");
            }
            std::thread::sleep(POLL_INTERVAL);
        };
        // Keep process handles across cancellation so PID reuse cannot produce
        // a false positive. All handles are closed after the termination check.
        let handles: Vec<_> = ids
            .iter()
            .map(|id| unsafe { OpenProcess(PROCESS_SYNCHRONIZE, false, *id).unwrap() })
            .collect();
        for handle in &handles {
            assert_eq!(unsafe { WaitForSingleObject(*handle, 0) }, WAIT_TIMEOUT);
        }
        let stopped = Instant::now();
        cancellation.cancel();
        let result = worker.join().unwrap();
        let error = result.unwrap_err();
        assert!(error.is::<Canceled>(), "{error:?}");
        assert!(stopped.elapsed() < crate::UNHURRIED);
        // run must not return while descendants still deny output deletion.
        std::fs::remove_file(locked_output).unwrap();
        for handle in handles {
            // WaitForSingleObject uses milliseconds. The deadline allows job
            // teardown to complete before checking both process objects.
            let status =
                unsafe { WaitForSingleObject(handle, crate::UNHURRIED.as_millis() as u32) };
            unsafe {
                CloseHandle(handle).unwrap();
            }
            assert_eq!(status, WAIT_OBJECT_0);
        }
    }
}

#[cfg(all(test, windows, feature = "presets"))]
mod memory_tests {
    use super::*;
    const PROBE_ENV: &str = "FLIP_MEMORY_LIMIT_PROBE";
    #[test]
    fn allocation_child() {
        if std::env::var_os(PROBE_ENV).is_none() {
            return;
        }
        let mut bytes = Vec::<u8>::new();
        // The test's 96 MiB allocation must be refused inside a 32 MiB job.
        let refused = bytes.try_reserve_exact(96 << 20).is_err();
        std::process::exit(if refused { 0 } else { 1 });
    }
    #[test]
    fn job_memory_budget_refuses_an_oversize_commit() {
        let mut command = Command::new(std::env::current_exe().unwrap());
        command
            .args([
                "--exact",
                "media::child::memory_tests::allocation_child",
                "--nocapture",
            ])
            .env(PROBE_ENV, "1");
        let (status, _) =
            run_with_memory_budget(&mut command, &Cancellation::default(), |_| {}, 32 << 20)
                .unwrap();
        assert!(
            status.success(),
            "Windows must refuse a commit beyond the job budget"
        );
        let (status, _) = run_limited(
            &mut command,
            &Cancellation::default(),
            |_| {},
            Some(crate::UNHURRIED),
            None,
        )
        .unwrap();
        assert_eq!(
            status.code(),
            Some(1),
            "the same allocation must work without the job limit"
        );
    }
}
