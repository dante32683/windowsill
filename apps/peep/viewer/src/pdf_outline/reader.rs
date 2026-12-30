//! The parent's side of an outline read: one thread per read starts the child (`super::child_main`) in its own job
//! object, collects its output, and kills it at its deadline (`deadline`), when its output passes `wire::MAX_OUTPUT_BYTES`, or
//! as soon as the card drops its `Reader`, and ends the job whichever way the child ends, so the read is bounded.
//! Each read has its own child and channel, so one card's read never replaces another's and an answer can only reach
//! the card that asked; at most `line::MAX_RUNNING` children run at once, and later reads wait their turn
//! (`line.rs`).

use super::{ChildCommand, Entry, Stamp, wire};
use sill::job::{Job, Pipes, Spawned, Start};
use std::{
    collections::VecDeque,
    io::Read,
    path::{Path, PathBuf},
    process::Command,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver, TryRecvError},
    },
    time::{Duration, Instant},
};
/// The memory any child may commit, on top of `MEMORY_PER_FILE_BYTE`: `lopdf`'s objects for everything but page
/// content and the object streams it decodes.
/// Small PDFs peak at a few MiB (`docs/performance.md`, PDF Contents), and a crafted one that builds past the limit
/// fails in the child instead of in Peep.
pub(crate) const MEMORY_LIMIT: usize = 256 << 20;
/// The memory added to the limit per byte of file: 1 for the child's copy of the file (`walk.rs`, `read_file`), and
/// 3 for the parse. Real textbooks' parses peaked at up to 2.3 bytes per byte of file (a 61 MiB physics textbook at
/// 141 MiB, a 78 MiB one at 167 MiB: thousands of tagged-structure objects and object streams), so 3 leaves room for
/// denser books of a few hundred MiB.
const MEMORY_PER_FILE_BYTE: usize = 4;
/// The most any child may commit, whatever the file's size: a 448 MiB file reaches it, and a bigger one still reads
/// when its parse is light (an art book's is a few MiB). `line::MAX_RUNNING` children run at once.
pub(super) const MEMORY_LIMIT_MAX: usize = 2 << 30;
/// How long any read may take before the child is killed, on top of `READ_TIME_PER_MIB` for the file's size.
pub(crate) const READ_DEADLINE: Duration = Duration::from_secs(5);
/// The time added to the deadline per MiB of file. Textbooks read at about 4 ms per MiB on a desktop PC (a 78 MiB one in
/// 324 ms); 25 times that covers a slow disk or a loaded laptop, and the read runs in the background anyway.
const READ_TIME_PER_MIB: Duration = Duration::from_millis(100);

/// The deadline for a file `len` bytes long: `READ_DEADLINE` and `READ_TIME_PER_MIB` for each MiB.
fn deadline(len: u64) -> Duration {
    READ_DEADLINE + READ_TIME_PER_MIB * u32::try_from(len >> 20).unwrap_or(u32::MAX)
}

/// The memory limit for a file `len` bytes long: `MEMORY_LIMIT` and `MEMORY_PER_FILE_BYTE` for each byte, at most
/// `MEMORY_LIMIT_MAX`.
fn memory_limit(len: u64) -> usize {
    let len = usize::try_from(len).unwrap_or(usize::MAX);
    MEMORY_LIMIT.saturating_add(len.saturating_mul(MEMORY_PER_FILE_BYTE)).min(MEMORY_LIMIT_MAX)
}

/// A read under way for one card. Dropping it kills the child.
pub(crate) struct Reader {
    answer: Receiver<Outline>,
    /// Set by the read's thread once `answer` holds the outline, so `due` can ask without taking it.
    news: Arc<AtomicBool>,
    stop: Arc<Stop>,
}

/// What a finished read gives the card: the entries (empty when there is no outline or it couldn't be read) and one
/// line for the log.
pub(crate) struct Outline {
    pub entries: Vec<Entry>,
    pub note: String,
}

pub(crate) enum Poll {
    Waiting,
    Done(Outline),
}

/// How the card stops a read: `stopped` tells the thread not to let a child run, and the job ends one that does.
struct Stop {
    stopped: AtomicBool,
    job: Job,
}

impl Reader {
    /// Starts reading the outline of the PDF at `path`, which Windows loaded with `page_count` pages from the file
    /// `stamp` describes. None when this host doesn't show Contents (`super::enable`); an error for the log when the
    /// read couldn't start.
    pub fn start(path: &Path, page_count: usize, stamp: Stamp) -> Option<Result<Reader, String>> {
        let command = super::child_command()?;
        Some(Reader::start_with(command.clone(), path.to_owned(), page_count, stamp, deadline(stamp.len)))
    }

    fn start_with(
        command: ChildCommand,
        path: PathBuf,
        page_count: usize,
        stamp: Stamp,
        deadline: Duration,
    ) -> Result<Reader, String> {
        let job = Job::new(Some(memory_limit(stamp.len))).map_err(|error| format!("couldn't make the reader's job ({error})"))?;
        // No window or other USER object outside the job: Peep's host window takes WM_COPYDATA and WM_CLOSE from
        // lower-integrity senders (`app.rs`, `create_host`), and the child must not reach it.
        job.restrict_ui().map_err(|error| format!("couldn't restrict the reader's job ({error})"))?;
        let stop = Arc::new(Stop { stopped: AtomicBool::new(false), job });
        let news = Arc::new(AtomicBool::new(false));
        let (send, answer) = mpsc::channel();
        let (thread_stop, thread_news) = (Arc::clone(&stop), Arc::clone(&news));
        std::thread::Builder::new()
            .name("peep-pdf-outline".into())
            .spawn(move || {
                let started = Instant::now();
                let read = sill::supervise::catch_panic(|| read(&command, &path, page_count, deadline, &thread_stop));
                let outline = finish(read, stamp, started, &thread_stop.job);
                // A card that closed dropped the receiver; the answer is simply unwanted.
                if send.send(outline).is_ok() {
                    thread_news.store(true, Ordering::Release);
                }
            })
            .map_err(|error| format!("couldn't start the reader's thread ({error})"))?;
        Ok(Reader { answer, news, stop })
    }

    /// True once the answer waits to be taken.
    pub fn has_news(&self) -> bool {
        self.news.load(Ordering::Acquire)
    }

    pub fn poll(&self) -> Poll {
        match self.answer.try_recv() {
            Ok(outline) => Poll::Done(outline),
            Err(TryRecvError::Empty) => Poll::Waiting,
            // The thread always sends (a panic included), so this is a thread that never ran its body.
            Err(TryRecvError::Disconnected) => {
                Poll::Done(Outline { entries: Vec::new(), note: "pdf contents: the read stopped without an answer".into() })
            }
        }
    }
}

impl Drop for Reader {
    fn drop(&mut self) {
        // In this order: the thread checks `stopped` once the child exists in the job, so it is ended either way.
        self.stop.stopped.store(true, Ordering::SeqCst);
        self.stop.job.terminate();
        // A read still waiting its turn leaves the line.
        super::line::LINE.wake();
    }
}

/// How many files' outlines this process keeps (`remembered`). A typical outline is a few kilobytes; the cap keeps a
/// pathological one (`MAX_ENTRIES` long titles) from holding more than a few megabytes.
const REMEMBERED: usize = 4;

/// Outlines this process read, newest last, by the stamp of the file read.
static RECENT: Mutex<VecDeque<(Stamp, Vec<Entry>)>> = Mutex::new(VecDeque::new());

/// The outline (empty for a file without one) read earlier in this process from the file `stamp` describes:
/// opening that file again (the next Space on it, or stepping back to it) shows its Contents at once instead of
/// reading it again, which takes about half a second and 245 MiB in the child for an 80 MB textbook (hand
/// check, 2026-11-23). A changed file has another stamp, so it is read afresh.
pub(crate) fn remembered(stamp: Stamp) -> Option<Vec<Entry>> {
    let recent = RECENT.lock().ok()?;
    find(&recent, stamp)
}

fn remember(stamp: Stamp, entries: &[Entry]) {
    if let Ok(mut recent) = RECENT.lock() {
        keep(&mut recent, stamp, entries);
    }
}

fn find(recent: &VecDeque<(Stamp, Vec<Entry>)>, stamp: Stamp) -> Option<Vec<Entry>> {
    recent.iter().find(|(kept, _)| *kept == stamp).map(|(_, entries)| entries.clone())
}

/// Adds `stamp`'s entries as the newest, dropping the oldest when `REMEMBERED` are kept.
fn keep(recent: &mut VecDeque<(Stamp, Vec<Entry>)>, stamp: Stamp, entries: &[Entry]) {
    recent.retain(|(kept, _)| *kept != stamp);
    if recent.len() == REMEMBERED {
        recent.pop_front();
    }
    recent.push_back((stamp, entries.to_vec()));
}

/// The outline for the card from what the child gave: its entries only when the file it read is the one Windows
/// loaded, and a log line either way. A read of that same file is remembered (`remembered`).
fn finish(read: std::thread::Result<Result<wire::Answer, String>>, stamp: Stamp, started: Instant, job: &Job) -> Outline {
    if let Ok(Ok(answer)) = &read
        && answer.stamp == Some(stamp)
    {
        remember(stamp, &answer.entries);
    }
    let ms = started.elapsed().as_secs_f64() * 1000.0;
    let peak = job.peak_process_memory().map_or(String::new(), |bytes| format!(", reader peak {} MiB", bytes.div_ceil(1 << 20)));
    let (entries, what) = match read {
        Ok(Ok(answer)) if !answer.entries.is_empty() && answer.stamp != Some(stamp) => {
            (Vec::new(), "none, the file changed after it loaded".to_owned())
        }
        Ok(Ok(answer)) if answer.entries.is_empty() => (Vec::new(), format!("none ({})", answer.note)),
        Ok(Ok(answer)) => {
            let what = crate::facts::count(answer.entries.len(), "entry", "entries");
            (answer.entries, format!("{what} ({})", answer.note))
        }
        Ok(Err(why)) => (Vec::new(), format!("none, {why}")),
        Err(_) => (Vec::new(), "none, the read panicked".to_owned()),
    };
    Outline { entries, note: format!("pdf contents: {what}; {ms:.0} ms after the request{peak}") }
}

/// How long the read waits, once the job has ended, for the child's pipe to close and its process to be gone. Both
/// take milliseconds; pending I/O can hold a terminated process a little longer (`TerminateProcess` docs), and a pipe
/// another program inherited by chance closes only when that program exits (`sill::job::Job::spawn`).
const AFTER_END_PATIENCE: Duration = Duration::from_secs(2);

/// Opens `path` and runs the child on it, on the lowered token where it can (`rights`), and parses its answer. Every way
/// the child can fail (it won't start, it crashes or runs out of memory, it outlives `deadline`, it writes too much or
/// nonsense) is an error for the log. The whole read is
/// bounded: on every way out (the child exits, the deadline, the card's drop, too much output) the job is ended
/// first, so no descendant can keep the pipe open, and then the output and the exit wait `AFTER_END_PATIENCE` at most.
fn read(
    command: &ChildCommand,
    path: &Path,
    page_count: usize,
    deadline: Duration,
    stop: &Arc<Stop>,
) -> Result<wire::Answer, String> {
    // Opened here, so the child reads it through this handle and never opens a path itself (`super::child_main`), and
    // before the turn, so a share or cloud provider that stalls the open holds up only this read.
    let file = open_within(path, deadline)?;
    // Held until the child is gone or `AFTER_END_PATIENCE` has passed (`ended`, which logs a child that outlasts it).
    let Some(_turn) = super::line::LINE.wait_turn(&stop.stopped) else { return Err("not needed any more".into()) };
    // Every parse runs on the lowered token; without one there are no Contents (`apps/peep/docs/design.md`).
    let token = sill::low_rights::Token::new().map_err(|error| format!("couldn't make the reader's lowered token ({error})"))?;
    let mut start = Command::new(&command.exe);
    start.args(&command.args).arg(page_count.to_string());
    let how = Start { pipes: Pipes { stdout: true, stderr: false }, stdin: Some(&file), token: Some(&token) };
    // Created inside the job, so it never runs, or waits, outside it.
    let mut child = stop.job.spawn(&start, how).map_err(|error| format!("couldn't create the reader's process ({error})"))?;
    drop(file);
    if stop.stopped.load(Ordering::SeqCst) {
        stop.job.terminate();
    }
    let Some(stdout) = child.stdout.take() else {
        stop.job.terminate();
        let _ = ended(&child);
        return Err("the reader had no output pipe".into());
    };
    // The output is read while the child runs, or a long answer would fill the pipe and stall it. The thread owns the
    // pipe and is never joined: it ends when the pipe closes, and the read waits for it only so long. Accepted: a
    // program std's `Command` starts at the same moment may inherit the pipe (`Job::spawn`), and then this thread
    // waits until that program exits; the read itself is still bounded.
    let (send, output) = mpsc::sync_channel(1);
    let pipe_stop = Arc::clone(stop);
    let reading = std::thread::Builder::new().name("peep-pdf-outline-pipe".into()).spawn(move || {
        let mut output = Vec::new();
        let _ = stdout.take(wire::MAX_OUTPUT_BYTES as u64 + 1).read_to_end(&mut output);
        if output.len() > wire::MAX_OUTPUT_BYTES {
            pipe_stop.job.terminate();
        }
        // A read that gave up waiting dropped the receiver.
        let _ = send.send(output);
    });
    let in_time = reading.is_ok() && matches!(child.wait_for(deadline), Ok(Some(_)));
    stop.job.terminate();
    if let Err(error) = reading {
        return Err(format!("couldn't start the reader's pipe thread ({error})"));
    }
    let output = output.recv_timeout(AFTER_END_PATIENCE);
    let code = ended(&child);
    if stop.stopped.load(Ordering::SeqCst) {
        return Err("not needed any more".into());
    }
    if !in_time {
        return Err(format!("the reader took over {} s and was stopped", deadline.as_secs_f32()));
    }
    let Ok(output) = output else {
        return Err(format!("the reader's output stayed open {} s after it ended", AFTER_END_PATIENCE.as_secs()));
    };
    let Some(code) = code else { return Err("the reader didn't end after it was stopped".into()) };
    if code == sill::low_rights::STATUS_DLL_INIT_FAILED {
        // Before `main`: user32 couldn't open the window station or desktop at Low integrity (`sill::low_rights`).
        return Err(format!("the reader couldn't start on its lowered token (exit code {code:#x})"));
    }
    if code != 0 {
        // A crash, the memory limit (an allocation failure aborts), or output past the cap.
        return Err(format!("the reader ended without an answer (exit code {code:#x})"));
    }
    wire::parse(&output, page_count).map_err(|why| format!("the reader's answer was refused: {why}"))
}

/// Opens `path` for the child on a thread of its own, waiting `deadline` at most: an open on a share or a cloud file
/// can block for as long as the network or provider takes, and Windows can't be relied on to cancel it. A stalled
/// open's thread ends whenever the open does; each read starts at most one, and its file closes then.
fn open_within(path: &Path, deadline: Duration) -> Result<std::fs::File, String> {
    let (send, opened) = mpsc::sync_channel(1);
    let path = path.to_owned();
    std::thread::Builder::new()
        .name("peep-pdf-outline-open".into())
        .spawn(move || {
            // A read that gave up waiting dropped the receiver, and the file closes here.
            let _ = send.send(std::fs::File::open(path));
        })
        .map_err(|error| format!("couldn't start the file's open ({error})"))?;
    match opened.recv_timeout(deadline) {
        Ok(Ok(file)) => Ok(file),
        Ok(Err(error)) => Err(format!("couldn't open the file ({error})")),
        Err(_) => Err(format!("opening the file took over {} s", deadline.as_secs_f32())),
    }
}

/// Waits up to `AFTER_END_PATIENCE` for the child, whose job has ended, to be gone: its exit code, or None (logged,
/// since the card may no longer be listening) when pending I/O still holds it (`TerminateProcess` docs). The read's
/// turn in the line goes after this either way, so a stuck child can outlast its permit by no more than the wait.
fn ended(child: &Spawned) -> Option<u32> {
    let code = child.wait_for(AFTER_END_PATIENCE).ok().flatten();
    if code.is_none() {
        super::log(&format!(
            "pdf contents: reader {} still running {} s after its job ended; its turn in the line goes anyway",
            child.id(),
            AFTER_END_PATIENCE.as_secs()
        ));
    }
    code
}

/// Reads the outline of the PDF at `path` in a child started from `exe` (Peep's exe, which handles
/// `super::CHILD_COMMAND`), waiting for the answer on this thread: for tests and measurements. The entries, or why
/// there are none, with the log line either way.
pub fn read_in_child(exe: &Path, path: &Path, page_count: usize) -> (Vec<Entry>, String) {
    let command = ChildCommand { exe: exe.to_owned(), args: vec![super::CHILD_COMMAND.into()] };
    let stamp = Stamp::of_path(path).unwrap_or(Stamp { volume: 0, index: 0, len: 0, written: 0 });
    let reader = match Reader::start_with(command, path.to_owned(), page_count, stamp, deadline(stamp.len)) {
        Ok(reader) => reader,
        Err(why) => return (Vec::new(), why),
    };
    match reader.answer.recv() {
        Ok(outline) => (outline.entries, outline.note),
        Err(_) => (Vec::new(), "the read stopped without an answer".into()),
    }
}

#[cfg(test)]
mod tests;
