//! Reading the listed files: a pager thread asks the source for pages, one ahead of the lister thread, which
//! drops binary names and queues the rest; a few reader threads open
//! each file and run ripgrep's searcher over it, and the calling thread hands each hit to the caller.
use super::files::{FileSource, Listed, has_binary_extension};
use anyhow::{Context, Result};
use grep_matcher::Matcher;
use grep_regex::{RegexMatcher, RegexMatcherBuilder};
use grep_searcher::{BinaryDetection, Searcher, SearcherBuilder, Sink, SinkMatch};
use std::{
    fs::File,
    io::{self, Read},
    sync::{
        Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc,
    },
    time::{Duration, Instant},
};

/// Files waiting between the lister and the readers. Small, so a cancelled search has little to drain and the
/// lister asks the index for the next page only when the readers are nearly through the last.
const QUEUE_DEPTH: usize = 256;
/// The most one reader's line buffer may hold. The searcher reads whole lines, so a file whose line is longer
/// than this fails to search and counts as `Stats::line_too_long` (minified bundles, data dumps). It is also
/// the bound on reader memory: `threads` buffers of at most this size.
const LINE_BUFFER_LIMIT: usize = 1 << 20;
/// The longest line text kept for a row; the popup shows one line.
const SNIPPET_BYTES: usize = 200;
/// Characters kept before the match when a row's line is cut to show it. The popup's line slot is about 90
/// characters wide at its small font, so this keeps the match in view with a phrase of context before it.
const CONTEXT_BEFORE_MATCH: usize = 30;
/// Marks text cut from the front of a row's line.
const CUT: &str = "…";
/// How often `search_with_progress` reports progress while no hit arrives: often enough for a status line that
/// counts up smoothly, rare enough that the popup redraws it at most ten times a second.
pub const PROGRESS_INTERVAL: Duration = Duration::from_millis(100);
/// Win32 `FILE_FLAG_SEQUENTIAL_SCAN`: the file is read front to back once.
#[cfg(windows)]
const FILE_FLAG_SEQUENTIAL_SCAN: u32 = 0x0800_0000;
/// Win32 file attributes of a cloud placeholder whose data is not on this disk (OneDrive's online-only
/// files, Phone Link's `CrossDevice` view of a phone's storage): `FILE_ATTRIBUTE_OFFLINE`,
/// `FILE_ATTRIBUTE_RECALL_ON_OPEN`, `FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS`. Reading one downloads it, so they
/// are skipped, and before they are opened: opening one goes through its cloud provider, and Phone Link's
/// blocked `CreateFileW` for good on a desktop PC (2026-11-14, every reader thread stuck in `scout grep`).
#[cfg(windows)]
const NOT_ON_DISK_ATTRIBUTES: u32 = 0x1000 | 0x4_0000 | 0x40_0000;

#[derive(Clone, Debug)]
pub struct Options {
    /// Larger files are not read.
    pub max_file_bytes: u64,
    /// Reader threads.
    pub threads: usize,
    /// Stop after this many files have matched.
    pub max_files: usize,
    /// Open files whose extension is in `BINARY_EXTENSIONS` too (for measuring what the list saves).
    pub open_binary_extensions: bool,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            max_file_bytes: super::DEFAULT_MAX_FILE_BYTES,
            threads: super::default_threads(),
            max_files: super::DEFAULT_MAX_FILES,
            open_binary_extensions: false,
        }
    }
}

/// A file with a matching line: the first one in the file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Hit {
    pub path: String,
    pub modified: Option<i64>,
    /// 1-based.
    pub line_number: u64,
    /// The line, trimmed, and cut to at most `SNIPPET_BYTES` around the match (`snippet`).
    pub line: String,
    /// Where the match is in `line`: a byte range on character boundaries. None if it couldn't be found again.
    pub found: Option<(usize, usize)>,
}

/// How far a running search has got, for the status slot ("Searching 12,400 of 28,340 files").
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Progress {
    /// Files finished with: dropped by name, skipped, or read.
    pub handled: u64,
    /// Files the source holds in all, once its first page has said (0 until then).
    pub total: u64,
}

/// What a search did, for the status slot and for measuring.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize)]
pub struct Stats {
    /// Files the source listed, and the pages they came in.
    pub listed: u64,
    pub pages: u64,
    /// Dropped by extension, never opened.
    pub binary_extension: u64,
    /// Opened (each open is one antivirus scan).
    pub opened: u64,
    /// Couldn't be opened or read: gone, locked, or no access.
    pub unreadable: u64,
    /// Cloud placeholders whose data isn't on disk, never opened.
    pub not_on_disk: u64,
    /// Over `Options::max_file_bytes`.
    pub too_large: u64,
    /// Held a NUL byte: binary, dropped at the first one.
    pub binary_content: u64,
    /// Held a line over the reader's buffer limit.
    pub line_too_long: u64,
    /// Read as text, to the end or to the first match.
    pub searched: u64,
    pub bytes_read: u64,
    /// Files with a match.
    pub matched: u64,
    /// Stopped early: `max_files` reached or the caller cancelled.
    pub stopped_early: bool,
    /// Milliseconds spent waiting on the source for pages.
    pub list_ms: u64,
}

#[derive(Default)]
struct Counters {
    listed: AtomicU64,
    pages: AtomicU64,
    binary_extension: AtomicU64,
    opened: AtomicU64,
    unreadable: AtomicU64,
    not_on_disk: AtomicU64,
    too_large: AtomicU64,
    binary_content: AtomicU64,
    line_too_long: AtomicU64,
    searched: AtomicU64,
    bytes_read: AtomicU64,
    list_micros: AtomicU64,
    /// Every file once, whatever happened to it (`Progress::handled`).
    handled: AtomicU64,
    /// The source's total, copied after each page (`Progress::total`).
    total: AtomicU64,
}

fn bump(counter: &AtomicU64) {
    counter.fetch_add(1, Ordering::Relaxed);
}

/// The matcher for literal `pattern`: case-insensitive unless the text has an uppercase letter (ripgrep's
/// smart case), matched a line at a time.
pub fn matcher(pattern: &str) -> Result<RegexMatcher> {
    RegexMatcherBuilder::new()
        .fixed_strings(true)
        .case_smart(true)
        .line_terminator(Some(b'\n'))
        .build(pattern)
        .context("the text can't be searched for")
}

/// Search every file `source` lists for `pattern`, calling `on_hit` on this thread for each file that
/// matches, in the order the readers finish (close to the source's order). Returns when the list is done,
/// `options.max_files` files have matched, or `cancel` is set (which this also sets when it stops early, so
/// a caller's flag reads true afterwards).
pub fn search(
    source: &mut dyn FileSource,
    pattern: &str,
    options: &Options,
    cancel: &AtomicBool,
    on_hit: &mut dyn FnMut(Hit),
) -> Result<Stats> {
    search_with_progress(source, pattern, options, cancel, on_hit, &mut |_| {})
}

/// `search`, also calling `on_progress` on this thread about every `PROGRESS_INTERVAL` while it runs.
pub fn search_with_progress(
    source: &mut dyn FileSource,
    pattern: &str,
    options: &Options,
    cancel: &AtomicBool,
    on_hit: &mut dyn FnMut(Hit),
    on_progress: &mut dyn FnMut(Progress),
) -> Result<Stats> {
    let matcher = matcher(pattern)?;
    let counters = Counters::default();
    let (file_tx, file_rx) = mpsc::sync_channel::<Listed>(QUEUE_DEPTH);
    let file_rx = Mutex::new(file_rx);
    let (hit_tx, hit_rx) = mpsc::channel::<Hit>();
    let mut matched = 0u64;
    let listing = std::thread::scope(|scope| {
        for _ in 0..options.threads.max(1) {
            let hit_tx = hit_tx.clone();
            let matcher = matcher.clone();
            let (file_rx, counters) = (&file_rx, &counters);
            scope.spawn(move || read_files(file_rx, &matcher, options, cancel, counters, &hit_tx));
        }
        drop(hit_tx);
        let counters = &counters;
        // A rendezvous channel: the pager fetches the next page while the lister queues the current one, then
        // waits with it in hand, so the readers never idle for a page and at most two pages are held.
        let (page_tx, page_rx) = mpsc::sync_channel::<Result<Vec<Listed>>>(0);
        scope.spawn(move || fetch_pages(source, &page_tx, cancel, counters));
        let lister = scope.spawn(move || list_files(page_rx, file_tx, options, cancel, counters));
        let mut reported = Instant::now();
        loop {
            match hit_rx.recv_timeout(PROGRESS_INTERVAL) {
                Ok(hit) if !cancel.load(Ordering::Relaxed) => {
                    matched += 1;
                    on_hit(hit);
                    if matched >= options.max_files as u64 {
                        cancel.store(true, Ordering::Relaxed);
                    }
                }
                // Cancelled: the readers are draining; their last hits are dropped.
                Ok(_) | Err(mpsc::RecvTimeoutError::Timeout) => {}
                // Every reader has finished.
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }
            if reported.elapsed() >= PROGRESS_INTERVAL {
                reported = Instant::now();
                on_progress(Progress {
                    handled: counters.handled.load(Ordering::Relaxed),
                    total: counters.total.load(Ordering::Relaxed),
                });
            }
        }
        lister
            .join()
            .unwrap_or_else(|_| Err(anyhow::anyhow!("the file lister panicked")))
    });
    listing?;
    let read = |counter: &AtomicU64| counter.load(Ordering::Relaxed);
    Ok(Stats {
        listed: read(&counters.listed),
        pages: read(&counters.pages),
        binary_extension: read(&counters.binary_extension),
        opened: read(&counters.opened),
        unreadable: read(&counters.unreadable),
        not_on_disk: read(&counters.not_on_disk),
        too_large: read(&counters.too_large),
        binary_content: read(&counters.binary_content),
        line_too_long: read(&counters.line_too_long),
        searched: read(&counters.searched),
        bytes_read: read(&counters.bytes_read),
        matched,
        stopped_early: cancel.load(Ordering::Relaxed),
        list_ms: read(&counters.list_micros) / 1000,
    })
}

/// The pager thread: the source's pages into `pages`, until the list ends, the source fails (the error goes to
/// the lister), the lister is gone, or `cancel` is set.
fn fetch_pages(
    source: &mut dyn FileSource,
    pages: &mpsc::SyncSender<Result<Vec<Listed>>>,
    cancel: &AtomicBool,
    counters: &Counters,
) {
    while !cancel.load(Ordering::Relaxed) {
        let asked = Instant::now();
        let page = source.next_page();
        counters
            .list_micros
            .fetch_add(asked.elapsed().as_micros() as u64, Ordering::Relaxed);
        if let Some(total) = source.total() {
            counters.total.store(total, Ordering::Relaxed);
        }
        let last = !matches!(page, Ok(Some(_)));
        let sent = match page.transpose() {
            Some(page) => pages.send(page).is_ok(),
            None => false,
        };
        if last || !sent {
            return;
        }
        bump(&counters.pages);
    }
}

/// The lister thread: each page's files into the queue, minus binary names, until the pages end or `cancel` is
/// set. Dropping `queue` on return is what ends the readers.
fn list_files(
    pages: mpsc::Receiver<Result<Vec<Listed>>>,
    queue: mpsc::SyncSender<Listed>,
    options: &Options,
    cancel: &AtomicBool,
    counters: &Counters,
) -> Result<()> {
    for page in pages {
        for file in page? {
            bump(&counters.listed);
            if !options.open_binary_extensions && has_binary_extension(&file.path) {
                bump(&counters.binary_extension);
                bump(&counters.handled);
                continue;
            }
            // The readers keep taking files after a cancel (and drop them), so this never blocks for long.
            if cancel.load(Ordering::Relaxed) || queue.send(file).is_err() {
                return Ok(());
            }
        }
    }
    Ok(())
}

/// A reader thread: take files until the queue closes. After a cancel it keeps taking and drops them, so the
/// lister is never left blocked on a full queue.
fn read_files(
    queue: &Mutex<mpsc::Receiver<Listed>>,
    matcher: &RegexMatcher,
    options: &Options,
    cancel: &AtomicBool,
    counters: &Counters,
    hits: &mpsc::Sender<Hit>,
) {
    let mut searcher = SearcherBuilder::new()
        .binary_detection(BinaryDetection::quit(0))
        .line_number(true)
        .heap_limit(Some(LINE_BUFFER_LIMIT))
        .build();
    loop {
        let next = queue.lock().unwrap_or_else(|e| e.into_inner()).recv();
        let Ok(file) = next else {
            return;
        };
        if cancel.load(Ordering::Relaxed) {
            continue;
        }
        let found = read_file(
            &file.path,
            matcher,
            &mut searcher,
            options,
            cancel,
            counters,
        );
        bump(&counters.handled);
        if let Some((line_number, Snippet { line, found })) = found {
            let hit = Hit {
                path: file.path,
                modified: file.modified,
                line_number,
                line,
                found,
            };
            if hits.send(hit).is_err() {
                return;
            }
        }
    }
}

/// Whether `path` is a cloud placeholder whose data isn't on disk, read from its attributes without opening it:
/// `GetFileAttributesW` answers from the file system's own record and never calls the cloud provider. False
/// when the attributes can't be read; the open that follows then says what's wrong.
#[cfg(windows)]
fn not_on_disk(path: &str) -> bool {
    use windows::{
        Win32::Storage::FileSystem::{GetFileAttributesW, INVALID_FILE_ATTRIBUTES},
        core::PCWSTR,
    };
    let wide: Vec<u16> = crate::names::to_utf16(path)
        .into_iter()
        .chain(Some(0))
        .collect();
    // SAFETY: `wide` is NUL-terminated and outlives the call.
    let attributes = unsafe { GetFileAttributesW(PCWSTR(wide.as_ptr())) };
    attributes != INVALID_FILE_ATTRIBUTES && attributes & NOT_ON_DISK_ATTRIBUTES != 0
}

#[cfg(not(windows))]
fn not_on_disk(_path: &str) -> bool {
    false
}

/// Whether the opened file is small enough to read.
fn small_enough(file: &File, max_bytes: u64) -> io::Result<bool> {
    Ok(file.metadata()?.len() <= max_bytes)
}

fn open(path: &str) -> io::Result<File> {
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        options.custom_flags(FILE_FLAG_SEQUENTIAL_SCAN);
    }
    options.open(crate::names::to_os(path))
}

/// Search one file; its first matching line, if any. Every outcome lands in one counter.
fn read_file(
    path: &str,
    matcher: &RegexMatcher,
    searcher: &mut Searcher,
    options: &Options,
    cancel: &AtomicBool,
    counters: &Counters,
) -> Option<(u64, Snippet)> {
    if not_on_disk(path) {
        bump(&counters.not_on_disk);
        return None;
    }
    let Ok(file) = open(path) else {
        bump(&counters.unreadable);
        return None;
    };
    bump(&counters.opened);
    match small_enough(&file, options.max_file_bytes) {
        Ok(true) => {}
        Ok(false) => {
            bump(&counters.too_large);
            return None;
        }
        Err(_) => {
            bump(&counters.unreadable);
            return None;
        }
    }
    let reader = Counted {
        file,
        bytes: &counters.bytes_read,
        cancel,
    };
    let mut sink = FirstMatch {
        matcher,
        line: None,
        binary: false,
    };
    match searcher.search_reader(matcher, reader, &mut sink) {
        Ok(()) if sink.binary => bump(&counters.binary_content),
        Ok(()) => bump(&counters.searched),
        // The searcher reports a line over its heap limit as an allocation failure.
        Err(error) if error.kind() == io::ErrorKind::Other => bump(&counters.line_too_long),
        Err(_) => bump(&counters.unreadable),
    }
    sink.line
}

/// The file as the searcher reads it: counts the bytes, and reads as ended once the search is cancelled so a
/// reader leaves a large file at its next buffer.
struct Counted<'a> {
    file: File,
    bytes: &'a AtomicU64,
    cancel: &'a AtomicBool,
}

impl Read for Counted<'_> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        if self.cancel.load(Ordering::Relaxed) {
            return Ok(0);
        }
        let n = self.file.read(buffer)?;
        self.bytes.fetch_add(n as u64, Ordering::Relaxed);
        Ok(n)
    }
}

/// Keeps a file's first matching line and stops the search there; notes when the searcher found a NUL.
struct FirstMatch<'a> {
    matcher: &'a RegexMatcher,
    line: Option<(u64, Snippet)>,
    binary: bool,
}

impl Sink for FirstMatch<'_> {
    type Error = io::Error;

    fn matched(&mut self, _searcher: &Searcher, found: &SinkMatch<'_>) -> io::Result<bool> {
        let line = snippet(found.bytes(), self.matcher);
        self.line = Some((found.line_number().unwrap_or(0), line));
        Ok(false)
    }

    fn binary_data(&mut self, _searcher: &Searcher, _offset: u64) -> io::Result<bool> {
        self.binary = true;
        Ok(false)
    }
}

/// A matched line as row text, and where the match is in it.
#[derive(Debug, PartialEq, Eq)]
struct Snippet {
    line: String,
    found: Option<(usize, usize)>,
}

/// A matched line as row text: lossy UTF-8, trimmed, and cut on character boundaries to at most `SNIPPET_BYTES`
/// (plus the `CUT` mark), starting `CONTEXT_BEFORE_MATCH` characters before the match so a match far into a long
/// line is still in the text. The match is found again in the trimmed text with the search's own matcher, so its
/// range follows the search's case rules exactly.
fn snippet(line: &[u8], matcher: &RegexMatcher) -> Snippet {
    let text = String::from_utf8_lossy(line);
    let text = text.trim();
    let found = matcher
        .find(text.as_bytes())
        .ok()
        .flatten()
        .map(|m| (m.start(), m.end()));
    let from = match found {
        Some((start, _)) => text[..start]
            .char_indices()
            .rev()
            .take(CONTEXT_BEFORE_MATCH)
            .last()
            .map_or(start, |(index, _)| index),
        None => 0,
    };
    let mut end = text.len().min(from + SNIPPET_BYTES);
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    let mark = if from > 0 { CUT } else { "" };
    let shift = |offset: usize| offset - from + mark.len();
    Snippet {
        line: format!("{mark}{}", &text[from..end]),
        found: found
            .filter(|&(start, _)| start < end)
            .map(|(start, stop)| (shift(start), shift(stop.min(end)))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::content::files::Fixed;
    use std::{path::Path, sync::Arc};

    fn write(folder: &Path, name: &str, bytes: &[u8]) -> String {
        let path = folder.join(name);
        std::fs::write(&path, bytes).unwrap();
        path.to_str().unwrap().to_owned()
    }

    fn run(paths: Vec<String>, pattern: &str, options: &Options) -> (Vec<Hit>, Stats) {
        let mut hits = Vec::new();
        let cancel = AtomicBool::new(false);
        let mut source = Fixed::new(paths, 3);
        let stats = search(&mut source, pattern, options, &cancel, &mut |hit| {
            hits.push(hit)
        })
        .unwrap();
        hits.sort_by(|a, b| a.path.cmp(&b.path));
        (hits, stats)
    }

    fn utf16le_with_bom(text: &str) -> Vec<u8> {
        let mut bytes = vec![0xFF, 0xFE];
        bytes.extend(text.encode_utf16().flat_map(u16::to_le_bytes));
        bytes
    }

    #[test]
    fn each_kind_of_file_lands_in_its_counter_and_text_files_report_their_first_line() {
        let folder = tempfile::tempdir().unwrap();
        let dir = folder.path();
        let paths = vec![
            write(
                dir,
                "a.txt",
                b"first\n  the Needle is here  \nneedle again\n",
            ),
            write(dir, "b.md", b"nothing to see\n"),
            write(
                dir,
                "c.log",
                &utf16le_with_bom("line one\r\nutf-16 needle\r\n"),
            ),
            write(dir, "d.bin2", b"needle before\n\0\0\0 a NUL, then needle\n"),
            write(dir, "e.dat2", b"\0\0\0\0binary from the start needle\n"),
            write(dir, "f.png", b"needle in a file the name rules out\n"),
            write(dir, "g.txt", &vec![b'x'; 5000]),
            dir.join("missing.txt").to_str().unwrap().to_owned(),
        ];
        let options = Options {
            max_file_bytes: 4096,
            threads: 2,
            ..Options::default()
        };
        let (hits, stats) = run(paths, "needle", &options);
        let found: Vec<_> = hits
            .iter()
            .map(|h| {
                let name = h.path.rsplit('\\').next().unwrap();
                (name, h.line_number, h.line.as_str())
            })
            .collect();
        assert_eq!(
            found,
            [
                ("a.txt", 2, "the Needle is here"),
                ("c.log", 2, "utf-16 needle"),
            ]
        );
        assert_eq!(
            (stats.listed, stats.binary_extension, stats.opened),
            (8, 1, 6)
        );
        assert_eq!(
            (stats.unreadable, stats.too_large, stats.binary_content),
            (1, 1, 2)
        );
        // d.bin2 has a match on its first line and a NUL after it: the searcher checks each buffer for a NUL
        // before it searches the buffer's lines, so a small file with a NUL anywhere is binary.
        assert_eq!((stats.searched, stats.matched), (3, 2));
        assert!(!stats.stopped_early && stats.pages == 3);
    }

    /// A placeholder is passed over by its attributes before any open: opening one can block for good
    /// (Phone Link's, `NOT_ON_DISK_ATTRIBUTES`). `FILE_ATTRIBUTE_OFFLINE` stands in for a real placeholder;
    /// NTFS lets anyone set it on a plain file.
    #[cfg(windows)]
    #[test]
    fn a_file_whose_data_is_not_on_disk_is_never_opened() {
        use windows::{
            Win32::Storage::FileSystem::{FILE_ATTRIBUTE_OFFLINE, SetFileAttributesW},
            core::PCWSTR,
        };
        let folder = tempfile::tempdir().unwrap();
        let offline = write(folder.path(), "offline.txt", b"needle\n");
        let local = write(folder.path(), "local.txt", b"needle\n");
        let wide: Vec<u16> = offline.encode_utf16().chain(Some(0)).collect();
        // SAFETY: `wide` is NUL-terminated and outlives the call.
        unsafe { SetFileAttributesW(PCWSTR(wide.as_ptr()), FILE_ATTRIBUTE_OFFLINE) }.unwrap();
        let (hits, stats) = run(vec![offline, local.clone()], "needle", &Options::default());
        assert_eq!(hits.iter().map(|h| &h.path).collect::<Vec<_>>(), [&local]);
        assert_eq!((stats.not_on_disk, stats.opened), (1, 1));
    }

    #[test]
    fn smart_case_matches_any_case_until_the_text_has_a_capital() {
        let folder = tempfile::tempdir().unwrap();
        let paths = vec![
            write(folder.path(), "lower.txt", b"idle release\n"),
            write(folder.path(), "upper.txt", b"Idle Release\n"),
        ];
        let options = Options::default();
        assert_eq!(run(paths.clone(), "idle release", &options).0.len(), 2);
        let (hits, _) = run(paths, "Idle Release", &options);
        assert_eq!(hits.len(), 1);
        assert!(hits[0].path.ends_with("upper.txt"));
        // The text is literal: regex characters match themselves.
        let dots = vec![write(folder.path(), "dots.txt", b"a.b\naxb\n")];
        let (hits, _) = run(dots, "a.b", &options);
        assert_eq!((hits.len(), hits[0].line_number), (1, 1));
    }

    #[test]
    fn the_search_stops_at_max_files_and_when_cancelled_before_it_starts() {
        let folder = tempfile::tempdir().unwrap();
        let paths: Vec<String> = (0..40)
            .map(|i| write(folder.path(), &format!("f{i}.txt"), b"needle\n"))
            .collect();
        let options = Options {
            max_files: 5,
            threads: 2,
            ..Options::default()
        };
        let (hits, stats) = run(paths.clone(), "needle", &options);
        assert_eq!((hits.len(), stats.matched), (5, 5));
        assert!(stats.stopped_early);

        let cancel = AtomicBool::new(true);
        let mut source = Fixed::new(paths, 3);
        let mut count = 0;
        let stats = search(
            &mut source,
            "needle",
            &Options::default(),
            &cancel,
            &mut |_| count += 1,
        )
        .unwrap();
        assert_eq!((count, stats.opened, stats.pages), (0, 0, 0));
    }

    /// A source whose second page waits for `release`, so the search has nothing to hand over and reports
    /// progress while the first page's files are done.
    struct LatePages(Fixed, usize, Arc<AtomicBool>);

    impl FileSource for LatePages {
        fn next_page(&mut self) -> Result<Option<Vec<Listed>>> {
            self.1 += 1;
            if self.1 == 2 {
                let waited = Instant::now();
                while !self.2.load(Ordering::Acquire) {
                    assert!(
                        waited.elapsed() < crate::UNHURRIED,
                        "no progress report released the second page"
                    );
                    std::thread::sleep(Duration::from_millis(5));
                }
            }
            self.0.next_page()
        }

        fn total(&self) -> Option<u64> {
            self.0.total()
        }
    }

    #[test]
    fn progress_counts_handled_files_against_the_sources_total() {
        let folder = tempfile::tempdir().unwrap();
        let paths: Vec<String> = (0..4)
            .map(|i| write(folder.path(), &format!("f{i}.txt"), b"nothing\n"))
            .chain(Some(write(folder.path(), "skip.png", b"")))
            .collect();
        let release = Arc::new(AtomicBool::new(false));
        let mut source = LatePages(Fixed::new(paths, 2), 0, release.clone());
        let mut reports = Vec::new();
        let stats = search_with_progress(
            &mut source,
            "needle",
            &Options::default(),
            &AtomicBool::new(false),
            &mut |_| {},
            &mut |progress| {
                // The second page is held back, so the first page's two files are all that can be done, and the
                // pager stored the total before it sent that page: the first report to reach them must say both.
                // Reports after the release may count the second page's files too.
                if progress.handled >= 2 && !release.load(Ordering::Acquire) {
                    assert_eq!(
                        progress,
                        Progress {
                            handled: 2,
                            total: 5
                        }
                    );
                    release.store(true, Ordering::Release);
                }
                reports.push(progress);
            },
        )
        .unwrap();
        assert_eq!(stats.listed, 5);
        assert!(!reports.is_empty());
        // A report before the pager has stored the total reads 0 ("not known yet": the status line then says
        // "Searching files"), which a loaded machine can produce for the first one; once known it is 5 and stays.
        assert!(
            reports
                .iter()
                .all(|p| (p.total == 0 || p.total == 5) && p.handled <= 5)
        );
        let first_known = reports
            .iter()
            .position(|p| p.total == 5)
            .expect("a report with the total");
        assert!(reports[first_known..].iter().all(|p| p.total == 5));
        // While the late page was out, the first page's two files were done.
        assert!(reports.iter().any(|p| p.handled >= 2 && p.total == 5));
    }

    #[test]
    fn a_line_over_the_buffer_limit_is_counted_and_a_snippet_is_cut_on_a_character() {
        let folder = tempfile::tempdir().unwrap();
        let mut long = vec![b'x'; LINE_BUFFER_LIMIT * 2];
        long.extend_from_slice(b" needle\n");
        let paths = vec![write(folder.path(), "min.js", &long)];
        let (hits, stats) = run(paths, "needle", &Options::default());
        assert!(hits.is_empty());
        assert_eq!((stats.line_too_long, stats.searched), (1, 0));

        let line = format!("needle {}", "é".repeat(SNIPPET_BYTES));
        let cut = snippet(line.as_bytes(), &matcher("needle").unwrap());
        assert!(cut.line.len() <= SNIPPET_BYTES && cut.line.starts_with("needle é"));
        assert_eq!(cut.found, Some((0, 6)));
    }

    #[test]
    fn a_far_match_is_kept_in_the_snippet_with_context_and_its_range() {
        let far = format!("  {}Needle at the end  ", "x".repeat(300));
        let cut = snippet(far.as_bytes(), &matcher("needle").unwrap());
        assert!(cut.line.starts_with(CUT));
        assert!(cut.line.len() <= SNIPPET_BYTES + CUT.len());
        let (start, end) = cut.found.unwrap();
        assert_eq!(&cut.line[start..end], "Needle");
        assert_eq!(
            cut.line[CUT.len()..start].chars().count(),
            CONTEXT_BEFORE_MATCH
        );
        // Smart case: a capital in the text makes the search exact, and the range follows it.
        let exact = snippet(b"needle and Needle", &matcher("Needle").unwrap());
        assert_eq!(exact.found, Some((11, 17)));
        // Multi-byte characters before the match: the range is in bytes, on character boundaries.
        let wide = snippet("éé needle".as_bytes(), &matcher("needle").unwrap());
        assert_eq!(wide.found, Some((5, 11)));
    }
}
