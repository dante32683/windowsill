//! File names between NTFS (arbitrary 16-bit units) and the store (valid UTF-8 `str`).
//!
//! NTFS doesn't require names to be valid UTF-16, so a name can hold a lone surrogate. Decoding it lossily gave
//! every such unit the same U+FFFD: two distinct names in one folder collapsed to one entry, and the name
//! read back for a Win32 call (`Files::holder`) no longer existed. The store keeps names as `str` throughout
//! (the arena, folding, collation, queries), so true WTF-8 would touch all of it. Instead each lone surrogate
//! maps to its own character in a private-use range, and `to_utf16` maps it back at the Win32 boundary.
//!
//! The range is Supplementary Private Use Area-A (U+F0000 to U+FFFFD): no assigned characters, and fonts and
//! apps that use private-use characters stay in the BMP one. A real name holding a character from the 2,048
//! mapped here would read back as a lone surrogate and fail to open (the same safe failure as before); that
//! needs a file named with a private-use character from a plane nothing uses.

/// First and last UTF-16 surrogate code units.
const SURROGATE_FIRST: u16 = 0xD800;
const SURROGATE_LAST: u16 = 0xDFFF;
/// The private-use character a lone surrogate maps to is this plus the unit's distance from `SURROGATE_FIRST`.
const STAND_IN_BASE: u32 = 0xF_0000;

/// The text of UTF-16 `units`, each lone surrogate replaced by its own stand-in character.
pub fn from_utf16(units: impl IntoIterator<Item = u16>) -> String {
    char::decode_utf16(units)
        .map(|c| c.unwrap_or_else(|e| stand_in(e.unpaired_surrogate())))
        .collect()
}

fn stand_in(unit: u16) -> char {
    // Every value in range is a valid scalar: STAND_IN_BASE + 0x7FF is below the plane's last character.
    char::from_u32(STAND_IN_BASE + (unit - SURROGATE_FIRST) as u32)
        .unwrap_or(char::REPLACEMENT_CHARACTER)
}

/// The UTF-16 units of `name` for Win32, mapping stand-in characters back to the lone surrogates they replaced.
pub fn to_utf16(name: &str) -> Vec<u16> {
    let mut units = Vec::with_capacity(name.len());
    let mut buffer = [0u16; 2];
    for c in name.chars() {
        let offset = (c as u32).wrapping_sub(STAND_IN_BASE);
        if offset <= (SURROGATE_LAST - SURROGATE_FIRST) as u32 {
            units.push(SURROGATE_FIRST + offset as u16);
        } else {
            units.extend_from_slice(c.encode_utf16(&mut buffer));
        }
    }
    units
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lone_surrogates_stay_distinct_and_round_trip() {
        let low = [b'a' as u16, 0xD800];
        let high = [b'a' as u16, 0xD801];
        let (low_name, high_name) = (from_utf16(low), from_utf16(high));
        assert_ne!(low_name, high_name, "two names must not collapse");
        assert_eq!(to_utf16(&low_name), low);
        assert_eq!(to_utf16(&high_name), high);
        // The extremes of the range, a trailing surrogate on its own, and a high surrogate before text.
        for units in [
            vec![0xDFFF],
            vec![0xDC00, 0xD800],
            vec![0xD800, b'x' as u16],
        ] {
            assert_eq!(to_utf16(&from_utf16(units.clone())), units);
        }
    }

    #[test]
    fn valid_text_is_unchanged() {
        // "é", a character outside the BMP (a surrogate pair in UTF-16), and a BMP private-use character.
        let text = "é\u{1F600}\u{E000}a b";
        let units: Vec<u16> = text.encode_utf16().collect();
        assert_eq!(from_utf16(units.iter().copied()), text);
        assert_eq!(to_utf16(text), units);
        // A proper pair next to a lone one decodes as a pair plus one stand-in.
        let mixed = from_utf16([0xD83D, 0xDE00, 0xD800]);
        assert!(mixed.starts_with('\u{1F600}') && mixed.chars().count() == 2);
    }
}
