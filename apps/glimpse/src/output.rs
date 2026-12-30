//! Turns a shot into PNG bytes for the clipboard and the private copy, and saves it as lossless WebP.

use crate::capture::Shot;
use crate::naming;
use crate::outcome;
use markup::output::{
    CLOUD_UPLOAD_NO, SAVED_EXTENSION, atomic_save_using, copy_image, encode_png, encode_webp, global_copy, put_prepared,
    replace_file, replace_reserved, with_clipboard,
};
use std::{
    env, fs,
    io::ErrorKind,
    os::windows::ffi::OsStrExt,
    path::{Path, PathBuf},
    sync::{Mutex, PoisonError},
    time::{Duration, Instant, SystemTime},
};
use windows::{
    Win32::{
        Foundation::HWND,
        System::{Com::CoTaskMemFree, DataExchange::RegisterClipboardFormatW, Ole::CF_HDROP, SystemInformation::GetLocalTime},
        UI::Shell::{FOLDERID_Screenshots, FOLDERID_Videos, KF_FLAG_CREATE, SHGetKnownFolderPath},
    },
    core::{Result, w},
};

/// How many numbered names (`name (2).webp`, ...) to try before giving up on a folder full of collisions.
const MAX_NAME_ATTEMPTS: u32 = 1000;
/// `Preferred DropEffect` = DROPEFFECT_COPY, so pasting the file copies it rather than moving it.
const DROP_EFFECT_COPY: u32 = 1;

/// A capture for the output thread to write.
pub struct Job {
    pub id: u64,
    pub shot: Shot,
    pub folder: PathBuf,
    pub stem: String,
}

/// The first result for a capture, posted as soon as the clipboard and the private copy are done. The slow WebP
/// encode is a separate stage (`SaveJob`), so card actions and the next capture's clipboard never wait for it.
pub struct Written {
    pub id: u64,
    /// Intended markup target until `Saved` supplies the actual reserved name (which may be numbered).
    pub target: PathBuf,
    /// The private copy that keeps drag, markup, and Copy text working, even when the save fails.
    pub temp: Option<PathBuf>,
    pub copy_error: Option<String>,
    /// Set when PNG encoding failed, so no `Saved` follows.
    pub save_error: Option<String>,
    /// A `SaveJob` follows, and its `Saved` result is still to come.
    pub saving: bool,
}

/// The slow half of a capture: reserve a name in the save folder, then encode and save the WebP.
pub struct SaveJob {
    pub id: u64,
    pub shot: Shot,
    pub folder: PathBuf,
    pub stem: String,
}

/// The second result for a capture: the saved file, or why saving failed.
pub struct Saved {
    pub id: u64,
    /// Actual reserved name, or the intended name if reservation failed; markup can retry this target.
    pub target: PathBuf,
    pub result: std::result::Result<PathBuf, String>,
}

/// Encodes the PNG, puts it on the clipboard (owned by `owner`), and refreshes the private copy.
/// Returns the first result and the save job without touching the configured save folder.
pub fn write(owner: HWND, job: Job, log: fn(&str)) -> (Written, Option<SaveJob>) {
    let started = Instant::now();
    let png = match encode_png(&job.shot) {
        Ok(png) => png,
        Err(e) => {
            log(&format!("encode failed: {e}"));
            let written = Written {
                id: job.id,
                target: intended_path(&job.folder, &job.stem),
                temp: None,
                copy_error: Some(e.to_string()),
                save_error: Some(e.to_string()),
                saving: false,
            };
            return (written, None);
        }
    };
    let encoded = started.elapsed();
    let copy_error = copy_image(owner, &job.shot, &png).err().map(|e| e.to_string());
    if let Some(e) = &copy_error {
        log(&format!("clipboard failed: {e}"));
    }
    let copied = started.elapsed();
    let temp = save_temp(&job.stem, &png).map_err(|e| log(&format!("temp copy failed: {e}"))).ok();
    log(&format!(
        "{}x{}: encoded in {} ms, copied {} ms, temp copy ready {} ms",
        job.shot.width,
        job.shot.height,
        encoded.as_millis(),
        copied.as_millis(),
        started.elapsed().as_millis()
    ));
    let target = intended_path(&job.folder, &job.stem);
    let written = Written { id: job.id, target, temp, copy_error, save_error: None, saving: true };
    let save_job = SaveJob { id: job.id, shot: job.shot, folder: job.folder, stem: job.stem };
    (written, Some(save_job))
}

/// Encodes the WebP and atomically replaces the reserved empty file with it. On failure the placeholder is
/// removed, so no empty `.webp` is left in the screenshots folder.
pub fn save_webp(job: SaveJob, log: fn(&str)) -> Saved {
    let started = Instant::now();
    let reserved = match reserve(&job.folder, &job.stem, SAVED_EXTENSION) {
        Ok(path) => path,
        Err(e) => {
            log(&format!("reserving the file name failed: {e}"));
            return Saved { id: job.id, target: intended_path(&job.folder, &job.stem), result: Err(outcome::io_reason(&e)) };
        }
    };
    let result = encode_webp(&job.shot).map_err(|e| format!("WebP encoding: {e}")).and_then(|webp| {
        atomic_save_using(&reserved, &webp, |from, to| replace_reserved(from, to, &webp, replace_file)).map_err(|e| {
            log(&format!("replacing the reserved file failed: {e}"));
            outcome::windows_reason(&e)
        })
    });
    let result = match result {
        Ok(()) => {
            log(&format!("saved in {} ms", started.elapsed().as_millis()));
            Ok(reserved.clone())
        }
        Err(e) => {
            log(&format!("save failed: {e}"));
            // The placeholder is ours and empty; the save error is the one to report.
            let _ = fs::remove_file(&reserved);
            Err(e)
        }
    };
    Saved { id: job.id, target: reserved, result }
}

/// Gives up on a save job that no saver thread could take. No file has been reserved yet.
pub fn abandon_save(job: SaveJob, reason: &str) -> Saved {
    Saved { id: job.id, target: intended_path(&job.folder, &job.stem), result: Err(reason.to_owned()) }
}
pub use markup::output::copy_text;

fn known_folder(id: &windows::core::GUID) -> Option<PathBuf> {
    unsafe {
        let path = SHGetKnownFolderPath(id, KF_FLAG_CREATE, None).ok()?;
        let folder = path.to_string().ok().map(PathBuf::from);
        CoTaskMemFree(Some(path.0 as *const _));
        folder
    }
}

pub fn screenshots_folder(configured: &str) -> PathBuf {
    if !configured.trim().is_empty() {
        return PathBuf::from(configured);
    }
    if let Some(path) = known_folder(&FOLDERID_Screenshots) {
        return path;
    }
    PathBuf::from(env::var_os("USERPROFILE").unwrap_or_default()).join("Pictures").join("Screenshots")
}

/// The folder recordings go to: the configured one, or `Videos\Screen Recordings`, where Windows' own recorder saves.
pub fn recordings_folder(configured: &str) -> PathBuf {
    if !configured.trim().is_empty() {
        return PathBuf::from(configured);
    }
    let videos = known_folder(&FOLDERID_Videos)
        .unwrap_or_else(|| PathBuf::from(env::var_os("USERPROFILE").unwrap_or_default()).join("Videos"));
    videos.join("Screen Recordings")
}

/// Where a recording goes when its folder can't be written. Separate from the screenshot copies, which are cleared.
pub fn fallback_recordings() -> PathBuf {
    env::temp_dir().join("Glimpse Recordings")
}

/// Claims a new, empty file named for `stem` in `dir`, for a writer that fills it in later (a recording's `.mp4`, or
/// a screenshot's `.webp` while the saver encodes it).
pub fn reserve(dir: &Path, stem: &str, ext: &str) -> std::io::Result<PathBuf> {
    let path = write_new(dir, stem, ext, &[])?;
    let mut held = RESERVATIONS.lock().unwrap_or_else(PoisonError::into_inner);
    // Reservations that were filled (or removed) are done; keep only the ones that are still empty.
    held.retain(|path| is_empty_file(path));
    held.push(path.clone());
    Ok(path)
}

/// Files `reserve` created that may still be empty. If Windows ends the session before their WebP or MP4 is
/// written, they would stay as empty files in the user's folders.
static RESERVATIONS: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());

fn is_empty_file(path: &Path) -> bool {
    fs::metadata(path).is_ok_and(|meta| meta.len() == 0)
}

/// Deletes the reserved files that are still empty. Called when the session ends; a file already filled stays.
pub fn remove_empty_reservations() {
    let held = std::mem::take(&mut *RESERVATIONS.lock().unwrap_or_else(PoisonError::into_inner));
    remove_empty(&held);
}

fn remove_empty(paths: &[PathBuf]) {
    for path in paths.iter().filter(|path| is_empty_file(path)) {
        // The session is ending; an empty file that can't be removed stays, as it would after a crash.
        let _ = fs::remove_file(path);
    }
}

/// Puts a file on the clipboard the way Explorer's Copy does, so it pastes into chats, mail, and folders.
pub fn copy_file(owner: HWND, path: &Path) -> Result<()> {
    let privacy = global_copy(&CLOUD_UPLOAD_NO.to_le_bytes())?;
    let files = global_copy(&dropfiles_bytes(path))?;
    let effect = global_copy(&DROP_EFFECT_COPY.to_le_bytes())?;
    with_clipboard(owner, || unsafe {
        put_prepared(RegisterClipboardFormatW(w!("CanUploadToCloudClipboard")), privacy)?;
        put_prepared(u32::from(CF_HDROP.0), files)?;
        put_prepared(RegisterClipboardFormatW(w!("Preferred DropEffect")), effect)
    })
}

/// The `CF_HDROP` payload for one file: a `DROPFILES` header, then the UTF-16 path ending in two NULs
/// (one ends the name, one ends the list). Written field by field, so no struct padding is ever copied.
fn dropfiles_bytes(path: &Path) -> Vec<u8> {
    use windows::Win32::UI::Shell::DROPFILES;
    /// Where the file list starts: right after the header (20 bytes: `pFiles`, `pt.x`, `pt.y`, `fNC`, `fWide`).
    const LIST_OFFSET: u32 = size_of::<DROPFILES>() as u32;
    let header = [
        LIST_OFFSET, // pFiles
        0,           // pt.x: no drop point
        0,           // pt.y
        0,           // fNC: the point isn't in a non-client area
        1,           // fWide: names are UTF-16
    ];
    let mut bytes: Vec<u8> = header.iter().flat_map(|v| v.to_le_bytes()).collect();
    bytes.extend(path.as_os_str().encode_wide().chain([0, 0]).flat_map(u16::to_le_bytes));
    bytes
}

fn write_new(dir: &Path, stem: &str, ext: &str, bytes: &[u8]) -> std::io::Result<PathBuf> {
    use std::io::Write;
    fs::create_dir_all(dir)?;
    for n in 0..MAX_NAME_ATTEMPTS {
        let path = dir.join(naming::file_name(stem, n, ext));
        match fs::OpenOptions::new().write(true).create_new(true).open(&path) {
            Ok(mut file) => {
                if let Err(e) = file.write_all(bytes) {
                    drop(file);
                    // Only this attempt's partial file; the write error is the one worth reporting.
                    let _ = fs::remove_file(&path);
                    return Err(e);
                }
                return Ok(path);
            }
            Err(e) if e.kind() == ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e),
        }
    }
    Err(ErrorKind::AlreadyExists.into())
}

/// The file stem for a shot taken now, e.g. `2026-11-09 14-32-05 Edge`.
pub fn stem_now(app: Option<&str>) -> String {
    let t = unsafe { GetLocalTime() };
    let stamp =
        naming::Stamp { year: t.wYear, month: t.wMonth, day: t.wDay, hour: t.wHour, minute: t.wMinute, second: t.wSecond };
    naming::stem(&stamp, app)
}

/// Writes a private copy used for dragging, opening markup, and Copy text. A
/// separate copy means something renaming the saved file can't break them, and they still work when the
/// save itself failed.
pub fn save_temp(stem: &str, png: &[u8]) -> std::io::Result<PathBuf> {
    let temp_dir = env::temp_dir().join("Glimpse");
    save_temp_in(&temp_dir, stem, png)
}

// Keep copies for a day so a new capture doesn't invalidate an editor, drag, or OCR still using one.
const TEMP_RETENTION: Duration = Duration::from_secs(24 * 60 * 60);

fn save_temp_in(temp_dir: &Path, stem: &str, png: &[u8]) -> std::io::Result<PathBuf> {
    clean_old_temps(temp_dir, SystemTime::now());
    // create_new in write_new keeps every capture distinct, even when their stems match.
    write_new(temp_dir, stem, "png", png)
}

fn clean_old_temps(temp_dir: &Path, now: SystemTime) {
    if let Ok(old) = fs::read_dir(temp_dir) {
        for entry in old.flatten() {
            let path = entry.path();
            if path.extension().is_none_or(|ext| ext != "png") {
                continue;
            }
            let age = entry.metadata().and_then(|m| m.modified()).ok().and_then(|modified| now.duration_since(modified).ok());
            if age.is_some_and(|age| age >= TEMP_RETENTION) {
                // A copy still open in an editor can't be removed; the next capture tries again.
                let _ = fs::remove_file(path);
            }
        }
    }
}

/// Where the editor writes edits when the original save failed: the name the save would have had.
pub fn intended_path(folder: &Path, stem: &str) -> PathBuf {
    folder.join(naming::file_name(stem, 0, SAVED_EXTENSION))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn later_capture_preserves_earlier_temp_with_the_same_stem() {
        let dir = env::temp_dir().join(format!("glimpse-temp-captures-{}", std::process::id()));
        let first = save_temp_in(&dir, "shot", b"first").unwrap();
        let second = save_temp_in(&dir, "shot", b"second").unwrap();
        assert_ne!(first, second);
        assert_eq!(fs::read(first).unwrap(), b"first");
        assert_eq!(fs::read(second).unwrap(), b"second");
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn temp_cleanup_removes_only_expired_pngs() {
        let dir = env::temp_dir().join(format!("glimpse-temp-cleanup-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let now = SystemTime::now();
        for (name, modified) in [
            ("old.png", now - TEMP_RETENTION),
            ("recent.png", now - TEMP_RETENTION + Duration::from_secs(1)),
            ("future.png", now + Duration::from_secs(1)),
            ("other.txt", now - TEMP_RETENTION),
        ] {
            let file = fs::File::create(dir.join(name)).unwrap();
            file.set_times(fs::FileTimes::new().set_modified(modified)).unwrap();
        }
        clean_old_temps(&dir, now);
        assert!(!dir.join("old.png").exists());
        for name in ["recent.png", "future.png", "other.txt"] {
            assert!(dir.join(name).exists());
        }
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn saver_reserves_a_numbered_name_and_reports_reservation_failure() {
        let dir = env::temp_dir().join(format!("glimpse-saver-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let existing = intended_path(&dir, "shot");
        fs::write(&existing, b"keep").unwrap();
        let job = || SaveJob {
            id: 42,
            shot: Shot { width: 1, height: 1, pixels: vec![0xFF11_2233] },
            folder: dir.clone(),
            stem: "shot".to_owned(),
        };
        let saved = save_webp(job(), |_| {});
        assert_eq!(saved.id, 42);
        let path = saved.result.unwrap();
        assert_eq!(path, dir.join(naming::file_name("shot", 1, SAVED_EXTENSION)));
        assert!(webp::Decoder::new(&fs::read(path).unwrap()).decode().is_some());
        assert_eq!(fs::read(&existing).unwrap(), b"keep");
        let mut blocked = job();
        blocked.folder = existing.clone(); // A file cannot be the save directory.
        assert!(save_webp(blocked, |_| {}).result.is_err());
        assert!(abandon_save(job(), "No saver").result.is_err());
        assert_eq!(fs::read(existing).unwrap(), b"keep");
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn session_end_removes_only_empty_reservations() {
        let dir = env::temp_dir().join(format!("glimpse-session-end-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let (empty, filled) = (dir.join("empty.webp"), dir.join("filled.webp"));
        fs::write(&empty, b"").unwrap();
        fs::write(&filled, b"webp").unwrap();
        remove_empty(&[empty.clone(), filled.clone(), dir.join("missing.webp")]);
        assert!(!empty.exists());
        assert_eq!(fs::read(&filled).unwrap(), b"webp");
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_failed_save_names_a_full_disk_in_words_that_fit() {
        let error = windows::core::Error::new(
            windows::Win32::Foundation::ERROR_DISK_FULL.to_hresult(),
            "There is not enough space on the disk. (os error 112)",
        );
        assert_eq!(outcome::windows_reason(&error), "Disk full");
    }

    #[test]
    fn dropfiles_header_matches_the_win32_layout() {
        use windows::Win32::UI::Shell::DROPFILES;
        let path = Path::new(r"C:\Shots\café 1.mp4");
        let bytes = dropfiles_bytes(path);
        let header = size_of::<DROPFILES>();
        assert_eq!(header, 20);
        let field = |i: usize| u32::from_le_bytes(bytes[i * 4..i * 4 + 4].try_into().unwrap());
        assert_eq!(field(0) as usize, header, "pFiles points just past the header");
        assert_eq!((field(1), field(2), field(3)), (0, 0, 0));
        assert_eq!(field(4), 1, "fWide");
        let names: Vec<u16> = bytes[header..].as_chunks::<2>().0.iter().map(|c| u16::from_le_bytes(*c)).collect();
        let (name, end) = names.split_at(names.len() - 2);
        assert_eq!(String::from_utf16(name).unwrap(), path.to_str().unwrap());
        assert_eq!(end, [0, 0], "one NUL ends the name, one ends the list");
    }

    #[test]
    fn write_new_numbers_collisions_and_keeps_empty_reservations() {
        let dir = env::temp_dir().join(format!("glimpse-write-new-{}", std::process::id()));
        let first = reserve(&dir, "clip", "mp4").unwrap();
        let second = write_new(&dir, "clip", SAVED_EXTENSION, b"png").unwrap();
        assert_ne!(first, second);
        assert_eq!(first, dir.join(naming::file_name("clip", 0, "mp4")));
        assert_eq!(fs::metadata(&first).unwrap().len(), 0, "a reservation stays as an empty file");
        assert_eq!(fs::read(&second).unwrap(), b"png");
        let third = reserve(&dir, "clip", "mp4").unwrap();
        assert_eq!(third, dir.join(naming::file_name("clip", 1, "mp4")));
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn saving_fills_the_reservation_with_webp_and_leaves_nothing_else() {
        let dir = env::temp_dir().join(format!("glimpse-save-ok-{}", std::process::id()));
        let shot = Shot { width: 2, height: 1, pixels: vec![0xFF11_2233, 0xFF44_5566] };
        let reserved = intended_path(&dir, "shot");
        let expected = encode_webp(&shot).unwrap();
        let saved = save_webp(SaveJob { id: 7, shot, folder: dir.clone(), stem: "shot".to_owned() }, |_| {});
        assert_eq!(saved.id, 7);
        assert_eq!(saved.result.as_deref(), Ok(reserved.as_path()));
        assert_eq!(fs::read(&reserved).unwrap(), expected);
        let names: Vec<_> = fs::read_dir(&dir).unwrap().map(|e| e.unwrap().file_name()).collect();
        assert_eq!(names, [reserved.file_name().unwrap()], "no temp file is left beside the saved one");
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn failed_save_removes_the_placeholder() {
        let dir = env::temp_dir().join(format!("glimpse-save-fail-{}", std::process::id()));
        let reserved = intended_path(&dir, "shot");
        // A zero-sized shot can't be encoded, so the save fails after the name was reserved.
        let shot = Shot { width: 0, height: 0, pixels: Vec::new() };
        let saved = save_webp(SaveJob { id: 1, shot, folder: dir.clone(), stem: "shot".to_owned() }, |_| {});
        assert!(saved.result.is_err());
        assert_eq!(saved.target, reserved);
        assert!(!reserved.exists());
        fs::remove_dir_all(dir).unwrap();
    }
}
