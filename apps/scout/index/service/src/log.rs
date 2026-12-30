//! The service's log: `service.log` capped at `MAX_LOG_BYTES` with one rotated copy (rotation stays in the same
//! folder), written without following links (plan.md, "What runs as SYSTEM"). It starts in the service exe's own
//! folder (`C:\Program Files\Scout`, admin-only), which needs no validation; once the settings folder has
//! passed its check it moves there. `console` mode logs to stderr instead.
use std::{
    fs::OpenOptions,
    io::Write as _,
    os::windows::fs::OpenOptionsExt,
    path::{Path, PathBuf},
    sync::{Mutex, TryLockError},
    time::{SystemTime, UNIX_EPOCH},
};

/// The log's size before it is rotated: a line is about 100 bytes and the service logs a few a day when
/// healthy, so 1 MiB holds months; a failure loop fills it in hours, and the rotated copy keeps the start.
const MAX_LOG_BYTES: u64 = 1 << 20;
/// `FILE_FLAG_OPEN_REPARSE_POINT`: open a link itself, never its target.
const OPEN_REPARSE_POINT: u32 = 0x0020_0000;

enum Sink {
    Stderr,
    File(PathBuf),
}

static SINK: Mutex<Sink> = Mutex::new(Sink::Stderr);

/// Log to `service.log` in `folder` from now on. The caller has checked that SYSTEM may write there.
pub fn to_file(folder: &Path) {
    *SINK.lock().unwrap_or_else(|e| e.into_inner()) = Sink::File(folder.join("service.log"));
}

/// Log to `service.log` beside the service's exe. Where the log goes until the settings folder is validated, so
/// a failure of that check never touches the folder. (With `install --allow-dev-path` the exe sits wherever
/// the developer put it, and that folder is theirs to keep safe.)
pub fn to_exe_folder() {
    if let Some(folder) = std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(Path::to_owned))
    {
        to_file(&folder);
    }
}

/// Write one line, with the UTC time in front. A log that can't be written is skipped: the service keeps
/// running, and its status reply says what's wrong.
pub fn line(message: &str) {
    let text = format!("{} {message}\n", utc_now());
    write(&SINK.lock().unwrap_or_else(|e| e.into_inner()), &text);
}

/// `line`, except that it skips the line, returning false, when another thread holds the log (whose write may be
/// stalled on the disk): for a path that must not wait, the stop deadline's.
pub fn try_line(message: &str) -> bool {
    let text = format!("{} {message}\n", utc_now());
    let sink = match SINK.try_lock() {
        Ok(sink) => sink,
        Err(TryLockError::Poisoned(poisoned)) => poisoned.into_inner(),
        Err(TryLockError::WouldBlock) => return false,
    };
    write(&sink, &text);
    true
}

fn write(sink: &Sink, text: &str) {
    match sink {
        Sink::Stderr => eprint!("{text}"),
        Sink::File(path) => {
            let _ = append(path, text.as_bytes());
        }
    }
}

/// Holds the log, as a write stalled on the disk would, until the guard is dropped.
#[cfg(test)]
pub fn hold_for_test() -> impl Sized {
    SINK.lock().unwrap_or_else(|e| e.into_inner())
}

/// `log!("...", args)`: format and log a line.
#[macro_export]
macro_rules! log {
    ($($arg:tt)*) => { $crate::log::line(&format!($($arg)*)) };
}

fn append(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let rotated = path.with_extension("log.1");
    match std::fs::symlink_metadata(path) {
        // Anything but a plain file at the name (a link someone planted) is removed, not followed.
        Ok(meta) if !meta.file_type().is_file() => {
            scout_index::settings::remove_without_following(path).map_err(std::io::Error::other)?
        }
        Ok(meta) if meta.len() + bytes.len() as u64 > MAX_LOG_BYTES => {
            scout_index::settings::remove_without_following(&rotated)
                .map_err(std::io::Error::other)?;
            std::fs::rename(path, &rotated)?;
        }
        _ => {}
    }
    let mut file = OpenOptions::new()
        .create(true)
        .append(true)
        .custom_flags(OPEN_REPARSE_POINT)
        .open(path)?;
    file.write_all(bytes)
}

/// The current UTC time as `2026-11-13T17:36:44Z`.
fn utc_now() -> String {
    let seconds = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    utc(seconds)
}

/// Unix seconds as an ISO 8601 UTC time, by Howard Hinnant's `civil_from_days`.
fn utc(seconds: u64) -> String {
    let days = (seconds / 86_400) as i64;
    let in_day = seconds % 86_400;
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}Z",
        in_day / 3600,
        in_day / 60 % 60,
        in_day % 60
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn utc_times() {
        assert_eq!(utc(0), "1970-01-01T00:00:00Z");
        // 2026-11-13T17:36:44Z, and a leap day.
        assert_eq!(utc(1_794_591_404), "2026-11-13T17:36:44Z");
        assert_eq!(utc(1_709_164_800), "2024-02-29T00:00:00Z");
    }

    #[test]
    fn the_log_rotates_past_its_cap_and_replaces_a_planted_link() {
        let folder = std::env::temp_dir().join(format!("scout-index-log-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&folder);
        std::fs::create_dir_all(&folder).unwrap();
        let path = folder.join("service.log");
        let line = vec![b'x'; 1000];
        for _ in 0..(MAX_LOG_BYTES as usize / 1000 + 5) {
            append(&path, &line).unwrap();
        }
        let rotated = folder.join("service.log.1");
        assert!(std::fs::metadata(&rotated).unwrap().len() <= MAX_LOG_BYTES);
        assert!(std::fs::metadata(&path).unwrap().len() < MAX_LOG_BYTES);
        // A folder planted at the log's name is removed rather than written into.
        std::fs::remove_file(&path).unwrap();
        std::fs::create_dir(&path).unwrap();
        append(&path, b"after\n").unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"after\n");
        std::fs::remove_dir_all(&folder).unwrap();
    }
}
