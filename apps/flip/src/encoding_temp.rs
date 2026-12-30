//! Crash ownership for encodes and GIF palettes, independent of undo's transaction journal.
use crate::undo::{self, Identity, StoreOptions};
use anyhow::{Context, Result, ensure};
use fs2::FileExt;
use serde::{Deserialize, Serialize};
use std::{
    fs::{self, File, OpenOptions},
    io::{Read, Write},
    ops::Deref,
    path::{Path, PathBuf},
    sync::Once,
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tempfile::TempPath;
use uuid::Uuid;

// A full day preserves interrupted work for inspection and avoids treating a slow encode as stale.
const STALE_GRACE: Duration = Duration::from_secs(24 * 60 * 60);
// Windows paths can be 32,767 UTF-16 units; JSON escaping two paths can exceed that many bytes.
// This generous metadata-read bound limits malformed records, never the encoded file or input.
const MAX_RECORD_BYTES: u64 = 1024 * 1024;
static SWEEP: Once = Once::new();

#[derive(Serialize, Deserialize)]
struct Record {
    version: u32,
    token: Uuid,
    output: PathBuf,
    identity: Identity,
    created: u64,
    started: u64,
    store: Option<PathBuf>,
}

/// Held through encode and the entire undo commit, including its journal handoff.
pub(crate) struct Ownership {
    _lock: File,
    _record: TempPath,
}

/// Both fields are `Some` from `new` until `into_parts` or `Drop` takes them.
pub(crate) struct Output {
    path: Option<TempPath>,
    ownership: Option<Ownership>,
}
impl Output {
    pub(crate) fn new(
        dir: &Path,
        extension: &str,
        journal: Option<(&Path, &StoreOptions)>,
    ) -> Result<Self> {
        let root = registry()?;
        SWEEP.call_once(|| sweep(&root, SystemTime::now()));
        Self::new_in(&root, dir, extension, journal)
    }

    fn new_in(
        root: &Path,
        dir: &Path,
        extension: &str,
        journal: Option<(&Path, &StoreOptions)>,
    ) -> Result<Self> {
        ensure!(
            !extension.is_empty() && extension.bytes().all(|b| b.is_ascii_alphanumeric()),
            "invalid encoding temporary extension"
        );
        let token = Uuid::new_v4();
        let output = tempfile::Builder::new()
            .prefix(&format!(".flip-{token}-"))
            .suffix(&format!(".{extension}"))
            .tempfile_in(fs::canonicalize(dir)?)?;
        let store = journal
            .map(|(input, options)| undo::encoding::store_root(input, options))
            .transpose()?;
        let record = Record {
            version: 1,
            token,
            output: output.path().to_owned(),
            identity: undo::identity(output.as_file())?,
            created: undo::encoding::created(output.as_file())?,
            started: SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs(),
            store,
        };
        let marker = tempfile::Builder::new()
            .prefix(&format!("{token}-"))
            .suffix(".json")
            .tempfile_in(root)?;
        let (mut lock, marker) = marker.into_parts();
        FileExt::lock_exclusive(&lock)?;
        serde_json::to_writer(&mut lock, &record)?;
        lock.flush()?;
        lock.sync_all()
            .context("saving encoding temporary ownership")?;
        Ok(Self {
            path: Some(output.into_temp_path()),
            ownership: Some(Ownership {
                _lock: lock,
                _record: marker,
            }),
        })
    }

    pub(crate) fn into_parts(mut self) -> (TempPath, Ownership) {
        let parts = (self.path.take(), self.ownership.take());
        let (Some(path), Some(ownership)) = parts else {
            unreachable!("an Output's parts are taken only once")
        };
        (path, ownership)
    }

    fn path(&self) -> &Path {
        self.path
            .as_deref()
            .expect("an Output's path is present until into_parts")
    }
}
impl Drop for Output {
    /// A discarded output (an error, a cancel) is deleted with its ownership record. If the delete fails (a media
    /// process that outlived its stop deadline still holds it open), the record stays on disk, unlocked, so the
    /// next sweep removes the file once it is stale and its identity still matches.
    fn drop(&mut self) {
        let (Some(path), Some(ownership)) = (self.path.take(), self.ownership.take()) else {
            return;
        };
        match path.close() {
            Ok(()) => drop(ownership),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => drop(ownership),
            Err(_) => {
                let Ownership { _lock, mut _record } = ownership;
                _record.disable_cleanup(true);
            }
        }
    }
}
impl Deref for Output {
    type Target = Path;
    fn deref(&self) -> &Path {
        self.path()
    }
}
impl AsRef<Path> for Output {
    fn as_ref(&self) -> &Path {
        self.path()
    }
}

/// Replaces the registry folder (default `%LOCALAPPDATA%\Flip\encoding`), as `FLIP_UNDO_ROOT` replaces the undo
/// store; its parent must exist or be creatable. Tests that convert, in Flip and in the crates that convert through
/// it (preview-card, Stash), set it with `isolate_registry_for_tests`; Flip's unit tests use `unit_test_registry`
/// without it.
const ROOT_OVERRIDE: &str = "FLIP_ENCODING_ROOT";

/// The folder `test_process_folder` made, for `delete_test_process_folder`.
static TEST_PROCESS_FOLDER: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();

/// For test processes only: one temporary folder for this process's shared test state, made by the first call and
/// deleted as the process ends. Rust drops no statics, so a `TempDir` in one would leave its folder behind in every
/// run; the C runtime runs `atexit` functions when `main` returns, which is how a test binary whose tests all passed
/// ends. A failed run ends through `ExitProcess`, which skips them, and leaves the folder to look into.
fn test_process_folder() -> &'static Path {
    unsafe extern "C" {
        /// The C runtime's `atexit`; 0 when the function was registered.
        safe fn atexit(function: extern "C" fn()) -> std::ffi::c_int;
    }
    extern "C" fn delete_test_process_folder() {
        if let Some(folder) = TEST_PROCESS_FOLDER.get() {
            // Nothing is left to report to at exit; a folder that won't go stays in the temp folder.
            let _ = fs::remove_dir_all(folder);
        }
    }
    TEST_PROCESS_FOLDER.get_or_init(|| {
        let folder = tempfile::tempdir().expect("a temporary folder for the tests' shared state");
        // Registering fails only when memory runs out; the folder then stays, as after a failed run.
        atexit(delete_test_process_folder);
        folder.keep()
    })
}

/// For test processes only: points `FLIP_ENCODING_ROOT` at one temporary folder for the whole process, so its
/// conversions keep their ownership records out of the real `%LOCALAPPDATA%\Flip\encoding`. Every test that
/// converts calls it first; CLI children started afterwards inherit the variable. Returns the folder holding the
/// registry, which lives until the process ends (`test_process_folder`); tests may keep other shared files in it.
#[doc(hidden)]
pub fn isolate_registry_for_tests() -> &'static Path {
    static SET: Once = Once::new();
    let folder = test_process_folder();
    // SAFETY: set once, before any conversion in this process reads it; every later call returns the same folder
    // without writing the environment again.
    SET.call_once(|| unsafe { std::env::set_var(ROOT_OVERRIDE, folder.join("encoding")) });
    folder
}

/// One temporary registry for this unit-test process, so no unit test writes into the real one.
#[cfg(test)]
fn unit_test_registry() -> PathBuf {
    test_process_folder().join("encoding")
}

fn registry() -> Result<PathBuf> {
    let over = std::env::var_os(ROOT_OVERRIDE).map(PathBuf::from);
    #[cfg(test)]
    let over = over.or_else(|| Some(unit_test_registry()));
    if let Some(root) = over {
        if let Some(parent) = root.parent() {
            fs::create_dir_all(parent)?;
        }
        undo::encoding::private_registry(&root)?;
        return Ok(root);
    }
    #[cfg(windows)]
    let base = std::env::var_os("LOCALAPPDATA").context("LOCALAPPDATA is unavailable")?;
    #[cfg(not(windows))]
    let base = std::env::var_os("HOME").context("HOME is unavailable")?;
    let app = PathBuf::from(base).join("Flip");
    fs::create_dir_all(&app)?;
    let root = app.join("encoding");
    undo::encoding::private_registry(&root)?;
    Ok(root)
}

/// One streaming pass per converting process; no directory tree or user-folder scan.
fn sweep(root: &Path, now: SystemTime) {
    let entries = match fs::read_dir(root) {
        Ok(entries) => entries,
        Err(error) => {
            log_cleanup(
                root,
                &format!("Opening encoding ownership records needs attention: {error}"),
            );
            return;
        }
    };
    for entry in entries {
        let result = entry
            .map_err(anyhow::Error::from)
            .and_then(|entry| sweep_record(&entry.path(), now));
        if let Err(error) = result {
            log_cleanup(
                root,
                &format!("Cleaning an encoding temporary needs attention: {error:#}"),
            );
        }
    }
}

/// Library housekeeping must not contaminate the CLI's JSON progress stream.
fn log_cleanup(root: &Path, message: &str) {
    // 64 KiB keeps hundreds of diagnostics for inspection without unbounded per-launch growth.
    const MAX_LOG_BYTES: u64 = 64 * 1024;
    let path = root.join("cleanup.log");
    let full = fs::metadata(&path).is_ok_and(|m| m.len() >= MAX_LOG_BYTES);
    let file = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(full)
        .append(!full)
        .open(path);
    if let Ok(mut file) = file {
        let _ = writeln!(file, "{message}");
    }
}

fn sweep_record(path: &Path, now: SystemTime) -> Result<()> {
    if path.extension().is_none_or(|extension| extension != "json") {
        return Ok(());
    }
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error.into()),
    };
    // A fresh marker can still be between creation and its owner's first write/lock.
    if now.duration_since(metadata.modified()?).unwrap_or_default() < STALE_GRACE {
        return Ok(());
    }
    let lock = match OpenOptions::new().read(true).write(true).open(path) {
        Ok(lock) => lock,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error.into()),
    };
    undo::check_source(path, &lock)?;
    if FileExt::try_lock_exclusive(&lock).is_err() {
        return Ok(()); // Another conversion still owns it, however long it has run.
    }
    ensure!(
        lock.metadata()?.len() <= MAX_RECORD_BYTES,
        "ownership record is too large"
    );
    let record: Record =
        serde_json::from_reader(std::io::BufReader::new((&lock).take(MAX_RECORD_BYTES)))?;
    let prefix = format!(".flip-{}-", record.token);
    ensure!(
        record.version == 1
            && record.output.is_absolute()
            && record
                .output
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with(&prefix))
            && path
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with(&format!("{}-", record.token)))
            && record
                .store
                .as_ref()
                .is_none_or(|store| store.is_absolute()),
        "invalid encoding temporary ownership"
    );
    let started = UNIX_EPOCH
        .checked_add(Duration::from_secs(record.started))
        .context("invalid encoding ownership timestamp")?;
    if now.duration_since(started).unwrap_or_default() < STALE_GRACE {
        return Ok(());
    }
    let removed = undo::encoding::remove_stale(
        &record.output,
        &record.identity,
        record.created,
        record.store.as_deref(),
        now,
        STALE_GRACE,
    )?;
    if removed {
        // Close before unlinking on Windows; each marker has one dead owner's random name.
        drop(lock);
        fs::remove_file(path)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests;
