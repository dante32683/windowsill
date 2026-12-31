//! Case- and diacritic-insensitive matching, the way Everything matches with `match_case=0` and
//! `match_diacritics=0` (its defaults, and a laptop's Everything.ini). Everything uses its own folding tables;
//! this uses Unicode lowercase plus canonical decomposition with combining marks dropped, which agrees on the
//! Latin names this index sees but may differ on rarer scripts (see the oracle report).
use unicode_normalization::char::{decompose_canonical, is_combining_mark};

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
    // Canonical ordering only moves combining marks, which are discarded.
    // Decompose non-ASCII scalars directly so a single accent doesn't send the
    // rest of a long filename through the normalizer.
    for c in text.chars() {
        if c.is_ascii() {
            out.push(c.to_ascii_lowercase());
        } else {
            decompose_canonical(c, |part| {
                if !is_combining_mark(part) {
                    out.extend(part.to_lowercase());
                }
            });
        }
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
    fn folding_mixed_names_agrees_with_the_normalized_reference() {
        use unicode_normalization::UnicodeNormalization;
        for name in [
            "Résumé-01.DLL",
            "e\u{301}\u{323}cole",
            "ΑΘΉΝΑ.txt",
            "İstanbul",
            "한글",
            "案内🔎.pdf",
            "A\u{F0000}a",
            "\u{344}\u{30a}",
            "\u{212b}ngström",
        ] {
            let reference: String = name
                .nfd()
                .filter(|&c| !is_combining_mark(c))
                .flat_map(char::to_lowercase)
                .collect();
            assert_eq!(fold(name), reference);
        }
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
