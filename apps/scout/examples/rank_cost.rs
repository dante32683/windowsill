//! Times the part of a search Scout does itself, after the index has answered: filtering, reading the pick
//! history, scoring every candidate, and ordering them (`SearchResults::local_ms`). It needs no index, service,
//! or window: a stand-in index hands back a fixed pool shaped like a broad one-letter search, which fills the
//! whole pool (`MAX_POOL_SIZE`).
//!
//! `cargo run --release -p scout --example rank_cost [-- <pool size>]`
//! Prints the median and the slowest of `ROUNDS` runs for each query.

use scout::{
    Candidate, Engine,
    everything::{Order, Pool},
    history::History,
    index::FileIndex,
    ranking::Ranker,
    search::Search,
};
use std::sync::Arc;

/// Runs per query; the median is reported.
const ROUNDS: usize = 41;
/// Rows the popup asks for.
const LIMIT: usize = 100;

/// An index that answers every search with the same pool.
#[derive(Debug)]
struct Fixed(Vec<Candidate>);

impl FileIndex for Fixed {
    fn search(&self, _search: &Search, cap: u32, _order: Order) -> anyhow::Result<Pool> {
        let files: Vec<Candidate> = self.0.iter().take(cap as usize).cloned().collect();
        Ok(Pool {
            total: self.0.len() as u32,
            files,
            note: None,
        })
    }
}

/// A pool with the mix a real drive gives: deep paths, repeated names, system and generated folders, and some
/// non-ASCII names.
fn pool(size: usize) -> Vec<Candidate> {
    const FOLDERS: [&str; 8] = [
        r"C:\Users\alex\Documents\School\Fall 2026\Physics",
        r"C:\Users\alex\dev\windowsill\target\release\deps",
        r"C:\Windows\System32\DriverStore\FileRepository\prnms003.inf_amd64",
        r"C:\Program Files\Common Files\microsoft shared\ClickToRun",
        r"C:\Users\alex\AppData\Local\Packages\Some.App_8wekyb3d8bbwe\LocalCache",
        r"C:\Users\alex\Pictures\Camera Roll\2026",
        r"C:\Users\alex\dev\site\node_modules\@types\node\fs",
        r"C:\Users\alex\Downloads",
    ];
    const NAMES: [&str; 8] = [
        "Lab Report 3 - Projectile Motion.docx",
        "libserde_json-7c2f1b9a55e0d3aa.rlib",
        "prnms003.inf",
        "résumé final (2).pdf",
        "IMG_20261104_181523.jpg",
        "index.d.ts",
        "a",
        "Archive Notes",
    ];
    (0..size)
        .map(|i| {
            let name = if i % 8 == 6 {
                format!("a{i}")
            } else {
                format!("{i:05} {}", NAMES[i % 8])
            };
            Candidate {
                path: format!(r"{}\{}", FOLDERS[(i / 8) % 8], name),
                name,
                modified: Some(1_780_000_000 - (i as u64) * 977),
                attributes: if i % 8 == 7 {
                    scout::DIRECTORY_ATTRIBUTE
                } else {
                    0
                },
                run_count: 0,
            }
        })
        .collect()
}

fn main() -> anyhow::Result<()> {
    let size = std::env::args()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or(scout::MAX_POOL_SIZE as usize);
    let folder = std::env::temp_dir().join(format!("scout-rank-cost-{}", std::process::id()));
    std::fs::create_dir_all(&folder)?;
    let engine = Engine {
        ranker: Ranker::for_home(r"C:\Users\alex"),
        history: History::new(folder.join("picks.jsonl")),
        pool_size: scout::MAX_POOL_SIZE,
        index: Arc::new(Fixed(pool(size))),
    };
    for query in ["a", "report", "lab report", "physics lab report"] {
        let mut local = Vec::with_capacity(ROUNDS);
        let mut whole = Vec::with_capacity(ROUNDS);
        for _ in 0..ROUNDS {
            let started = std::time::Instant::now();
            let found = engine.query(query, LIMIT)?;
            let took = started.elapsed().as_secs_f64() * 1000.0;
            assert_eq!(found.results.len(), LIMIT.min(size));
            local.push(found.local_ms);
            // The stand-in's clone of the pool is in `retrieval_ms`; dropping the results is in neither, so
            // time the call too.
            whole.push(took - found.retrieval_ms);
        }
        local.sort_by(f64::total_cmp);
        whole.sort_by(f64::total_cmp);
        println!(
            "pool {size} query {query:?}: local median {:.2} ms, slowest {:.2} ms; with the drop {:.2} ms",
            local[ROUNDS / 2],
            local[ROUNDS - 1],
            whole[ROUNDS / 2],
        );
    }
    let _ = std::fs::remove_dir_all(&folder);
    Ok(())
}
