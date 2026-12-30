//! Writing a small state or settings file so a crash, a full disk, or a held file can never leave it half written.
//! Every app's state and settings writes go through here (Stash's history and assets, Peep's pins, the preview
//! card's sizes, and the update check's state), so there is one staging rule to get right.
//!
//! Scout's index settings (`apps/scout/index/src/settings.rs`) keep their own writer on purpose: they live in a
//! SYSTEM-owned, admin-only folder that must already exist with its trusted DACL when the file is written, so
//! that writer never creates the folder (this one does) and renames with `MOVEFILE_WRITE_THROUGH`; and the index
//! service shouldn't build this UI crate for one file operation.

use std::{
    fs,
    io::{self, Write},
    path::Path,
    sync::atomic::{AtomicU64, Ordering},
    time::Duration,
};

/// How often a rename Windows refused with "Access is denied" is tried in all, and the wait between tries. Two
/// renames onto the same name at once (Stash's two image jobs for one hash, both writing the same bytes) make
/// `MoveFileExW` fail that way while the other one lands; so can a scanner holding the old file for a moment.
const RENAME_ATTEMPTS: usize = 5;
const RENAME_RETRY: Duration = Duration::from_millis(10);

/// `FILE_ATTRIBUTE_REPARSE_POINT`: a symlink or junction (winnt.h).
const REPARSE_POINT: u32 = 0x400;

/// What a write guarantees beyond the default (the default suits a file in the user's own profile).
#[derive(Clone, Copy, Debug, Default)]
pub struct Options {
    /// Refuse, with an error, when the folder or the file is a reparse point (a symlink or junction): for a folder
    /// other accounts can write that a higher-integrity process writes into, where a planted link could aim the
    /// write elsewhere. Without it a link at the file's name is replaced by the new file, never written through.
    pub refuse_links: bool,
}

/// Whether `path` exists as a reparse point (a symlink or junction).
pub fn is_reparse_point(path: &Path) -> bool {
    use std::os::windows::fs::MetadataExt;
    fs::symlink_metadata(path).is_ok_and(|m| m.file_attributes() & REPARSE_POINT != 0)
}

/// Writes `path` whole through `write`: into a new temporary file beside it (so the rename stays on one volume),
/// flushed to disk, then renamed over it. The folder is created when missing. The live file is never truncated;
/// the rename (`fs::rename`, which is `MoveFileExW` with `MOVEFILE_REPLACE_EXISTING`) replaces an existing file
/// with no delete-then-rename gap, and is retried briefly when refused. On any failure the old file stays as it
/// was and the temporary file is removed.
pub fn write_atomic(
    path: &Path,
    write: impl FnOnce(&mut fs::File) -> io::Result<()>,
) -> io::Result<()> {
    write_atomic_with(path, Options::default(), write)
}

/// `write_atomic` with the extra guarantees in `options`.
pub fn write_atomic_with(
    path: &Path,
    options: Options,
    write: impl FnOnce(&mut fs::File) -> io::Result<()>,
) -> io::Result<()> {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let folder = path
        .parent()
        .filter(|folder| !folder.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    fs::create_dir_all(folder)?;
    if options.refuse_links {
        for checked in [folder, path] {
            if is_reparse_point(checked) {
                return Err(io::Error::other(format!(
                    "{} is a reparse point, so it is left alone",
                    checked.display()
                )));
            }
        }
    }
    let stem = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    // A unique name, created exclusively: `create_new` opens with `FILE_FLAG_OPEN_REPARSE_POINT`, so a link planted
    // at the name (even a dangling one) is never followed; the name is skipped instead.
    let (temp, mut file) = loop {
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        let temp = path.with_file_name(format!(".{stem}-{}-{id}.tmp", std::process::id()));
        match fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp)
        {
            Ok(file) => break (temp, file),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error),
        }
    };
    // The data must reach the disk before the rename: NTFS journals the rename but not the data, so after a power
    // cut an unflushed file can come back zero-length under its final name.
    let result = write(&mut file).and_then(|()| file.sync_all());
    // Close before the rename or removal: Windows may otherwise refuse either.
    drop(file);
    let result = result.and_then(|()| rename_retrying(&temp, path));
    if result.is_err() {
        let _ = fs::remove_file(&temp);
    }
    result
}

/// `write_atomic` of `bytes`.
pub fn write_bytes_atomic(path: &Path, bytes: &[u8]) -> io::Result<()> {
    write_atomic(path, |file| file.write_all(bytes))
}

/// `write_atomic_with` of `bytes`.
pub fn write_bytes_atomic_with(path: &Path, options: Options, bytes: &[u8]) -> io::Result<()> {
    write_atomic_with(path, options, |file| file.write_all(bytes))
}

/// `fs::rename`, retried while Windows refuses it with "Access is denied" (std maps `ERROR_ACCESS_DENIED` to
/// `PermissionDenied`).
fn rename_retrying(from: &Path, to: &Path) -> io::Result<()> {
    let mut result = fs::rename(from, to);
    for _ in 1..RENAME_ATTEMPTS {
        match &result {
            Err(error) if error.kind() == io::ErrorKind::PermissionDenied => {
                std::thread::sleep(RENAME_RETRY);
                result = fs::rename(from, to);
            }
            _ => break,
        }
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_partial_staging_write_leaves_the_original_and_no_temp() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.json");
        let original = br#"{"hotkey":"Win+F","index":"native"}"#;
        fs::write(&path, original).unwrap();
        let result = write_atomic(&path, |file| {
            file.write_all(b"{ half-written")?;
            Err(io::Error::other("injected disk-full failure"))
        });
        assert!(result.is_err());
        assert_eq!(fs::read(&path).unwrap(), original);
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[test]
    fn a_write_replaces_the_file_and_leaves_no_temp() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.txt");
        fs::write(&path, "old").unwrap();
        write_bytes_atomic(&path, b"new").unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"new");
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[test]
    fn a_write_creates_a_missing_folder() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a").join("b").join("state.txt");
        write_bytes_atomic(&path, b"new").unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"new");
    }

    #[test]
    fn concurrent_writes_of_one_file_use_distinct_temporary_files() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("image.png");
        let bytes = vec![42; 1024 * 1024];
        std::thread::scope(|scope| {
            let jobs: Vec<_> = (0..4)
                .map(|_| scope.spawn(|| write_bytes_atomic(&path, &bytes)))
                .collect();
            for job in jobs {
                job.join().unwrap().unwrap();
            }
        });
        assert_eq!(fs::read(&path).unwrap(), bytes);
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    /// A link at the file's name, or a linked folder, is refused under `refuse_links` and its target left alone;
    /// without it the link itself is replaced. Making a junction needs no rights; a file symlink needs Developer
    /// Mode or elevation, so that half is skipped where Windows refuses it.
    #[test]
    fn refuse_links_leaves_a_linked_folder_and_a_linked_file_alone() {
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("real");
        fs::create_dir(&real).unwrap();
        let junction = dir.path().join("linked");
        let made = std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(&junction)
            .arg(&real)
            .output()
            .unwrap();
        assert!(made.status.success(), "mklink /J failed");
        let refuse = Options { refuse_links: true };
        assert!(write_bytes_atomic_with(&junction.join("state.json"), refuse, b"x").is_err());
        assert_eq!(fs::read_dir(&real).unwrap().count(), 0);

        let target = real.join("victim.txt");
        fs::write(&target, "victim").unwrap();
        let link = dir.path().join("state.json");
        if std::os::windows::fs::symlink_file(&target, &link).is_err() {
            return;
        }
        assert!(write_bytes_atomic_with(&link, refuse, b"x").is_err());
        assert_eq!(fs::read(&target).unwrap(), b"victim");
        write_bytes_atomic(&link, b"x").unwrap();
        assert_eq!(fs::read(&target).unwrap(), b"victim");
        assert!(!is_reparse_point(&link));
        assert_eq!(fs::read(&link).unwrap(), b"x");
    }
}
