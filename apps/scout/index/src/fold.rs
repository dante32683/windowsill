//! Case- and diacritic-insensitive matching, the way Everything matches with `match_case=0` and
//! `match_diacritics=0` (its defaults, and a laptop's Everything.ini). Everything uses its own folding tables;
//! this uses Unicode lowercase plus canonical decomposition with combining marks dropped, which agrees on the
//! Latin names this index sees but may differ on rarer scripts (see the oracle report).
use unicode_normalization::{UnicodeNormalization, char::is_combining_mark};

/// The folded form of `text`: lowercase, accents removed ("Résumé" becomes "resume").
pub fn fold(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    fold_into(text, &mut out);
    out
}

/// Fold `text` into `out`, replacing its contents. Pure ASCII takes a byte-wise fast path.
pub fn fold_into(text: &str, out: &mut String) {
    out.clear();
    if text.is_ascii() {
        out.push_str(text);
        out.make_ascii_lowercase();
        return;
    }
    for c in text.nfd().filter(|&c| !is_combining_mark(c)) {
        out.extend(c.to_lowercase());
    }
}

/// Whether ASCII `haystack` contains `needle`, which must already be folded; compares ASCII letters without case.
pub fn contains_ascii(haystack: &[u8], needle: &[u8]) -> bool {
    let Some((&first, rest)) = needle.split_first() else {
        return true;
    };
    if needle.len() > haystack.len() {
        return false;
    }
    let last_start = haystack.len() - needle.len();
    haystack[..=last_start].iter().enumerate().any(|(i, &b)| {
        b.to_ascii_lowercase() == first
            && haystack[i + 1..i + needle.len()]
                .iter()
                .zip(rest)
                .all(|(h, n)| h.to_ascii_lowercase() == *n)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn folds_case_and_accents() {
        assert_eq!(fold("Résumé.PDF"), "resume.pdf");
        assert_eq!(fold("ÅNGSTRÖM"), "angstrom");
        assert_eq!(fold("Cargo.toml"), "cargo.toml");
    }

    #[test]
    fn ascii_substring_without_case() {
        assert!(contains_ascii(b"README.md", b"readme"));
        assert!(contains_ascii(b"README.md", b"e.m"));
        assert!(contains_ascii(b"x", b""));
        assert!(!contains_ascii(b"READ", b"readme"));
        assert!(!contains_ascii(b"Cargo.lock", b"toml"));
    }
}
