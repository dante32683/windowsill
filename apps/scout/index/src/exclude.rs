//! Excluded folders, applied while the tree is built and while changes are followed, so excluded folders and
//! everything under them are never stored. The index's own list lives in `%ProgramData%\Scout\index.json`
//! (`settings.rs`), seeded once from Everything's `exclude_folders` in `%APPDATA%\Everything\Everything.ini`.
//!
//! Everything's rules as the prototype reads them: an entry without a `\` matches a folder's name anywhere
//! (`.git`, `node_modules`); an entry with one matches the folder's full path (`C:\Windows\WinSxS`). `*` and `?`
//! are wildcards; matching ignores case. Whether Everything's `*` may cross a `\` is not established; here neither
//! `*` nor `?` may, which matters only for patterns like `C:\Users\ellis\dev\*\target`. `?` takes one whole
//! character.
use crate::fold::fold;
use anyhow::{Context, Result};

/// Where Everything 1.5 keeps its settings for the installed (unnamed) instance, under `%APPDATA%`.
const EVERYTHING_INI: &str = r"Everything\Everything.ini";

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Excludes {
    /// Folded name patterns.
    names: Vec<String>,
    /// Folded full-path patterns.
    paths: Vec<String>,
}

impl Excludes {
    /// Read the installed Everything's exclusions. Read-only: Everything rewrites this file on exit.
    pub fn from_everything_config() -> Result<Self> {
        let appdata = std::env::var("APPDATA").context("APPDATA is missing")?;
        let path = std::path::Path::new(&appdata).join(EVERYTHING_INI);
        let text = std::fs::read_to_string(&path)
            .with_context(|| format!("reading {}", path.display()))?;
        Ok(Self::from_ini(&text))
    }

    /// Parse `exclude_list_enabled` and `exclude_folders` from Everything.ini text.
    pub fn from_ini(text: &str) -> Self {
        Self::from_patterns(&everything_patterns(text))
    }

    /// Rules from patterns as Everything writes them (`.git`, `C:\Windows\WinSxS`, `C:\dev\*\target`).
    pub fn from_patterns(patterns: &[String]) -> Self {
        let mut excludes = Self::default();
        for pattern in patterns {
            let folded = fold(pattern.trim().trim_end_matches('\\'));
            if folded.is_empty() {
                continue;
            }
            if folded.contains('\\') {
                excludes.paths.push(folded);
            } else {
                excludes.names.push(folded);
            }
        }
        excludes
    }

    pub fn is_empty(&self) -> bool {
        self.names.is_empty() && self.paths.is_empty()
    }

    /// A CRC-32 of the rules, saved in each index file (`persist.rs`) so a store built under other exclusions is
    /// rebuilt instead of loaded. The order the patterns were listed in doesn't change what they exclude, so
    /// they are sorted first.
    pub fn fingerprint(&self) -> u32 {
        let mut names = self.names.clone();
        let mut paths = self.paths.clone();
        names.sort();
        paths.sort();
        let mut hasher = crc32fast::Hasher::new();
        for (kind, patterns) in [(b'n', &names), (b'p', &paths)] {
            for pattern in patterns {
                hasher.update(&[kind]);
                hasher.update(pattern.as_bytes());
                // A NUL can't occur in a folder name or path, so it separates patterns unambiguously.
                hasher.update(&[0]);
            }
        }
        hasher.finalize()
    }

    /// Whether some full-path pattern could match a folder below this folded path: the pattern is longer and
    /// its leading pieces match the path's pieces (`*` never crosses `\`, so pieces match one for one). A
    /// folder moving away from such a path may uncover folders the pattern hid.
    pub fn may_exclude_below(&self, folded_path: &str) -> bool {
        let pieces: Vec<&str> = folded_path.trim_end_matches('\\').split('\\').collect();
        self.paths.iter().any(|pattern| {
            let pattern: Vec<&str> = pattern.split('\\').collect();
            pattern.len() > pieces.len()
                && pattern
                    .iter()
                    .zip(&pieces)
                    .all(|(p, s)| glob(p.as_bytes(), s.as_bytes()))
        })
    }

    /// Whether any full-path pattern exists, so callers can skip building paths when none does.
    pub fn has_path_patterns(&self) -> bool {
        !self.paths.is_empty()
    }

    /// Whether a folder with this folded name and folded full path is excluded.
    pub fn excludes(&self, folded_name: &str, folded_path: Option<&str>) -> bool {
        self.names
            .iter()
            .any(|p| glob(p.as_bytes(), folded_name.as_bytes()))
            || folded_path.is_some_and(|path| {
                self.paths
                    .iter()
                    .any(|p| glob(p.as_bytes(), path.as_bytes()))
            })
    }
}

/// The patterns in Everything.ini's `exclude_folders`, or none when `exclude_list_enabled=0`.
pub fn everything_patterns(text: &str) -> Vec<String> {
    let value = |key: &str| {
        text.lines()
            .find_map(|line| line.trim().strip_prefix(key)?.strip_prefix('='))
            .map(str::trim)
    };
    if value("exclude_list_enabled") == Some("0") {
        return Vec::new();
    }
    split_list(value("exclude_folders").unwrap_or_default())
        .into_iter()
        .map(str::to_owned)
        .collect()
}

/// Everything's comma-separated list, where an entry holding a comma is wrapped in double quotes.
fn split_list(list: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut start = 0;
    let mut quoted = false;
    for (i, c) in list.char_indices() {
        match c {
            '"' => quoted = !quoted,
            ',' if !quoted => {
                out.push(list[start..i].trim().trim_matches('"'));
                start = i + 1;
            }
            _ => {}
        }
    }
    out.push(list[start..].trim().trim_matches('"'));
    out.retain(|s| !s.is_empty());
    out
}

/// Whether a UTF-8 byte continues a multi-byte character (`10xxxxxx`), so `?` can take whole characters.
fn is_utf8_continuation(byte: u8) -> bool {
    byte & 0b1100_0000 == 0b1000_0000
}

/// Wildcard match of the whole text: `*` is any run of characters other than `\`, `?` any one character other
/// than `\` (a whole character, not one byte of it).
fn glob(pattern: &[u8], text: &[u8]) -> bool {
    match pattern.split_first() {
        None => text.is_empty(),
        Some((b'*', rest)) => {
            let mut i = 0;
            loop {
                if glob(rest, &text[i..]) {
                    return true;
                }
                if i == text.len() || text[i] == b'\\' {
                    return false;
                }
                i += 1;
            }
        }
        Some((b'?', rest)) => match text.split_first() {
            Some((&first, tail)) if first != b'\\' => {
                let char_len = tail
                    .iter()
                    .take_while(|&&b| is_utf8_continuation(b))
                    .count();
                glob(rest, &tail[char_len..])
            }
            _ => false,
        },
        Some((&p, rest)) => text.first() == Some(&p) && glob(rest, &text[1..]),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const INI: &str = "x=1\nexclude_list_enabled=1\nexclude_folders=.git,C:\\$Recycle.Bin,\"C:\\a,b\",C:\\Users\\ellis\\dev\\*\\target,node_modules\n";

    #[test]
    fn names_paths_quotes_and_wildcards() {
        let e = Excludes::from_ini(INI);
        assert_eq!(e.names, [".git", "node_modules"]);
        assert_eq!(
            e.paths,
            [
                "c:\\$recycle.bin",
                "c:\\a,b",
                "c:\\users\\ellis\\dev\\*\\target"
            ]
        );
        assert!(e.excludes(".git", Some("c:\\x\\.git")));
        assert!(e.excludes("target", Some("c:\\users\\ellis\\dev\\scout\\target")));
        assert!(!e.excludes("target", Some("c:\\users\\ellis\\dev\\scout\\app\\target")));
        assert!(!e.excludes("target", Some("c:\\users\\ellis\\dev\\target")));
        assert!(!e.excludes("git", Some("c:\\git")));
    }

    #[test]
    fn path_patterns_that_reach_below_a_folder() {
        let e = Excludes::from_ini(INI);
        assert!(e.may_exclude_below("c:\\users\\ellis\\dev\\scout"));
        assert!(e.may_exclude_below("c:\\users\\ellis"));
        assert!(!e.may_exclude_below("c:\\users\\ellis\\dev\\scout\\target"));
        assert!(!e.may_exclude_below("c:\\proj"));
    }

    #[test]
    fn question_mark_takes_one_character_and_never_a_separator() {
        let e = Excludes::from_patterns(&[r"C:\foo?bar".into(), r"C:\a?\z".into()]);
        assert!(e.excludes("fooxbar", Some(r"c:\fooxbar")));
        // The old byte matcher let `?` swallow the `\` and hid the nested folder.
        assert!(!e.excludes("bar", Some(r"c:\foo\bar")));
        assert!(!e.excludes("z", Some(r"c:\a\z")));
        assert!(e.excludes("z", Some(r"c:\ab\z")));
        // One non-ASCII character is one `?`, not two.
        assert!(e.excludes("fooébar", Some(r"c:\fooébar")));
        assert!(e.excludes("z", Some(r"c:\aé\z")));
        assert!(!e.excludes("z", Some(r"c:\aéé\z")));
        // A pattern with a longer piece list than the folder's path reaches below it only if the leading pieces match.
        assert!(!e.may_exclude_below(r"c:\foo"));
        assert!(e.may_exclude_below(r"c:\ab"));
        assert!(!e.may_exclude_below(r"c:\a\b"));
    }

    #[test]
    fn a_disabled_list_excludes_nothing() {
        let e =
            Excludes::from_ini(&INI.replace("exclude_list_enabled=1", "exclude_list_enabled=0"));
        assert!(e.is_empty());
    }
}
