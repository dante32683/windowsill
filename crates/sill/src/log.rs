//! Every app's log, written one way: each line starts with local time, so lines from different apps and runs line
//! up, and the file keeps its history across restarts, rotating to `<name>.1` near `MAX_BYTES`.
//!
//! Why one scheme (2026-11-14): Peep, Glimpse, and Stash used to empty their log at each start and carry only the
//! supervisor's lines over, so a crash restart erased the lines that led up to the crash, and unstamped carried
//! lines made a Peep crash from hours earlier read as current. Scout and Banners already rotated (Banners' scheme
//! came from its C# source's `Log.cs`); now all of them do.

use std::{
    fs,
    io::Write,
    path::Path,
    sync::{Mutex, OnceLock, PoisonError},
};

use windows::Win32::{Foundation::SYSTEMTIME, System::SystemInformation::GetLocalTime};

/// Each file stays under about this size, and one previous file is kept, so a log never takes more than twice it.
pub const MAX_BYTES: u64 = 2 * 1024 * 1024;

/// Threads in one process log together (a window, its workers); one lock keeps a rotation from racing an append. The
/// supervisor and its app are two processes writing one file: if one holds it open during the other's rename, the
/// rename fails and the file grows a little past `MAX_BYTES` until the next line, which beats losing lines.
static LOCK: Mutex<()> = Mutex::new(());

/// Appends `line`, stamped, to the log at `path`, creating its folder. Best effort: a log failure has nowhere to be
/// reported and must not replace the error the caller is logging. One open, one size read from the open handle, and
/// one write per line (the folder is made only when the open fails), since apps log from their UI threads.
pub fn append(path: &Path, line: &str) {
    let Ok(_guard) = LOCK.lock() else { return };
    let line = format!("{} {line}\n", stamp());
    let Some(mut file) = open_for_append(path) else {
        return;
    };
    let bytes = file.metadata().map_or(0, |meta| meta.len());
    if bytes > 0 && bytes + line.len() as u64 > MAX_BYTES {
        // The rename needs the file closed.
        drop(file);
        let mut previous = path.as_os_str().to_owned();
        previous.push(".1");
        // Absent on the first rotation; a failed rename leaves the log growing, which beats losing the line.
        let _ = fs::remove_file(&previous);
        let _ = fs::rename(path, previous);
        let Some(reopened) = open_for_append(path) else {
            return;
        };
        file = reopened;
    }
    let _ = file.write_all(line.as_bytes());
}

/// The app's own log, for sill's lines (its menus, tooltips, and shortcut card, the priority mode, a slow
/// prefetch), which have no log of their own.
static APP_LOG: OnceLock<fn(&str)> = OnceLock::new();

/// Lines sill wrote before the app named its log, kept until it does: the priority mode's line can come from the
/// keyboard hook's thread before the window's thread gets that far.
static EARLY: Mutex<Vec<String>> = Mutex::new(Vec::new());

/// How many early lines are kept; a few at most come before an app names its log.
const EARLY_LINES: usize = 32;

/// Names the app's log for sill's own lines, and writes out the ones that came before. Every app calls it (through
/// `latency::init` or directly) as it starts; the first call wins.
pub fn set_app_log(log: fn(&str)) {
    let early = {
        // Under the lock, so a `note` racing this either sees the log or leaves its line here for the flush.
        let mut early = EARLY.lock().unwrap_or_else(PoisonError::into_inner);
        if APP_LOG.set(log).is_err() {
            return;
        }
        std::mem::take(&mut *early)
    };
    for line in early {
        log(&line);
    }
}

/// Writes one of sill's own lines to the app's log, or keeps it until the app names one (`set_app_log`).
pub(crate) fn note(line: &str) {
    let mut early = EARLY.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(log) = APP_LOG.get() {
        drop(early);
        log(line);
    } else if early.len() < EARLY_LINES {
        early.push(line.to_owned());
    }
}

fn open_for_append(path: &Path) -> Option<fs::File> {
    let open = || fs::OpenOptions::new().create(true).append(true).open(path);
    if let Ok(file) = open() {
        return Some(file);
    }
    fs::create_dir_all(path.parent()?).ok()?;
    open().ok()
}

/// Now, as `2026-11-13 17:59:39.120`.
pub fn stamp() -> String {
    // SAFETY: GetLocalTime only fills the returned struct.
    format_stamp(&unsafe { GetLocalTime() })
}

fn format_stamp(t: &SYSTEMTIME) -> String {
    format!(
        "{:04}-{:02}-{:02} {:02}:{:02}:{:02}.{:03}",
        t.wYear, t.wMonth, t.wDay, t.wHour, t.wMinute, t.wSecond, t.wMilliseconds
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    static SEEN: Mutex<Vec<String>> = Mutex::new(Vec::new());

    fn collect(line: &str) {
        SEEN.lock().unwrap().push(line.to_owned());
    }

    #[test]
    fn sills_lines_before_the_app_names_its_log_reach_it_once_it_does() {
        // The only test that names the app log; other tests' lines may land in SEEN too.
        note("early line");
        set_app_log(collect);
        note("late line");
        let seen = SEEN.lock().unwrap();
        assert!(seen.iter().any(|l| l == "early line"), "{seen:?}");
        assert!(seen.iter().any(|l| l == "late line"), "{seen:?}");
    }

    #[test]
    fn a_full_log_rotates_to_one_previous_file() {
        let dir = std::env::temp_dir().join(format!("sill-log-test-{}", std::process::id()));
        let path = dir.join("app.log");
        append(&path, "first");
        assert!(fs::read_to_string(&path).unwrap().ends_with(" first\n"));
        fs::write(&path, vec![b'x'; MAX_BYTES as usize]).unwrap();
        append(&path, "after the rotation");
        let previous = dir.join("app.log.1");
        assert_eq!(fs::metadata(&previous).unwrap().len(), MAX_BYTES);
        assert!(
            fs::read_to_string(&path)
                .unwrap()
                .ends_with(" after the rotation\n")
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_stamp_pads_every_field() {
        let t = SYSTEMTIME {
            wYear: 2026,
            wMonth: 11,
            wDay: 3,
            wHour: 7,
            wMinute: 5,
            wSecond: 9,
            wMilliseconds: 42,
            ..Default::default()
        };
        assert_eq!(format_stamp(&t), "2026-11-03 07:05:09.042");
    }
}
