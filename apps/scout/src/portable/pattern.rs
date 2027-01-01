//! A device snapshot is searched in full on every edit. Prepare wildcards
//! once and run them against the already folded text without per-row buffers.
use scout::search::{Pattern, Role};

pub(super) struct Glob {
    pattern: String,
    name_only: bool,
    excluded: bool,
}

impl Glob {
    pub(super) fn new(pattern: &Pattern) -> Self {
        let name_only = pattern.role == Role::Name && !pattern.glob.contains('\\');
        let pattern_text = if name_only {
            pattern.glob.clone()
        } else {
            format!("*{}*", pattern.glob)
        };
        Self {
            name_only,
            excluded: pattern.role == Role::Excluded,
            pattern: pattern_text,
        }
    }

    pub(super) fn keeps(&self, name: &str, path: &str) -> bool {
        let text = if self.name_only { name } else { path };
        matches_glob(&self.pattern, text) != self.excluded
    }
}

fn matches_glob(mut pattern: &str, mut text: &str) -> bool {
    // Common camera searches (IMG_*.jpg, *.heic) reduce to two slice comparisons.
    if let Some((head, tail)) = pattern.split_once('*')
        && !head.contains('?')
        && !tail.contains(['*', '?'])
    {
        return text
            .strip_prefix(head)
            .is_some_and(|rest| rest.ends_with(tail));
    }
    // Only the most recent star can need to grow. Slicing on scalar boundaries
    // makes '?' match one Unicode character, as in Scout's regular file search.
    let mut retry = None;
    while !text.is_empty() {
        let c = text.chars().next().unwrap();
        if let Some(rest) = pattern.strip_prefix('*') {
            pattern = rest;
            retry = Some((rest, text));
        } else if let Some(rest) = pattern
            .strip_prefix('?')
            .or_else(|| pattern.strip_prefix(c))
        {
            pattern = rest;
            text = &text[c.len_utf8()..];
        } else if let Some((after, at)) = retry {
            let Some(next) = at.chars().next() else {
                return false;
            };
            text = &at[next.len_utf8()..];
            pattern = after;
            retry = Some((after, text));
        } else {
            return false;
        }
    }
    pattern.trim_matches('*').is_empty()
}

#[cfg(test)]
mod tests {
    use super::*;
    use scout::search::{Clock, parse_search};

    #[test]
    fn same_results_as_scout_including_unicode_and_exclusions() {
        let clock = Clock {
            now: 0,
            midnight: 0,
        };
        for query in [
            "*",
            "a*b",
            "*a*a*",
            "?a?",
            "a*a",
            "*.*",
            "a?*b",
            "**?*a*",
            "-*ab*",
            "dc?m *",
            "dcim\\a*",
            "?.jpg",
            "*界?.jpg",
        ] {
            let search = parse_search(query);
            let patterns: Vec<_> = search.patterns.iter().map(Glob::new).collect();
            for name in [
                "",
                "a",
                "aa",
                "ab",
                "aba",
                "aaab",
                "bob",
                "a.jpg",
                "界.jpg",
                "世界a.jpg",
                "😀.jpg",
            ] {
                let path = format!("device\\dcim\\{name}");
                assert_eq!(
                    patterns.iter().all(|p| p.keeps(name, &path)),
                    search.keeps(&path, None, &clock),
                    "{query} {name}"
                );
            }
        }
    }
}
