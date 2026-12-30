//! The elevated host: starts a volume's index from its saved file (`%ProgramData%\Scout\<letter>.index`) or a
//! `$MFT` read, keeps it live from the change journal, saves it now and then, and answers queries typed
//! on stdin. Run elevated:
//!
//! `cargo run --release -p scout-index --example live -- [letter]`
//!
//! A line of words searches names (`path:x` searches full paths, `-x` excludes paths holding x, `folder:` keeps
//! folders). Commands: `:recent` and `:name` pick the order, `:status`, `:inject wrap|replace|rollback`, `:quit`.
use anyhow::Result;
use scout_index::{
    Kind, Order, Query, Term,
    follow::{Inject, Live, SavePolicy},
    os::process_memory,
    settings,
};
use std::{io::BufRead, time::Instant};

/// Hits printed per query.
const SHOWN: usize = 20;

fn parse(line: &str) -> Query {
    let mut kind = Kind::Any;
    let mut terms = Vec::new();
    for word in line.split_whitespace() {
        if word == "folder:" {
            kind = Kind::Folders;
        } else if let Some(text) = word.strip_prefix("path:") {
            terms.push(Term::path(text));
        } else if let Some(text) = word.strip_prefix('-') {
            terms.push(Term::not_path(text));
        } else {
            terms.push(Term::name(word));
        }
    }
    Query {
        kind,
        terms,
        size: None,
    }
}

fn print_status(live: &Live) -> Result<()> {
    let s = live.status();
    let (len, delta, heap, garbage) = {
        let store = live.store();
        (
            store.len(),
            store.delta_len(),
            store.heap_bytes(),
            store.garbage(),
        )
    };
    let memory = process_memory()?;
    println!(
        "{len} entries, delta {delta}, store {:.1} MiB, process {:.1} MiB private; {garbage:?}",
        heap as f64 / 1048576.0,
        memory.private_bytes as f64 / 1048576.0
    );
    println!(
        "{} batches, {} records, lag {:?} (max {:?}), {} merges, {} rebuilds (last gap {:?}, rebuilding {}), {} errors {:?}",
        s.batches,
        s.records,
        s.last_lag,
        s.max_lag,
        s.merges,
        s.rebuilds,
        s.last_gap,
        s.rebuilding,
        s.errors,
        s.last_error
    );
    println!("{:?}", s.applied);
    println!(
        "loaded {:?}, rejected {:?}; {} saves (last {:?}), {} failed (last {:?})",
        s.loaded, s.load_rejected, s.saves, s.last_save, s.save_failures, s.last_save_error
    );
    Ok(())
}

fn main() -> Result<()> {
    let letter = std::env::args()
        .nth(1)
        .and_then(|a| a.chars().next())
        .unwrap_or('C')
        .to_ascii_uppercase();
    let (index_settings, origin) = settings::load_or_import()?;
    println!(
        "exclusions from {} ({origin:?})",
        settings::settings_path()?.display()
    );
    let start = Instant::now();
    let live = Live::start(
        letter,
        index_settings.excludes(),
        Some(SavePolicy::for_volume(letter)?),
    )?;
    let how = if live.status().loaded.is_some() {
        "loaded"
    } else {
        "built"
    };
    println!("{how} {letter}: in {:.2} s", start.elapsed().as_secs_f64());
    print_status(&live)?;
    let mut order = Order::Name;
    for line in std::io::stdin().lock().lines() {
        let line = line?;
        match line.trim() {
            "" => continue,
            ":quit" => break,
            ":status" => print_status(&live)?,
            ":recent" => order = Order::RecentFirst,
            ":name" => order = Order::Name,
            ":inject wrap" => live.inject(Inject::Wrap),
            ":inject replace" => live.inject(Inject::Replace),
            ":inject rollback" => live.inject(Inject::Rollback),
            ":inject panic" => live.inject(Inject::Panic),
            text => {
                let start = Instant::now();
                let results = live.store().search(&parse(text), SHOWN, order)?;
                let took = start.elapsed();
                for hit in &results.hits {
                    println!(
                        "{} {:?} {}",
                        if hit.is_folder { "dir " } else { "file" },
                        hit.modified,
                        hit.path
                    );
                }
                println!(
                    "{} total in {:.1} ms",
                    results.total,
                    took.as_secs_f64() * 1000.0
                );
            }
        }
    }
    live.stop();
    Ok(())
}
