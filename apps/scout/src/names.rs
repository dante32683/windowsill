//! File names between Windows (arbitrary 16-bit units) and Scout's `String` paths.
//!
//! NTFS doesn't require names to be valid UTF-16, so a name can hold a lone surrogate. Result paths are `String`s
//! all the way through ranking, history, and the rows, so each lone surrogate maps to its own private-use
//! character (Supplementary Private Use Area-A) and maps back at the Win32 boundary (`to_os`). Decoding lossily
//! gave every such unit U+FFFD: two names collapsed to one row, and Open, Reveal, and Copy used a name that
//! didn't exist. This is the same scheme as the index's (`index/src/names.rs`), so a name from Everything and
//! one from the index read the same. Keep the two in step: `tests::stand_ins_match_the_index_scheme` pins the
//! values.
use std::{ffi::OsString, path::Path};

/// First and last UTF-16 surrogate code units.
const SURROGATE_FIRST: u16 = 0xD800;
const SURROGATE_LAST: u16 = 0xDFFF;
/// The private-use character a lone surrogate maps to is this plus the unit's distance from `SURROGATE_FIRST`
/// (the index's `STAND_IN_BASE`).
const STAND_IN_BASE: u32 = 0xF_0000;

/// The text of UTF-16 `units`, each lone surrogate replaced by its own stand-in character.
pub fn from_utf16(units: impl IntoIterator<Item = u16>) -> String {
    char::decode_utf16(units)
        .map(|c| c.unwrap_or_else(|e| stand_in(e.unpaired_surrogate())))
        .collect()
}

fn stand_in(unit: u16) -> char {
    // Every value in range is a valid scalar: STAND_IN_BASE + 0x7FF is below the plane's last character.
    char::from_u32(STAND_IN_BASE + u32::from(unit - SURROGATE_FIRST))
        .unwrap_or(char::REPLACEMENT_CHARACTER)
}

/// The UTF-16 units of `name` for Win32, mapping stand-in characters back to the lone surrogates they replaced.
pub fn to_utf16(name: &str) -> Vec<u16> {
    let mut units = Vec::with_capacity(name.len());
    let mut buffer = [0u16; 2];
    for c in name.chars() {
        let offset = (c as u32).wrapping_sub(STAND_IN_BASE);
        if offset <= u32::from(SURROGATE_LAST - SURROGATE_FIRST) {
            units.push(SURROGATE_FIRST + offset as u16);
        } else {
            units.extend_from_slice(c.encode_utf16(&mut buffer));
        }
    }
    units
}

/// The real path for a result path: what to hand to every file call, so a name with a lone surrogate reopens.
#[cfg(windows)]
pub fn to_os(name: &str) -> OsString {
    use std::os::windows::ffi::OsStringExt;
    OsString::from_wide(&to_utf16(name))
}

/// Hosts without Windows' wide names have no lone surrogates to carry.
#[cfg(not(windows))]
pub fn to_os(name: &str) -> OsString {
    OsString::from(name)
}

/// The result-path text of a real path, the inverse of `to_os`: how History keys a pick so it matches the
/// candidate that Everything or the index returned.
#[cfg(windows)]
pub fn from_os(path: &Path) -> String {
    use std::os::windows::ffi::OsStrExt;
    from_utf16(path.as_os_str().encode_wide())
}

#[cfg(not(windows))]
pub fn from_os(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stand_ins_match_the_index_scheme() {
        assert_eq!(from_utf16([0xD800]), "\u{F0000}");
        assert_eq!(from_utf16([0xDFFF]), "\u{F07FF}");
    }

    #[test]
    fn lone_surrogates_stay_distinct_and_round_trip() {
        let low = [b'a' as u16, 0xD800];
        let high = [b'a' as u16, 0xD801];
        let (low_name, high_name) = (from_utf16(low), from_utf16(high));
        assert_ne!(low_name, high_name, "two names must not collapse");
        assert_eq!(to_utf16(&low_name), low);
        assert_eq!(to_utf16(&high_name), high);
    }

    #[test]
    fn valid_text_is_unchanged() {
        let text = "é\u{1F600}\u{E000}a b";
        let units: Vec<u16> = text.encode_utf16().collect();
        assert_eq!(from_utf16(units.iter().copied()), text);
        assert_eq!(to_utf16(text), units);
    }

    #[cfg(windows)]
    #[test]
    fn a_path_with_a_lone_surrogate_round_trips_through_the_os_form() {
        let text = from_utf16(r"C:\x\a".encode_utf16().chain([0xD800]));
        assert_eq!(from_os(Path::new(&to_os(&text))), text);
        assert_eq!(to_os(&text).to_string_lossy(), "C:\\x\\a\u{FFFD}");
    }
}
