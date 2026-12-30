//! 7z and RAR member lists from Windows' own `tar.exe` (bsdtar over libarchive), run as a separate process so a
//! hostile archive can crash or bloat only that process. Only its `-tv` text is read; nothing is extracted. It starts
//! inside a job (`sill::job::Job::spawn`) that ends it with Peep, and inherits only its stdin, stdout, and the null
//! device, never a handle another of Peep's children is being handed at that moment (the PDF outline reader's file
//! and pipe).

use super::listing::{DAMAGED, LIMITED, Listing, date};
use sill::job::{Pipes, Spawned, Start};
use std::{
    ffi::OsString,
    fs::File,
    io::{BufRead, BufReader, Read},
    os::windows::ffi::OsStringExt,
    path::{Path, PathBuf},
    process::Command,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver, RecvTimeoutError, SyncSender},
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use windows::Win32::{
    Globalization::{CP_ACP, MULTI_BYTE_TO_WIDE_CHAR_FLAGS, MultiByteToWideChar},
    System::SystemInformation::GetSystemDirectoryW,
};

/// How long tar.exe may run before it is killed (the brief's figure; the Folder viewer uses the same three seconds).
const TOOL_TIME: Duration = Duration::from_secs(3);
/// Listing text read from tar.exe, in bytes. About 100 bytes per line, so this outlasts the 20,000-entry cap.
const MAX_OUTPUT: u64 = 8 * 1024 * 1024;
/// How often the supervisor looks at the cancel flag and the clock while tar.exe is quiet.
const TICK: Duration = Duration::from_millis(20);
/// Lines the reader thread may queue ahead of the parser.
const LINE_QUEUE: usize = 1024;
/// `MAX_PATH` UTF-16 units; the system directory is far shorter (`C:\Windows\System32`).
const SYSTEM_DIRECTORY_UNITS: usize = 260;
/// `drwxr-xr-x`: libarchive's `strmode` gives ten characters, then an optional `+` or `@` for ACLs or attributes.
const MODE_LEN: usize = 10;
/// Fields scanned for the date: mode, link count, owner, group, size, three date fields, and room for spaced names.
const MAX_PREFIX_FIELDS: usize = 12;
/// Clock-skew allowance for a time-form date: bsdtar prints local time, `Today` is UTC. One month in `month * 100 + day`.
const FUTURE_SLACK: i64 = 100;
const MONTHS: [&str; 12] = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];

/// Whether the archive viewer lists this file through tar.exe instead of in-process.
pub(super) fn handles(path: &Path) -> bool {
    let extension = path.extension().map(|e| e.to_string_lossy().to_lowercase()).unwrap_or_default();
    matches!(extension.as_str(), "7z" | "rar")
}

pub(super) enum Outcome {
    /// Rows were read; the listing may carry a partial notice.
    Listing(Listing),
    /// No rows at all: encrypted headers, not an archive, or no tar.exe. The caller shows the plain icon card.
    Nothing,
}

pub(super) enum Poll {
    Running,
    Done(Outcome),
}

/// One tar.exe run on a worker thread. Dropping it kills the process.
pub(super) struct Job {
    receiver: Receiver<Outcome>,
    cancel: Arc<AtomicBool>,
}

impl Job {
    /// None when tar.exe can't be found or started, which the caller treats like an unreadable archive.
    pub fn start(path: &Path) -> Option<Self> {
        // tar.exe reads its arguments in the ANSI code page, so a path with other characters reaches it as `?`.
        // It gets the file we opened as its stdin instead (`-f -`); libarchive seeks a redirected file handle,
        // which 7z needs. This also makes tar.exe read exactly the file Peep opened.
        let file = File::open(path).ok()?;
        let mut command = Command::new(system_tar()?);
        command.arg("-tvf").arg("-");
        // The guard kills the process if the thread below can't start.
        let running = Running::start(&command, &file)?;
        let (sender, receiver) = mpsc::channel();
        let cancel = Arc::new(AtomicBool::new(false));
        let worker_cancel = cancel.clone();
        let today = Today::now();
        std::thread::Builder::new()
            .name("peep-archive-tool".into())
            .spawn(move || {
                let outcome = supervise(running, &worker_cancel, TOOL_TIME, today);
                if !worker_cancel.load(Ordering::Relaxed) {
                    let _ = sender.send(outcome);
                }
            })
            .ok()?;
        Some(Self { receiver, cancel })
    }

    /// Waits up to `wait` for the result. A worker that died without one counts as `Nothing`.
    pub fn poll(&self, wait: Duration) -> Poll {
        match self.receiver.recv_timeout(wait) {
            Ok(outcome) => Poll::Done(outcome),
            Err(RecvTimeoutError::Timeout) => Poll::Running,
            Err(RecvTimeoutError::Disconnected) => Poll::Done(Outcome::Nothing),
        }
    }
}

impl Drop for Job {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
    }
}

/// The child in its own job, which ends it on every exit path, including a thread that never started.
struct Running {
    job: sill::job::Job,
    child: Spawned,
}

/// How long dropping a `Running` waits for the ended child to be gone (`TerminateProcess` docs: pending I/O can hold it
/// a little); the job's handle closes either way, so nothing outlives it.
const END_PATIENCE: Duration = Duration::from_secs(2);

impl Running {
    /// Starts `command` with `stdin` as its stdin and its stdout piped. Nothing on stderr is used (the exit code says
    /// whether the listing is whole), so it is the null device, which can't fill and block.
    fn start(command: &Command, stdin: &File) -> Option<Running> {
        let job = sill::job::Job::new(None).ok()?;
        let start = Start { pipes: Pipes { stdout: true, stderr: false }, stdin: Some(stdin), token: None };
        let child = job.spawn(command, start).ok()?;
        Some(Running { job, child })
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        self.job.terminate();
        let _ = self.child.wait_for(END_PATIENCE);
    }
}

/// `%SystemRoot%\System32\tar.exe`, resolved from the system directory and never from PATH.
fn system_tar() -> Option<PathBuf> {
    let mut buffer = [0u16; SYSTEM_DIRECTORY_UNITS];
    // SAFETY: the buffer is valid for its whole length and the call writes at most that many units.
    let length = unsafe { GetSystemDirectoryW(Some(&mut buffer)) } as usize;
    if length == 0 || length >= buffer.len() {
        return None;
    }
    Some(PathBuf::from(OsString::from_wide(&buffer[..length])).join("tar.exe"))
}

/// Reads the lines on a helper thread, so the clock and cancel flag stay live while tar.exe is silent, then
/// parses them under the entry, byte, and time caps. Returns once tar.exe is done or has been told to stop.
fn supervise(mut running: Running, cancel: &AtomicBool, limit: Duration, today: Today) -> Outcome {
    let started = Instant::now();
    let Some(stdout) = running.child.stdout.take() else { return Outcome::Nothing };
    let (sender, lines) = mpsc::sync_channel(LINE_QUEUE);
    if std::thread::Builder::new().name("peep-archive-lines".into()).spawn(move || read_lines(stdout, &sender)).is_err() {
        return Outcome::Nothing;
    }
    let mut collector = Collector::new(today);
    let mut finished = false;
    loop {
        if cancel.load(Ordering::Relaxed) {
            return Outcome::Nothing;
        }
        if started.elapsed() >= limit {
            collector.limit();
            break;
        }
        match lines.recv_timeout(TICK) {
            Ok(line) => {
                if !collector.feed(&line) {
                    break;
                }
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => {
                finished = true;
                break;
            }
        }
    }
    // A closed pipe means tar.exe is exiting; the exit code tells whether it read the whole archive.
    let clean = finished && exited_cleanly(&running.child, cancel, started, limit);
    collector.finish(clean)
}

/// Feeds `lines` until the cap-limited stream ends or the supervisor stops listening.
fn read_lines(stdout: File, lines: &SyncSender<Vec<u8>>) {
    // One byte past the cap, so the collector can tell "exactly the cap" from "more than the cap".
    let mut reader = BufReader::new(stdout.take(MAX_OUTPUT + 1));
    loop {
        let mut line = Vec::new();
        match reader.read_until(b'\n', &mut line) {
            Ok(0) | Err(_) => return,
            Ok(_) => {
                if lines.send(line).is_err() {
                    return;
                }
            }
        }
    }
}

fn exited_cleanly(child: &Spawned, cancel: &AtomicBool, started: Instant, limit: Duration) -> bool {
    loop {
        match child.wait_for(Duration::ZERO) {
            Ok(Some(code)) => return code == 0,
            Ok(None) if started.elapsed() < limit && !cancel.load(Ordering::Relaxed) => std::thread::sleep(TICK),
            _ => return false,
        }
    }
}

/// Turns output lines into a listing and applies the byte and entry caps.
struct Collector {
    listing: Listing,
    today: Today,
    bytes: u64,
}

impl Collector {
    fn new(today: Today) -> Self {
        Self { listing: Listing::default(), today, bytes: 0 }
    }

    fn limit(&mut self) {
        self.listing.notice = Some(LIMITED);
    }

    /// Takes one raw output line. False once a cap says to stop reading.
    fn feed(&mut self, raw: &[u8]) -> bool {
        self.bytes += raw.len() as u64;
        if self.bytes > MAX_OUTPUT {
            self.limit();
            return false;
        }
        // bsdtar ends every line with a newline, so a line without one was cut short and is not trusted.
        let Some(text) = raw.strip_suffix(b"\n") else { return true };
        let text = decode_ansi(text.strip_suffix(b"\r").unwrap_or(text));
        match parse_line(&text, self.today) {
            // `push` refuses past the entry, path, and metadata caps and records the partial notice itself.
            Some(row) => self.listing.push(row.path, row.directory, row.size, row.date),
            None => true,
        }
    }

    /// `complete` is whether tar.exe read the whole archive and exited with success.
    fn finish(mut self, complete: bool) -> Outcome {
        if self.listing.entries.is_empty() {
            return Outcome::Nothing;
        }
        if !complete && self.listing.notice.is_none() {
            self.listing.notice = Some(DAMAGED);
        }
        self.listing.tree();
        Outcome::Listing(self.listing)
    }
}

/// tar.exe prints names in the ANSI code page (checked: `é` comes out as the single byte E9 on a 1252 system),
/// and skips names that page can't hold. Converting from `CP_ACP` reads whatever page the system uses.
fn decode_ansi(bytes: &[u8]) -> String {
    if bytes.is_ascii() {
        return String::from_utf8_lossy(bytes).into_owned();
    }
    let flags = MULTI_BYTE_TO_WIDE_CHAR_FLAGS(0);
    // SAFETY: both calls only read `bytes`; the second writes inside `wide`, sized by the first call.
    unsafe {
        let needed = MultiByteToWideChar(CP_ACP, flags, bytes, None);
        if needed <= 0 {
            return String::from_utf8_lossy(bytes).into_owned();
        }
        let mut wide = vec![0u16; needed as usize];
        let written = MultiByteToWideChar(CP_ACP, flags, bytes, Some(&mut wide));
        String::from_utf16_lossy(&wide[..written.max(0) as usize])
    }
}

/// The current UTC day, which gives the year for dates that bsdtar prints without one.
#[derive(Clone, Copy, Debug)]
struct Today {
    year: i64,
    month: i64,
    day: i64,
}

impl Today {
    fn now() -> Self {
        Self::at(SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs()))
    }

    fn at(seconds: u64) -> Self {
        let text = date(seconds);
        let mut parts = text.split('-').map(|part| part.parse::<i64>().unwrap_or_default());
        Self {
            year: parts.next().unwrap_or_default(),
            month: parts.next().unwrap_or_default(),
            day: parts.next().unwrap_or_default(),
        }
    }
}

#[derive(Debug, PartialEq)]
struct Row {
    path: String,
    directory: bool,
    size: Option<u64>,
    date: String,
}

/// The leading space-separated fields of `line` with their byte offsets, up to `MAX_PREFIX_FIELDS`.
fn leading_fields(line: &str) -> Vec<(usize, &str)> {
    let mut fields = Vec::new();
    let mut at = 0;
    while fields.len() < MAX_PREFIX_FIELDS {
        let start = at + line[at..].len() - line[at..].trim_start_matches(' ').len();
        let rest = &line[start..];
        if rest.is_empty() {
            break;
        }
        let length = rest.find(' ').unwrap_or(rest.len());
        fields.push((start, &rest[..length]));
        at = start + length;
    }
    fields
}

fn all_digits(text: &str) -> bool {
    !text.is_empty() && text.bytes().all(|b| b.is_ascii_digit())
}

/// `HH:MM` for a recent file.
fn is_clock(text: &str) -> bool {
    text.len() == 5 && text.as_bytes()[2] == b':' && all_digits(&text[..2]) && all_digits(&text[3..])
}

/// One `-tv` line, for example `-rw-r--r--  0 0      0       14582 Nov 13 02:40 people.csv`, or
/// `Mar 04  2023` for a file older than about six months. None for anything else, such as a cut-off line.
fn parse_line(line: &str, today: Today) -> Option<Row> {
    let fields = leading_fields(line);
    let mode = fields.first()?.1;
    if mode.len() < MODE_LEN || !all_digits(fields.get(1)?.1) {
        return None;
    }
    // Owner and group names can hold spaces, so find the date by its shape: size, Mon, day, then clock or year.
    let at = (3..fields.len().saturating_sub(2)).find(|&i| {
        let (size, month, day, when) = (fields[i - 1].1, fields[i].1, fields[i + 1].1, fields[i + 2].1);
        (all_digits(size) || size.contains(','))
            && month.chars().next().is_some_and(char::is_alphabetic)
            && all_digits(day)
            && day.len() <= 2
            && (is_clock(when) || (all_digits(when) && when.len() == 4))
    })?;
    let (month, day, when) = (fields[at].1, fields[at + 1].1, fields[at + 2]);
    let name = line[when.0 + when.1.len()..].strip_prefix(' ').filter(|n| !n.is_empty())?;
    let name = match mode.as_bytes()[0] {
        b'l' => name.split_once(" -> ").map_or(name, |(link, _)| link),
        b'h' => name.split_once(" link to ").map_or(name, |(link, _)| link),
        _ => name,
    };
    let directory = mode.starts_with('d') || name.ends_with('/');
    let size = if directory { None } else { fields[at - 1].1.parse().ok() };
    Some(Row { path: name.to_owned(), directory, size, date: format_date(month, day, when.1, today) })
}

/// `YYYY-MM-DD` like the zip and tar rows. Empty when the month name isn't English (bsdtar localizes it).
fn format_date(month: &str, day: &str, when: &str, today: Today) -> String {
    let Some(month) = MONTHS.iter().position(|m| *m == month).map(|i| i as i64 + 1) else { return String::new() };
    let day = day.parse::<i64>().unwrap_or_default();
    let year = if is_clock(when) {
        // Time-form dates are within the last six months, so one later in the calendar than today is last year's.
        if month * 100 + day > today.month * 100 + today.day + FUTURE_SLACK { today.year - 1 } else { today.year }
    } else {
        when.parse().unwrap_or_default()
    };
    // bsdtar prints a zeroed timestamp (common in reproducible archives) as the Unix epoch in local time: 1970-01-01,
    // or 1969-12-31 west of UTC. Neither is a real date, so leave it unknown.
    if matches!((year, month, day), (1970, 1, 1) | (1969, 12, 31)) {
        return String::new();
    }
    format!("{year:04}-{month:02}-{day:02}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::archive::listing::MAX_ENTRIES;

    // 2026-11-13, the day the sample line below was printed.
    const TODAY: Today = Today { year: 2026, month: 11, day: 13 };

    fn row(line: &str) -> Row {
        parse_line(line, TODAY).unwrap_or_else(|| panic!("no row from {line:?}"))
    }

    #[test]
    fn recent_and_old_dates_both_parse() {
        let recent = row("-rw-r--r--  0 0      0       14582 Nov 13 02:40 people.csv");
        assert_eq!(recent, Row { path: "people.csv".into(), directory: false, size: Some(14582), date: "2026-11-13".into() });
        let old = row("-rw-r--r--  0 0      0           3 Mar 04  2023 old.txt");
        assert_eq!(old.date, "2023-03-04");
        assert_eq!(old.size, Some(3));
        // A clock-form date later in the calendar than today is from last year.
        assert_eq!(row("-rw-r--r--  0 0      0           3 Dec 25 10:00 gift.txt").date, "2025-12-25");
        // Clock skew of a day or two stays in the current year.
        assert_eq!(row("-rw-r--r--  0 0      0           3 Nov 14 00:10 soon.txt").date, "2026-11-14");
    }

    #[test]
    fn names_keep_their_spaces_and_depth() {
        assert_eq!(row("-rw-r--r--  0 0      0       3 Nov 13 02:44 sub dir/a  b.txt").path, "sub dir/a  b.txt");
        assert_eq!(row("-rw-r--r--  0 0      0       3 Mar 04  2023  leading space.txt").path, " leading space.txt");
        // Spaces in an owner name don't move the date.
        assert_eq!(row("-rw-r--r--  1 Jane Doe staff 5 Nov 13 02:44 x.txt").path, "x.txt");
        // A name that looks like a date doesn't confuse the real one.
        assert_eq!(row("-rw-r--r--  0 0      0       3 Nov 13 02:44 Nov 12 2020 notes").path, "Nov 12 2020 notes");
    }

    #[test]
    fn folders_and_links_keep_the_name_only() {
        let folder = row("drwxr-xr-x  0 0      0           0 Nov 13 02:44 sub dir/");
        assert!(folder.directory);
        assert_eq!(folder.size, None);
        assert!(row("-rwxr-xr-x  0 0      0           0 Nov 13 02:44 odd/").directory);
        assert_eq!(row("lrwxrwxrwx  0 0      0           0 Nov 13 02:44 latest -> release/1.0").path, "latest");
        assert_eq!(row("hrw-r--r--  0 0      0           0 Nov 13 02:44 copy link to original").path, "copy");
        // A regular file with an arrow in its name is not a link.
        assert_eq!(row("-rw-r--r--  0 0      0           1 Nov 13 02:44 a -> b").path, "a -> b");
    }

    #[test]
    fn junk_and_cut_off_lines_give_no_row() {
        for line in [
            "",
            "tar.exe: Error exit delayed from previous errors",
            "drwxr-xr-x",
            "-rw-r--r--  0 0      0       14582 Nov 13",
            "-rw-r--r--  0 0      0       14582 Nov 13 02:4",
            "-rw-r--r--  0 0      0       14582 Nov 13 02:40",
            "-rw-r--r--  0 0      0       14582 Nov 13 02:40 ",
            "short  0 0 0 5 Nov 13 02:40 a",
        ] {
            assert_eq!(parse_line(line, TODAY), None, "{line:?}");
        }
    }

    #[test]
    fn epoch_dates_are_unknown_in_any_time_zone() {
        assert_eq!(row("-rw-r--r--  0 0      0           3 Jan  1  1970 a.txt").date, "");
        assert_eq!(row("-rw-r--r--  0 0      0           3 Dec 31  1969 a.txt").date, "");
        assert_eq!(row("-rw-r--r--  0 0      0           3 Jan  2  1970 a.txt").date, "1970-01-02");
    }

    #[test]
    fn unknown_month_names_keep_the_row_without_a_date() {
        assert_eq!(row("-rw-r--r--  0 0      0           3 nov. 13 02:40 a.txt").date, "");
    }

    #[test]
    fn a_line_without_its_newline_is_not_trusted() {
        let mut collector = Collector::new(TODAY);
        assert!(collector.feed(b"-rw-r--r--  0 0      0       3 Nov 13 02:44 whole.txt\r\n"));
        assert!(collector.feed(b"-rw-r--r--  0 0      0       3 Nov 13 02:44 cut-of"));
        assert_eq!(collector.listing.entries.len(), 1);
        assert_eq!(collector.listing.entries[0].path, "whole.txt");
    }

    #[test]
    fn the_entry_cap_stops_reading() {
        let mut collector = Collector::new(TODAY);
        let line = b"-rw-r--r--  0 0      0       3 Nov 13 02:44 file\n";
        for _ in 0..MAX_ENTRIES {
            assert!(collector.feed(line));
        }
        assert!(!collector.feed(line));
        assert_eq!(collector.listing.entries.len(), MAX_ENTRIES);
        assert_eq!(collector.listing.notice, Some(LIMITED));
    }

    #[test]
    fn the_byte_cap_stops_reading() {
        let mut collector = Collector::new(TODAY);
        assert!(collector.feed(b"-rw-r--r--  0 0      0       3 Nov 13 02:44 file\n"));
        assert!(!collector.feed(&vec![b'x'; MAX_OUTPUT as usize]));
        assert_eq!(collector.listing.notice, Some(LIMITED));
        assert_eq!(collector.listing.entries.len(), 1);
    }

    #[test]
    fn exit_status_decides_between_whole_partial_and_nothing() {
        let line = b"-rw-r--r--  0 0      0       3 Nov 13 02:44 file\n";
        let make = || {
            let mut collector = Collector::new(TODAY);
            collector.feed(line);
            collector
        };
        let Outcome::Listing(whole) = make().finish(true) else { panic!("whole") };
        assert_eq!(whole.notice, None);
        let Outcome::Listing(partial) = make().finish(false) else { panic!("partial") };
        assert_eq!(partial.notice, Some(DAMAGED));
        assert!(partial.partial());
        let mut limited = make();
        limited.limit();
        let Outcome::Listing(limited) = limited.finish(false) else { panic!("limited") };
        assert_eq!(limited.notice, Some(LIMITED));
        assert!(matches!(Collector::new(TODAY).finish(true), Outcome::Nothing));
        assert!(matches!(Collector::new(TODAY).finish(false), Outcome::Nothing));
    }

    #[test]
    fn ansi_names_decode_without_panicking() {
        assert_eq!(decode_ansi(b"plain.txt"), "plain.txt");
        assert_eq!(decode_ansi(b""), "");
        assert_eq!(decode_ansi(b"caf\xe9").chars().count(), 4);
    }

    #[test]
    fn today_comes_from_the_utc_date() {
        let today = Today::at(1_704_067_200);
        assert_eq!((today.year, today.month, today.day), (2024, 1, 1));
    }

    #[test]
    fn only_7z_and_rar_use_the_tool() {
        assert!(handles(Path::new("a.7z")) && handles(Path::new("B.RAR")));
        assert!(!handles(Path::new("a.zip")) && !handles(Path::new("a.tar")) && !handles(Path::new("rar")));
    }

    /// Runs the real Windows tar.exe: `cargo test -p peep-viewer -- --ignored external`.
    #[test]
    #[ignore = "runs the system tar.exe"]
    fn external_runs_the_real_tar_exe() {
        let dir = std::env::temp_dir().join(format!("peep-external-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("sub dir")).unwrap();
        std::fs::write(dir.join("one two.txt"), b"abc").unwrap();
        std::fs::write(dir.join("sub dir").join("inner.txt"), b"de").unwrap();
        let tar = system_tar().expect("tar.exe path");
        let made = Command::new(tar)
            .current_dir(&dir)
            .args(["--format", "7zip", "-cf", "x.7z", "one two.txt", "sub dir"])
            .stdin(std::process::Stdio::null())
            .status()
            .unwrap();
        assert!(made.success());
        let wait = Duration::from_secs(10);
        let Poll::Done(Outcome::Listing(listing)) = Job::start(&dir.join("x.7z")).unwrap().poll(wait) else { panic!("7z") };
        let paths: Vec<_> = listing.entries.iter().map(|e| e.path.as_str()).collect();
        assert_eq!(paths, ["sub dir", "sub dir/inner.txt", "one two.txt"]);
        assert_eq!((listing.files, listing.unpacked), (2, 5));
        assert_eq!(listing.notice, None);
        // A path with characters outside the ANSI code page (tar.exe would see `?` in an argument) still lists,
        // because the file reaches it on stdin.
        let unicode_dir = dir.join("\u{65e5}\u{672c}\u{8a9e} \u{1f600}");
        std::fs::create_dir_all(&unicode_dir).unwrap();
        let unicode_path = unicode_dir.join("\u{540d}\u{524d}.7z");
        std::fs::copy(dir.join("x.7z"), &unicode_path).unwrap();
        let Poll::Done(Outcome::Listing(_)) = Job::start(&unicode_path).unwrap().poll(wait) else { panic!("unicode path") };
        // Not an archive: no rows, so the caller falls back to the icon card.
        let Poll::Done(Outcome::Nothing) = Job::start(&dir.join("one two.txt")).unwrap().poll(wait) else { panic!("text") };
        // A cut-off archive keeps what was read, with the partial notice, or gives nothing.
        let bytes = std::fs::read(dir.join("x.7z")).unwrap();
        std::fs::write(dir.join("cut.7z"), &bytes[..bytes.len() - 20]).unwrap();
        match Job::start(&dir.join("cut.7z")).unwrap().poll(wait) {
            Poll::Done(Outcome::Listing(listing)) => assert!(listing.partial()),
            Poll::Done(Outcome::Nothing) => {}
            Poll::Running => panic!("cut archive hung"),
        }
        // A process that outlives the limit is killed and, with no rows, gives nothing.
        let mut ping = Command::new(system_tar().unwrap().with_file_name("PING.EXE"));
        // About five minutes, well past `UNHURRIED`: only the 300 ms budget can end it within the bound below.
        ping.args(["-n", "300", "127.0.0.1"]);
        let sleeper = Running::start(&ping, &File::open(dir.join("one two.txt")).unwrap()).unwrap();
        let started = Instant::now();
        let outcome = supervise(sleeper, &AtomicBool::new(false), Duration::from_millis(300), TODAY);
        assert!(matches!(outcome, Outcome::Nothing));
        assert!(started.elapsed() < crate::style::UNHURRIED);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
