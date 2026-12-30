//! Times a rebuild part by part, elevated: a plain `$MFT` build first, then a live store with an injected
//! journal wrap, twice, printing where each rebuild's time went (`Status::last_build`, `Status::last_rebuild`).
//! Written to find why a rebuild took 65 s on a desktop PC against 7 s on a laptop (`docs/performance.md`).
//!
//! `target\release\examples\rebuild.exe [--queries]`: with `--queries`, a second thread searches the live store
//! all through each rebuild, as the churn test does.
use anyhow::{Result, bail};
use scout_index::{
    Kind, Order, Query, Term,
    follow::{Inject, Live},
    os::process_memory,
    reader, settings,
};
use std::{
    sync::atomic::{AtomicBool, Ordering},
    time::{Duration, Instant},
};

const VOLUME: char = 'C';
const REBUILDS: usize = 4;
/// A rebuild that takes longer than this is reported as stuck.
const LIMIT: Duration = Duration::from_secs(300);

fn mib(bytes: u64) -> f64 {
    bytes as f64 / 1048576.0
}

fn main() -> Result<()> {
    let with_queries = std::env::args().any(|a| a == "--queries");
    let excludes = settings::load_or_import()?.0.excludes();
    let start = Instant::now();
    let (store, stats) = reader::build(VOLUME, &excludes, &AtomicBool::new(false))?;
    println!(
        "plain build: {:.2} s (read and parse {:.2} s, tree and sort {:.2} s), {} entries, peak {:.0} MiB",
        start.elapsed().as_secs_f64(),
        stats.read_and_parse.as_secs_f64(),
        stats.tree_and_sort.as_secs_f64(),
        store.len(),
        mib(process_memory()?.peak_working_set)
    );
    println!(
        "  records: {}, damaged {} ({} allocated without a signature), repaired {}, unreadable {}, $MFT bitmap {}",
        stats.records,
        stats.corrupt_records,
        stats.unsigned_records,
        stats.repaired_records,
        stats.unreadable_records,
        stats.bitmap_error.as_deref().unwrap_or("read")
    );
    drop(store);

    let start = Instant::now();
    let live = Live::start(VOLUME, excludes, None)?;
    println!("live start: {:.2} s", start.elapsed().as_secs_f64());
    live.wait_until_current(Duration::from_secs(60))?;
    let stop = AtomicBool::new(false);
    std::thread::scope(|scope| -> Result<()> {
        if with_queries {
            scope.spawn(|| {
                let query = Query {
                    kind: Kind::Any,
                    terms: vec![Term::name("readme")],
                    size: None,
                };
                let (mut count, mut slowest) = (0u32, Duration::ZERO);
                while !stop.load(Ordering::SeqCst) {
                    let t = Instant::now();
                    let _ = live.store().search(&query, 10_000, Order::Name);
                    slowest = slowest.max(t.elapsed());
                    count += 1;
                    std::thread::sleep(Duration::from_millis(50));
                }
                println!("queries: {count}, slowest {slowest:?}");
            });
        }
        let run = || -> Result<()> {
            for round in 0..REBUILDS {
                let before = live.status().rebuilds;
                let start = Instant::now();
                live.inject(Inject::Wrap);
                while live.status().rebuilds == before {
                    if start.elapsed() > LIMIT {
                        bail!("no rebuild: {:?}", live.status());
                    }
                    std::thread::sleep(Duration::from_millis(5));
                }
                let seen = start.elapsed();
                let s = live.status();
                let build = s.last_build.unwrap_or_default();
                let times = s.last_rebuild.unwrap_or_default();
                println!(
                    "rebuild {round}: seen after {:.2} s; total {:.2} s = read and parse {:.2} (disk {:.2}, slowest read {:.0} ms, {:.0} MiB of $MFT) + tree and sort {:.2} + catch-up {:.2} ({} records, {} groups, {} walked) + swap {:.2}; peak {:.0} MiB",
                    seen.as_secs_f64(),
                    times.total.as_secs_f64(),
                    build.read_and_parse.as_secs_f64(),
                    build.disk_read.as_secs_f64(),
                    build.slowest_read.as_secs_f64() * 1000.0,
                    mib(build.mft_bytes),
                    build.tree_and_sort.as_secs_f64(),
                    times.catch_up.as_secs_f64(),
                    times.catch_up_records,
                    s.applied.groups,
                    s.applied.folders_walked,
                    times.swap.as_secs_f64(),
                    mib(process_memory()?.peak_working_set)
                );
                std::thread::sleep(Duration::from_secs(1));
            }
            Ok(())
        };
        let result = run();
        stop.store(true, Ordering::SeqCst);
        result
    })?;
    live.stop();
    Ok(())
}
