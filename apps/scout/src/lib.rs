//! In-process ranking over Everything. Use Engine on a background thread, or
//! QueryWorker for coalesced per-keystroke requests. No shell commands or UI.
pub mod browse;
pub mod content;
pub mod everything;
pub mod history;
pub mod index;
pub mod media;
pub mod names;
pub mod ranking;
pub mod recent;
pub mod search;
pub mod worker;

/// Every positive wait in a test takes this bound: it exists only to end a hang, so it is long enough for a loaded
/// gate machine (`docs/testing.md`, intro). The same name and value as `peep_viewer::style::UNHURRIED`.
#[cfg(test)]
pub(crate) const UNHURRIED: std::time::Duration = std::time::Duration::from_secs(60);

use anyhow::{Context, Result, ensure};
use history::History;
use index::FileIndex;
use ranking::{Ranker, Score};
use serde::Serialize;
use std::{
    sync::Arc,
    time::{Instant, SystemTime, UNIX_EPOCH},
};

/// Win32 FILE_ATTRIBUTE_DIRECTORY, retained in candidates for pure ranking
/// without requiring the Windows bindings on non-Windows test hosts.
pub const DIRECTORY_ATTRIBUTE: u32 = 0x10;

/// Scout's existing candidate budget: rank at most ten thousand SDK rows per query.
pub const MAX_POOL_SIZE: u32 = 10_000;

pub fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

#[derive(Clone, Debug, Serialize)]
pub struct Candidate {
    pub path: String,
    pub name: String,
    /// Unix seconds; None when Everything has no indexed timestamp.
    pub modified: Option<u64>,
    pub attributes: u32,
    pub run_count: u32,
}

#[derive(Clone, Debug, Serialize)]
pub struct Ranked {
    pub file: Candidate,
    pub score: Score,
    /// A content search's row (`content`): the file's first matching line. None for a name search.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub line: Option<ContentLine>,
}

/// The line a content search found in a file, shown under the row's name instead of its folder.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ContentLine {
    /// 1-based.
    pub number: u64,
    /// The line, trimmed and cut to the snippet length around the match (`content::scan`).
    pub text: String,
    /// The match in `text`, a byte range on character boundaries.
    pub found: Option<(usize, usize)>,
}

/// A candidate with its score summed once, for ordering.
struct Scored {
    total: f64,
    /// Where the index put the row: the last tie-break, so equal rows keep the index's order.
    position: usize,
    row: Ranked,
}

impl Scored {
    /// Highest score first, then by path, then in the index's order: a total order, so choosing the best rows
    /// and sorting them gives the same list as sorting everything.
    fn best_first(a: &Self, b: &Self) -> std::cmp::Ordering {
        b.total
            .total_cmp(&a.total)
            .then_with(|| a.row.file.path.cmp(&b.row.file.path))
            .then_with(|| a.position.cmp(&b.position))
    }
}

#[derive(Debug, Serialize)]
pub struct SearchResults {
    pub results: Vec<Ranked>,
    pub candidates: usize,
    pub truncated: bool,
    pub elapsed_ms: f64,
    /// SDK setup, server wait, and copying rows, including any lock wait.
    pub retrieval_ms: f64,
    /// History read, scoring, and ordering after retrieval.
    pub local_ms: f64,
    /// Nonfatal failures, such as unavailable pick history. Surface these in UI.
    pub warnings: Vec<String>,
    /// The index's caveat for these rows (rebuilding, or the trial using Everything), for the status slot.
    pub index_note: Option<index::Note>,
}

#[derive(Clone, Debug)]
pub struct Engine {
    pub ranker: Ranker,
    pub history: History,
    /// One name-ascending candidate pool; truncation is reported.
    pub pool_size: u32,
    /// Where candidates come from (`index::default_index()` is Everything).
    pub index: Arc<dyn FileIndex>,
}

impl Engine {
    pub fn local() -> Result<Self> {
        let home = std::env::var("USERPROFILE").context("USERPROFILE is missing")?;
        Ok(Self {
            ranker: Ranker::for_home(&home),
            history: History::local()?,
            pool_size: MAX_POOL_SIZE,
            index: index::default_index(),
        })
    }

    pub fn query(&self, text: &str, limit: usize) -> Result<SearchResults> {
        self.query_scoped(text, limit, None)
    }

    /// Folder scope constrains retrieval, while only the user's text contributes to ranking and history.
    pub fn query_scoped(
        &self,
        text: &str,
        limit: usize,
        folder: Option<&std::path::Path>,
    ) -> Result<SearchResults> {
        self.query_until(text, limit, folder, &|| false)
    }

    /// `query_scoped` that a date word's paged read abandons between pages once `superseded` says the answer is no
    /// longer wanted (the popup's worker: a newer keystroke), returning an error nobody reads.
    pub fn query_until(
        &self,
        text: &str,
        limit: usize,
        folder: Option<&std::path::Path>,
        superseded: &dyn Fn() -> bool,
    ) -> Result<SearchResults> {
        self.query_with_media(text, limit, folder, superseded, &media::Catalog::default())
    }

    /// Use an immutable user-mode snapshot. A keystroke never waits on a drive.
    pub fn query_with_media(
        &self,
        text: &str,
        limit: usize,
        folder: Option<&std::path::Path>,
        superseded: &dyn Fn() -> bool,
        catalog: &media::Catalog,
    ) -> Result<SearchResults> {
        if let Some(folder) = folder
            && text.trim().is_empty()
        {
            return browse::list(folder, limit);
        }
        let start = Instant::now();
        ensure!(
            (1..=MAX_POOL_SIZE).contains(&self.pool_size),
            "pool_size must be 1..=10000"
        );
        if text.contains('\0') {
            anyhow::bail!("search text cannot contain NUL characters");
        }
        let mut search = search::parse_search(text);
        if let Some(folder) = folder {
            browse::scope(&mut search, folder);
        }
        if search.is_empty() || limit == 0 {
            return Ok(SearchResults {
                results: vec![],
                candidates: 0,
                truncated: false,
                elapsed_ms: start.elapsed().as_secs_f64() * 1000.0,
                retrieval_ms: 0.0,
                local_ms: 0.0,
                warnings: vec![],
                index_note: None,
            });
        }
        let order = if search.wants_recent_first()
            || crate::search::parse(text).ranking.trim().is_empty()
        {
            everything::Order::RecentFirst
        } else {
            everything::Order::Name
        };
        let clock = search::Clock::local();
        let (mut files, mut truncated, index_note) = if search.since.is_some() {
            // A date word reads past the first pool: today's files can fill it (`recent`).
            let gathered = recent::gather(
                &search,
                &clock,
                self.pool_size,
                recent::MAX_DATE_PAGES,
                |skip, cap| {
                    if skip > 0 && superseded() {
                        anyhow::bail!("a newer search replaced this one");
                    }
                    self.index.search_from(&search, skip, cap, order)
                },
            )?;
            (gathered.files, gathered.truncated, gathered.note)
        } else {
            let global = self.index.search(&search, self.pool_size, order)?;
            let truncated = global.total > global.files.len() as u32;
            let mut files = global.files;
            files.retain(|file| search.keeps(&file.path, file.modified, &clock));
            (files, truncated, global.note)
        };
        if !catalog.is_empty() {
            ensure!(!superseded(), "a newer search replaced this one");
            truncated |=
                catalog.include(&mut files, &search, &clock, order, self.pool_size as usize);
        }
        let retrieved = Instant::now();
        let retrieval_ms = start.elapsed().as_secs_f64() * 1000.0;
        let candidates = files.len();
        let mut warnings = Vec::new();
        let picks = match self.history.read() {
            Ok((picks, 0)) => picks,
            Ok((picks, skipped)) => {
                warnings.push(format!("Skipped {skipped} damaged pick history line(s)"));
                picks
            }
            Err(error) => {
                warnings.push(format!("Pick history unavailable: {error:#}"));
                Vec::new()
            }
        };
        let time = now();
        let ranking = self.ranker.prepare(text, &picks, time);
        let mut scored: Vec<Scored> = files
            .into_iter()
            .enumerate()
            .map(|(position, file)| {
                let score = ranking.score(&file);
                Scored {
                    total: score.total(),
                    position,
                    row: Ranked {
                        file,
                        score,
                        line: None,
                    },
                }
            })
            .collect();
        // Only the best `limit` rows are shown, so pick them out first and order just those: a broad search
        // scores the whole pool (10,000) for a list of a hundred.
        if scored.len() > limit {
            scored.select_nth_unstable_by(limit, Scored::best_first);
            scored.truncate(limit);
        }
        scored.sort_unstable_by(Scored::best_first);
        let results = scored.into_iter().map(|scored| scored.row).collect();
        Ok(SearchResults {
            results,
            candidates,
            truncated,
            elapsed_ms: start.elapsed().as_secs_f64() * 1000.0,
            retrieval_ms,
            local_ms: retrieved.elapsed().as_secs_f64() * 1000.0,
            warnings,
            index_note,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use everything::{Order, Pool};

    /// An index that answers every search with the same files.
    #[derive(Debug)]
    struct Fixed(Vec<Candidate>);

    impl FileIndex for Fixed {
        fn search(&self, _: &search::Search, _: u32, _: Order) -> Result<Pool> {
            Ok(Pool {
                files: self.0.clone(),
                total: self.0.len() as u32,
                note: None,
            })
        }
    }

    #[test]
    fn the_rows_shown_are_the_first_rows_of_the_fully_sorted_pool() {
        // Many equal scores (the same name in several folders, undated) and a few better ones, so the cut
        // falls inside a run of ties.
        let files: Vec<Candidate> = (0..500)
            .map(|i| {
                let name = if i % 97 == 0 { "notes" } else { "notes.txt" };
                Candidate {
                    path: format!("C:\\data\\{:03}\\{name}", (i * 37) % 500),
                    name: name.into(),
                    modified: (i % 5 == 0).then_some(1_700_000_000 + i),
                    attributes: 0,
                    run_count: 0,
                }
            })
            .collect();
        let folder = tempfile::tempdir().unwrap();
        let engine = Engine {
            ranker: Ranker::for_home("C:\\Users\\alex"),
            history: History::new(folder.path().join("picks.jsonl")),
            pool_size: MAX_POOL_SIZE,
            index: Arc::new(Fixed(files)),
        };
        let all = engine.query("notes", 500).unwrap().results;
        assert_eq!(all.len(), 500);
        for limit in [1, 7, 100, 499, 500, 900] {
            let shown = engine.query("notes", limit).unwrap().results;
            let paths = |rows: &[Ranked]| -> Vec<String> {
                rows.iter().map(|row| row.file.path.clone()).collect()
            };
            assert_eq!(
                paths(&shown),
                paths(&all[..limit.min(500)]),
                "limit {limit}"
            );
        }
        assert!(all.windows(2).all(|pair| {
            pair[0].score.total() > pair[1].score.total()
                || (pair[0].score.total() == pair[1].score.total()
                    && pair[0].file.path < pair[1].file.path)
        }));
    }

    /// SCOUT-22: each query rereads the whole pick history. Times `History::read` and a full query over a
    /// 1,000-file pool with histories of 1,000 to 100,000 picks (a laptop's had 29 on 2026-11-16).
    /// `cargo test -p scout --release --lib health_bench_pick_history -- --ignored --nocapture`
    #[test]
    #[ignore = "timing probe on the temp folder's disk; run with --release --nocapture"]
    fn health_bench_pick_history() {
        use std::io::Write;
        let files: Vec<Candidate> = (0..1000)
            .map(|i| Candidate {
                path: format!("C:\\Users\\alex\\Documents\\{:03}\\report {i}.docx", i % 40),
                name: format!("report {i}.docx"),
                modified: Some(1_700_000_000 + i),
                attributes: 0,
                run_count: 0,
            })
            .collect();
        for picks in [1_000usize, 10_000, 100_000] {
            let folder = tempfile::tempdir().unwrap();
            let path = folder.path().join("picks.jsonl");
            let mut out = std::io::BufWriter::new(std::fs::File::create(&path).unwrap());
            for n in 0..picks {
                let pick = history::Pick {
                    path: format!(
                        "c:\\users\\alex\\documents\\{:03}\\report {}.docx",
                        n % 40,
                        n % 1000
                    ),
                    time: 1_700_000_000 + n as u64,
                    query: format!("report {}", n % 300),
                };
                serde_json::to_writer(&mut out, &pick).unwrap();
                out.write_all(b"\n").unwrap();
            }
            drop(out);
            let engine = Engine {
                ranker: Ranker::for_home("C:\\Users\\alex"),
                history: History::new(path),
                pool_size: MAX_POOL_SIZE,
                index: Arc::new(Fixed(files.clone())),
            };
            let started = Instant::now();
            let read = engine.history.read().unwrap().0.len();
            let read_ms = started.elapsed().as_secs_f64() * 1000.0;
            let started = Instant::now();
            let shown = engine.query("report", 100).unwrap().results.len();
            let query_ms = started.elapsed().as_secs_f64() * 1000.0;
            println!(
                "scout-22 picks={read} read_ms={read_ms:.1} query_ms={query_ms:.1} shown={shown}"
            );
        }
    }
}
