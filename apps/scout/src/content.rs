//! Content search (prototype, `docs/content-search-plan.md`): find files by a line of text inside them.
//!
//! No folder is walked. The file list comes from a `FileSource` a page at a time (the index service's paged
//! search, `files::IndexFiles`), names that can't hold text are dropped before anything is opened
//! (`files::BINARY_EXTENSIONS`), and a few threads read the rest with ripgrep's searcher (`scan`). A file
//! reports its first matching line and is read no further, since the popup shows one row per file.
//!
//! The search box marks the text with `>`: `code windowsill > idle release` searches the contents of code
//! files whose path holds "windowsill" for the literal text "idle release". Windows allows no `>` in a file
//! name, so the marker can never be part of a name search.
pub mod files;
pub mod message;
pub mod scan;

use crate::search::{self, Kind, Role, Search, Term};

/// The character that starts the content text in the search box. Not legal in a Windows file name.
pub const CONTENT_MARKER: char = '>';

/// Files larger than this are not read: text a person wrote is far smaller, and big files are logs, data, and
/// bundles. Measured on a desktop PC's trees (plan, "Which files"): the cap drops under 0.1% of text files.
pub const DEFAULT_MAX_FILE_BYTES: u64 = 4 << 20;
/// Stop once this many files have matched: the popup keeps its top 100 results (`docs/design.md`, Cohesion).
pub const DEFAULT_MAX_FILES: usize = 100;
/// The most reader threads. Measured on a desktop PC (28 logical cores; plan, "Threads"): 8 readers finish as soon
/// as 16 or 28 do, and each reader adds about 1.3 MiB at the peak.
pub const MAX_THREADS: usize = 8;
/// The fewest reader threads: opening files runs in parallel even on two cores, since each open waits on the
/// antivirus.
const MIN_THREADS: usize = 2;

/// Reader threads for this machine: half its logical cores, so a search leaves room for the antivirus's own
/// scanning (its CPU time was several times the search's), within `MIN_THREADS..=MAX_THREADS`.
pub fn default_threads() -> usize {
    let cores = std::thread::available_parallelism().map_or(MIN_THREADS, std::num::NonZero::get);
    (cores / 2).clamp(MIN_THREADS, MAX_THREADS)
}
/// The shortest content text worth a search: one or two letters match nearly every file.
pub const MIN_PATTERN_CHARS: usize = 3;

/// Folders left out unless the search names them, as path terms the index applies (`\name\` is a folder with
/// exactly that name, anywhere; `c:\name\` is one at the root of C:). Build output, dependency caches, version
/// control, and the system's own folders: millions of files nobody wrote by hand.
pub const DEFAULT_EXCLUDED_FOLDERS: [&str; 14] = [
    r"\node_modules\",
    r"\.git\",
    r"\target\",
    r"\.venv\",
    r"\venv\",
    r"\__pycache__\",
    r"\.gradle\",
    r"\build\",
    r"\appdata\",
    r"\$recycle.bin\",
    r"c:\windows\",
    r"c:\program files\",
    r"c:\program files (x86)\",
    r"c:\programdata\",
];

/// A typed word shorter than this never lifts a default exclusion: "a" is inside half the folder names.
const MIN_NAMING_WORD_BYTES: usize = 3;

/// The search box's text split at the content marker.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ContentQuery {
    /// Which files to read: the chip and words before the marker, every word a path term.
    pub files: Search,
    /// The literal text to find, trimmed. Spaces inside it are part of the text.
    pub pattern: String,
}

/// Why a box text with a marker can't run as a content search; the status slot shows it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refusal {
    /// Fewer than `MIN_PATTERN_CHARS` characters after the marker (still being typed).
    TooShort,
    /// The `folder` chip: folders have no contents to read.
    FoldersChip,
}

impl std::fmt::Display for Refusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::TooShort => "Type 3 or more letters to search inside files",
            Self::FoldersChip => "Folders have no text to search",
        })
    }
}

/// Split the box text at its content marker (`split_at_marker`). `None` when there is none: an ordinary name search.
///
/// Before the marker, the usual chip, words, and `-word` exclusions choose the files. Every positive word is a
/// path term here, the last one included: in a name search the last word is the name being looked for, but a
/// content search names no file, so all its words say where to look. `include_default_excludes` adds
/// `DEFAULT_EXCLUDED_FOLDERS`, except those a typed word names (`appdata > token` searches AppData).
pub fn parse(text: &str, include_default_excludes: bool) -> Option<Result<ContentQuery, Refusal>> {
    parse_scoped(text, None, include_default_excludes)
}

/// `parse` inside the popup's folder chip (browsing into a folder, or the Explorer window it opened over): the
/// folder narrows the files exactly as a path word before the marker would, so it also lifts a default exclusion
/// it names (browsing into `AppData` and typing `> token` searches AppData). This is not the `folder` type chip,
/// which `Refusal::FoldersChip` refuses.
pub fn parse_scoped(
    text: &str,
    folder: Option<&std::path::Path>,
    include_default_excludes: bool,
) -> Option<Result<ContentQuery, Refusal>> {
    let (before, after) = split_at_marker(text)?;
    let pattern = after.trim();
    if pattern.chars().count() < MIN_PATTERN_CHARS {
        return Some(Err(Refusal::TooShort));
    }
    let mut files = search::parse_search(before);
    if files.kind == Some(Kind::Folders) {
        return Some(Err(Refusal::FoldersChip));
    }
    for term in &mut files.terms {
        if term.role == Role::Name {
            term.role = Role::Path;
        }
    }
    for pattern in &mut files.patterns {
        if pattern.role == Role::Name {
            pattern.role = Role::Path;
        }
    }
    if let Some(folder) = folder {
        crate::browse::scope(&mut files, folder);
    }
    if include_default_excludes {
        let typed: Vec<String> = files
            .terms
            .iter()
            .filter(|term| term.role == Role::Path)
            .map(|term| term.text.to_lowercase())
            .filter(|word| word.len() >= MIN_NAMING_WORD_BYTES)
            .collect();
        for folder in DEFAULT_EXCLUDED_FOLDERS {
            let named = typed.iter().any(|word| {
                folder.contains(word.as_str()) || word.contains(folder.trim_matches('\\'))
            });
            if !named {
                files.terms.push(Term {
                    text: folder.to_owned(),
                    role: Role::Excluded,
                });
            }
        }
    }
    Some(Ok(ContentQuery {
        files,
        pattern: pattern.to_owned(),
    }))
}

/// The box text before and after its content marker: the first `>` that starts a word (the text's start, or after
/// a space). A `>` inside a word belongs to that word, as in `size:>1mb`.
pub fn split_at_marker(text: &str) -> Option<(&str, &str)> {
    let mut previous = None;
    for (at, ch) in text.char_indices() {
        if ch == CONTENT_MARKER && previous.is_none_or(char::is_whitespace) {
            return Some((&text[..at], &text[at + ch.len_utf8()..]));
        }
        previous = Some(ch);
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_marker_that_starts_a_word_splits() {
        assert_eq!(split_at_marker("> needle"), Some(("", " needle")));
        assert_eq!(split_at_marker(">needle"), Some(("", "needle")));
        assert_eq!(split_at_marker("docs > needle"), Some(("docs ", " needle")));
        assert_eq!(split_at_marker("size:>1mb"), None);
        assert_eq!(split_at_marker("size:>=10mb pdf"), None);
        assert_eq!(
            split_at_marker("size:>1mb > needle"),
            Some(("size:>1mb ", " needle"))
        );
        assert!(
            parse("size:>1mb", false).is_none(),
            "a size filter is a name search"
        );
    }

    fn parsed(text: &str) -> ContentQuery {
        parse(text, false).unwrap().unwrap()
    }

    #[test]
    fn the_marker_splits_files_from_text_and_every_word_is_a_path_term() {
        assert_eq!(parse("scout design", true), None);
        let query = parsed("code dev/windowsill -vendor scout > idle  release ");
        assert_eq!(query.pattern, "idle  release");
        assert_eq!(query.files.kind, Some(search::PREFIXES[5].1));
        let terms: Vec<_> = query
            .files
            .terms
            .iter()
            .map(|t| (t.text.as_str(), t.role))
            .collect();
        assert_eq!(
            terms,
            [
                ("dev\\windowsill", Role::Path),
                ("vendor", Role::Excluded),
                ("scout", Role::Path)
            ]
        );
        // Nothing before the marker: every file the defaults allow.
        let everywhere = parsed("> TODO(alex)");
        assert!(everywhere.files.terms.is_empty() && everywhere.files.kind.is_none());
        // Only the first marker splits; later ones are text.
        assert_eq!(parsed("a > b > c").pattern, "b > c");
    }

    #[test]
    fn short_text_and_the_folder_chip_are_refused() {
        assert_eq!(parse("dev > ab", true), Some(Err(Refusal::TooShort)));
        assert_eq!(parse("dev >", true), Some(Err(Refusal::TooShort)));
        assert_eq!(
            parse("folder dev > abc", true),
            Some(Err(Refusal::FoldersChip))
        );
    }

    #[test]
    fn the_folder_chip_scopes_the_files_like_a_path_word() {
        let folder = std::path::Path::new(r"C:\Users\me\AppData\Roaming");
        let query = parse_scoped("code > token", Some(folder), true)
            .unwrap()
            .unwrap();
        assert_eq!(query.files.terms[0].text, r"C:\Users\me\AppData\Roaming\");
        assert_eq!(query.files.terms[0].role, Role::Path);
        // The scope names AppData, so the default exclusion is lifted; the others stay.
        let excluded: Vec<_> = query
            .files
            .terms
            .iter()
            .filter(|t| t.role == Role::Excluded)
            .map(|t| t.text.as_str())
            .collect();
        assert!(!excluded.contains(&r"\appdata\"));
        assert_eq!(excluded.len(), DEFAULT_EXCLUDED_FOLDERS.len() - 1);
        // The `folder` type word is still refused inside a scope, and no marker is still a name search.
        assert_eq!(
            parse_scoped("folder > token", Some(folder), true),
            Some(Err(Refusal::FoldersChip))
        );
        assert_eq!(parse_scoped("token", Some(folder), true), None);
    }

    #[test]
    fn default_excludes_are_added_unless_a_word_names_them() {
        let excluded = |text: &str| -> Vec<String> {
            parse(text, true)
                .unwrap()
                .unwrap()
                .files
                .terms
                .into_iter()
                .filter(|t| t.role == Role::Excluded)
                .map(|t| t.text)
                .collect()
        };
        assert_eq!(excluded("dev > abc"), DEFAULT_EXCLUDED_FOLDERS);
        let named = excluded("AppData roaming > abc");
        assert!(!named.contains(&r"\appdata\".to_owned()));
        assert_eq!(named.len(), DEFAULT_EXCLUDED_FOLDERS.len() - 1);
        // A longer word that holds the folder's name counts too.
        assert!(!excluded(r"scout\target\debug > abc").contains(&r"\target\".to_owned()));
        // The user's own exclusions stay, ahead of the defaults.
        assert_eq!(excluded("dev -old > abc")[0], "old");
    }
}
