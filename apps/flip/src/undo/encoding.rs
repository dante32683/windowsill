//! The encode scavenger shares undo's volume lock, but never recovers or edits journals.
use super::*;
use std::time::Duration;

pub(crate) fn private_registry(path: &Path) -> Result<()> {
    platform::private_dir(path)
}

pub(crate) fn created(file: &File) -> Result<u64> {
    platform::created(file)
}

pub(crate) fn store_root(input: &Path, options: &StoreOptions) -> Result<PathBuf> {
    Ok(std::path::absolute(root(input, options)?)?)
}

pub(crate) fn remove_stale(
    path: &Path,
    expected: &Identity,
    created: u64,
    root: Option<&Path>,
    now: SystemTime,
    grace: Duration,
) -> Result<bool> {
    // Never create an undo store for a pre-journal encode. If one exists, hold its lock until deletion.
    let existing_root = match root {
        Some(root) => match fs::symlink_metadata(root) {
            Ok(_) => Some(root),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(error) => return Err(error.into()),
        },
        None => None,
    };
    let _store_lock = if let Some(root) = existing_root {
        platform::private_dir(root)?;
        let lock = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(root.join("lock"))?;
        if FileExt::try_lock_exclusive(&lock).is_err() {
            return Ok(false);
        }
        for entry in fs::read_dir(root)? {
            let journal = entry?.path();
            // Malformed, quarantined, or unreadable state is ambiguous: leave encoding data alone.
            if journal
                .extension()
                .is_some_and(|ext| ext.to_string_lossy().starts_with("quarantine-"))
            {
                return Ok(false);
            }
            if journal.extension().is_some_and(|ext| ext == "json") {
                let record: Record =
                    serde_json::from_reader(std::io::BufReader::new(File::open(&journal)?))?;
                if !record.well_formed() || record.id == *expected || record.temp_path == path {
                    return Ok(false);
                }
            }
        }
        Some(lock)
    } else {
        None
    };
    let file = match protected(path) {
        Ok(file) => file,
        Err(error)
            if error
                .downcast_ref::<std::io::Error>()
                .is_some_and(|e| e.kind() == std::io::ErrorKind::NotFound) =>
        {
            return Ok(true);
        }
        Err(error) => return Err(error),
    };
    check_source(path, &file)?;
    ensure!(
        identity(&file)? == *expected && platform::created(&file)? == created,
        "encoding temporary identity changed: {}",
        path.display()
    );
    if now
        .duration_since(file.metadata()?.modified()?)
        .unwrap_or_default()
        < grace
    {
        return Ok(false);
    }
    platform::delete_owned(&file, path)?;
    Ok(true)
}
