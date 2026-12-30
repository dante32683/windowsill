//! The name order: Windows' own word sort (`CompareStringEx` with `NORM_IGNORECASE | SORT_DIGITSASNUMBERS`, the
//! invariant locale), without a call into Windows per comparison. Everything's results come in the same order, so
//! the index returns the same first `cap` results as Scout's Everything backend.
//!
//! Case doesn't matter; `-` and `'` are ignored, so "a-b" ties with "ab" and `Store::order` breaks the tie; runs of
//! digits compare as numbers, and of two equal numbers the one with more leading zeros sorts first. The tests
//! compare the order of every ASCII pair, and of the digit rules, with Windows itself.
//!
//! Characters outside ASCII are folded first (`fold`: accents and ligatures), and what is still outside ASCII sorts
//! after `z` by code point. Windows gives those characters weights of their own, so names in other scripts can
//! come out in a different order; the oracle example reports such differences.
use crate::fold::fold;
use std::cmp::Ordering;

/// The version of the name order `compare` (with `fold`) gives, saved in each index file (`persist.rs`): a store
/// sorted under one order answers `find` and ordered queries wrongly under another. Bump it whenever the order
/// changes: a move within `ASCII_ORDER`, a new rule in `compare`, or a change to `fold`.
pub const COLLATION_VERSION: u32 = 1;

/// The ASCII characters that count, in Windows' order. The rest (control characters, `-`, and `'`) are ignored.
const ASCII_ORDER: &[u8] =
    b" \t\n\x0b\x0c\r!\"#$%&()*,./:;?@[\\]^_`{|}~+<=>0123456789abcdefghijklmnopqrstuvwxyz";

/// Each ASCII character's weight: its place in `ASCII_ORDER` from 1, upper case as lower case, and 0 for an ignored
/// one.
const ASCII_WEIGHTS: [u8; 128] = {
    let mut weights = [0; 128];
    let mut i = 0;
    while i < ASCII_ORDER.len() {
        let c = ASCII_ORDER[i];
        weights[c as usize] = i as u8 + 1;
        weights[c.to_ascii_uppercase() as usize] = i as u8 + 1;
        i += 1;
    }
    weights
};

const ZERO: u32 = ASCII_WEIGHTS[b'0' as usize] as u32;
const NINE: u32 = ASCII_WEIGHTS[b'9' as usize] as u32;
/// Weights for characters outside ASCII after folding: above every ASCII one, ordered by code point.
const NON_ASCII_BASE: u32 = 0x100;

fn is_digit(weight: u32) -> bool {
    (ZERO..=NINE).contains(&weight)
}

/// A name as a sequence of weights.
enum Weights<'a> {
    Ascii(&'a [u8]),
    Folded(Vec<u32>),
}

impl Weights<'_> {
    fn new(name: &[u8]) -> Weights<'_> {
        if name.is_ascii() {
            return Weights::Ascii(name);
        }
        let folded = fold(&String::from_utf8_lossy(name));
        Weights::Folded(
            folded
                .chars()
                .map(|c| match u8::try_from(c) {
                    Ok(b) if b.is_ascii() => ASCII_WEIGHTS[b as usize] as u32,
                    _ => NON_ASCII_BASE + c as u32,
                })
                .collect(),
        )
    }
    fn len(&self) -> usize {
        match self {
            Weights::Ascii(b) => b.len(),
            Weights::Folded(w) => w.len(),
        }
    }
    /// The weight at `i`, or 0 past the end.
    fn at(&self, i: usize) -> u32 {
        match self {
            Weights::Ascii(b) => b.get(i).map_or(0, |&b| ASCII_WEIGHTS[b as usize] as u32),
            Weights::Folded(w) => w.get(i).copied().unwrap_or(0),
        }
    }
}

/// Compare two names in Windows' order, before the path and exact-bytes tie-breaks (`Store::order`).
pub fn compare(a: &[u8], b: &[u8]) -> Ordering {
    let (a, b) = (Weights::new(a), Weights::new(b));
    let (mut i, mut j) = (0, 0);
    loop {
        while i < a.len() && a.at(i) == 0 {
            i += 1;
        }
        while j < b.len() && b.at(j) == 0 {
            j += 1;
        }
        let (wa, wb) = (a.at(i), b.at(j));
        if wa == 0 && wb == 0 {
            return Ordering::Equal;
        }
        if !(is_digit(wa) && is_digit(wb)) {
            if wa != wb {
                return wa.cmp(&wb);
            }
            i += 1;
            j += 1;
            continue;
        }
        // Digit runs: skip leading zeros (counting them), then the longer number is larger; equal lengths
        // compare by their first differing digit. An ignored character ends a run: "1-2" isn't 12.
        let zeros_a = (i..a.len()).take_while(|&k| a.at(k) == ZERO).count();
        let zeros_b = (j..b.len()).take_while(|&k| b.at(k) == ZERO).count();
        i += zeros_a;
        j += zeros_b;
        let mut first_difference = Ordering::Equal;
        loop {
            match (is_digit(a.at(i)), is_digit(b.at(j))) {
                (true, true) => {
                    if first_difference == Ordering::Equal {
                        first_difference = a.at(i).cmp(&b.at(j));
                    }
                    i += 1;
                    j += 1;
                }
                (true, false) => return Ordering::Greater,
                (false, true) => return Ordering::Less,
                (false, false) => break,
            }
        }
        if first_difference != Ordering::Equal {
            return first_difference;
        }
        if zeros_a != zeros_b {
            return zeros_b.cmp(&zeros_a);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sorted(mut names: Vec<&str>) -> Vec<&str> {
        names.sort_by(|a, b| compare(a.as_bytes(), b.as_bytes()));
        names
    }

    /// Orders observed in Everything's results on one PC (oracle, 2026-11-12).
    #[test]
    fn matches_everything_on_observed_pairs() {
        assert_eq!(
            sorted(vec!["fall-2026-unit-34", "fall-2026-unit-6"]),
            ["fall-2026-unit-6", "fall-2026-unit-34"]
        );
        assert_eq!(
            sorted(vec!["fix-scout", "fix2-scout"]),
            ["fix2-scout", "fix-scout"]
        );
        assert_eq!(
            sorted(vec!["10.3-hidden_main.cpp", "__main__.json"]),
            ["__main__.json", "10.3-hidden_main.cpp"]
        );
        assert_eq!(
            sorted(vec!["+cgvTarget", "@alteratarget"]),
            ["@alteratarget", "+cgvTarget"]
        );
        assert_eq!(
            sorted(vec!["x_111bdb", "x_9cab7f"]),
            ["x_9cab7f", "x_111bdb"]
        );
        assert_eq!(sorted(vec!["-66d3", ".config"]), [".config", "-66d3"]);
    }

    #[test]
    fn case_zeros_and_prefixes() {
        assert_eq!(compare(b"README", b"readme"), Ordering::Equal);
        assert_eq!(compare(b"a-b", b"ab"), Ordering::Equal);
        assert_eq!(sorted(vec!["a01", "a1", "a001"]), ["a001", "a01", "a1"]);
        assert_eq!(sorted(vec!["ab", "a"]), ["a", "ab"]);
        assert_eq!(compare("Résumé".as_bytes(), b"resume"), Ordering::Equal);
    }

    /// Windows' order of two names, which `compare` reproduces for ASCII.
    #[cfg(windows)]
    fn windows_order(a: &str, b: &str) -> Ordering {
        use windows::Win32::Globalization::{
            CompareStringEx, LOCALE_NAME_INVARIANT, NORM_IGNORECASE, SORT_DIGITSASNUMBERS,
        };
        let wide = |s: &str| s.encode_utf16().collect::<Vec<u16>>();
        let flags = NORM_IGNORECASE | SORT_DIGITSASNUMBERS;
        // SAFETY: both strings are passed with their lengths, and the last three arguments are reserved and empty.
        let result = unsafe {
            CompareStringEx(
                LOCALE_NAME_INVARIANT,
                flags,
                &wide(a),
                &wide(b),
                None,
                None,
                None,
            )
        };
        // CSTR_LESS_THAN, CSTR_EQUAL, and CSTR_GREATER_THAN are 1, 2, and 3; 0 is a failure.
        assert_ne!(result.0, 0, "CompareStringEx failed on {a:?} and {b:?}");
        result.0.cmp(&2)
    }

    #[cfg(windows)]
    #[test]
    fn matches_windows_on_every_ascii_pair() {
        let counted: Vec<char> = (0..128u8)
            .filter(|&b| ASCII_WEIGHTS[b as usize] != 0)
            .map(char::from)
            .collect();
        for a in &counted {
            for b in &counted {
                let (a, b) = (a.to_string(), b.to_string());
                assert_eq!(
                    compare(a.as_bytes(), b.as_bytes()),
                    windows_order(&a, &b),
                    "{a:?} and {b:?}"
                );
            }
        }
    }

    #[cfg(windows)]
    #[test]
    fn matches_windows_on_numbers_and_words() {
        let names = [
            "a1",
            "a01",
            "a001",
            "a2",
            "a10",
            "a010b",
            "a10a",
            "1-2",
            "12",
            "1-10",
            "x_9cab7f",
            "x_111bdb",
            "10.3-main",
            "__main__",
            "+target",
            "@target",
            "Read me",
            "readme",
            "v1.2.10",
            "v1.2.9",
        ];
        for a in names {
            for b in names {
                assert_eq!(
                    compare(a.as_bytes(), b.as_bytes()),
                    windows_order(a, b),
                    "{a:?} and {b:?}"
                );
            }
        }
    }
}
