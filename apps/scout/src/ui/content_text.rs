//! The words and row text of content search in the popup (`docs/design.md`, Content search): the status slot's
//! progress and outcome, a row's name and matching line, and the offer to search inside files. Pure, so it is
//! tested without a window.
use scout::content::message::ListProblem;

/// Shown with `"index": "everything"`: the file list comes only from Scout's own index.
pub(super) const NEEDS_NATIVE_INDEX: &str =
    "Searching inside files needs the native index (\"index\": \"native\" in settings)";
/// The helper couldn't be started, or it ended without saying how the search went.
pub(super) const COULDNT_SEARCH: &str = "Couldn't search inside files";

/// `n` with thousands separators: 28340 → "28,340".
pub(super) fn count(n: u64) -> String {
    let digits = n.to_string();
    let mut out = String::new();
    for (i, digit) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(digit);
    }
    out
}

fn files(n: u64) -> String {
    if n == 1 {
        "1 file".into()
    } else {
        format!("{} files", count(n))
    }
}

/// The status slot while a search runs: "Searching 12,400 of 28,340 files", or before the index has said how
/// many there are, "Searching files".
pub(super) fn progress(handled: u64, total: u64) -> String {
    if total == 0 {
        "Searching files".into()
    } else {
        format!(
            "Searching {} of {}",
            count(handled.min(total)),
            files(total)
        )
    }
}

/// The status slot once a search ends: the count, "No matches in N files", or "100 files, stopped", then the
/// files it couldn't read when there were any.
pub(super) fn outcome(matched: u64, listed: u64, unreadable: u64, stopped: bool) -> String {
    let mut text = if matched == 0 {
        format!("No matches in {}", files(listed))
    } else if stopped {
        format!("{}, stopped", files(matched))
    } else if matched == 1 {
        "1 matching file".into()
    } else {
        format!("{} matching files", count(matched))
    };
    if unreadable > 0 {
        text.push_str(&format!(" · {} couldn't be read", count(unreadable)));
    }
    text
}

/// The status slot when the file list couldn't be had.
pub(super) fn failure(problem: ListProblem) -> &'static str {
    match problem {
        ListProblem::OldService => "Restart the index service to search inside files",
        ListProblem::Unavailable => "Index unavailable",
        ListProblem::Building => "Index is building",
        ListProblem::TooSlow => "The index didn't answer in time",
        ListProblem::Failed => COULDNT_SEARCH,
    }
}

/// A content row's first line: the file name and the matching line's number.
pub(super) fn row_name(name: &str, line_number: u64) -> String {
    format!("{name}:{line_number}")
}

/// The last row a name search with no results offers.
pub(super) fn offer(text: &str) -> String {
    format!("Search inside files for \"{text}\"")
}

/// A matching line as the row's second line shows it.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct Snippet {
    pub text: String,
    /// The match, in UTF-16 units of `text` (DirectWrite's ranges): start and length.
    pub accent: Option<(u32, u32)>,
}

/// The line with control characters as spaces (tabs, a stray carriage return), and the match (`found`, a byte
/// range the helper measured with the search's own matcher, already cut around it) in UTF-16 units. Every control
/// character and a space are one UTF-16 unit each, so the swap keeps the range. A range that isn't on character
/// boundaries of `line` gets no accent.
pub(super) fn snippet(line: &str, found: Option<(usize, usize)>) -> Snippet {
    let text: String = line
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    let utf16 = |slice: &str| slice.encode_utf16().count() as u32;
    let accent = found.and_then(|(start, end)| {
        let before = line.get(..start)?;
        let matched = line.get(start..end)?;
        Some((utf16(before), utf16(matched)))
    });
    Snippet { text, accent }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counts_group_thousands() {
        assert_eq!(count(0), "0");
        assert_eq!(count(999), "999");
        assert_eq!(count(1_000), "1,000");
        assert_eq!(count(28_340), "28,340");
        assert_eq!(count(3_400_000), "3,400,000");
    }

    #[test]
    fn status_texts_say_progress_then_the_outcome() {
        assert_eq!(progress(12_400, 28_340), "Searching 12,400 of 28,340 files");
        assert_eq!(progress(5, 0), "Searching files");
        assert_eq!(progress(9, 1), "Searching 1 of 1 file");
        assert_eq!(outcome(0, 28_340, 0, false), "No matches in 28,340 files");
        assert_eq!(outcome(100, 9_000, 0, true), "100 files, stopped");
        assert_eq!(outcome(7, 9_000, 0, false), "7 matching files");
        assert_eq!(outcome(1, 9_000, 0, false), "1 matching file");
        assert_eq!(
            outcome(0, 120, 3, false),
            "No matches in 120 files · 3 couldn't be read"
        );
        assert_eq!(
            failure(ListProblem::OldService),
            "Restart the index service to search inside files"
        );
        assert_eq!(row_name("notes.md", 12), "notes.md:12");
        assert_eq!(
            offer("invoice 4471"),
            "Search inside files for \"invoice 4471\""
        );
    }

    #[test]
    fn a_snippet_turns_the_helpers_byte_range_into_utf16_and_controls_into_spaces() {
        let plain = snippet("let Idle = idle_release();", Some((4, 8)));
        assert_eq!(plain.accent, Some((4, 4)));
        assert_eq!(snippet("a\tb\rc", None).text, "a b c");
        assert_eq!(snippet("a\tneedle", Some((2, 8))).accent, Some((2, 6)));
        // Two bytes in UTF-8 but one UTF-16 unit; a character outside the basic plane is two units.
        assert_eq!(snippet("é needle", Some((3, 9))).accent, Some((2, 6)));
        assert_eq!(snippet("😀 needle", Some((5, 11))).accent, Some((3, 6)));
        // A range off the line or inside a character draws no accent.
        assert_eq!(snippet("short", Some((2, 40))).accent, None);
        assert_eq!(snippet("é needle", Some((1, 4))).accent, None);
    }
}
