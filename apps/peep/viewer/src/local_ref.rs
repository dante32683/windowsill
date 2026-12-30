//! Which addresses inside a document Peep may load from disk. A Markdown or SVG file can name any path, and
//! Windows answers a UNC path (`\\host\share`, `//host/share`, `\\?\UNC\...`) by connecting over SMB, which hangs
//! on a dead host and hands the user's NTLM response to a live one. Peep never fetches from the network, so only
//! relative paths and paths on a local drive pass.

use std::path::{Component, Path, Prefix};
use windows::{Win32::Storage::FileSystem::GetDriveTypeW, core::PCWSTR};

/// `GetDriveTypeW`'s result for a network drive (winbase.h `DRIVE_REMOTE`).
const DRIVE_REMOTE: u32 = 4;

/// True if `reference`, a decoded path or `href` from a document, names something on this machine: a relative
/// path, or an absolute one on a local drive. False for UNC and device paths, URLs (`http:`, `https:`, `file:`),
/// any colon past a drive letter, and drives that are network mappings.
pub(crate) fn is_local_reference(reference: &str) -> bool {
    if !has_local_syntax(reference) {
        return false;
    }
    match Path::new(reference).components().next() {
        Some(Component::Prefix(prefix)) => match prefix.kind() {
            Prefix::Disk(letter) => !drive_is_remote(letter),
            _ => false,
        },
        _ => true,
    }
}

/// True if following `reference` from folder `base` would pass through a link (a symlink or junction) that points
/// off this machine, which `is_local_reference` can't see because it reads only the text. A folder of a cloned
/// repository can carry `assets -> \\host\share`, and opening `assets\a.png` would connect to the host. Walks the
/// path one name at a time with `symlink_metadata` and `read_link`, which don't follow the link, and stops at the
/// first name that doesn't exist. Call it after `is_local_reference` and before opening the path.
pub(crate) fn reaches_remote_link(base: &Path, reference: &Path) -> bool {
    let mut at = base.to_path_buf();
    for part in reference.components() {
        // An absolute reference replaces `at`, so the walk starts again from its root.
        at.push(part);
        let Ok(metadata) = std::fs::symlink_metadata(&at) else { return false };
        if metadata.file_type().is_symlink()
            && let Ok(target) = std::fs::read_link(&at)
            && link_target_is_remote(&target)
        {
            return true;
        }
    }
    false
}

/// True for a link target that is a UNC or device path, or on a network drive. Relative targets stay on the
/// link's own drive.
fn link_target_is_remote(target: &Path) -> bool {
    match target.components().next() {
        Some(Component::Prefix(prefix)) => match prefix.kind() {
            Prefix::Disk(letter) | Prefix::VerbatimDisk(letter) => drive_is_remote(letter),
            _ => true,
        },
        _ => false,
    }
}

/// The checks that need no system call: no leading double separator (UNC, `\\?\`, `\\.\`) and no colon except
/// the one after a drive letter.
fn has_local_syntax(reference: &str) -> bool {
    if reference.is_empty() || starts_with_double_separator(reference) {
        return false;
    }
    let bytes = reference.as_bytes();
    let drive_colon = (bytes.len() > 1 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':').then_some(1);
    bytes.iter().enumerate().all(|(i, &b)| b != b':' || Some(i) == drive_colon)
}

fn starts_with_double_separator(reference: &str) -> bool {
    let mut chars = reference.chars();
    let is_separator = |c: Option<char>| matches!(c, Some('\\' | '/'));
    is_separator(chars.next()) && is_separator(chars.next())
}

/// `reference` with its `%XX` escapes decoded (invalid escapes stay as written, bad UTF-8 becomes U+FFFD).
pub(crate) fn percent_decoded(reference: &str) -> String {
    let bytes = reference.as_bytes();
    let mut raw = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(hi), Some(lo)) = ((bytes[i + 1] as char).to_digit(16), (bytes[i + 2] as char).to_digit(16))
        {
            raw.push((hi * 16 + lo) as u8);
            i += 3;
        } else {
            raw.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&raw).into_owned()
}

/// True if the address is plainly a remote one, a URL or a UNC path, for wording the placeholder that stands in
/// for the image. Anything else Peep refuses (see `is_local_reference`) is just an image it couldn't load.
/// Checked after decoding, so `%5C%5Chost` counts. A Markdown destination `\\host\share\b.png` arrives with its
/// first backslash consumed as an escape, so one leading backslash counts too: a document that means a root-relative
/// path writes it with `/`.
pub(crate) fn is_remote(reference: &str) -> bool {
    let decoded = percent_decoded(reference);
    decoded.contains("://") || starts_with_double_separator(&decoded) || decoded.starts_with('\\')
}

fn drive_is_remote(letter: u8) -> bool {
    let root = [u16::from(letter), u16::from(b':'), u16::from(b'\\'), 0];
    // SAFETY: `root` is a NUL-terminated UTF-16 string that outlives the call.
    unsafe { GetDriveTypeW(PCWSTR(root.as_ptr())) == DRIVE_REMOTE }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unc_and_device_forms_are_refused() {
        for reference in [
            "//h/s/a.png",
            r"\\h\s\a.png",
            r"\\?\UNC\h\s\a.png",
            r"\\.\pipe\x",
            "/\\h/s/a.png",
            r"\\?\C:\a.png",
            "//192.0.2.1/share/a.png",
        ] {
            assert!(!is_local_reference(reference), "{reference}");
        }
    }

    #[test]
    fn urls_and_stray_colons_are_refused() {
        for reference in [
            "http://h/a.png",
            "https://h/a.png",
            "file://h/s/a.png",
            "file:///C:/a.png",
            "file:\\\\h\\s\\a.png",
            "a.png:stream",
            "dir/b:c.png",
            "C:\\x:y.png",
        ] {
            assert!(!is_local_reference(reference), "{reference}");
        }
    }

    #[test]
    fn placeholders_call_urls_and_unc_paths_remote() {
        for reference in ["http://h/a.png", "//h/s/a.png", r"\\h\s\a.png", r"\h\s\a.png", "%5C%5Ch/s/a.png"] {
            assert!(is_remote(reference), "{reference}");
        }
        for reference in ["a.png", "../a.png", r"C:\a.png", "/a.png"] {
            assert!(!is_remote(reference), "{reference}");
        }
    }

    #[test]
    fn link_targets_off_the_machine_are_remote() {
        for target in [r"\\h\s\d", r"\\?\UNC\h\s\d", r"\\.\pipe\x"] {
            assert!(link_target_is_remote(Path::new(target)), "{target}");
        }
        for target in [r"C:\Windows", r"\\?\C:\Windows", "sub", r"..\sub"] {
            assert!(!link_target_is_remote(Path::new(target)), "{target}");
        }
    }

    #[test]
    fn plain_and_missing_paths_pass_the_link_walk() {
        let base = std::env::temp_dir();
        assert!(!reaches_remote_link(&base, Path::new("peep-no-such-folder/a.png")));
        assert!(!reaches_remote_link(&base, Path::new(r"C:\Windows\notepad.exe")));
    }

    #[test]
    fn a_folder_symlink_to_a_share_is_found_without_connecting() {
        let dir = std::env::temp_dir().join(format!("peep-link-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        // Making the link needs the symlink privilege; without it there is nothing to check. 192.0.2.0/24 is
        // reserved for documentation, and creating a link never connects to its target anyway.
        if std::os::windows::fs::symlink_dir(r"\\192.0.2.1\share", dir.join("assets")).is_ok() {
            assert!(reaches_remote_link(&dir, Path::new("assets/a.png")));
            assert!(!reaches_remote_link(&dir, Path::new("other/a.png")));
            std::fs::remove_dir(dir.join("assets")).unwrap();
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn relative_and_local_drive_paths_pass() {
        for reference in ["a.png", "img/a.png", "../a.png", r"..\a b.png", "/a.png", r"C:\Windows\a.png"] {
            assert!(is_local_reference(reference), "{reference}");
        }
        assert!(!is_local_reference(""));
    }
}
