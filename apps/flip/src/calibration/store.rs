use super::{Calibration, Key};
use crate::batch::Cancellation;
use anyhow::{Context, Result};
use fs2::FileExt;
use std::{
    fs::{self, File},
    path::{Path, PathBuf},
    time::Duration,
};

const LOCK_POLL: Duration = Duration::from_millis(20);
const RENAME_RETRIES: u32 = 5;

/// Tests and portable runs can override the machine-local calibration store.
pub const PATH_OVERRIDE: &str = "FLIP_CALIBRATION_PATH";

pub fn default_path() -> Option<PathBuf> {
    if let Some(path) = std::env::var_os(PATH_OVERRIDE) {
        return Some(path.into());
    }
    Some(PathBuf::from(std::env::var_os("LOCALAPPDATA")?).join("Flip/calibration.json"))
}

pub fn read_valid(path: &Path, key: &Key) -> Option<Calibration> {
    let bytes = fs::read(path).ok()?;
    let calibration: Calibration = serde_json::from_slice(&bytes).ok()?;
    calibration.is_valid(key).then_some(calibration)
}

/// A sibling lock serializes CLI calibration and subsequent strike updates.
/// It is acquired cooperatively so a queued job remains cancellable.
pub(super) fn lock(path: &Path, cancellation: &Cancellation) -> Result<File> {
    cancellation.check()?;
    let directory = parent(path);
    fs::create_dir_all(directory)?;
    let mut name = path
        .file_name()
        .context("calibration file has no name")?
        .to_os_string();
    name.push(".lock");
    let file = File::options()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path.with_file_name(name))?;
    loop {
        cancellation.check()?;
        match file.try_lock_exclusive() {
            Ok(()) => return Ok(file),
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                std::thread::sleep(LOCK_POLL)
            }
            Err(error) => return Err(error).context("locking calibration"),
        }
    }
}

fn parent(path: &Path) -> &Path {
    path.parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
}

pub(super) fn write(
    path: &Path,
    contents: &Calibration,
    cancellation: &Cancellation,
) -> Result<()> {
    cancellation.check()?;
    let mut temp = tempfile::Builder::new()
        .prefix(".calibration-")
        .tempfile_in(parent(path))?;
    serde_json::to_writer_pretty(&mut temp, contents)?;
    temp.as_file().sync_all()?;
    for attempt in 0..=RENAME_RETRIES {
        cancellation.check()?;
        match temp.persist(path) {
            Ok(_) => return Ok(()),
            Err(error) if attempt < RENAME_RETRIES => {
                temp = error.file;
                std::thread::sleep(LOCK_POLL);
            }
            Err(error) => {
                return Err(error.error).with_context(|| format!("writing {}", path.display()));
            }
        }
    }
    unreachable!("persist returns on the last attempt")
}

/// Updates only a matching existing calibration; a conversion never creates one.
pub fn record(
    path: &Path,
    key: &Key,
    encoder: &str,
    failure: Option<&str>,
    cancellation: &Cancellation,
) -> Result<()> {
    let _lock = lock(path, cancellation)?;
    if let Some(mut calibration) = read_valid(path, key) {
        calibration.record(encoder, failure);
        write(path, &calibration, cancellation)?;
    }
    Ok(())
}
