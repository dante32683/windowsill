//! Opening a file for a viewer that keeps reading it while the preview is up, without getting in the way of
//! anyone else (rename, move, and delete stay possible) and without the 260-character path limit.
//!
//! WIC's `CreateDecoderFromFilename` takes no share mode, so the decoder's handle blocked renaming and deleting
//! the file being previewed; and several APIs (WIC, Windows.Storage, Media Foundation) only take paths up to
//! `MAX_PATH` unless the process opts into long paths. A COM stream made by `SHCreateStreamOnFileEx` with
//! `STGM_SHARE_DENY_NONE` fixes the first, and a `\\?\` path fixes the second.

use std::{
    os::windows::ffi::OsStrExt,
    path::{Path, PathBuf},
    sync::{
        Once,
        atomic::{AtomicU32, Ordering::Relaxed},
    },
};
use windows::{
    Win32::{
        Foundation::{CloseHandle, E_ACCESSDENIED, GENERIC_WRITE},
        Storage::FileSystem::{
            CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_DELETE,
            FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
        },
        System::{
            Com::{IStream, STGM_READ, STGM_SHARE_DENY_NONE},
            IO::DeviceIoControl,
            Ioctl::FSCTL_SET_REPARSE_POINT,
            Threading::{GetExitCodeProcess, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION},
        },
        UI::Shell::SHCreateStreamOnFileEx,
    },
    core::{HSTRING, Result},
};

/// `MAX_PATH` (windef.h): paths this long or longer, counting the terminating NUL, need the `\\?\` form for APIs
/// that don't opt into long paths.
const MAX_PATH_UNITS: usize = 260;
/// The prefix that turns off Win32 path parsing and its length limit, and the form of it for UNC paths.
const VERBATIM_PREFIX: &str = r"\\?\";
const VERBATIM_UNC_PREFIX: &str = r"\\?\UNC\";
const DEVICE_PREFIX: &str = r"\\.\";

/// True when `path` is too long for APIs that only take `MAX_PATH` characters.
pub(crate) fn is_long(path: &Path) -> bool {
    path.as_os_str().encode_wide().count() >= MAX_PATH_UNITS
}

/// `path` in the `\\?\` form when it is long, so the APIs that take a path string accept it; shorter paths come
/// back unchanged. The path is made absolute first, which also resolves `.` and `..` that the prefix would turn
/// into literal names.
pub(crate) fn extended(path: &Path) -> PathBuf {
    if !is_long(path) {
        return path.to_path_buf();
    }
    let Ok(absolute) = std::path::absolute(path) else { return path.to_path_buf() };
    let text = absolute.to_string_lossy();
    // Already verbatim (`\\?\`) or a device path (`\\.\`): the prefix is there, or doesn't apply.
    if text.starts_with(VERBATIM_PREFIX) || text.starts_with(DEVICE_PREFIX) {
        absolute
    } else if let Some(unc) = text.strip_prefix(r"\\") {
        PathBuf::from(format!("{VERBATIM_UNC_PREFIX}{unc}"))
    } else {
        PathBuf::from(format!("{VERBATIM_PREFIX}{text}"))
    }
}

/// `IO_REPARSE_TAG_MOUNT_POINT` (winnt.h): the reparse tag of a directory junction.
const IO_REPARSE_TAG_MOUNT_POINT: u32 = 0xA000_0003;
/// Bytes of a junction's reparse buffer before its path buffer: tag (4), data length (2), reserved (2), and the
/// substitute and print names' offsets and lengths (8). The data length counts everything after the first 8.
const JUNCTION_HEADER_BYTES: usize = 16;
const JUNCTION_DATA_LENGTH_SKIP: usize = 8;
/// `MAXIMUM_REPARSE_DATA_BUFFER_SIZE` (ntifs.h): the most a reparse point's data may hold.
const MAX_REPARSE_BYTES: usize = 16 * 1024;
/// The NT form of a path, which a junction's target is stored in.
const NT_PATH_PREFIX: &str = r"\??\";
/// Numbers the aliases of one process apart.
static ALIAS_COUNTER: AtomicU32 = AtomicU32::new(0);
/// The folder in the temp folder that holds every alias. An alias is named `<pid>-<n>` (plus the file's extension
/// for a hard link), so the sweep can tell whose it is.
const ALIAS_FOLDER: &str = "peep-alias";
static SWEEP: Once = Once::new();

/// A short path to a file whose own path is too long for an API that cannot take the `\\?\` form (the Media
/// Foundation engine opens its source itself and ignores a stream handed to it).
///
/// It is a hard link to the file in the temp folder when the file is on the same volume (a leaked one is just
/// another name for the file, and deleting it never touches the original), else a directory junction to the file's
/// folder, or for a file on a network share a directory symlink to its folder. A junction can outlive a killed process and still shows the user's folder, and a recursive delete that
/// follows links would reach through it, so `sweep_stale_aliases` removes the leftovers of dead processes.
pub(crate) struct ShortAlias {
    /// What `Drop` removes: the hard link, or the junction.
    entry: PathBuf,
    file: PathBuf,
}

impl ShortAlias {
    /// The file's short path.
    pub(crate) fn path(&self) -> &Path {
        &self.file
    }
}

impl Drop for ShortAlias {
    fn drop(&mut self) {
        remove_entry(&self.entry);
    }
}

/// Removes an alias: a junction through `remove_dir`, which removes the link and never follows it (and fails on
/// a real folder that has anything in it), or a hard link through `remove_file`.
fn remove_entry(entry: &Path) {
    if std::fs::remove_dir(entry).is_err() {
        let _ = std::fs::remove_file(entry);
    }
}

fn alias_folder() -> PathBuf {
    std::env::temp_dir().join(ALIAS_FOLDER)
}

/// An alias for a file whose path is long, or `None` when the path isn't long or no alias can be made (a share's
/// file needs a symlink, which takes Developer Mode or the symlink privilege); the caller then uses the path as is.
pub(crate) fn short_alias(path: &Path) -> Option<ShortAlias> {
    if !is_long(path) {
        return None;
    }
    let absolute = std::path::absolute(path).ok()?;
    let folder = alias_folder();
    std::fs::create_dir_all(&folder).ok()?;
    let name = format!("{}-{}", std::process::id(), ALIAS_COUNTER.fetch_add(1, Relaxed));
    hard_link_alias(&absolute, &folder, &name)
        .or_else(|| junction_alias(&absolute, &folder, &name))
        .or_else(|| symlink_alias(&absolute, &folder, &name))
}

/// A hard link `<folder>\<name>.<extension>` to `file`, which keeps the extension the engine picks its handler by.
/// None when the link can't be made (another volume, a file system without hard links).
fn hard_link_alias(file: &Path, folder: &Path, name: &str) -> Option<ShortAlias> {
    let mut link = folder.join(name);
    if let Some(extension) = file.extension() {
        link.set_extension(extension);
    }
    std::fs::hard_link(file, &link).ok()?;
    Some(ShortAlias { entry: link.clone(), file: link })
}

/// A junction `<folder>\<name>` to the folder that holds `file`; the alias is the same file name inside it.
fn junction_alias(file: &Path, folder: &Path, name: &str) -> Option<ShortAlias> {
    let (parent, file_name) = (file.parent()?, file.file_name()?);
    let text = parent.to_string_lossy();
    let local = text.strip_prefix(VERBATIM_PREFIX).unwrap_or(&text);
    if local.starts_with(r"\\") || local.starts_with(r"UNC\") {
        return None;
    }
    let buffer = junction_buffer(local)?;
    let entry = folder.join(name);
    std::fs::create_dir(&entry).ok()?;
    if set_junction(&entry, &buffer).is_err() {
        let _ = std::fs::remove_dir(&entry);
        return None;
    }
    let file = entry.join(file_name);
    Some(ShortAlias { entry, file })
}

/// The folder holding `file` when it is on a network share, in plain `\\host\share\...` form (a verbatim
/// `\\?\UNC\host\...` path becomes that), or None for a local path.
fn unc_folder(file: &Path) -> Option<PathBuf> {
    let parent = file.parent()?.to_string_lossy();
    let rest = parent.strip_prefix(VERBATIM_UNC_PREFIX).or_else(|| {
        let plain = parent.strip_prefix(r"\\")?;
        (!plain.starts_with(['?', '.'])).then_some(plain)
    })?;
    Some(PathBuf::from(format!(r"\\{rest}")))
}

/// A directory symbolic link `<folder>\<name>` to the share folder that holds `file`; the alias is the same file
/// name inside it. A junction can't point at a share, a hard link can't cross to one, and a symlink can. Creating
/// one never contacts the host. None for a local path, or when the process may not create symlinks (without
/// Developer Mode or the privilege); the caller then uses the path as is.
fn symlink_alias(file: &Path, folder: &Path, name: &str) -> Option<ShortAlias> {
    let target = unc_folder(file)?;
    let entry = folder.join(name);
    std::os::windows::fs::symlink_dir(target, &entry).ok()?;
    let file = entry.join(file.file_name()?);
    Some(ShortAlias { entry, file })
}

/// Removes the aliases that processes which have since ended left behind, once per process. `remove_dir` never
/// follows a junction, so this can't reach the folders the junctions point at.
pub(crate) fn sweep_stale_aliases() {
    SWEEP.call_once(|| sweep_folder(&alias_folder()));
}

fn sweep_folder(folder: &Path) {
    let Ok(entries) = std::fs::read_dir(folder) else { return };
    for entry in entries.flatten() {
        let owner = entry.file_name().to_str().and_then(|name| name.split(['-', '.']).next()?.parse::<u32>().ok());
        if owner.is_some_and(|pid| !process_is_running(pid)) {
            remove_entry(&entry.path());
        }
    }
}

/// True if a process with this id is running. One that can't be opened because access is denied (a protected or
/// elevated process) is running; any other failure means the id isn't in use.
fn process_is_running(pid: u32) -> bool {
    // SAFETY: plain calls; the handle is closed once, and the exit code is written to a local.
    unsafe {
        let handle = match OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) {
            Ok(handle) => handle,
            Err(error) => return error.code() == E_ACCESSDENIED,
        };
        let mut code = 0;
        let alive = GetExitCodeProcess(handle, &mut code).is_ok() && code == STILL_ACTIVE_EXIT_CODE;
        let _ = CloseHandle(handle);
        alive
    }
}

/// The exit code `GetExitCodeProcess` reports for a process that hasn't ended (`STILL_ACTIVE`, minwinbase.h).
const STILL_ACTIVE_EXIT_CODE: u32 = 259;

/// The reparse buffer of a junction to the local folder `target` (a drive path such as `D:\a\b`), or `None` if it
/// would not fit in a reparse point.
fn junction_buffer(target: &str) -> Option<Vec<u8>> {
    let substitute: Vec<u16> = format!("{NT_PATH_PREFIX}{target}").encode_utf16().collect();
    let substitute_bytes = substitute.len() * size_of::<u16>();
    // Both the substitute name and the empty print name end in a NUL.
    let path_buffer_bytes = substitute_bytes + 2 * size_of::<u16>();
    if JUNCTION_HEADER_BYTES + path_buffer_bytes > MAX_REPARSE_BYTES {
        return None;
    }
    let data_length = JUNCTION_HEADER_BYTES - JUNCTION_DATA_LENGTH_SKIP + path_buffer_bytes;
    let print_offset = substitute_bytes + size_of::<u16>();
    let mut buffer = Vec::with_capacity(JUNCTION_HEADER_BYTES + path_buffer_bytes);
    buffer.extend(IO_REPARSE_TAG_MOUNT_POINT.to_le_bytes());
    // The casts below fit: the whole buffer is under MAX_REPARSE_BYTES.
    for field in [data_length as u16, 0, 0, substitute_bytes as u16, print_offset as u16, 0] {
        buffer.extend(field.to_le_bytes());
    }
    buffer.extend(substitute.iter().flat_map(|unit| unit.to_le_bytes()));
    buffer.extend([0; 2 * size_of::<u16>()]);
    Some(buffer)
}

/// Turns the empty folder `folder` into a junction described by `buffer`.
fn set_junction(folder: &Path, buffer: &[u8]) -> Result<()> {
    // SAFETY: plain call with a valid NUL-terminated path. Backup semantics let it open a folder, and the
    // reparse flag stops it from following a link that might already be there.
    let handle = unsafe {
        CreateFileW(
            &HSTRING::from(folder.as_os_str()),
            GENERIC_WRITE.0,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            None,
            OPEN_EXISTING,
            FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT,
            None,
        )?
    };
    // SAFETY: `handle` is the open folder; the input buffer is a complete REPARSE_DATA_BUFFER for a mount point,
    // read only for the length given; there is no output buffer.
    let result = unsafe {
        DeviceIoControl(handle, FSCTL_SET_REPARSE_POINT, Some(buffer.as_ptr().cast()), buffer.len() as u32, None, 0, None, None)
    };
    // SAFETY: the handle was opened above and is closed once.
    let _ = unsafe { CloseHandle(handle) };
    result
}

/// A read-only stream on `path` that lets other programs read, write, rename, and delete the file meanwhile.
pub(crate) fn open_stream(path: &Path) -> Result<IStream> {
    let path = HSTRING::from(extended(path).as_os_str());
    // SAFETY: plain call with a valid NUL-terminated path; no template stream, and the file is not created.
    unsafe { SHCreateStreamOnFileEx(&path, (STGM_READ | STGM_SHARE_DENY_NONE).0, FILE_ATTRIBUTE_NORMAL.0, false, None) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn short_paths_are_left_alone_and_long_ones_get_the_prefix() {
        let short = Path::new(r"C:\a\b.png");
        assert_eq!(extended(short), short);
        let long = format!(r"C:\{}\x.png", "d".repeat(300));
        assert_eq!(extended(Path::new(&long)), PathBuf::from(format!(r"\\?\{long}")));
        let unc = format!(r"\\host\share\{}\x.png", "d".repeat(300));
        assert_eq!(extended(Path::new(&unc)), PathBuf::from(format!(r"\\?\UNC\host\share\{}\x.png", "d".repeat(300))));
        let verbatim = format!(r"\\?\C:\{}\x.png", "d".repeat(300));
        assert_eq!(extended(Path::new(&verbatim)), PathBuf::from(&verbatim));
        assert!(is_long(Path::new(&long)) && !is_long(short));
        let device = format!(r"\\.\{}", "d".repeat(300));
        assert_eq!(extended(Path::new(&device)), PathBuf::from(&device));
    }

    #[test]
    fn a_stream_leaves_the_file_free_to_rename_and_delete() {
        let dir = std::env::temp_dir().join(format!("peep-shared-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("a.bin");
        std::fs::write(&file, b"data").unwrap();
        let stream = open_stream(&file).unwrap();
        std::fs::rename(&file, dir.join("b.bin")).expect("rename while open");
        std::fs::OpenOptions::new().write(true).open(dir.join("b.bin")).expect("write open while open");
        std::fs::remove_file(dir.join("b.bin")).expect("delete while open");
        drop(stream);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A file under a path over 260 characters, and the root folder to delete afterward.
    fn long_path_file(tag: &str) -> (PathBuf, PathBuf) {
        let mut dir = std::env::temp_dir().join(format!("peep-alias-test-{tag}-{}", std::process::id()));
        let root = dir.clone();
        while dir.as_os_str().len() < 300 {
            dir.push("d".repeat(50));
        }
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("a.bin");
        std::fs::write(&file, b"data").unwrap();
        (file, root)
    }

    #[test]
    fn a_short_alias_reaches_a_file_below_a_path_over_260_characters() {
        let (file, root) = long_path_file("link");
        let alias = short_alias(&file).expect("alias for a long path");
        assert!(!is_long(alias.path()));
        assert_eq!(std::fs::read(alias.path()).unwrap(), b"data");
        assert!(alias.path().extension().is_some_and(|e| e == "bin"), "the extension survives");
        let link = alias.path().to_path_buf();
        drop(alias);
        assert!(!link.exists(), "the alias is removed");
        assert!(file.exists(), "its target is untouched");
        let _ = std::fs::remove_dir_all(&root);
        assert!(short_alias(Path::new(r"C:\a\b.wav")).is_none(), "short paths need none");
    }

    #[test]
    fn a_junction_alias_reaches_the_file_and_leaves_the_folder_alone() {
        let (file, root) = long_path_file("junction");
        let folder = std::env::temp_dir().join(format!("peep-alias-test-junctions-{}", std::process::id()));
        std::fs::create_dir_all(&folder).unwrap();
        let alias = junction_alias(&file, &folder, "1-1").expect("junction to a local folder");
        assert_eq!(std::fs::read(alias.path()).unwrap(), b"data");
        drop(alias);
        assert!(!folder.join("1-1").exists());
        assert!(file.exists(), "the folder the junction pointed at is untouched");
        let unc = Path::new(r"\\host\share\d\x.wav");
        assert!(junction_alias(unc, &folder, "1-2").is_none(), "network paths get none");
        let _ = std::fs::remove_dir_all(&folder);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_long_share_path_gets_a_short_symlink_alias_without_connecting() {
        let unc = format!(r"\\192.0.2.1\share\{}\x.wav", "d".repeat(300));
        assert_eq!(unc_folder(Path::new(&unc)), Some(PathBuf::from(format!(r"\\192.0.2.1\share\{}", "d".repeat(300)))));
        let verbatim = format!(r"\\?\UNC\192.0.2.1\share\{}\x.wav", "d".repeat(300));
        assert_eq!(unc_folder(Path::new(&verbatim)), unc_folder(Path::new(&unc)));
        assert_eq!(unc_folder(Path::new(r"C:\a\b.wav")), None);
        assert_eq!(unc_folder(Path::new(r"\\?\C:\a\b.wav")), None);
        let folder = std::env::temp_dir().join(format!("peep-alias-test-symlinks-{}", std::process::id()));
        std::fs::create_dir_all(&folder).unwrap();
        // Making the link needs the symlink privilege; without it there is nothing to check. 192.0.2.0/24 is
        // reserved for documentation, and creating a link never connects to its target.
        if let Some(alias) = symlink_alias(Path::new(&unc), &folder, "1-1") {
            assert!(!is_long(alias.path()));
            assert!(alias.path().extension().is_some_and(|e| e == "wav"), "the extension survives");
            let entry = folder.join("1-1");
            assert!(std::fs::symlink_metadata(&entry).unwrap().file_type().is_symlink());
            drop(alias);
            assert!(std::fs::symlink_metadata(&entry).is_err(), "the alias is removed");
        }
        assert!(symlink_alias(Path::new(r"C:\a\b.wav"), &folder, "1-2").is_none(), "local paths get none");
        let _ = std::fs::remove_dir_all(&folder);
    }

    #[test]
    fn the_sweep_removes_a_dead_process_junction_without_touching_its_target() {
        let (file, root) = long_path_file("sweep");
        let folder = std::env::temp_dir().join(format!("peep-alias-test-sweep-{}", std::process::id()));
        std::fs::create_dir_all(&folder).unwrap();
        // Process ids are multiples of four, so this one is never in use.
        let dead = format!("{}-0", u32::MAX - 3);
        let live = format!("{}-0", std::process::id());
        let stale = junction_alias(&file, &folder, &dead).unwrap();
        let current = junction_alias(&file, &folder, &live).unwrap();
        std::mem::forget(stale);
        sweep_folder(&folder);
        assert!(!folder.join(&dead).exists(), "a dead process's alias is swept");
        assert!(folder.join(&live).exists(), "a running process's alias stays");
        assert!(file.exists(), "the target is untouched");
        drop(current);
        let _ = std::fs::remove_dir_all(&folder);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn the_sweep_removes_a_dead_process_hard_link_without_touching_its_target() {
        let (file, root) = long_path_file("hard-link-sweep");
        let folder = std::env::temp_dir().join(format!("peep-alias-test-hard-link-sweep-{}", std::process::id()));
        std::fs::create_dir_all(&folder).unwrap();
        // Process ids are multiples of four, so this one is never in use.
        let dead = format!("{}-0", u32::MAX - 3);
        let alias = hard_link_alias(&file, &folder, &dead).expect("same-volume test file gets a hard link");
        let entry = alias.path().to_path_buf();
        std::mem::forget(alias);

        sweep_folder(&folder);
        let removed = std::fs::symlink_metadata(&entry).is_err();
        let original = std::fs::read(&file).ok();
        let _ = std::fs::remove_dir_all(&folder);
        let _ = std::fs::remove_dir_all(&root);

        assert!(removed, "a dead process's hard-link alias is swept");
        assert_eq!(original.as_deref(), Some(b"data".as_slice()), "the original file remains intact");
    }

    #[test]
    fn a_stream_opens_a_file_below_a_path_over_260_characters() {
        let mut dir = std::env::temp_dir().join(format!("peep-long-{}", std::process::id()));
        let root = dir.clone();
        while dir.as_os_str().len() < 300 {
            dir.push("d".repeat(50));
        }
        // Rust's own file functions add the prefix themselves.
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("a.bin");
        std::fs::write(&file, b"data").unwrap();
        let result = open_stream(&file);
        let _ = std::fs::remove_dir_all(&root);
        result.expect("stream on a long path");
    }
}
