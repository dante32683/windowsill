//! A PDF's outline (its bookmarks; the card calls it Contents), read here because Windows.Data.Pdf has no outline
//! API. Only Peep shows it: Peep calls `enable` at startup, and Scout's and Stash's previews never start a read.
//!
//! Before Windows loads a PDF, its load worker asks `look` whether the file has an outline: the outline this process
//! remembers for it, or a presence check that reads a few kilobytes (`lazy.rs`, bounded and safe in this process),
//! so the card's button shows with the pages. The entries are read later, when the list first needs them
//! (`pdf/contents.rs`).
//!
//! The file is hostile (`apps/peep/AGENTS.md`). The entry read follows many objects, and for a file the lazy reader
//! can't follow it falls back to `lopdf`, which builds every object of a file before anything can weigh it, so a
//! crafted file could exhaust memory, overflow the stack, or parse for hours. That read therefore runs in a
//! child process: Peep's own front exe with the hidden `CHILD_COMMAND` (`child_main`), which writes the entries to
//! stdout in a small line format (`wire.rs`). The parent (`reader.rs`) keeps the child in a job object with a memory
//! limit that dies with the parent, kills it at a deadline or as soon as the card stops wanting the answer, and reads
//! its output on a thread, never the UI thread. A crash, a timeout, a kill, or output that doesn't parse means no
//! Contents for that file, logged once.
//!
//! The child is sandboxed too: the parent opens the file and hands the child that handle as its stdin, and starts it
//! on a lowered token (`sill::low_rights`: Low integrity, no privileges, no UIAccess), so a parser exploit can't drive
//! windows or write the user's files the way the uiAccess resident could. Reading through the parent's handle keeps
//! every file Peep opens readable, on any drive or share; only a cloud file not yet on disk keeps the resident's token
//! (`reader.rs`, `rights`).
//!
//! Inside the child, the walk (`walk.rs`) still stops at `MAX_ENTRIES` entries, `MAX_DEPTH` levels, and the first item
//! it sees twice.

mod lazy;
mod line;
mod reader;
mod walk;
mod wire;

pub(crate) use lazy::Presence;
pub use reader::read_in_child;
pub(crate) use reader::{Poll, Reader, remembered};
use std::{ffi::OsString, io::Write, path::PathBuf, sync::OnceLock};

/// The hidden subcommand of Peep's exe that reads one outline: `peep <CHILD_COMMAND> <page count> < file.pdf`, the
/// file as its stdin. Not in Peep's usage: only Peep starts it.
pub const CHILD_COMMAND: &str = "read-pdf-outline";

/// The most entries kept. Long textbooks have a few hundred to a couple of thousand.
pub(crate) const MAX_ENTRIES: usize = 4000;
/// The most levels kept; deeper entries are left out. Real outlines go four or five deep.
pub(crate) const MAX_DEPTH: usize = 16;
/// The longest title kept, in characters; a longer one ends in an ellipsis.
pub(crate) const MAX_TITLE_CHARS: usize = 200;

/// One kept entry: its title, its level (0 at the top), and the page it goes to (0-based).
#[derive(Clone, Debug, PartialEq)]
pub struct Entry {
    pub title: String,
    pub depth: u8,
    pub page: u32,
}

/// Which file was read: its volume's serial number and its index on that volume (together the file's identity), its
/// length, and its last-write time (a `FILETIME`). The parent takes it before Windows loads the pages and the child
/// from the handle it reads, so an outline from a file replaced in between, even by one of the same length and
/// last-write time, is never shown over the old pages.
///
/// A race remains: the stamp comes from the load worker's open of the path, and Windows and the outline reader's
/// parent (which hands the child its handle) each open the path again. A file swapped in after the load worker's open,
/// read by Windows, and swapped back before the reader's open passes. Closing it would take loading the pages from the parent's handle; it isn't worth that for a preview.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Stamp {
    pub volume: u32,
    pub index: u64,
    pub len: u64,
    pub written: u64,
}

impl Stamp {
    /// The stamp of the open `file`.
    pub fn of_file(file: &std::fs::File) -> std::io::Result<Stamp> {
        use std::os::windows::io::AsRawHandle;
        use windows::Win32::{
            Foundation::HANDLE,
            Storage::FileSystem::{BY_HANDLE_FILE_INFORMATION, GetFileInformationByHandle},
        };
        let mut info = BY_HANDLE_FILE_INFORMATION::default();
        // SAFETY: the handle is live for the call, which fills a local.
        unsafe { GetFileInformationByHandle(HANDLE(file.as_raw_handle()), &mut info) }.map_err(std::io::Error::other)?;
        let joined = |high: u32, low: u32| (u64::from(high) << 32) | u64::from(low);
        Ok(Stamp {
            volume: info.dwVolumeSerialNumber,
            index: joined(info.nFileIndexHigh, info.nFileIndexLow),
            len: joined(info.nFileSizeHigh, info.nFileSizeLow),
            written: joined(info.ftLastWriteTime.dwHighDateTime, info.ftLastWriteTime.dwLowDateTime),
        })
    }

    /// The stamp of the file at `path`, or None when it can't be read. The file is opened shared (std's default), so
    /// nobody writing, renaming, or deleting it is blocked.
    pub fn of_path(path: &std::path::Path) -> Option<Stamp> {
        Stamp::of_file(&std::fs::File::open(path).ok()?).ok()
    }
}

/// How the parent starts a child: the exe and the arguments before the file's.
#[derive(Clone)]
pub(crate) struct ChildCommand {
    pub exe: PathBuf,
    pub args: Vec<OsString>,
}

static CHILD: OnceLock<ChildCommand> = OnceLock::new();
/// The host's log, for what happens after the card stopped listening (`reader.rs`, a child that won't end).
static LOG: OnceLock<fn(&str)> = OnceLock::new();

/// Turns on PDF Contents for this process, with `exe` (Peep's front exe, which handles `CHILD_COMMAND`, as a full
/// path) as the reader and `log` as the host's log. Hosts that never call it show no Contents.
pub fn enable(exe: PathBuf, log: fn(&str)) {
    let _ = CHILD.set(ChildCommand { exe, args: vec![CHILD_COMMAND.into()] });
    let _ = LOG.set(log);
}

/// Writes `line` to the host's log, when `enable` gave one.
pub(crate) fn log(line: &str) {
    if let Some(log) = LOG.get() {
        log(line);
    }
}

pub(crate) fn child_command() -> Option<&'static ChildCommand> {
    CHILD.get()
}

/// What the PDF's load worker learned about its outline before the card shows (`look`).
pub(crate) struct Look {
    /// The file's stamp, which the outline read checks against.
    pub stamp: Stamp,
    pub known: Known,
    /// How long the look took, for the log.
    pub ms: f64,
    /// What the presence check read and decoded, for the log; empty when it didn't run.
    pub cost: String,
}

pub(crate) enum Known {
    /// Read earlier in this process (`remembered`): the entries, empty for a file without an outline.
    Remembered(Vec<Entry>),
    /// The presence check's answer (`lazy::presence`).
    Checked(Presence),
}

/// Looks at the PDF at `path` before Windows loads it, on the load worker: its stamp, and either the outline this
/// process remembers for it or whether its catalog has one, which reads a few kilobytes of the file in this process
/// (`lazy.rs` says why that is safe for a hostile file). None in a host without Contents, or when the file can't be
/// opened.
pub(crate) fn look(path: &std::path::Path) -> Option<Look> {
    child_command()?;
    let started = std::time::Instant::now();
    let file = std::fs::File::open(path).ok()?;
    let stamp = Stamp::of_file(&file).ok()?;
    let (known, cost) = match remembered(stamp) {
        Some(entries) => (Known::Remembered(entries), String::new()),
        None => {
            let (found, cost) = sill::supervise::catch_panic(|| lazy::presence_and_cost(&file, stamp.len))
                .unwrap_or_else(|_| (Presence::Unsure("the presence check panicked".into()), String::new()));
            (Known::Checked(found), cost)
        }
    };
    Some(Look { stamp, known, ms: started.elapsed().as_secs_f64() * 1000.0, cost })
}

/// The presence check on the PDF at `path`, in this process, with its time and cost: for tests and measurements
/// (`apps/peep/tests/pdf_outline.rs`, `measure`). Peep runs it through `look`.
pub fn check_presence(path: &std::path::Path) -> String {
    let started = std::time::Instant::now();
    let Ok(file) = std::fs::File::open(path) else { return "couldn't open the file".into() };
    let Ok(len) = file.metadata().map(|m| m.len()) else { return "couldn't size the file".into() };
    let (found, cost) = lazy::presence_and_cost(&file, len);
    format!("{found:?} in {:.2} ms, {cost}", started.elapsed().as_secs_f64() * 1000.0)
}

/// The child's side of `CHILD_COMMAND`: reads the outline of the file on its stdin, which Windows says has the page
/// count in `args`, and writes it to stdout (`wire.rs`). It never opens a path: on its lowered token it might not be
/// allowed to, and the parent's handle already has the access it needs. Returns the process's exit code: 0 once the
/// answer is written (a stdin that isn't a readable PDF gives an answer without entries), 2 for arguments it can't use.
pub fn child_main(mut args: impl Iterator<Item = OsString>) -> i32 {
    use std::os::windows::io::AsHandle;
    /// The exit code for a start without a page count.
    const BAD_ARGUMENTS: i32 = 2;
    let Some(page_count) = args.next().and_then(|n| n.to_str()?.parse::<usize>().ok()) else {
        return BAD_ARGUMENTS;
    };
    let started = std::time::Instant::now();
    // A copy of the stdin handle as a file of its own; a console or pipe there fails the read below, not here.
    let read = std::io::stdin()
        .as_handle()
        .try_clone_to_owned()
        .map_err(|error| walk::Skip(format!("couldn't take the file from stdin ({error})")))
        .and_then(|handle| walk::read_file(std::fs::File::from(handle), page_count));
    let ms = started.elapsed().as_secs_f64() * 1000.0;
    let answer = match read {
        Ok((stamp, entries, how)) => wire::Answer { stamp: Some(stamp), entries, note: format!("read in {ms:.0} ms, {how}") },
        Err(skip) => wire::Answer { stamp: None, entries: Vec::new(), note: skip.0 },
    };
    let mut out = std::io::BufWriter::new(std::io::stdout().lock());
    // A parent that stopped listening closed the pipe; there is nobody to tell.
    let _ = wire::write(&mut out, &answer).and_then(|()| out.flush());
    0
}
