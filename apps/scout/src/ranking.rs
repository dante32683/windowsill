use crate::{Candidate, history::Pick};
use serde::Serialize;
use std::collections::HashMap;

/// All score weights. Exact sits 100 above prefix, and the lower tiers are 200
/// apart. Recency (up to 120) can lift a recent prefix match over a stale exact
/// one: "aero" should find the cursor pack made yesterday before a year-old
/// "aero" folder inside an unpacked installer. Location penalties can cross
/// match tiers.
#[derive(Clone, Debug)]
pub struct Weights {
    pub exact: f64,
    pub prefix: f64,
    pub word: f64,
    pub substring: f64,
    pub path: f64,
    pub context: f64,
    pub personal: f64,
    pub modified: f64,
    pub modified_half_life_days: f64,
    pub picked: f64,
    pub same_query: f64,
    pub pick_half_life_days: f64,
    pub system_penalty: f64,
    pub generated_penalty: f64,
}

impl Default for Weights {
    fn default() -> Self {
        Self {
            exact: 700.0,
            prefix: 600.0,
            word: 400.0,
            substring: 200.0,
            path: 0.0,
            // Typed folder words are explicit, so they outrank recency.
            context: 150.0,
            personal: 35.0,
            modified: 120.0,
            modified_half_life_days: 14.0,
            picked: 30.0,
            same_query: 50.0,
            pick_half_life_days: 30.0,
            system_penalty: -500.0,
            generated_penalty: -350.0,
        }
    }
}

#[derive(Clone, Debug)]
pub struct Ranker {
    pub weights: Weights,
    /// The preferred folders, normalized: a file under one gets `Weights::personal`.
    pub personal_roots: Vec<String>,
    /// The user's profile folder, which relative preferred folders are under.
    pub home: String,
}

/// Preferred folders when settings.json names none (`"preferredFolders"`), under the user's profile folder: where
/// people keep their own files.
pub const DEFAULT_PREFERRED_FOLDERS: [&str; 5] =
    ["Documents", "dev", "Downloads", "Desktop", "Pictures"];

/// A path as history and ranking compare it: lowercase, backslashes only, no trailing backslash.
pub fn normalize(path: &str) -> String {
    // Lowercasing first makes the one copy every path needs; a forward slash is rare in a Windows path, so the
    // second copy almost never happens. Neither slash is a letter, so the order doesn't change the result.
    let mut path = path.to_lowercase();
    if path.contains('/') {
        path = path.replace('/', "\\");
    }
    let kept = path.trim_end_matches('\\').len();
    path.truncate(kept);
    path
}

pub fn under(path: &str, root: &str) -> bool {
    path == root || path.strip_prefix(root).is_some_and(|s| s.starts_with('\\'))
}

pub fn normalized_query(query: &str) -> String {
    query
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct Score {
    pub name: f64,
    pub context: f64,
    pub personal: f64,
    pub modified: f64,
    pub picked: f64,
    pub same_query: f64,
    pub penalty: f64,
}

impl Score {
    pub fn total(&self) -> f64 {
        self.name
            + self.context
            + self.personal
            + self.modified
            + self.picked
            + self.same_query
            + self.penalty
    }
}

// Civil days used by the ranking half-life settings: 24 hours × 60 minutes × 60 seconds.
const SECONDS_PER_DAY: u64 = 86_400;

fn decay(now: u64, then: u64, half_life: f64) -> f64 {
    (-(now.saturating_sub(then) as f64) / (SECONDS_PER_DAY as f64 * half_life)).exp2()
}

// Space-separated input should rank hyphenated and underscored names just as
// naturally as spaced names. Retrieval still decides which files match.
fn phrase(text: &str) -> String {
    let mut joined = String::with_capacity(text.len());
    push_phrase(&mut joined, text);
    joined
}

/// The runs of letters and digits in `text`: the words `phrase` joins with single spaces.
fn words(text: &str) -> impl Iterator<Item = &str> {
    text.split(|c: char| !c.is_alphanumeric())
        .filter(|part| !part.is_empty())
}

/// Appends `phrase(text)` to `out`.
fn push_phrase(out: &mut String, text: &str) {
    for (index, word) in words(text).enumerate() {
        if index > 0 {
            out.push(' ');
        }
        out.push_str(word);
    }
}

/// Whether `phrase(text)` equals `expected`, without building it. `expected` must be a nonempty phrase.
fn phrase_is(text: &str, expected: &str) -> bool {
    words(text).eq(expected.split(' '))
}

/// `phrase` with a space on each side, so a whole-word search is one `contains`.
fn spaced(phrase: &str) -> String {
    format!(" {phrase} ")
}

/// The phrase inside a `spaced` string.
fn unspaced(spaced: &str) -> &str {
    &spaced[1..spaced.len() - 1]
}

impl Ranker {
    pub fn for_home(home: &str) -> Self {
        let mut ranker = Self {
            weights: Weights::default(),
            personal_roots: Vec::new(),
            home: home.to_owned(),
        };
        ranker.set_preferred(&DEFAULT_PREFERRED_FOLDERS.map(str::to_owned));
        ranker
    }

    /// Use `folders` as the preferred folders: each a full path (`D:\Projects`) or a path under the profile
    /// folder (`Documents\Notes`).
    pub fn set_preferred(&mut self, folders: &[String]) {
        self.personal_roots = folders
            .iter()
            .map(|folder| {
                let folder = folder.replace('/', "\\");
                let full = folder.starts_with("\\\\") || folder.as_bytes().get(1) == Some(&b':');
                if full {
                    normalize(&folder)
                } else {
                    normalize(&format!(
                        "{}\\{}",
                        self.home,
                        folder.trim_start_matches('\\')
                    ))
                }
            })
            .collect();
    }

    pub fn score(&self, file: &Candidate, query: &str, picks: &[Pick], now: u64) -> Score {
        self.prepare(query, picks, now).score(file)
    }

    pub fn prepare<'a>(&'a self, query: &str, picks: &'a [Pick], now: u64) -> PreparedRanking<'a> {
        let history_query = normalized_query(query);
        let query = normalized_query(&crate::search::parse(query).ranking);
        let mut history = HashMap::<&str, PickStats>::new();
        for pick in picks {
            let stats = history.entry(pick.path.as_str()).or_default();
            let strength = decay(now, pick.time, self.weights.pick_half_life_days);
            stats.picked += strength;
            if pick.query == history_query {
                stats.same += strength;
            }
        }
        PreparedRanking {
            ranker: self,
            terms: query.split_whitespace().map(str::to_owned).collect(),
            full_phrase: spaced(&phrase(&query)),
            leaf: query.rsplit(' ').next().unwrap_or("").to_owned(),
            leaf_phrase: spaced(&phrase(query.rsplit(' ').next().unwrap_or(""))),
            context_phrase: query.rsplit_once(' ').map(|(context, _)| phrase(context)),
            query,
            history,
            now,
        }
    }
}

#[derive(Default)]
struct PickStats {
    picked: f64,
    same: f64,
}

/// Query normalization and decayed history totals shared by every candidate in a search.
pub struct PreparedRanking<'a> {
    ranker: &'a Ranker,
    query: String,
    terms: Vec<String>,
    /// The whole query as a phrase, with a space on each side (`spaced`).
    full_phrase: String,
    leaf: String,
    /// The last word as a phrase, with a space on each side.
    leaf_phrase: String,
    context_phrase: Option<String>,
    history: HashMap<&'a str, PickStats>,
    now: u64,
}

impl PreparedRanking<'_> {
    pub fn score(&self, file: &Candidate) -> Score {
        let w = &self.ranker.weights;
        let now = self.now;
        let name = file.name.to_lowercase();
        let stem = name.rsplit_once('.').map_or(name.as_str(), |(s, _)| s);
        // Earlier words can name a folder. Score the requested leaf name when
        // those words aren't all in the name itself.
        let (name_query, spaced_query) = if self.terms.iter().all(|term| name.contains(term)) {
            (self.query.as_str(), self.full_phrase.as_str())
        } else {
            (self.leaf.as_str(), self.leaf_phrase.as_str())
        };
        // Scoring runs once per candidate, up to `MAX_POOL_SIZE` times per keystroke, so it builds only the
        // strings it must: the phrase comparisons that can run word by word do (`phrase_is`), and the name's
        // phrase is built once, already spaced for the whole-word test.
        let query_phrase = unspaced(spaced_query);
        let spaced_name = if query_phrase.is_empty() {
            String::new()
        } else {
            let mut spaced_name = String::with_capacity(name.len() + 2);
            spaced_name.push(' ');
            push_phrase(&mut spaced_name, &name);
            spaced_name.push(' ');
            spaced_name
        };
        let name_score = if name_query.is_empty() {
            w.path
        } else if name == name_query
            || stem == name_query
            || (!query_phrase.is_empty()
                && (unspaced(&spaced_name) == query_phrase || phrase_is(stem, query_phrase)))
        {
            w.exact
        } else if name.starts_with(name_query)
            || (!query_phrase.is_empty() && unspaced(&spaced_name).starts_with(query_phrase))
        {
            w.prefix
        } else if !query_phrase.is_empty() && spaced_name.contains(spaced_query) {
            w.word
        } else if name.contains(name_query)
            || name_query
                .split_whitespace()
                .all(|term| name.contains(term))
        {
            w.substring
        } else {
            w.path
        };
        let path = normalize(&file.path);
        let parent_name = path
            .rsplit_once('\\')
            .map_or("", |(parent, _)| parent.rsplit('\\').next().unwrap_or(""));
        let context = self.context_phrase.as_ref().map_or(0.0, |context| {
            if !context.is_empty() && phrase_is(parent_name, context) {
                w.context
            } else {
                0.0
            }
        });
        // Penalties apply to directories, never a regular file named "build".
        let directory = if file.attributes & crate::DIRECTORY_ATTRIBUTE != 0 {
            path.as_str()
        } else {
            path.rsplit_once('\\').map_or("", |(parent, _)| parent)
        };
        let system = directory.split('\\').any(|p| {
            matches!(
                p,
                "windows"
                    | "windowsapps"
                    | "program files"
                    | "program files (x86)"
                    | "programdata"
                    | "$recycle.bin"
                    | "system volume information"
            )
        });
        let generated = directory.split('\\').any(|p| {
            matches!(
                p,
                "temp"
                    | "tmp"
                    | "cache"
                    | "caches"
                    | ".cache"
                    | ".git"
                    | "node_modules"
                    | "target"
                    | "build"
                    | "__pycache__"
                    | ".venv"
                    | ".gradle"
                    | ".npm"
                    | "npm-cache"
                    | "gpucache"
                    | "code cache"
                    | "localcache"
            )
        });
        let stats = self.history.get(path.as_str());
        let picked = stats.map_or(0.0, |stats| stats.picked);
        let same = stats.map_or(0.0, |stats| stats.same);
        Score {
            name: name_score,
            context,
            personal: if self.ranker.personal_roots.iter().any(|r| under(&path, r)) {
                w.personal
            } else {
                0.0
            },
            modified: file.modified.map_or(0.0, |t| {
                w.modified * decay(now, t, w.modified_half_life_days)
            }),
            picked: w.picked * (1.0 - (-picked).exp()),
            same_query: w.same_query * (1.0 - (-same).exp()),
            penalty: if system { w.system_penalty } else { 0.0 }
                + if generated { w.generated_penalty } else { 0.0 },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn syntax_does_not_score_but_typed_query_still_learns() {
        let ranker = Ranker::for_home("C:\\Users\\alex");
        let file = candidate("C:\\files\\quarterly report.pdf");
        let typed = "pdf \"quarterly report\" -draft";
        let picks = [Pick {
            path: normalize(&file.path),
            query: normalized_query(typed),
            time: 100,
        }];
        let filtered = ranker.score(&file, typed, &picks, 100);
        let plain = ranker.score(&file, "quarterly report", &picks, 100);
        assert_eq!(filtered.name, plain.name);
        assert_eq!(filtered.context, plain.context);
        assert!(filtered.same_query > 0.0);
        assert_eq!(plain.same_query, 0.0);
        let type_only = ranker.score(&file, "pdf ", &picks, 100);
        assert_eq!(type_only.name, ranker.weights.path);
        assert!(type_only.picked > 0.0);
    }

    #[test]
    fn prepared_history_totals_for_ten_thousand_candidates() {
        const CANDIDATES: usize = 10_000;
        const NOW: u64 = 100 * SECONDS_PER_DAY;
        let ranker = Ranker::for_home("C:\\Users\\alex");
        for pick_count in [10_000, 100_000] {
            let picks: Vec<_> = (0..pick_count)
                .map(|i| Pick {
                    path: normalize(&format!("C:\\files\\{}.txt", i % CANDIDATES)),
                    time: NOW - 30 * SECONDS_PER_DAY,
                    query: if (i / CANDIDATES).is_multiple_of(2) {
                        "file"
                    } else {
                        "other"
                    }
                    .into(),
                })
                .collect();
            let prepared = ranker.prepare("  FILE  ", &picks, NOW);
            // Every pick is exactly one half-life old. Known totals exercise
            // aggregation and path/query normalization without a second scorer.
            let per_path = pick_count / CANDIDATES;
            let expected_picked = ranker.weights.picked * (1.0 - (-0.5 * per_path as f64).exp());
            let same_count = per_path.div_ceil(2);
            let expected_same =
                ranker.weights.same_query * (1.0 - (-0.5 * same_count as f64).exp());
            for i in 0..CANDIDATES {
                let score = prepared.score(&candidate(&format!("C:\\FILES\\{i}.TXT")));
                assert_eq!(score.picked, expected_picked);
                assert_eq!(score.same_query, expected_same);
            }
            let missing = prepared.score(&candidate("C:\\files\\absent.txt"));
            assert_eq!(missing.picked, 0.0);
            assert_eq!(missing.same_query, 0.0);
        }
    }

    #[test]
    fn component_scans_preserve_every_penalty_and_filename_boundary() {
        let ranker = Ranker::for_home(r"C:\Users\example");
        for component in [
            "windows",
            "windowsapps",
            "program files",
            "program files (x86)",
            "programdata",
            "$recycle.bin",
            "system volume information",
        ] {
            let file = candidate(&format!(r"C:\{component}\example.txt"));
            assert_eq!(
                ranker.score(&file, "example", &[], 0).penalty,
                ranker.weights.system_penalty,
                "{component}"
            );
        }
        for component in [
            "temp",
            "tmp",
            "cache",
            "caches",
            ".cache",
            ".git",
            "node_modules",
            "target",
            "build",
            "__pycache__",
            ".venv",
            ".gradle",
            ".npm",
            "npm-cache",
            "gpucache",
            "code cache",
            "localcache",
        ] {
            let mut file = candidate(&format!(r"C:\{component}\example.txt"));
            assert_eq!(
                ranker.score(&file, "example", &[], 0).penalty,
                ranker.weights.generated_penalty,
                "{component}"
            );
            file.path = format!(r"C:\{component}");
            file.name = component.into();
            assert_eq!(ranker.score(&file, "example", &[], 0).penalty, 0.0);
            file.attributes = crate::DIRECTORY_ATTRIBUTE;
            assert_eq!(
                ranker.score(&file, "example", &[], 0).penalty,
                ranker.weights.generated_penalty
            );
        }
        let both = candidate(r"C:\Windows\build\example.txt");
        assert_eq!(
            ranker.score(&both, "example", &[], 0).penalty,
            ranker.weights.system_penalty + ranker.weights.generated_penalty
        );
    }

    /// `normalize` as it was first written, one string operation per rule.
    fn normalize_plainly(path: &str) -> String {
        path.replace('/', "\\")
            .trim_end_matches('\\')
            .to_lowercase()
    }

    /// `phrase` as it was first written.
    fn phrase_plainly(text: &str) -> String {
        text.split(|c: char| !c.is_alphanumeric())
            .filter(|part| !part.is_empty())
            .collect::<Vec<_>>()
            .join(" ")
    }

    /// The name tier as it was first written, every phrase built as its own string: what `score` must still
    /// give now that it compares word by word.
    fn name_score_plainly(weights: &Weights, file_name: &str, typed: &str) -> f64 {
        let w = weights;
        let query = normalized_query(&crate::search::parse(typed).ranking);
        let terms: Vec<&str> = query.split_whitespace().collect();
        let leaf = query.rsplit(' ').next().unwrap_or("");
        let name = file_name.to_lowercase();
        let stem = name.rsplit_once('.').map_or(name.as_str(), |(s, _)| s);
        let (name_query, query_phrase) = if terms.iter().all(|term| name.contains(term)) {
            (query.as_str(), phrase_plainly(&query))
        } else {
            (leaf, phrase_plainly(leaf))
        };
        let name_phrase = phrase_plainly(&name);
        let stem_phrase = phrase_plainly(stem);
        if name_query.is_empty() {
            w.path
        } else if name == name_query
            || stem == name_query
            || (!query_phrase.is_empty()
                && (name_phrase == query_phrase || stem_phrase == query_phrase))
        {
            w.exact
        } else if name.starts_with(name_query)
            || (!query_phrase.is_empty() && name_phrase.starts_with(&query_phrase))
        {
            w.prefix
        } else if !query_phrase.is_empty()
            && format!(" {name_phrase} ").contains(&format!(" {query_phrase} "))
        {
            w.word
        } else if name.contains(name_query)
            || name_query
                .split_whitespace()
                .all(|term| name.contains(term))
        {
            w.substring
        } else {
            w.path
        }
    }

    #[test]
    fn scoring_without_the_spare_strings_gives_the_same_tiers_and_paths() {
        let names = [
            "Lab Report.docx",
            "lab-report",
            "lab_report (2).final.PDF",
            "report",
            "Report.lab",
            "labreport.txt",
            "my lab report notes.md",
            "RÉSUMÉ final.pdf",
            "ΟΔΟΣ.txt",
            "a",
            "a.b",
            ".gitignore",
            "---",
            "...",
            " spaced  name .txt",
            "x-lab",
            "lab",
            "",
        ];
        let queries = [
            "lab report",
            "report",
            "lab",
            "a",
            "physics lab report",
            "lab-report",
            "LAB  REPORT",
            "résumé",
            "οδοσ",
            "-",
            ".",
            "pdf report",
            "\"lab report\" -draft",
            "",
        ];
        let ranker = Ranker::for_home("C:\\Users\\alex");
        for name in names {
            for query in queries {
                let file = Candidate {
                    path: format!("C:\\Physics Lab\\{name}"),
                    name: name.into(),
                    modified: None,
                    attributes: 0,
                    run_count: 0,
                };
                assert_eq!(
                    ranker.score(&file, query, &[], 0).name,
                    name_score_plainly(&ranker.weights, name, query),
                    "name {name:?}, query {query:?}"
                );
            }
        }
        for folder in ["Physics Lab", "physics-lab", "Physics", "lab", "--", ""] {
            let file = candidate(&format!("C:\\{folder}\\notes.txt"));
            for query in [
                "physics lab notes",
                "lab notes",
                "physics-lab notes",
                "notes",
            ] {
                let context = normalized_query(query)
                    .rsplit_once(' ')
                    .map(|(context, _)| phrase_plainly(context));
                let expected = context.is_some_and(|context| {
                    !context.is_empty() && phrase_plainly(&folder.to_lowercase()) == context
                });
                assert_eq!(
                    ranker.score(&file, query, &[], 0).context > 0.0,
                    expected,
                    "folder {folder:?}, query {query:?}"
                );
            }
        }
        for path in [
            "C:\\Users\\Alex\\Docs\\",
            "C:/Users/Alex/Docs//",
            "C:/Mixed\\Slashes/",
            "\\\\Server\\Share\\ΟΔΟΣ\\",
            "D:\\ΟΔΟΣ/",
            "\\",
            "",
        ] {
            assert_eq!(normalize(path), normalize_plainly(path), "{path:?}");
        }
    }

    fn candidate(path: &str) -> Candidate {
        Candidate {
            path: path.into(),
            name: path.rsplit('\\').next().unwrap().into(),
            modified: None,
            attributes: 0,
            run_count: 0,
        }
    }
    #[test]
    fn match_order_and_bounded_boosts() {
        let r = Ranker::for_home("C:\\Users\\alex");
        let names = [
            "aero.zip",
            "aero-modern.zip",
            "modern-aero.zip",
            "modernaero.zip",
            "other.zip",
        ];
        let scores: Vec<_> = names
            .iter()
            .map(|n| r.score(&candidate(n), "aero", &[], 0).total())
            .collect();
        assert!(scores.windows(2).all(|s| s[0] > s[1]));
        assert_eq!(
            r.score(&candidate("AERO.ZIP"), " Aero ", &[], 0).name,
            700.0
        );
    }
    #[test]
    fn cursor_pack_beats_system_and_generated_files() {
        let r = Ranker::for_home("C:\\Users\\alex");
        let cursor = r
            .score(
                &candidate("C:\\Users\\alex\\Documents\\Projects\\aero-modern-cursors.zip"),
                "aero",
                &[],
                0,
            )
            .total();
        for p in [
            "C:\\Program Files\\aero.dll",
            "C:\\Program Files\\WindowsApps\\aero.dll",
            "C:\\Windows\\aero.dll",
            "C:\\Users\\alex\\dev\\target\\aero.dll",
        ] {
            assert!(
                cursor > r.score(&candidate(p), "aero", &[], 0).total(),
                "{p}"
            );
        }
    }
    #[test]
    fn smooth_recency_and_same_query_history() {
        let r = Ranker::for_home("C:\\Users\\alex");
        let now = 100 * SECONDS_PER_DAY;
        let mut f = candidate("C:\\Users\\alex\\Downloads\\aero.zip");
        f.modified = Some(now - 14 * SECONDS_PER_DAY);
        assert_eq!(r.score(&f, "aero", &[], now).modified, 60.0);
        let picks = vec![Pick {
            path: normalize(&f.path),
            time: now,
            query: "aero".into(),
        }];
        let same = r.score(&f, "aero", &picks, now);
        let other = r.score(&f, "zip", &picks, now);
        assert!(same.same_query > other.same_query);
        assert!(same.picked > 0.0 && same.picked < 30.0);
        assert!(r.score(&f, "aero", &picks, now + SECONDS_PER_DAY).picked < same.picked);
    }
    #[test]
    fn recent_prefix_beats_stale_exact_installer_folder() {
        let r = Ranker::for_home("C:\\Users\\alex");
        let now = 400 * SECONDS_PER_DAY;
        let mut stale =
            candidate("C:\\Users\\alex\\Downloads\\MATLAB\\Setup\\archives\\common\\aero");
        stale.modified = Some(now - 300 * SECONDS_PER_DAY);
        stale.attributes = crate::DIRECTORY_ATTRIBUTE;
        let mut cursors = candidate(
            "C:\\Users\\alex\\Documents\\Projects\\desktop-setup\\artifacts\\aero-modern-cursors",
        );
        cursors.modified = Some(now - SECONDS_PER_DAY);
        cursors.attributes = crate::DIRECTORY_ATTRIBUTE;
        assert!(
            r.score(&cursors, "aero", &[], now).total() > r.score(&stale, "aero", &[], now).total()
        );
    }
    #[test]
    fn boundaries_and_unicode() {
        assert!(!under("c:\\devil", "c:\\dev"));
        let r = Ranker::for_home("C:\\Users\\alex");
        assert_eq!(r.score(&candidate("CAFÉ.txt"), "café", &[], 0).name, 700.0);
        assert_eq!(
            r.score(&candidate("C:\\builder\\aero.txt"), "aero", &[], 0)
                .penalty,
            0.0
        );
    }

    #[test]
    fn multiword_queries_rank_punctuated_names() {
        let r = Ranker::for_home("C:\\Users\\alex");
        assert_eq!(
            r.score(&candidate("phone-toolbox"), "Phone Toolbox", &[], 0)
                .name,
            700.0
        );
        assert_eq!(
            r.score(
                &candidate("aero-modern-cursors.zip"),
                "Aero Modern Cursors",
                &[],
                0
            )
            .name,
            700.0
        );
        assert_eq!(
            r.score(&candidate("phone-toolbox-ui"), "phone toolbox", &[], 0)
                .name,
            600.0
        );
        assert_eq!(
            r.score(&candidate("my_phone_toolbox.md"), "phone toolbox", &[], 0)
                .name,
            400.0
        );
        assert_eq!(
            r.score(&candidate("phone-toolbox"), "tool phone", &[], 0)
                .name,
            200.0
        );
        assert_eq!(r.score(&candidate("build"), "build", &[], 0).penalty, 0.0);
    }

    #[test]
    fn exact_parent_context_beats_recent_sibling_readmes() {
        let r = Ranker::for_home("C:\\Users\\alex");
        let main = candidate("C:\\Users\\alex\\dev\\phone-toolbox\\README.md");
        let mut sibling = candidate("C:\\Users\\alex\\dev\\phone-toolbox-ui\\README.md");
        sibling.modified = Some(100);
        let main_score = r.score(&main, "Phone Toolbox README", &[], 100);
        let sibling_score = r.score(&sibling, "Phone Toolbox README", &[], 100);
        assert_eq!(main_score.name, 700.0);
        assert_eq!(main_score.context, 150.0);
        assert_eq!(sibling_score.context, 0.0);
        assert!(main_score.total() > sibling_score.total());
    }
    #[test]
    fn preferred_folders_take_profile_relative_and_full_paths() {
        let mut r = Ranker::for_home("C:\\Users\\alex");
        let personal = |r: &Ranker, path: &str| r.score(&candidate(path), "notes", &[], 0).personal;
        assert_eq!(personal(&r, "C:\\Users\\alex\\Documents\\notes.txt"), 35.0);
        assert_eq!(personal(&r, "D:\\Projects\\notes.txt"), 0.0);
        r.set_preferred(&["Documents/Notes".into(), "d:\\projects\\".into()]);
        assert_eq!(
            personal(&r, "C:\\Users\\alex\\Documents\\Notes\\notes.txt"),
            35.0
        );
        assert_eq!(personal(&r, "D:\\Projects\\notes.txt"), 35.0);
        // Documents itself is no longer preferred.
        assert_eq!(personal(&r, "C:\\Users\\alex\\Documents\\notes.txt"), 0.0);
    }
}
