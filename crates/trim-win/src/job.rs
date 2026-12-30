//! A process-wide Windows Job Object (`sill::job::Job`) that kills every ffmpeg and ffprobe this process started
//! when the process ends, however it ends: a host that quits mid-trim (Peep's quit waits only so long for a save) or
//! crashes leaves no encoder running. The job is never dropped; Windows closes its handle at process exit, and
//! `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE` then ends the children.
//!
//! The tools are created inside the job (`Job::spawn`, `PROC_THREAD_ATTRIBUTE_JOB_LIST`), so there is no moment
//! when one runs, or sits suspended, outside it. That runs outside std's spawn lock, so `process.rs` bounds every
//! wait on their pipes.

use sill::job::{Job, Pipes, Spawned, Start};
use std::process::Command;
use std::sync::OnceLock;

/// The job, or `None` when Windows refused to make it.
static JOB: OnceLock<Option<Job>> = OnceLock::new();

/// Starts `command` (a full path, no env changes) inside the job with its stdout and stderr piped. An error means
/// nothing started.
pub fn spawn(command: &Command) -> std::io::Result<Spawned> {
    let pipes = Pipes {
        stdout: true,
        stderr: true,
    };
    JOB.get_or_init(|| Job::new(None).ok())
        .as_ref()
        .ok_or_else(|| std::io::Error::other("Windows refused to make the job object"))?
        .spawn(
            command,
            Start {
                pipes,
                ..Default::default()
            },
        )
}

/// `GetExitCodeProcess`'s code for a process still running (winbase.h `STILL_ACTIVE`, 259).
const STILL_ACTIVE: u32 = 259;

/// Whether a process with this id is running. Only a definite "no such process" counts as gone: a process another
/// account owns (access denied) is running as far as the caller knows, so its files are left alone.
pub fn running(pid: u32) -> bool {
    use windows::Win32::Foundation::{CloseHandle, ERROR_INVALID_PARAMETER};
    use windows::Win32::System::Threading::{
        GetExitCodeProcess, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
    };
    // SAFETY: OpenProcess returns an owned handle or an error; the handle is closed once below.
    unsafe {
        let process = match OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) {
            Ok(process) => process,
            // OpenProcess reports an id no process has as an invalid parameter.
            Err(e) => return e.code() != ERROR_INVALID_PARAMETER.to_hresult(),
        };
        let mut code = 0u32;
        let alive = GetExitCodeProcess(process, &mut code).is_err() || code == STILL_ACTIVE;
        let _ = CloseHandle(process);
        alive
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::BufRead;
    use std::process::{Command, Stdio};
    use std::time::{Duration, Instant};

    /// Set in the helper process this test starts, which contains a long-running child and then waits to be killed.
    const HELPER_ENV: &str = "TRIM_WIN_JOB_HELPER";

    #[test]
    fn a_child_dies_with_the_process_that_contained_it() {
        if std::env::var_os(HELPER_ENV).is_some() {
            // `ping -n 300` runs about five minutes: well past `UNHURRIED`, so only the job can end it within the
            // test's wait, and present on every Windows.
            let ping = std::path::PathBuf::from(std::env::var_os("SystemRoot").unwrap())
                .join(r"System32\PING.EXE");
            let mut command = Command::new(ping);
            command.args(["-n", "300", "127.0.0.1"]);
            let child = spawn(&command).unwrap();
            println!("child {}", child.id());
            // Killed by the test while it waits here.
            // clock: the helper's own wait, which the test ends by killing it.
            let _ = child.wait_for(Duration::from_secs(600));
            return;
        }
        let mut helper = Command::new(std::env::current_exe().unwrap())
            .args([
                "job::tests::a_child_dies_with_the_process_that_contained_it",
                "--exact",
                "--nocapture",
            ])
            .env(HELPER_ENV, "1")
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut lines = std::io::BufReader::new(helper.stdout.take().unwrap()).lines();
        let pid: u32 = lines
            .by_ref()
            .map_while(Result::ok)
            .find_map(|line| {
                line.strip_prefix("child ")
                    .and_then(|p| p.trim().parse().ok())
            })
            .expect("the helper never reported its child");
        assert!(running(pid), "the child isn't running");
        helper.kill().unwrap();
        helper.wait().unwrap();
        let start = Instant::now();
        // Windows ends a job's processes as the handle closes; the bound only ends a hang.
        while running(pid) && start.elapsed() < crate::UNHURRIED {
            std::thread::sleep(Duration::from_millis(50));
        }
        assert!(
            !running(pid),
            "the child outlived the process that contained it"
        );
    }
}
