//! Dragging the card's file out of the title row as the shell's own data object, so it can be dropped into a chat,
//! an email, another folder, or any app that takes files. Glimpse's card drag (`apps/glimpse/src/app.rs`,
//! `drag_file`) works the same way.

use std::{
    env, fs, io,
    os::windows::fs::MetadataExt,
    path::{Path, PathBuf},
    time::{Duration, SystemTime},
};
use windows::{
    Win32::{
        Foundation::E_FAIL,
        System::{
            Com::IDataObject,
            Ole::{DROPEFFECT, DROPEFFECT_COPY, DROPEFFECT_LINK, DROPEFFECT_NONE},
        },
        UI::Shell::{BHID_DataObject, IShellItem, SHCreateItemFromParsingName, SHDoDragDrop},
    },
    core::{HSTRING, Result},
};

/// What the title row's icon drags out.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DragOut {
    /// The file itself (copy or link, never move).
    File(PathBuf),
    /// A copy of an app's private file under a readable name (Stash's saved image), written to the temp folder
    /// when the drag starts and offered as a copy only, so nothing can link to or take the original.
    CopyOf { file: PathBuf, name: String },
}

/// The temp folder the `CopyOf` copies go to; each drag replaces the file of the same name.
const COPY_FOLDER: &str = "windowsill-drag";
// Drop targets can keep a copy after the drag. Keep at least a full day before best-effort cleanup (health R4).
const COPY_GRACE: Duration = Duration::from_secs(24 * 60 * 60);
// Win32 FILE_ATTRIBUTE_REPARSE_POINT: never prune or write through a redirected temp folder/file.
const REPARSE_POINT: u32 = 0x400;

/// Prunes only recognized, day-old copies. Each host calls this at startup, and each new copy prunes again.
/// Unrecognized files, directories, and reparse points are left alone. Locked copies retry on the next prune.
pub fn clear_copies() {
    prune_copies(&env::temp_dir().join(COPY_FOLDER), SystemTime::now());
}

/// The only generated display-name family currently passed by a CopyOf host (Stash). Keep this exact so
/// unrelated files placed in the temp folder are never treated as ours, including legacy drag copies.
fn copy_name(name: &str) -> bool {
    let Some(size) = name.strip_prefix("Image ").and_then(|name| name.strip_suffix(".png")) else { return false };
    let Some((width, height)) = size.split_once('x') else { return false };
    let dimension = |part: &str| part.parse::<u32>().is_ok_and(|value| value.to_string() == part);
    dimension(width) && dimension(height)
}

fn plain_folder(folder: &Path) -> bool {
    fs::symlink_metadata(folder).is_ok_and(|meta| meta.is_dir() && meta.file_attributes() & REPARSE_POINT == 0)
}

fn prune_copies(folder: &Path, now: SystemTime) {
    if !plain_folder(folder) {
        return;
    }
    let Ok(entries) = fs::read_dir(folder) else { return };
    for entry in entries.flatten() {
        let path = entry.path();
        if !entry.file_name().to_str().is_some_and(copy_name) {
            continue;
        }
        let Ok(meta) = fs::symlink_metadata(&path) else { continue };
        let old = meta.modified().ok().and_then(|time| now.duration_since(time).ok()).is_some_and(|age| age > COPY_GRACE);
        if meta.is_file() && meta.file_attributes() & REPARSE_POINT == 0 && old {
            let _ = fs::remove_file(path);
        }
    }
}

/// Runs the shell's drag-and-drop loop until the button is released, and says whether anything took the drop.
/// Returns when the drag ends, so the caller is busy for as long as the user holds the file.
pub fn drag(out: &DragOut) -> Result<bool> {
    match out {
        DragOut::File(path) => drag_file(path, DROPEFFECT_COPY | DROPEFFECT_LINK),
        DragOut::CopyOf { file, name } => {
            let copy = copy_for_drag(file, name).map_err(|error| windows::core::Error::new(E_FAIL, error.to_string()))?;
            drag_file(&copy, DROPEFFECT_COPY)
        }
    }
}

/// Copies `file` to the temp folder as `name` (its own file name only, so a name can't climb out of the folder).
fn copy_for_drag(file: &Path, name: &str) -> io::Result<PathBuf> {
    copy_for_drag_in(file, name, &env::temp_dir().join(COPY_FOLDER))
}

fn copy_for_drag_in(file: &Path, name: &str, folder: &Path) -> io::Result<PathBuf> {
    let name = Path::new(name).file_name().ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "no file name"))?;
    fs::create_dir_all(folder)?;
    if !plain_folder(folder) {
        return Err(io::Error::other("drag folder is redirected"));
    }
    prune_copies(folder, SystemTime::now());
    let copy = folder.join(name);
    if let Ok(meta) = fs::symlink_metadata(&copy)
        && (!meta.is_file() || meta.file_attributes() & REPARSE_POINT != 0)
    {
        return Err(io::Error::other("drag copy is redirected or isn't a regular file"));
    }
    fs::copy(file, &copy)?;
    // CopyFile preserves the source's last-write time on Windows. The grace starts at this drag, even when
    // its saved source is months old or this display name was used before.
    fs::File::options().write(true).open(&copy)?.set_modified(SystemTime::now())?;
    Ok(copy)
}

fn drag_file(path: &Path, allowed: DROPEFFECT) -> Result<bool> {
    // SAFETY: the shell item and data object live until the synchronous drag loop returns.
    unsafe {
        let item: IShellItem = SHCreateItemFromParsingName(&HSTRING::from(path.as_os_str()), None)?;
        let data: IDataObject = item.BindToHandler(None, &BHID_DataObject)?;
        let effect = SHDoDragDrop(None, &data, None, allowed)?;
        Ok(effect != DROPEFFECT_NONE)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pruning_keeps_recent_foreign_and_directory_entries() {
        let dir = tempfile::tempdir().unwrap();
        let old = dir.path().join("Image 100x200.png");
        let recent = dir.path().join("Image 300x400.png");
        let foreign = dir.path().join("notes.png");
        let nested = dir.path().join("Image 1x1.png");
        let now = SystemTime::now();
        for path in [&old, &recent, &foreign] {
            fs::write(path, b"keep unless old and ours").unwrap();
        }
        let aged = now - COPY_GRACE - Duration::from_secs(1);
        for path in [&old, &foreign] {
            fs::File::options().write(true).open(path).unwrap().set_modified(aged).unwrap();
        }
        fs::create_dir(&nested).unwrap();
        fs::write(nested.join("user-file"), b"keep").unwrap();
        prune_copies(dir.path(), now);
        assert!(!old.exists());
        assert!(recent.exists() && foreign.exists() && nested.join("user-file").exists());
        for name in ["Image 1x2.png", "Image 4294967295x0.png"] {
            assert!(copy_name(name));
        }
        for name in ["Image ax2.png", "Image 1x2.png.bak", "Image 1x2x3.png", "Image 4294967296x2.png"] {
            assert!(!copy_name(name));
        }
    }

    #[test]
    fn copies_at_the_grace_boundary_or_with_future_times_are_kept() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("Image 10x20.png");
        fs::write(&path, b"png").unwrap();
        let modified = fs::metadata(&path).unwrap().modified().unwrap();
        prune_copies(dir.path(), modified + COPY_GRACE);
        assert!(path.exists());
        prune_copies(dir.path(), modified - Duration::from_secs(1));
        assert!(path.exists());
    }

    #[test]
    #[ignore = "creates Windows symlinks; needs Developer Mode or elevation; scratch files only"]
    fn pruning_never_follows_a_copy_or_folder_link() {
        let dir = tempfile::tempdir().unwrap();
        let outside = dir.path().join("outside");
        let copies = dir.path().join(COPY_FOLDER);
        fs::create_dir(&outside).unwrap();
        fs::create_dir(&copies).unwrap();
        let target = outside.join("Image 10x20.png");
        fs::write(&target, b"user file").unwrap();
        let now = SystemTime::now();
        fs::File::options().write(true).open(&target).unwrap().set_modified(now - COPY_GRACE * 2).unwrap();
        let link = copies.join("Image 10x20.png");
        std::os::windows::fs::symlink_file(&target, &link).unwrap();
        prune_copies(&copies, now);
        assert!(fs::symlink_metadata(&link).unwrap().file_type().is_symlink());
        assert_eq!(fs::read(&target).unwrap(), b"user file");
        assert!(copy_for_drag_in(&target, "Image 10x20.png", &copies).is_err());
        let folder_link = dir.path().join("redirected-drag-folder");
        std::os::windows::fs::symlink_dir(&outside, &folder_link).unwrap();
        prune_copies(&folder_link, now);
        assert!(target.exists());
        assert!(copy_for_drag_in(&target, "Image 20x30.png", &folder_link).is_err());
    }

    #[test]
    fn a_copy_for_dragging_keeps_only_the_names_last_part() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("0123abcd.png");
        fs::write(&file, b"png").unwrap();
        fs::File::options().write(true).open(&file).unwrap().set_modified(SystemTime::now() - COPY_GRACE * 2).unwrap();
        let folder = dir.path().join(COPY_FOLDER);
        let copy = copy_for_drag_in(&file, r"..\..\Stash image.png", &folder).unwrap();
        assert_eq!(copy, folder.join("Stash image.png"));
        assert_eq!(fs::read(&copy).unwrap(), b"png");
        let written = fs::metadata(&copy).unwrap().modified().unwrap();
        assert!(written.elapsed().unwrap() < COPY_GRACE);
        fs::remove_file(copy).unwrap();
        assert!(copy_for_drag_in(&file, "", &folder).is_err());
    }

    /// `cargo test -p preview-card --release --lib health_bench_drag_copy -- --ignored --nocapture`. The busy rounds
    /// copy while another thread writes and flushes 64 MiB files to the same disk without pause.
    #[test]
    #[ignore = "synthetic disk-copy timing probe; no window, input, or installed files"]
    fn health_bench_drag_copy() {
        use std::io::Write;
        use std::sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
        };
        use std::time::Instant;
        let dir = tempfile::tempdir().unwrap();
        let busy = Arc::new(AtomicBool::new(true));
        let mut writer = None;
        // A 16 MiB clipboard PNG is at the read limit; a saved PNG encoded from a large DIB may be larger.
        for (load, mib) in [("idle", 16), ("idle", 64), ("busy", 16), ("busy", 64)] {
            if load == "busy" && writer.is_none() {
                let (busy, path) = (busy.clone(), dir.path().join("load.bin"));
                writer = Some(std::thread::spawn(move || {
                    let chunk = vec![0xa5u8; 1024 * 1024];
                    while busy.load(Ordering::Acquire) {
                        let mut file = fs::File::create(&path).unwrap();
                        for _ in 0..64 {
                            file.write_all(&chunk).unwrap();
                        }
                        file.sync_all().unwrap();
                    }
                }));
                std::thread::sleep(std::time::Duration::from_millis(500));
            }
            let source = dir.path().join("source.png");
            let mut file = fs::File::create(&source).unwrap();
            let chunk = [0x5a; 64 * 1024];
            for _ in 0..mib * 16 {
                file.write_all(&chunk).unwrap();
            }
            file.sync_all().unwrap();
            drop(file);
            for round in 1..=3 {
                let start = Instant::now();
                let copy = copy_for_drag_in(&source, "Image 10x20.png", &dir.path().join(COPY_FOLDER)).unwrap();
                println!(
                    "shared-4 disk={load} copy_mib={mib} round={round} elapsed_ms={:.3}",
                    start.elapsed().as_secs_f64() * 1000.0
                );
                assert_eq!(fs::metadata(copy).unwrap().len(), mib as u64 * 1024 * 1024);
            }
        }
        busy.store(false, Ordering::Release);
        writer.unwrap().join().unwrap();
    }
}
