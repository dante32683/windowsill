//! Running ffmpeg and ffprobe: started inside the kill-on-close job (`job::spawn`), output captured, a bounded
//! stderr tail kept for errors, and the child killed when the cancel flag is set.
//!
//! `Job::spawn` runs outside std's spawn lock, so a program std starts on another thread in the same instant can
//! inherit a pipe's write end, and that pipe then ends only when that program exits. Every wait here is bounded: once
//! the tool has exited, its stdout gets `PIPE_END_PATIENCE` to end. Only a pipe read to its end counts as the
//! tool's output: a reader that hasn't reached the end by then may have missed the last bytes (a valid prefix of
//! ffprobe's packet CSV would cut too few frames), so the run fails with `Error::Unended` instead.

use crate::Cancel;
use crate::error::Error;
use std::time::Duration;

#[cfg(windows)]
use crate::error::STDERR_TAIL_BYTES;
#[cfg(windows)]
use std::io::Read;
#[cfg(windows)]
use std::sync::{Arc, Mutex, mpsc};
#[cfg(windows)]
use std::thread;

/// How often a running child is checked for exit and the cancel flag. Cancel is noticed within this time.
const POLL: Duration = Duration::from_millis(20);

/// How long a pipe may stay open after its tool has exited (or been killed) before the read stops waiting for it and
/// the run fails: far longer than draining what a tool left in the pipe takes (milliseconds), and room for a short
/// program that inherited the pipe by accident to end first.
#[cfg(windows)]
const PIPE_END_PATIENCE: Duration = Duration::from_secs(5);

/// How long a killed child may take to exit. `TerminateProcess` returns before the process ends (pending I/O can
/// hold it), and until it ends it may hold the output and scratch files; past this the run reports `Error::Unended`
/// rather than a clean cancel (the job still ends the child with the host, and the leftovers are swept later).
#[cfg(windows)]
const KILL_PATIENCE: Duration = Duration::from_secs(5);

/// Runs `command` to completion and returns its stdout. A non-zero exit is `Error::Tool` with the stderr tail;
/// `cancel` set kills the child and returns `Error::Canceled` once it has exited, or `Error::Unended` when it hadn't
/// after `KILL_PATIENCE`. The program must be a full path (`Job::spawn`).
#[cfg(windows)]
pub fn run(
    tool: &'static str,
    command: std::process::Command,
    cancel: &dyn Cancel,
) -> Result<Vec<u8>, Error> {
    // A child that can't start inside the job doesn't run at all, so nothing can outlive the host.
    let mut child = crate::job::spawn(&command).map_err(|e| Error::Tool {
        tool,
        code: None,
        stderr_tail: e.to_string(),
    })?;
    // Both pipes are drained on their own threads so a chatty child never blocks on a full pipe.
    let stdout = child.stdout.take().map(|pipe| Drain::start(pipe, None));
    let stderr = child
        .stderr
        .take()
        .map(|pipe| Drain::start(pipe, Some(STDERR_TAIL_BYTES)));
    let code = loop {
        if cancel.is_set() {
            break Err(Error::Canceled);
        }
        match child.wait_for(POLL) {
            Ok(Some(code)) => break Ok(code),
            Ok(None) => {}
            Err(e) => break Err(Error::Io(format!("waiting for {tool}"), e)),
        }
    };
    let code = match code {
        Ok(code) => code,
        Err(stop) => {
            // Ending early, by a cancel or a wait that failed: the child is killed and the run returns only once it
            // has exited, so the caller's cleanup never races a tool still writing its files. Its output is
            // discarded, so its pipes aren't waited on.
            let killed = child.kill();
            match child.wait_for(KILL_PATIENCE) {
                Ok(Some(_)) => return Err(stop),
                waited => {
                    return Err(Error::Unended(format!(
                        "{tool} was still running {}s after it was stopped (kill: {killed:?}, wait: {waited:?}); \
                         its temporary files are left for a later sweep",
                        KILL_PATIENCE.as_secs()
                    )));
                }
            }
        }
    };
    let Some(out) = Drain::finish(stdout) else {
        return Err(Error::Unended(format!(
            "{tool}'s output didn't end {}s after it exited",
            PIPE_END_PATIENCE.as_secs()
        )));
    };
    if code == 0 {
        return Ok(out);
    }
    // A failure's stderr is only for the log, so a tail that didn't end is kept as read.
    let tail = match Drain::finish_or_partial(stderr) {
        (tail, true) => String::from_utf8_lossy(&tail).into_owned(),
        (tail, false) => format!("{}\n(stderr didn't end)", String::from_utf8_lossy(&tail)),
    };
    Err(Error::Tool {
        tool,
        // An exit code is a DWORD; Windows' NTSTATUS crash codes read as the negative numbers std gives too.
        code: Some(code as i32),
        stderr_tail: tail,
    })
}

/// ffmpeg runs only inside a Windows job here, so elsewhere it never starts.
#[cfg(not(windows))]
pub fn run(tool: &'static str, _: std::process::Command, _: &dyn Cancel) -> Result<Vec<u8>, Error> {
    let _ = POLL;
    Err(Error::Tool {
        tool,
        code: None,
        stderr_tail: "ffmpeg runs only on Windows".into(),
    })
}

/// A pipe read to its end on its own thread into a shared buffer (only its last `keep` bytes, when given), so the
/// caller can stop waiting for the end and keep what was read.
#[cfg(windows)]
struct Drain {
    bytes: Arc<Mutex<Vec<u8>>>,
    /// Disconnects when the reader thread ends: its sender is never used, only dropped.
    ended: mpsc::Receiver<()>,
}

#[cfg(windows)]
impl Drain {
    fn start(mut pipe: impl Read + Send + 'static, keep: Option<usize>) -> Drain {
        let bytes = Arc::new(Mutex::new(Vec::new()));
        let (sender, ended) = mpsc::channel::<()>();
        let shared = Arc::clone(&bytes);
        thread::spawn(move || {
            let _ended = sender;
            let mut chunk = [0u8; 4096];
            while let Ok(n) = pipe.read(&mut chunk) {
                if n == 0 {
                    break;
                }
                let mut bytes = shared.lock().unwrap_or_else(|e| e.into_inner());
                bytes.extend_from_slice(&chunk[..n]);
                if let Some(keep) = keep.filter(|&keep| bytes.len() > keep) {
                    let extra = bytes.len() - keep;
                    bytes.drain(..extra);
                }
            }
        });
        Drain { bytes, ended }
    }

    /// Everything the pipe carried, once it ended; `None` when it hadn't ended after `PIPE_END_PATIENCE`, since what
    /// was read by then may be a prefix. A reader still waiting is left to end with the pipe.
    fn finish(drain: Option<Drain>) -> Option<Vec<u8>> {
        match Drain::finish_or_partial(drain) {
            (bytes, true) => Some(bytes),
            (_, false) => None,
        }
    }

    /// What was read once the pipe ended or `PIPE_END_PATIENCE` passed, and whether it ended. No pipe reads as an
    /// empty one that ended.
    fn finish_or_partial(drain: Option<Drain>) -> (Vec<u8>, bool) {
        let Some(drain) = drain else {
            return (Vec::new(), true);
        };
        // The sender is never used, so the only way out other than the timeout is the reader thread ending, which
        // it does once its read reached the end (or failed, as when the pipe broke).
        let ended = matches!(
            drain.ended.recv_timeout(PIPE_END_PATIENCE),
            Err(mpsc::RecvTimeoutError::Disconnected)
        );
        let bytes = std::mem::take(&mut *drain.bytes.lock().unwrap_or_else(|e| e.into_inner()));
        (bytes, ended)
    }
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicBool;

    /// A pipe some other process still holds open after the tool exits: the read gives up after the bound instead of
    /// waiting for that process, and what it had by then is never passed off as the whole output.
    #[test]
    fn a_pipe_that_never_ends_is_not_taken_for_the_whole_output() {
        struct Stalls(Option<&'static [u8]>);
        impl Read for Stalls {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                match self.0.take() {
                    Some(first) => {
                        buf[..first.len()].copy_from_slice(first);
                        Ok(first.len())
                    }
                    None => {
                        // Far past the bound; the test ends long before this does.
                        thread::sleep(Duration::from_secs(60));
                        Ok(0)
                    }
                }
            }
        }
        let started = std::time::Instant::now();
        assert_eq!(
            Drain::finish(Some(Drain::start(Stalls(Some(b"part")), None))),
            None
        );
        let waited = started.elapsed();
        assert!(
            waited >= PIPE_END_PATIENCE && waited < PIPE_END_PATIENCE * 3,
            "{waited:?}"
        );
        // A failure's stderr keeps what was read, marked as not ended.
        let started = std::time::Instant::now();
        let (read, ended) =
            Drain::finish_or_partial(Some(Drain::start(Stalls(Some(b"part")), None)));
        assert_eq!((read.as_slice(), ended), (&b"part"[..], false));
        let waited = started.elapsed();
        assert!(
            waited >= PIPE_END_PATIENCE && waited < PIPE_END_PATIENCE * 3,
            "{waited:?}"
        );
    }

    /// The whole run: a tool whose stdout a program it started still holds after it exits fails as unended instead
    /// of passing off what was read as its output.
    #[test]
    fn a_tool_whose_pipe_outlives_it_fails_instead_of_returning_a_prefix() {
        let cmd = std::path::PathBuf::from(std::env::var_os("SystemRoot").unwrap())
            .join(r"System32\cmd.exe");
        let mut command = std::process::Command::new(&cmd);
        // `start /b` leaves ping (about 8 s, past the bound) holding cmd's inherited stdout after cmd exits.
        command.args(["/d", "/c", "start /b ping -n 9 127.0.0.1 >nul & echo out"]);
        match run("cmd", command, &AtomicBool::new(false)) {
            Err(Error::Unended(why)) => assert!(why.contains("didn't end"), "{why}"),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn a_tail_keeps_only_the_last_bytes() {
        let read = Drain::finish(Some(Drain::start(&b"0123456789"[..], Some(4))));
        assert_eq!(read.as_deref(), Some(&b"6789"[..]));
    }

    /// A reader slower than the tool still hands back every byte once the pipe ends, however long the tool's exit
    /// came before it.
    #[test]
    fn a_slow_reader_gives_back_every_byte_once_the_pipe_ends() {
        struct Slow(Vec<&'static [u8]>);
        impl Read for Slow {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                thread::sleep(Duration::from_millis(100));
                match self.0.pop() {
                    Some(piece) => {
                        buf[..piece.len()].copy_from_slice(piece);
                        Ok(piece.len())
                    }
                    None => Ok(0),
                }
            }
        }
        let read = Drain::finish(Some(Drain::start(Slow(vec![b"c\n", b"b\n", b"a\n"]), None)));
        assert_eq!(read.as_deref(), Some(&b"a\nb\nc\n"[..]));
    }

    #[test]
    fn a_cancel_kills_the_tool_at_once() {
        let ping = std::path::PathBuf::from(std::env::var_os("SystemRoot").unwrap())
            .join(r"System32\PING.EXE");
        let mut command = std::process::Command::new(ping);
        // `ping -n 300` runs about five minutes, well past `UNHURRIED`, so only the kill can end it within the bound.
        command.args(["-n", "300", "127.0.0.1"]);
        let started = std::time::Instant::now();
        assert!(matches!(
            run("ping", command, &AtomicBool::new(true)),
            Err(Error::Canceled)
        ));
        assert!(
            started.elapsed() < crate::UNHURRIED,
            "{:?}",
            started.elapsed()
        );
    }

    #[test]
    fn a_tool_runs_in_the_job_and_its_output_and_exit_code_come_back() {
        let cmd = std::path::PathBuf::from(std::env::var_os("SystemRoot").unwrap())
            .join(r"System32\cmd.exe");
        let mut command = std::process::Command::new(&cmd);
        command.args(["/d", "/c", "echo out& echo err 1>&2& exit 3"]);
        match run("cmd", command, &AtomicBool::new(false)) {
            Err(Error::Tool {
                code: Some(3),
                stderr_tail,
                ..
            }) => assert!(stderr_tail.contains("err")),
            other => panic!("{other:?}"),
        }
        let mut command = std::process::Command::new(&cmd);
        command.args(["/d", "/c", "echo out"]);
        assert_eq!(
            run("cmd", command, &AtomicBool::new(false)).unwrap(),
            b"out\r\n"
        );
        let mut bare = std::process::Command::new("cmd");
        bare.args(["/d", "/c", "exit 0"]);
        assert!(
            matches!(
                run("cmd", bare, &AtomicBool::new(false)),
                Err(Error::Tool { code: None, .. })
            ),
            "a bare name runs nothing"
        );
    }
}
