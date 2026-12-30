//! Wording for the short line of facts in the card's title (`Content::facts`). Plain functions, so the
//! formats are tested without any viewer.

/// Between two facts: `1:23 · 1920 × 1080`.
const SEPARATOR: &str = " \u{00B7} ";

/// Pixel size: `4032 × 3024`.
pub(crate) fn dimensions(w: u32, h: u32) -> String {
    format!("{} \u{00D7} {}", group(u64::from(w)), group(u64::from(h)))
}

/// `1 page`, `12 pages`.
pub(crate) fn count(n: usize, one: &str, many: &str) -> String {
    format!("{} {}", group(n as u64), if n == 1 { one } else { many })
}

/// A line count, with how much of the file was read when it was cut off: `1,204 lines (first 4.0 MB)`.
pub(crate) fn lines(n: usize, cut_at: Option<u64>) -> String {
    let counted = count(n, "line", "lines");
    match cut_at {
        Some(bytes) => format!("{counted} (first {})", crate::gfx::bytes(bytes)),
        None => counted,
    }
}

/// The facts that are known, in order, or None when none is.
pub(crate) fn join<const N: usize>(parts: [Option<String>; N]) -> Option<String> {
    let known: Vec<String> = parts.into_iter().flatten().collect();
    (!known.is_empty()).then(|| known.join(SEPARATOR))
}

/// Digits in groups of three: `12,345`.
pub(crate) fn group(n: u64) -> String {
    let digits = n.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pixel_sizes_use_the_multiplication_sign() {
        assert_eq!(dimensions(4032, 3024), "4,032 \u{00D7} 3,024");
        assert_eq!(dimensions(16, 9), "16 \u{00D7} 9");
    }

    #[test]
    fn counts_agree_with_their_number() {
        assert_eq!(count(1, "page", "pages"), "1 page");
        assert_eq!(count(0, "page", "pages"), "0 pages");
        assert_eq!(count(12, "page", "pages"), "12 pages");
        assert_eq!(count(24, "frame", "frames"), "24 frames");
    }

    #[test]
    fn digits_group_in_threes() {
        for (n, text) in [(0, "0"), (999, "999"), (1000, "1,000"), (12_345, "12,345"), (1_234_567, "1,234,567")] {
            assert_eq!(group(n), text);
        }
    }

    #[test]
    fn a_cut_file_says_how_much_was_read() {
        assert_eq!(lines(1, None), "1 line");
        assert_eq!(lines(1204, None), "1,204 lines");
        assert_eq!(lines(90_000, Some(4 * 1024 * 1024)), "90,000 lines (first 4.0 MB)");
    }

    #[test]
    fn joined_facts_skip_the_unknown_ones() {
        assert_eq!(
            join([Some("1:23".into()), Some("1920 \u{00D7} 1080".into())]).as_deref(),
            Some("1:23 \u{00B7} 1920 \u{00D7} 1080")
        );
        assert_eq!(join([None, Some("1:23".into())]).as_deref(), Some("1:23"));
        assert_eq!(join::<2>([None, None]), None);
    }
}
