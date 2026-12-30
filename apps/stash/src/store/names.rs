//! File paths between Windows (arbitrary 16-bit units) and the history file's JSON text.
//!
//! NTFS doesn't require names to be valid UTF-16, so a copied path can hold a lone surrogate. In memory a `PathBuf`
//! keeps it, but JSON strings can't, and a lossy conversion gave every such unit U+FFFD: the saved path named a
//! file that doesn't exist, and two different names collapsed to one text (and one fingerprint). So each lone
//! surrogate maps to its own private-use character (Supplementary Private Use Area-A) in the saved text and in
//! the fingerprint, and maps back when a path is loaded. This is Scout's scheme (`apps/scout/src/names.rs`) and
//! the Scout index's, so the suite reads such names one way: keep the values in step (`tests::stand_ins_match_scout`
//! pins them).
use std::{ffi::OsString, os::windows::ffi::OsStrExt, os::windows::ffi::OsStringExt, path::Path};

/// First and last UTF-16 surrogate code units.
const SURROGATE_FIRST: u16 = 0xD800;
const SURROGATE_LAST: u16 = 0xDFFF;
/// The private-use character a lone surrogate maps to is this plus the unit's distance from `SURROGATE_FIRST`
/// (Scout's `STAND_IN_BASE`).
const STAND_IN_BASE: u32 = 0xF_0000;

/// The text of `path`, each lone surrogate replaced by its own stand-in character.
pub fn from_os(path: &Path) -> String {
    char::decode_utf16(path.as_os_str().encode_wide()).map(|c| c.unwrap_or_else(|e| stand_in(e.unpaired_surrogate()))).collect()
}

fn stand_in(unit: u16) -> char {
    // Every value in range is a valid scalar: STAND_IN_BASE + 0x7FF is below the plane's last character.
    char::from_u32(STAND_IN_BASE + u32::from(unit - SURROGATE_FIRST)).unwrap_or(char::REPLACEMENT_CHARACTER)
}

/// The real path for saved text: what to hand to every file call, so a name with a lone surrogate reopens.
pub fn to_os(text: &str) -> OsString {
    let mut units = Vec::with_capacity(text.len());
    let mut buffer = [0u16; 2];
    for c in text.chars() {
        let offset = (c as u32).wrapping_sub(STAND_IN_BASE);
        if offset <= u32::from(SURROGATE_LAST - SURROGATE_FIRST) {
            units.push(SURROGATE_FIRST + offset as u16);
        } else {
            units.extend_from_slice(c.encode_utf16(&mut buffer));
        }
    }
    OsString::from_wide(&units)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn path_with(unit: u16) -> PathBuf {
        PathBuf::from(OsString::from_wide(&[b'C' as u16, b':' as u16, b'\\' as u16, b'a' as u16, unit]))
    }

    #[test]
    fn stand_ins_match_scout() {
        assert_eq!(from_os(&path_with(0xD800)), "C:\\a\u{F0000}");
        assert_eq!(from_os(&path_with(0xDFFF)), "C:\\a\u{F07FF}");
    }

    #[test]
    fn lone_surrogates_stay_distinct_and_round_trip() {
        let (low, high) = (path_with(0xD800), path_with(0xD801));
        assert_ne!(from_os(&low), from_os(&high), "two names must not collapse");
        assert_eq!(PathBuf::from(to_os(&from_os(&low))), low);
        assert_eq!(PathBuf::from(to_os(&from_os(&high))), high);
    }

    #[test]
    fn valid_text_is_unchanged() {
        let text = "C:\\é\u{1F600}\u{E000}a b";
        assert_eq!(from_os(Path::new(text)), text);
        assert_eq!(to_os(text), OsString::from(text));
    }
}
