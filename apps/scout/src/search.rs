//! Scout's small typed query language. The file index (`crate::index`) performs the filtering it can: `parse_search`
//! gives the structured `Search` an index runs, and `Search::everything_syntax` renders it for Everything. Wildcards
//! and date words are checked here, on the index's rows (`Search::keeps`), so both indexes and the content search
//! treat them the same and the index service's protocol doesn't change: a wildcard word asks the index for its
//! longest plain piece, and a date word asks for the newest files first.

/// What a type chip keeps: folders only, or files whose name ends in one of these extensions (Everything's
/// `ext:`, which skips folders).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Folders,
    Extensions(&'static [&'static str]),
}

impl Kind {
    /// Everything's filter for this kind: `folder:` or `ext:a;b;c`.
    pub fn everything_filter(self) -> String {
        match self {
            Self::Folders => "folder:".to_owned(),
            Self::Extensions(list) => format!("ext:{}", list.join(";")),
        }
    }
}

/// Prefix labels and what each keeps. Keep extensions here, not in the UI.
pub const PREFIXES: [(&str, Kind); 6] = [
    ("folder", Kind::Folders),
    ("pdf", Kind::Extensions(&["pdf"])),
    (
        "img",
        Kind::Extensions(&[
            "png", "jpg", "jpeg", "gif", "webp", "heic", "avif", "bmp", "tif", "tiff", "svg",
        ]),
    ),
    (
        "video",
        Kind::Extensions(&["mp4", "mov", "mkv", "webm", "avi", "m4v"]),
    ),
    (
        "doc",
        Kind::Extensions(&[
            "doc", "docx", "odt", "rtf", "txt", "md", "ppt", "pptx", "xls", "xlsx", "csv",
        ]),
    ),
    (
        "code",
        Kind::Extensions(&[
            "rs", "py", "c", "h", "cpp", "hpp", "cs", "java", "kt", "js", "ts", "tsx", "jsx", "go",
            "v", "sv", "vhd", "m", "ps1", "sh", "toml", "json", "yaml", "yml",
        ]),
    ),
];

/// A date word: files changed within a window of local calendar days.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Since {
    /// Since midnight.
    Today,
    /// The day before today, midnight to midnight.
    Yesterday,
    /// Today and the 6 days before it.
    Week,
    /// Today and the 29 days before it.
    Month,
}

/// The date words and what each keeps. `pastweek` and `pastmonth` are Everything's names for the same rolling
/// windows (its `dm:pastweek` is the past 7 days, where `dm:thisweek` is the calendar week).
pub const DATE_WORDS: [(&str, Since); 6] = [
    ("today", Since::Today),
    ("yesterday", Since::Yesterday),
    ("week", Since::Week),
    ("month", Since::Month),
    ("pastweek", Since::Week),
    ("pastmonth", Since::Month),
];

const DAY_SECONDS: u64 = 86_400;

/// The time the date words count from, in Unix seconds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Clock {
    pub now: u64,
    /// The start of today in local time.
    pub midnight: u64,
}

impl Clock {
    /// Now, and the last local midnight from the local time of day (`GetLocalTime`), so "today" follows the
    /// calendar the taskbar shows.
    #[cfg(windows)]
    pub fn local() -> Clock {
        let now = crate::now();
        // SAFETY: GetLocalTime only fills the returned struct.
        let t = unsafe { windows::Win32::System::SystemInformation::GetLocalTime() };
        let into_day = u64::from(t.wHour) * 3600 + u64::from(t.wMinute) * 60 + u64::from(t.wSecond);
        Clock {
            now,
            midnight: now.saturating_sub(into_day),
        }
    }

    /// UTC days off Windows, where only the tests run.
    #[cfg(not(windows))]
    pub fn local() -> Clock {
        let now = crate::now();
        Clock {
            now,
            midnight: now - now % DAY_SECONDS,
        }
    }
}

impl Since {
    /// The window this word keeps: from, and before (none means up to now and any clock skew past it).
    pub fn window(self, clock: &Clock) -> (u64, Option<u64>) {
        let days_before = |days: u64| clock.midnight.saturating_sub(days * DAY_SECONDS);
        match self {
            Self::Today => (clock.midnight, None),
            Self::Yesterday => (days_before(1), Some(clock.midnight)),
            Self::Week => (days_before(6), None),
            Self::Month => (days_before(29), None),
        }
    }
}

/// One chip word: a type or a date.
enum Label {
    Kind(Kind),
    Since(Since),
}

fn label(word: &str) -> Option<Label> {
    PREFIXES
        .iter()
        .find(|&&(label, _)| label == word)
        .map(|&(_, kind)| Label::Kind(kind))
        .or_else(|| {
            DATE_WORDS
                .iter()
                .find(|&&(label, _)| label == word)
                .map(|&(_, since)| Label::Since(since))
        })
}

/// The chip's words, single-spaced: at most one type and one date, in either order (`pdf today`, `week code`).
fn labels(chip: &str) -> Option<(Option<Kind>, Option<Since>)> {
    let (mut kind, mut since) = (None, None);
    for word in chip.split(' ') {
        let taken = match label(word)? {
            Label::Kind(k) => kind.replace(k).is_some(),
            Label::Since(s) => since.replace(s).is_some(),
        };
        if taken {
            return None;
        }
    }
    Some((kind, since))
}

/// Whether `word` is a chip the search box shows (`sill::chips`): a type, a date word, or one of each. The box
/// grows a type chip into `pdf today` when a date word follows it, and hands `parse` its chip and text joined by a
/// space (`ChipField::query`).
pub fn is_label(word: &str) -> bool {
    labels(word).is_some()
}

/// How many words a chip holds at most: one type and one date.
const MAX_CHIP_WORDS: usize = 2;

/// Byte range of the leading chip words in the original text, with what they keep.
fn prefix(text: &str) -> Option<(std::ops::Range<usize>, Option<Kind>, Option<Since>)> {
    let trimmed = text.trim_start();
    let lead = text.len() - trimmed.len();
    let mut found = None;
    let mut start = 0;
    for _ in 0..MAX_CHIP_WORDS {
        let rest = &trimmed[start..];
        let len = rest.find(' ').unwrap_or(rest.len());
        let end = start + len;
        // A bare label also gives type-only results, matching Stash's field.
        match (len > 0).then(|| labels(&trimmed[..end])).flatten() {
            Some((kind, since)) => found = Some((lead..lead + end, kind, since)),
            None => break,
        }
        if end == trimmed.len() {
            break;
        }
        start = end + 1;
    }
    found
}

/// How one search word constrains a result.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Role {
    /// An earlier positive word: it must appear somewhere in the full path (Everything's `path:`).
    Path,
    /// The last positive word: it must appear in the name. Everything matches it against the full path instead
    /// when it holds a `\` (its `match_path_when_search_contains_path_separator` setting, on by default).
    Name,
    /// A `-word`: it must not appear anywhere in the full path (Everything's `!path:`).
    Excluded,
}

/// One word or phrase, with `/` already turned into `\`. Matching is case-insensitive substring.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Term {
    pub text: String,
    pub role: Role,
}

/// A word with `*` (any run of characters) or `?` (one character). Windows names can hold neither, so these are
/// always wildcards. A name word must match the whole name, as in Explorer (`*.rs`, `main*`); a path or `-` word,
/// or a name word holding a `\`, matches anywhere in the full path.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Pattern {
    /// Lowercase, with `/` already turned into `\`.
    pub glob: String,
    pub role: Role,
}

impl Pattern {
    /// Whether this word lets a row through; `path` is lowercase.
    fn keeps(&self, path: &str) -> bool {
        let glob: Vec<char> = self.glob.chars().collect();
        match self.role {
            Role::Name if !self.glob.contains('\\') => {
                let name = path.rsplit('\\').next().unwrap_or(path);
                glob_matches(&glob, name)
            }
            Role::Excluded => !glob_matches_within(&glob, path),
            Role::Name | Role::Path => glob_matches_within(&glob, path),
        }
    }
}

/// Whether `glob` (`*` and `?`) matches all of `text`. Greedy with one backtrack point, so it stays linear for
/// ordinary patterns.
fn glob_matches(glob: &[char], text: &str) -> bool {
    let text: Vec<char> = text.chars().collect();
    let (mut g, mut t) = (0, 0);
    let mut star: Option<(usize, usize)> = None;
    while t < text.len() {
        match glob.get(g) {
            Some('*') => {
                star = Some((g, t));
                g += 1;
            }
            Some(&c) if c == '?' || c == text[t] => {
                g += 1;
                t += 1;
            }
            _ => match star {
                Some((star_g, star_t)) => {
                    g = star_g + 1;
                    t = star_t + 1;
                    star = Some((star_g, star_t + 1));
                }
                None => return false,
            },
        }
    }
    glob[g..].iter().all(|&c| c == '*')
}

/// Whether `glob` matches somewhere inside `text`.
fn glob_matches_within(glob: &[char], text: &str) -> bool {
    let mut within = Vec::with_capacity(glob.len() + 2);
    within.push('*');
    within.extend_from_slice(glob);
    within.push('*');
    glob_matches(&within, text)
}

fn is_wild(word: &str) -> bool {
    word.contains(['*', '?'])
}

/// The longest run of a wildcard word without `*` or `?`: every match holds it, so the index can narrow by it.
fn longest_piece(word: &str) -> &str {
    word.split(['*', '?'])
        .max_by_key(|piece| piece.len())
        .unwrap_or("")
}

pub use scout_index_protocol::SizeRange;

/// What a `size:` word names after the colon: Everything's size constants and their byte ranges (voidtools,
/// Searching: `size:tiny` and the rest, 1,024-byte kilobytes, both ends included).
const SIZE_CONSTANTS: [(&str, u64, u64); 7] = [
    ("empty", 0, 0),
    ("tiny", 1, 10 << 10),
    ("small", (10 << 10) + 1, 100 << 10),
    ("medium", (100 << 10) + 1, 1 << 20),
    ("large", (1 << 20) + 1, 16 << 20),
    ("huge", (16 << 20) + 1, 128 << 20),
    ("gigantic", (128 << 20) + 1, u64::MAX),
];

/// Size units Everything accepts after a number, lowercased, binary as Everything's are by default.
const SIZE_UNITS: [(&str, u64); 5] = [
    ("tb", 1 << 40),
    ("gb", 1 << 30),
    ("mb", 1 << 20),
    ("kb", 1 << 10),
    ("b", 1),
];

/// The word's prefix that makes it a size filter.
const SIZE_PREFIX: &str = "size:";

/// A size like `10mb`, `1.5gb`, or `512`: its bytes, and the step its last digit stands for (a whole unit, or a
/// tenth of one after one decimal), which a bare `size:10mb` spans as Everything does (10 MB up to 11 MB).
fn size_value(text: &str) -> Option<(u64, u64)> {
    let (number, unit) = SIZE_UNITS
        .iter()
        .find_map(|&(suffix, bytes)| text.strip_suffix(suffix).map(|n| (n, bytes)))
        .unwrap_or((text, 1));
    let (whole, fraction) = number.split_once('.').unwrap_or((number, ""));
    if whole.is_empty() || !(whole.bytes().chain(fraction.bytes())).all(|b| b.is_ascii_digit()) {
        return None;
    }
    let scale = 10u64.checked_pow(fraction.len() as u32)?;
    let digits: u64 = format!("{whole}{fraction}").parse().ok()?;
    let bytes = digits.checked_mul(unit)? / scale;
    Some((bytes, (unit / scale).max(1)))
}

/// The range a `size:` word keeps, from the text after the colon: a constant (`large`), a comparison (`>10mb`,
/// `<=1kb`, `=0`), a range with both ends included (`1mb..5mb`, `1mb-5mb`), or a bare size, which spans its
/// last digit's step (`10mb` keeps 10 MB up to 11 MB, as in Everything 1.5). None for anything else (`!=`, `!`,
/// a typo): the word then stays an ordinary word, as it is in Scout's other syntax.
fn parse_size(spec: &str) -> Option<SizeRange> {
    let spec = spec.to_ascii_lowercase();
    if let Some(&(_, min, max)) = SIZE_CONSTANTS.iter().find(|(name, ..)| *name == spec) {
        return Some(SizeRange { min, max });
    }
    fn range(min: u64, max: u64) -> Option<SizeRange> {
        (min <= max).then_some(SizeRange { min, max })
    }
    for separator in ["..", "-"] {
        if let Some((from, to)) = spec.split_once(separator) {
            return range(size_value(from)?.0, size_value(to)?.0);
        }
    }
    /// What a comparison keeps, given the size after its operator.
    type Keeps = fn(u64) -> Option<SizeRange>;
    let comparisons: [(&str, Keeps); 6] = [
        ("<=", |v| range(0, v)),
        (">=", |v| range(v, u64::MAX)),
        ("==", |v| range(v, v)),
        ("<", |v| range(0, v.checked_sub(1)?)),
        (">", |v| range(v.checked_add(1)?, u64::MAX)),
        ("=", |v| range(v, v)),
    ];
    for (operator, keeps) in comparisons {
        if let Some(value) = spec.strip_prefix(operator) {
            return keeps(size_value(value)?.0);
        }
    }
    let (value, step) = size_value(&spec)?;
    range(value, value.saturating_add(step - 1))
}

/// Both ranges at once (Everything ANDs two `size:` words). Disjoint ones keep only files of `u64::MAX`
/// bytes, which no volume holds.
fn intersect(a: SizeRange, b: SizeRange) -> SizeRange {
    let (min, max) = (a.min.max(b.min), a.max.min(b.max));
    if min <= max {
        SizeRange { min, max }
    } else {
        SizeRange {
            min: u64::MAX,
            max: u64::MAX,
        }
    }
}

/// A parsed search: an optional type chip, an optional date word, and the words, in typed order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Search {
    pub kind: Option<Kind>,
    pub since: Option<Since>,
    /// From the `size:` words: files of this many bytes only. Both indexes filter by it themselves.
    pub size: Option<SizeRange>,
    /// What the index matches: plain words, and each wildcard word's longest plain piece.
    pub terms: Vec<Term>,
    /// The wildcard words in full, checked by `keeps` on the index's rows.
    pub patterns: Vec<Pattern>,
}

impl Search {
    /// Nothing to search for; Scout returns no results rather than the whole index.
    pub fn is_empty(&self) -> bool {
        self.kind.is_none()
            && self.since.is_none()
            && self.size.is_none()
            && self.terms.is_empty()
            && self.patterns.is_empty()
    }

    /// Whether the index should list the newest files first: a date word keeps only recent files, and a capped
    /// newest-first list holds all of them unless there are more than the cap.
    pub fn wants_recent_first(&self) -> bool {
        self.since.is_some()
    }

    /// Whether a row the index returned passes the parts the index doesn't check: the date word and the wildcard
    /// words. `modified` is Unix seconds; a row without a date fails any date word.
    pub fn keeps(&self, path: &str, modified: Option<u64>, clock: &Clock) -> bool {
        if let Some(since) = self.since {
            let (from, before) = since.window(clock);
            let inside = modified.is_some_and(|m| m >= from && before.is_none_or(|b| m < b));
            if !inside {
                return false;
            }
        }
        if self.patterns.is_empty() {
            return true;
        }
        let path = path.to_lowercase();
        self.patterns.iter().all(|pattern| pattern.keeps(&path))
    }

    /// The same search in Everything's syntax, each term quoted.
    pub fn everything_syntax(&self) -> String {
        let mut parts = Vec::new();
        if let Some(kind) = self.kind {
            parts.push(kind.everything_filter());
        }
        for term in &self.terms {
            let modifier = match term.role {
                Role::Excluded => "!path:",
                Role::Path => "path:",
                Role::Name => "",
            };
            parts.push(format!("{modifier}\"{}\"", term.text));
        }
        if let Some(size) = self.size {
            parts.push(match (size.min, size.max) {
                (min, u64::MAX) => format!("size:>={min}"),
                (0, max) => format!("size:<={max}"),
                (min, max) => format!("size:{min}..{max}"),
            });
        }
        parts.join(" ")
    }
}

#[derive(Debug, PartialEq)]
pub struct Query {
    pub everything: String,
    /// Positive text only: no chip, quote delimiters, or exclusions.
    pub ranking: String,
}

/// What `tokens` finds: the chip's type and date, the `size:` words' range, and the other words, each flagged
/// when it is a `-word` exclusion.
type Tokens = (
    Option<Kind>,
    Option<Since>,
    Option<SizeRange>,
    Vec<(String, bool)>,
);

/// The chip, the `size:` words (unquoted and not excluded), and the other typed words.
fn tokens(text: &str) -> Tokens {
    let chip = prefix(text);
    let rest = chip
        .as_ref()
        .map_or(text, |(range, _, _)| &text[range.end..]);
    let mut terms = Vec::new();
    let mut size: Option<SizeRange> = None;
    let mut chars = rest.chars().peekable();
    while let Some(c) = chars.next() {
        if c.is_whitespace() {
            continue;
        }
        let excluded = c == '-' && chars.peek().is_some_and(|c| !c.is_whitespace());
        let mut token = String::new();
        let mut quoted = false;
        let mut had_quote = false;
        let first = if excluded { chars.next().unwrap() } else { c };
        for c in std::iter::once(first).chain(chars.by_ref()) {
            if c == '"' {
                quoted = !quoted;
                had_quote = true;
            } else if c.is_whitespace() && !quoted {
                break;
            } else {
                token.push(c);
            }
        }
        let range = (!excluded && !had_quote)
            .then(|| {
                let spec = token.get(SIZE_PREFIX.len()..)?;
                token[..SIZE_PREFIX.len()]
                    .eq_ignore_ascii_case(SIZE_PREFIX)
                    .then(|| parse_size(spec))?
            })
            .flatten();
        if let Some(range) = range {
            size = Some(size.map_or(range, |s| intersect(s, range)));
        } else if !token.is_empty() {
            terms.push((token, excluded));
        }
    }
    let (kind, since) = chip.map_or((None, None), |(_, kind, since)| (kind, since));
    (kind, since, size, terms)
}

pub fn parse_search(text: &str) -> Search {
    let (kind, since, size, words) = tokens(text);
    let last_positive = words.iter().rposition(|(_, excluded)| !excluded);
    let mut terms = Vec::new();
    let mut patterns = Vec::new();
    for (i, (word, excluded)) in words.into_iter().enumerate() {
        let text = word.replace('/', "\\");
        let role = if excluded {
            Role::Excluded
        } else if Some(i) != last_positive {
            Role::Path
        } else {
            Role::Name
        };
        if !is_wild(&text) {
            terms.push(Term { text, role });
            continue;
        }
        // An excluded wildcard word only drops rows the whole pattern matches, so its piece can't go to the index.
        let piece = longest_piece(&text);
        if role != Role::Excluded && !piece.is_empty() {
            terms.push(Term {
                text: piece.to_owned(),
                role,
            });
        }
        patterns.push(Pattern {
            glob: text.to_lowercase(),
            role,
        });
    }
    Search {
        kind,
        since,
        size,
        terms,
        patterns,
    }
}

pub fn parse(text: &str) -> Query {
    let (_, _, _, words) = tokens(text);
    Query {
        everything: parse_search(text).everything_syntax(),
        // A wildcard word ranks nothing: its pieces are in every row the pattern keeps.
        ranking: words
            .into_iter()
            .filter(|(word, excluded)| !excluded && !is_wild(word))
            .map(|(term, _)| term)
            .collect::<Vec<_>>()
            .join(" "),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn phrases_and_unclosed_quotes() {
        for text in ["\"quarterly report\"", "\"quarterly report"] {
            assert_eq!(
                parse(text),
                Query {
                    everything: "\"quarterly report\"".into(),
                    ranking: "quarterly report".into()
                }
            );
        }
        assert_eq!(
            parse("\"engr 34\" syllabus").everything,
            "path:\"engr 34\" \"syllabus\""
        );
        assert_eq!(parse("bad\"text").everything, "\"badtext\"");
        assert_eq!(parse("\"\"").everything, "");
    }

    #[test]
    fn exclusions_and_literal_hyphens() {
        assert_eq!(
            parse("report -draft"),
            Query {
                everything: "\"report\" !path:\"draft\"".into(),
                ranking: "report".into()
            }
        );
        assert_eq!(
            parse("-draft report").everything,
            "!path:\"draft\" \"report\""
        );
        assert_eq!(
            parse("report -\"old draft\"").everything,
            "\"report\" !path:\"old draft\""
        );
        assert_eq!(
            parse("semi-final -").everything,
            "path:\"semi-final\" \"-\""
        );
        assert_eq!(parse("\"-draft\"").ranking, "-draft");
        assert_eq!(parse("-draft").ranking, "");
    }

    #[test]
    fn chip_filters_render_the_same_everything_syntax_as_before_the_index_trait() {
        let rendered: Vec<_> = PREFIXES
            .iter()
            .map(|&(label, kind)| (label, kind.everything_filter()))
            .collect();
        assert_eq!(
            rendered,
            [
                ("folder", "folder:".to_owned()),
                ("pdf", "ext:pdf".to_owned()),
                ("img", "ext:png;jpg;jpeg;gif;webp;heic;avif;bmp;tif;tiff;svg".to_owned()),
                ("video", "ext:mp4;mov;mkv;webm;avi;m4v".to_owned()),
                ("doc", "ext:doc;docx;odt;rtf;txt;md;ppt;pptx;xls;xlsx;csv".to_owned()),
                (
                    "code",
                    "ext:rs;py;c;h;cpp;hpp;cs;java;kt;js;ts;tsx;jsx;go;v;sv;vhd;m;ps1;sh;toml;json;yaml;yml"
                        .to_owned()
                ),
            ]
        );
    }

    #[test]
    fn structured_search_roles() {
        let search = parse_search("code dev/scout -target main");
        assert_eq!(search.kind, Some(PREFIXES[5].1));
        let roles: Vec<_> = search
            .terms
            .iter()
            .map(|t| (t.text.as_str(), t.role))
            .collect();
        assert_eq!(
            roles,
            [
                ("dev\\scout", Role::Path),
                ("target", Role::Excluded),
                ("main", Role::Name)
            ]
        );
        assert!(parse_search("\"\"").is_empty());
        assert!(!parse_search("img").is_empty());
    }

    #[test]
    fn every_chip_and_type_only_query() {
        for (label, kind) in PREFIXES {
            let filter = kind.everything_filter();
            assert_eq!(parse(label).everything, filter);
            assert_eq!(parse(&format!("{label} ")).ranking, "");
            assert_eq!(
                parse(&format!("{label} syllabus")).everything,
                format!("{filter} \"syllabus\"")
            );
            assert_eq!(parse(&format!("{label} syllabus")).ranking, "syllabus");
        }
        assert_eq!(prefix("  img x").unwrap().0, 2..5);
        assert_eq!(parse("pdfs").everything, "\"pdfs\"");
        assert_eq!(parse("codex").everything, "\"codex\"");
        assert_eq!(
            parse("\"pdf\" syllabus").everything,
            "path:\"pdf\" \"syllabus\""
        );
        assert!(prefix("pdf\tsyllabus").is_none());
    }

    #[test]
    fn the_box_query_of_a_chip_and_text_parses_to_the_same_filter() {
        for (label, kind) in PREFIXES {
            let filter = kind.everything_filter();
            let mut field = sill::chips::ChipField::with_text(is_label, &format!("{label} "));
            assert_eq!(field.chip.as_deref(), Some(label));
            assert_eq!(parse(&field.query()).everything, filter);
            field.insert("end of term");
            assert_eq!(
                parse(&field.query()).everything,
                format!("{filter} path:\"end\" path:\"of\" \"term\"")
            );
        }
        assert!(!is_label("pdfs"));
    }

    /// Everything's `size:` forms: comparisons, ranges with both ends included, a bare size spanning its last
    /// digit, the constants, and the units, in any case; the word leaves the terms and the ranking.
    #[test]
    fn size_words_keep_a_range_of_file_sizes() {
        const KB: u64 = 1 << 10;
        const MB: u64 = 1 << 20;
        const GB: u64 = 1 << 30;
        let range = |min, max| Some(SizeRange { min, max });
        for (word, size) in [
            ("size:>10mb", range(10 * MB + 1, u64::MAX)),
            ("size:>=10mb", range(10 * MB, u64::MAX)),
            ("size:<1kb", range(0, KB - 1)),
            ("size:<=1KB", range(0, KB)),
            ("size:=0", range(0, 0)),
            ("size:==4096", range(4096, 4096)),
            ("size:1mb..5mb", range(MB, 5 * MB)),
            ("size:1mb-5mb", range(MB, 5 * MB)),
            ("size:10mb", range(10 * MB, 11 * MB - 1)),
            ("size:512", range(512, 512)),
            ("size:512b", range(512, 512)),
            ("size:1.5gb", range(GB * 3 / 2, GB * 3 / 2 + GB / 10 - 1)),
            ("SIZE:>2TB", range((2 << 40) + 1, u64::MAX)),
            ("size:empty", range(0, 0)),
            ("size:tiny", range(1, 10 * KB)),
            ("size:large", range(MB + 1, 16 * MB)),
            ("size:gigantic", range(128 * MB + 1, u64::MAX)),
        ] {
            let search = parse_search(&format!("report {word}"));
            assert_eq!(search.size, size, "{word}");
            assert_eq!(search.terms.len(), 1, "{word}");
            assert_eq!(search.terms[0].role, Role::Name, "{word}");
            assert_eq!(parse(&format!("report {word}")).ranking, "report");
        }
        // Not a size: an excluded or quoted word, an operator Scout doesn't take, a typo, an inverted range.
        for word in [
            "-size:>1mb",
            "\"size:>1mb\"",
            "size:!=0",
            "size:>abc",
            "size:5mb..1mb",
            "size:",
        ] {
            let search = parse_search(word);
            assert_eq!(search.size, None, "{word}");
            assert_eq!(search.terms.len(), 1, "{word}");
        }
        // Two size words keep what both do; disjoint ones keep nothing a disk holds.
        assert_eq!(
            parse_search("size:>1mb size:<2mb").size,
            range(MB + 1, 2 * MB - 1)
        );
        assert_eq!(
            parse_search("size:<1kb size:>1mb").size,
            range(u64::MAX, u64::MAX)
        );
        // A size word alone is a search; Everything gets the range in bytes.
        assert!(!parse_search("size:>1gb").is_empty());
        assert_eq!(parse("size:>1gb").everything, format!("size:>={}", GB + 1));
        assert_eq!(parse("size:<1kb pdf").everything, "\"pdf\" size:<=1023");
        assert_eq!(
            parse("img size:1mb..2mb").everything,
            format!(
                "{} size:{MB}..{}",
                PREFIXES[2].1.everything_filter(),
                2 * MB
            )
        );
    }

    const CLOCK: Clock = Clock {
        now: 1_000_000_000 + 15 * 3600,
        midnight: 1_000_000_000,
    };
    const HOUR: u64 = 3600;

    #[test]
    fn date_words_chip_alone_or_with_a_type_in_either_order() {
        for (text, kind, since) in [
            ("today", None, Some(Since::Today)),
            ("pdf week x", Some(PREFIXES[1].1), Some(Since::Week)),
            ("month code x", Some(PREFIXES[5].1), Some(Since::Month)),
        ] {
            let search = parse_search(text);
            assert_eq!((search.kind, search.since), (kind, since), "{text}");
        }
        // Two of a kind, or a date word after other text, stay words.
        assert_eq!(parse_search("today week").since, Some(Since::Today));
        assert_eq!(parse_search("today week").terms[0].text, "week");
        assert_eq!(parse_search("notes today").since, None);
        assert!(is_label("pdf today") && is_label("yesterday img"));
        assert!(!is_label("pdf img") && !is_label("today week") && !is_label("pdf  today"));
        // A date word searches newest first, and its words still rank.
        assert!(parse_search("today").wants_recent_first());
        assert_eq!(parse("today syllabus").ranking, "syllabus");
        assert_eq!(
            parse("pdf today syllabus").everything,
            "ext:pdf \"syllabus\""
        );
    }

    #[test]
    fn a_type_and_a_date_typed_into_the_box_are_two_chips_that_go_one_at_a_time() {
        // Typed as in the popup, one character at a time (`pdf ` then `today `).
        let mut field = sill::chips::ChipField::new(is_label);
        for ch in "pdf today ".chars() {
            field.insert(&ch.to_string());
        }
        assert_eq!(field.chips(), ["pdf", "today"]);
        assert_eq!(field.text, "");
        let search = parse_search(&field.query());
        assert_eq!(
            (search.kind, search.since),
            (Some(PREFIXES[1].1), Some(Since::Today))
        );
        // Backspace takes off the date chip, then the type chip.
        field.backspace(false);
        assert_eq!(field.chips(), ["pdf"]);
        assert_eq!(parse_search(&field.query()).since, None);
        field.backspace(false);
        assert!(field.chips().is_empty() && field.is_empty());
        // The date first works the same way, and a second type stays text.
        let field = sill::chips::ChipField::with_text(is_label, "week code img ");
        assert_eq!(field.chips(), ["week", "code"]);
        assert_eq!(field.text, "img ");
    }

    #[test]
    fn date_windows_follow_local_days() {
        let keeps = |text: &str, modified: Option<u64>| {
            parse_search(text).keeps("c:\\a\\b.txt", modified, &CLOCK)
        };
        let midnight = CLOCK.midnight;
        assert!(keeps("today", Some(midnight)));
        assert!(!keeps("today", Some(midnight - 1)));
        assert!(keeps("yesterday", Some(midnight - 1)));
        assert!(keeps("yesterday", Some(midnight - 24 * HOUR)));
        assert!(!keeps("yesterday", Some(midnight)));
        assert!(!keeps("yesterday", Some(midnight - 24 * HOUR - 1)));
        assert!(keeps("week", Some(midnight - 6 * 24 * HOUR)));
        assert!(!keeps("week", Some(midnight - 6 * 24 * HOUR - 1)));
        assert!(keeps("month", Some(midnight - 29 * 24 * HOUR)));
        assert_eq!(parse_search("pastweek").since, Some(Since::Week));
        assert_eq!(parse_search("pastmonth x").since, Some(Since::Month));
        assert!(!keeps("today", None));
        assert!(keeps("anything", None));
    }

    #[test]
    fn wildcards_send_their_longest_piece_and_match_the_whole_name() {
        let search = parse_search("dev *.rs");
        assert_eq!(search.terms[1].text, ".rs");
        assert_eq!(search.terms[1].role, Role::Name);
        assert_eq!(search.everything_syntax(), "path:\"dev\" \".rs\"");
        let keeps = |text: &str, path: &str| parse_search(text).keeps(path, None, &CLOCK);
        assert!(keeps("*.rs", r"C:\dev\Main.RS"));
        assert!(!keeps("*.rs", r"C:\dev\main.rsync"));
        assert!(!keeps("*.rs", r"C:\dev\x.rs\notes.txt"));
        assert!(keeps("main*.rs", r"C:\dev\main_test.rs"));
        assert!(!keeps("main*.rs", r"C:\dev\domain.rs"));
        assert!(keeps("report-??.pdf", r"C:\d\report-07.pdf"));
        assert!(!keeps("report-??.pdf", r"C:\d\report-7.pdf"));
        // Earlier and excluded wildcard words match anywhere in the path.
        assert!(keeps("engr* lab", r"C:\school\engr34\lab.docx"));
        assert!(!keeps("engr* lab", r"C:\school\math\lab.docx"));
        assert!(!keeps("lab -*backup*", r"C:\old-backups\lab.docx"));
        assert!(keeps("lab -*backup*", r"C:\school\lab.docx"));
        // An excluded pattern sends nothing to the index; a bare `*` sends no term but still searches.
        assert!(
            parse_search("lab -*backup*")
                .terms
                .iter()
                .all(|t| t.role != Role::Excluded)
        );
        assert!(parse_search("*").terms.is_empty() && !parse_search("*").is_empty());
        // Wildcard words don't rank, so `*.rs` alone lists the newest first.
        assert_eq!(parse("*.rs").ranking, "");
        assert_eq!(parse("main *.rs").ranking, "main");
    }

    #[test]
    fn glob_backtracks_past_a_false_start() {
        let glob = |g: &str, t: &str| glob_matches(&g.chars().collect::<Vec<_>>(), t);
        assert!(glob("*ab*ab", "xabyabab"));
        assert!(glob("a*", "a"));
        assert!(glob("*", ""));
        assert!(!glob("a?", "a"));
        assert!(glob("ü?.txt", "üx.txt"));
    }

    #[test]
    fn plain_queries_keep_their_mapping() {
        assert_eq!(
            parse("phone-toolbox README.md").everything,
            "path:\"phone-toolbox\" \"README.md\""
        );
        assert_eq!(
            parse("  aero\tmodern  ").everything,
            "path:\"aero\" \"modern\""
        );
        assert_eq!(
            parse("dev/scout Cargo.toml").everything,
            "path:\"dev\\scout\" \"Cargo.toml\""
        );
        assert_eq!(
            parse("pdf \"engr 34\" report -draft").everything,
            "ext:pdf path:\"engr 34\" \"report\" !path:\"draft\""
        );
    }
}
