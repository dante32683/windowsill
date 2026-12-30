//! Search actions belong to the executable, never to the search library.
use anyhow::{Context, Result, bail, ensure};
pub use sill::launch::win32_unsafe_name;
use sill::launch::{OPEN_FAILED, UNSAFE_NAME_REFUSED};
use std::{
    ffi::{OsStr, OsString},
    os::windows::ffi::{OsStrExt, OsStringExt},
    path::{Path, PathBuf},
};
use windows::Win32::{
    Foundation::{GlobalFree, HANDLE, HWND},
    System::{
        DataExchange::{
            CloseClipboard, EmptyClipboard, GetClipboardData, IsClipboardFormatAvailable,
            OpenClipboard, SetClipboardData,
        },
        Memory::{GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalUnlock},
    },
    UI::Shell::DROPFILES,
};

#[derive(Clone, Copy)]
pub enum Action {
    Open,
    /// Windows' "Open with" dialog for a file.
    OpenWith,
    EditSettings,
    Reveal,
    CopyFile,
    CopyPath,
}

struct Clipboard;
impl Drop for Clipboard {
    fn drop(&mut self) {
        unsafe {
            // Drop cannot return an error; the process no longer uses the open clipboard.
            let _ = CloseClipboard();
        }
    }
}
fn clipboard(hwnd: HWND) -> Result<Clipboard> {
    unsafe {
        OpenClipboard(Some(hwnd)).context("The clipboard is busy")?;
    }
    Ok(Clipboard)
}

fn put(hwnd: HWND, format: u32, bytes: &[u8]) -> Result<()> {
    let _clipboard = clipboard(hwnd)?;
    unsafe {
        // Allocate before clearing: an allocation failure must preserve the old clipboard.
        let memory = GlobalAlloc(GMEM_MOVEABLE, bytes.len())?;
        let pointer = GlobalLock(memory);
        if pointer.is_null() {
            // Failed transfer leaves ownership here; freeing is best-effort cleanup.
            let _ = GlobalFree(Some(memory));
            bail!("Could not prepare the clipboard");
        }
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), pointer.cast(), bytes.len());
        // GlobalUnlock reports zero on the normal final unlock as well as failure.
        let _ = GlobalUnlock(memory);
        if let Err(error) = EmptyClipboard() {
            // Failed transfer leaves ownership here; freeing is best-effort cleanup.
            let _ = GlobalFree(Some(memory));
            return Err(error.into());
        }
        if let Err(error) = SetClipboardData(format, Some(HANDLE(memory.0))) {
            // Failed transfer leaves ownership here; freeing is best-effort cleanup.
            let _ = GlobalFree(Some(memory));
            return Err(error.into());
        }
    }
    Ok(())
}

// Win32 standard clipboard formats (CF_UNICODETEXT and CF_HDROP).
const TEXT_FORMAT: u32 = 13;
const FILE_DROP_FORMAT: u32 = 15;
pub fn read_text(hwnd: HWND) -> Result<Option<String>> {
    if unsafe { IsClipboardFormatAvailable(TEXT_FORMAT) }.is_err() {
        return Ok(None);
    }
    let _clipboard = clipboard(hwnd)?;
    unsafe {
        let memory = GetClipboardData(TEXT_FORMAT)?;
        let global = windows::Win32::Foundation::HGLOBAL(memory.0);
        let pointer = GlobalLock(global).cast::<u16>();
        ensure!(!pointer.is_null(), "Could not read the clipboard");
        let size = windows::Win32::System::Memory::GlobalSize(global) / size_of::<u16>();
        let units = std::slice::from_raw_parts(pointer, size);
        let text = decode_clipboard_utf16(units);
        // GlobalUnlock reports zero on the normal final unlock as well as failure.
        let _ = GlobalUnlock(global);
        Ok(Some(text))
    }
}

// Pasting into the search box tolerates bad UTF-16 (lossy decoding): inspect only the
// GlobalSize-bounded allocation and stop at its first NUL, even when the producer omitted one.
fn decode_clipboard_utf16(units: &[u16]) -> String {
    let length = units.iter().position(|c| *c == 0).unwrap_or(units.len());
    String::from_utf16_lossy(&units[..length])
}
fn encode_cf_unicode(units: impl Iterator<Item = u16>) -> Vec<u8> {
    units.chain([0]).flat_map(u16::to_le_bytes).collect()
}
fn encode_hdrop(path: &Path) -> Vec<u8> {
    // DROPFILES uses a double-NUL-terminated list of UTF-16 paths. The units go out as the path holds them, so a
    // name with a lone surrogate stays that name.
    let paths: Vec<u8> = path
        .as_os_str()
        .encode_wide()
        .chain([0, 0])
        .flat_map(u16::to_le_bytes)
        .collect();
    let header = DROPFILES {
        pFiles: size_of::<DROPFILES>() as u32,
        fWide: true.into(),
        ..Default::default()
    };
    let mut bytes = vec![0; size_of::<DROPFILES>() + paths.len()];
    unsafe {
        std::ptr::copy_nonoverlapping(
            (&header as *const DROPFILES).cast::<u8>(),
            bytes.as_mut_ptr(),
            size_of::<DROPFILES>(),
        );
    }
    bytes[size_of::<DROPFILES>()..].copy_from_slice(&paths);
    bytes
}

/// What an action did on the worker. Clipboard writes finish on the window thread, which owns the clipboard
/// (`copy`); the worker only checks the file first.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Done {
    Finished,
    NeedsClipboard,
}

/// The existence check, the name checks, and the shell call for `action`. Always runs on an action worker,
/// never for the clipboard write itself.
/// Runs `action` on `path`; `near` is the popup's window handle, whose monitor a new Explorer window goes to.
pub fn run(action: Action, path: &Path, near: isize) -> Result<Done> {
    if matches!(action, Action::EditSettings) {
        crate::config::ensure_settings(path)?;
    }
    let dotted = win32_unsafe_name(path);
    ensure!(
        exists_exact(path),
        "This file is no longer at {}",
        path.display()
    );
    match action {
        Action::CopyPath => Ok(Done::NeedsClipboard),
        // Explorer's paste resolves the dropped path the same normalized way as Open.
        Action::CopyFile if dotted => Err(dot_name_refusal()),
        Action::CopyFile => Ok(Done::NeedsClipboard),
        Action::Open | Action::EditSettings if dotted => Err(dot_name_refusal()),
        Action::Open | Action::EditSettings => open(path, near).map(|()| Done::Finished),
        Action::OpenWith if dotted => Err(dot_name_refusal()),
        Action::OpenWith if path.is_dir() => Err(anyhow::Error::new(ActionFailure(
            "Only a file opens with another app",
        ))),
        Action::OpenWith => shell_execute(
            "open",
            OsStr::new(sill::launch::OPEN_WITH_PROGRAM),
            OsStr::new(&sill::launch::open_with_arguments(path)),
            Action::OpenWith,
        )
        .map(|()| Done::Finished),
        // Explorer can't select these names at all, so the folder opens without a selection.
        Action::Reveal if dotted => {
            let parent = path.parent().filter(|parent| !win32_unsafe_name(parent));
            let parent = parent.ok_or_else(dot_name_refusal)?;
            in_new_window(parent, None, near, Action::Reveal).map(|()| Done::Finished)
        }
        Action::Reveal => reveal(path, near).map(|()| Done::Finished),
    }
}

/// The clipboard half of Copy file and Copy path, on the window thread.
pub fn copy(hwnd: HWND, action: Action, path: &Path) -> Result<()> {
    match action {
        Action::CopyFile => put(hwnd, FILE_DROP_FORMAT, &encode_hdrop(path)),
        _ => put(
            hwnd,
            TEXT_FORMAT,
            &encode_cf_unicode(path.as_os_str().encode_wide()),
        ),
    }
}

fn dot_name_refusal() -> anyhow::Error {
    anyhow::Error::new(ActionFailure(UNSAFE_NAME_REFUSED))
}

/// `path` in the extended form that Win32 passes through untouched, so a name ending in a dot or space reaches
/// its own file and not a sibling: `\\?\C:\x` for a drive path, `\\?\UNC\server\share\x` for a network path. A
/// path already in a `\\?\` or `\\.\` form stays as it is.
pub fn extended_path(path: &Path) -> PathBuf {
    let units: Vec<u16> = path.as_os_str().encode_wide().collect();
    // Prefixes are ASCII, so one unit per character.
    let starts = |prefix: &str| {
        prefix
            .encode_utf16()
            .eq(units.iter().copied().take(prefix.len()))
    };
    let (prefix, rest) = if starts(r"\\?\") || starts(r"\\.\") {
        return path.to_path_buf();
    } else if starts(r"\\") {
        (r"\\?\UNC\", &units[2..])
    } else {
        (r"\\?\", &units[..])
    };
    let extended: Vec<u16> = prefix.encode_utf16().chain(rest.iter().copied()).collect();
    PathBuf::from(OsString::from_wide(&extended))
}

/// Whether the file at exactly this name exists: through the extended form for a name Win32 would shorten.
pub fn exists_exact(path: &Path) -> bool {
    if win32_unsafe_name(path) {
        extended_path(path).exists()
    } else {
        path.exists()
    }
}

/// Opens a file with its default app, or a folder in a new Explorer window on the monitor of `near` (the popup's
/// window handle). Explorer reuses a window that already shows the folder, even one on another monitor or virtual
/// desktop (and Windows then switches desktops), so folders go through `sill::launch::folder_window`.
pub(super) fn open(path: &Path, near: isize) -> Result<()> {
    if !path.is_dir() {
        return shell_execute("open", path.as_os_str(), OsStr::new(""), Action::Open);
    }
    in_new_window(path, None, near, Action::Open)
}

/// Shows `path` selected in its folder, in a new Explorer window on the monitor of `near`. A drive has no folder
/// above it, so it opens on its own.
fn reveal(path: &Path, near: isize) -> Result<()> {
    match path.parent() {
        Some(folder) => in_new_window(folder, Some(path), near, Action::Reveal),
        None => in_new_window(path, None, near, Action::Reveal),
    }
}

/// Needs a COM apartment on the calling thread, which the action worker sets up. Explorer opens the window, so it
/// passes on none of the resident's UIAccess (`sill::launch`); the only failure is Explorer not taking the request.
fn in_new_window(folder: &Path, select: Option<&Path>, near: isize, action: Action) -> Result<()> {
    sill::launch::folder_window(folder, select, near)
        .map_err(|error| failure(action, &format!("Explorer didn't open the folder: {error}")))
}

/// Starts `file` from the desktop's Explorer (`sill::launch`), never from Scout's own process: a handler Scout
/// started itself could inherit the resident's UIAccess (a packaged app such as Photos did on a desktop PC). It waits
/// for Explorer to take the request; the worker thread absorbs a slow or stuck one. Explorer shows its own
/// dialogs (an app picker for an unknown type), so the only failure here is Explorer not taking the request.
fn shell_execute(verb: &str, file: &OsStr, arguments: &OsStr, action: Action) -> Result<()> {
    sill::launch::run_with(verb, file, arguments).map_err(|error| {
        failure(
            action,
            &format!("Explorer didn't take the {verb} request: {error}"),
        )
    })
}

/// The notice for a launch Explorer refused, with `detail` for scout.log.
fn failure(action: Action, detail: &str) -> anyhow::Error {
    let notice = match action {
        Action::Reveal => "Couldn't show this file in its folder",
        _ => OPEN_FAILED,
    };
    anyhow::Error::new(ActionFailure(notice)).context(detail.to_owned())
}

#[derive(Debug)]
struct ActionFailure(&'static str);
impl std::fmt::Display for ActionFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.0)
    }
}
impl std::error::Error for ActionFailure {}

impl Action {
    /// The status-slot sentence for a failed action. Checks the disk, so it belongs on a worker.
    pub fn failure(self, error: &anyhow::Error, path: &Path) -> &'static str {
        if matches!(self, Self::EditSettings) {
            return sill::about::OPEN_SETTINGS_FAILED;
        }
        if let Some(failure) = error.downcast_ref::<ActionFailure>() {
            return failure.0;
        }
        if !exists_exact(path) {
            return "Couldn't find this file. It may have moved";
        }
        match self {
            Self::Open | Self::OpenWith => OPEN_FAILED,
            Self::EditSettings => sill::about::OPEN_SETTINGS_FAILED,
            Self::Reveal => "Couldn't show this file in its folder",
            Self::CopyFile => "Couldn't copy this file",
            Self::CopyPath => "Couldn't copy this path",
        }
    }

    /// The notice for a clipboard write that failed on the window thread (no disk access).
    pub fn clipboard_failure(self) -> &'static str {
        match self {
            Self::CopyFile => "Couldn't copy this file",
            _ => "Couldn't copy this path",
        }
    }

    /// What the status slot says while this action is still running after the indicator delay.
    pub fn pending_label(self) -> &'static str {
        match self {
            Self::Open | Self::OpenWith | Self::EditSettings => "Opening",
            Self::Reveal => "Showing in folder",
            Self::CopyFile | Self::CopyPath => "Copying",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn clipboard_text_preserves_unicode_and_stops_at_the_first_nul() {
        let encoded = encode_cf_unicode("A😀".encode_utf16());
        let mut units: Vec<_> = encoded
            .as_chunks::<2>()
            .0
            .iter()
            .map(|b| u16::from_le_bytes([b[0], b[1]]))
            .collect();
        assert_eq!(units.last(), Some(&0));
        units.push(b'x' as u16);
        assert_eq!(decode_clipboard_utf16(&units), "A😀");
        assert_eq!(decode_clipboard_utf16(&[]), "");
        assert_eq!(decode_clipboard_utf16(&[0xD800]), "�");
        assert_eq!(decode_clipboard_utf16(&[b'a' as u16]), "a");
    }
    #[test]
    fn file_drop_has_a_wide_header_and_double_terminator() {
        let bytes = encode_hdrop(Path::new(r"C:\Files\😀.txt"));
        let header = unsafe { bytes.as_ptr().cast::<DROPFILES>().read_unaligned() };
        assert_eq!(header.pFiles as usize, size_of::<DROPFILES>());
        assert!(header.fWide.as_bool());
        let units: Vec<_> = bytes[size_of::<DROPFILES>()..]
            .as_chunks::<2>()
            .0
            .iter()
            .map(|b| u16::from_le_bytes([b[0], b[1]]))
            .collect();
        assert!(units.ends_with(&[0, 0]));
        assert_eq!(decode_clipboard_utf16(&units), r"C:\Files\😀.txt");
    }
    #[test]
    fn a_lone_surrogate_in_a_path_reaches_the_clipboard_and_extended_form_unchanged() {
        let name = OsString::from_wide(&[b'a' as u16, 0xD800, b'.' as u16]);
        let path = Path::new(r"C:\x").join(&name);
        let units = |bytes: &[u8]| -> Vec<u16> {
            bytes
                .as_chunks::<2>()
                .0
                .iter()
                .map(|b| u16::from_le_bytes([b[0], b[1]]))
                .collect()
        };
        let drop = encode_hdrop(&path);
        assert!(units(&drop[size_of::<DROPFILES>()..]).contains(&0xD800));
        let text = units(&encode_cf_unicode(path.as_os_str().encode_wide()));
        assert!(text.contains(&0xD800) && !text.contains(&0xFFFD));
        let extended: Vec<u16> = extended_path(&path).as_os_str().encode_wide().collect();
        assert!(extended.starts_with(&r"\\?\C:\x\a".encode_utf16().collect::<Vec<_>>()));
        assert!(extended.contains(&0xD800));
    }
    #[test]
    fn action_notices_keep_short_reasons_without_native_details() {
        let error = anyhow::Error::new(ActionFailure("Couldn't open this file. Access was denied"))
            .context("ShellExecuteExW returned 5");
        assert_eq!(
            Action::Open.failure(&error, Path::new(".")),
            "Couldn't open this file. Access was denied"
        );
        assert_eq!(
            Action::CopyPath.failure(&anyhow::anyhow!("HRESULT 0x80004005"), Path::new(".")),
            "Couldn't copy this path"
        );
    }
    #[test]
    fn names_ending_in_a_dot_or_space_are_unsafe() {
        // The cases themselves are `sill::launch`'s; Scout's actions use the same check.
        assert!(win32_unsafe_name(Path::new(r"C:\x\b.txt.")));
        assert!(!win32_unsafe_name(Path::new(r"C:\x\.gitignore")));
    }
    #[test]
    fn extended_paths_cover_drive_network_and_already_extended_forms() {
        let extended = |path: &str| {
            extended_path(Path::new(path))
                .to_string_lossy()
                .into_owned()
        };
        assert_eq!(extended(r"C:\x\b.txt."), r"\\?\C:\x\b.txt.");
        assert_eq!(extended(r"\\srv\share\x."), r"\\?\UNC\srv\share\x.");
        assert_eq!(extended(r"\\?\C:\x\b.txt."), r"\\?\C:\x\b.txt.");
        assert_eq!(extended(r"\\?\UNC\srv\share"), r"\\?\UNC\srv\share");
        assert_eq!(extended(r"\\.\C:\x"), r"\\.\C:\x");
    }
    #[test]
    fn a_dotted_name_is_refused_before_it_can_reach_its_sibling() {
        let dir = tempfile::tempdir().unwrap();
        let sibling = dir.path().join("b.txt");
        std::fs::write(&sibling, "x").unwrap();
        let dotted = PathBuf::from(format!("{}.", sibling.display()));
        // Plain Win32 resolves the dotted name to `b.txt`; exactly, it isn't there yet.
        assert!(!exists_exact(&dotted));
        assert!(run(Action::Open, &dotted, 0).is_err());
        std::fs::write(extended_path(&dotted), "y").unwrap();
        assert!(exists_exact(&dotted));
        for action in [Action::Open, Action::CopyFile, Action::OpenWith] {
            let error = run(action, &dotted, 0).unwrap_err();
            assert_eq!(action.failure(&error, &dotted), UNSAFE_NAME_REFUSED);
        }
        // Copy path is the text itself, which is exact.
        assert_eq!(
            run(Action::CopyPath, &dotted, 0).unwrap(),
            Done::NeedsClipboard
        );
        assert_eq!(
            run(Action::CopyFile, &sibling, 0).unwrap(),
            Done::NeedsClipboard
        );
        // Remove through the extended form: plain removal would delete the sibling.
        std::fs::remove_file(extended_path(&dotted)).unwrap();
    }
}
