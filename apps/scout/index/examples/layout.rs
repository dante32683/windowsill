//! Measures the store's layout and two proposed scans on C:, elevated, for `docs/performance.md`: array sizes
//! and repetition, the build's buffers, `Store::search` by query shape, the arena scan and the extension
//! column against it, and the name arena mapped from a file (warm, and right after the working set is
//! emptied).
//!
//! `target\release\examples\layout.exe <scratch file for the mapped arena>`
use anyhow::{Context, Result};
use scout_index::{
    Kind, Order, Query, Store, Term,
    measure::{ArenaScan, Extensions, Shared, layout_report, write_paths},
    os::{process_memory, trim_working_set},
    reader, settings,
};
use std::{
    sync::atomic::AtomicBool,
    time::{Duration, Instant},
};

const VOLUME: char = 'C';
/// Scout's pool size (`scout::MAX_POOL_SIZE`).
const CAP: usize = 10_000;
/// Timed runs per measurement; the median is reported.
const ROUNDS: usize = 21;
const NEEDLES: &[&str] = &[
    "e",
    "md",
    "aero",
    "scout",
    "readme",
    "cargo.toml",
    "context.md",
    "syllabus",
    "screenshot",
    ".pdf",
];
const IMAGE: &[&str] = &[
    "png", "jpg", "jpeg", "gif", "webp", "heic", "avif", "bmp", "tif", "tiff", "svg",
];

fn mib(bytes: u64) -> f64 {
    bytes as f64 / 1048576.0
}

fn ms(d: Duration) -> f64 {
    d.as_secs_f64() * 1000.0
}

/// The median time of `ROUNDS` runs, and the last run's answer.
fn median<T>(mut run: impl FnMut() -> T) -> (f64, T) {
    let mut times = Vec::with_capacity(ROUNDS);
    let mut last = None;
    for _ in 0..ROUNDS {
        let t = Instant::now();
        last = Some(run());
        times.push(t.elapsed());
    }
    times.sort_unstable();
    (ms(times[ROUNDS / 2]), last.expect("ROUNDS is positive"))
}

fn search(store: &Store, query: &Query, cap: usize, order: Order) -> (f64, u64) {
    let (time, total) = median(|| {
        store
            .search(query, cap, order)
            .map(|r| r.total)
            .unwrap_or(0)
    });
    (time, total)
}

fn name_query(text: &str) -> Query {
    Query {
        kind: Kind::Any,
        terms: vec![Term::name(text)],
        size: None,
    }
}

fn main() -> Result<()> {
    let scratch = std::env::args()
        .nth(1)
        .context("pass a scratch file path")?;
    let excludes = settings::load_or_import()?.0.excludes();
    let (store, stats) = reader::build(VOLUME, &excludes, &AtomicBool::new(false))?;
    let memory = process_memory()?;
    println!("## Build\n");
    println!(
        "{:.2} s (read and parse {:.2}, of it disk {:.2}; tree and sort {:.2}); peak working set {:.0} MiB; after the build {:.0} MiB private\n",
        (stats.read_and_parse + stats.tree_and_sort).as_secs_f64(),
        stats.read_and_parse.as_secs_f64(),
        stats.disk_read.as_secs_f64(),
        stats.tree_and_sort.as_secs_f64(),
        mib(memory.peak_working_set),
        mib(memory.private_bytes)
    );
    let (records, links, named) = (
        stats.records,
        stats.build.links,
        stats.build.records_with_names,
    );
    println!(
        "$MFT {:.0} MiB, {records} records, {named} with names ({:.1}%), {links} names, {} kept\n",
        mib(stats.mft_bytes),
        100.0 * named as f64 / records as f64,
        stats.build.entries
    );
    // The builder's buffers (`store.rs` `Builder` and `finish`), from their element sizes.
    let kept = stats.build.entries;
    let names = store.names_len() as u64;
    println!("| Build buffer | MiB |\n|---|---:|");
    for (what, bytes) in [
        ("names as read (capacity: 24 B per record)", records * 24),
        (
            "links, 16 B per name (capacity: records + 1/8)",
            (records + records / 8) * 16,
        ),
        (
            "per record: date 8 B, directory 1 B, sequence 2 B",
            records * 11,
        ),
        (
            "`finish`: directory link 4 B per record (freed before the sort)",
            records * 4,
        ),
        (
            "`finish`: child table, start and fill 4 B per record each, children 4 B per name",
            records * 8 + links * 4,
        ),
        (
            "`finish`: files (link, parent) 8 B, order 4 B per entry",
            kept * 12,
        ),
        (
            "the store being filled: entries 20 B, names, folder tables",
            kept * 20 + names + stats.build.folders * 29,
        ),
        (
            "two 8 MiB read buffers in flight, plus the one being parsed",
            24 << 20,
        ),
    ] {
        println!("| {what} | {:.0} |", mib(bytes));
    }
    println!("\n## Layout\n\n| | |\n|---|---|");
    print!("{}", layout_report(&store));

    println!(
        "\n## Scans (median of {ROUNDS} interleaved rounds, ms; {} threads)\n",
        rayon::current_num_threads()
    );
    let base = store.measured_base();
    let prepare = Instant::now();
    let arena = ArenaScan::new(&base);
    println!(
        "Arena scan setup (non-ASCII list, byte counts): {:.0} ms\n",
        ms(prepare.elapsed())
    );
    let share = Instant::now();
    let shared = Shared::build(&base);
    println!(
        "Shared-name arena: {:.1} MiB against {:.1} MiB, built in {:.0} ms\n",
        mib(shared.names.len() as u64),
        mib(base.names.len() as u64),
        ms(share.elapsed())
    );
    println!(
        "| Name term | Matches | `search`, count only | `search`, {CAP} hits | Arena scan, {CAP} ids | Arena scan, shared names | Same answers |\n|---|---:|---:|---:|---:|---:|---|"
    );
    for needle in NEEDLES {
        let query = name_query(needle);
        let mut times = [const { Vec::new() }; 4];
        let (mut total, mut arena_total, mut shared_total) = (0, 0, 0);
        let (mut ids, mut shared_ids) = (Vec::new(), Vec::new());
        for _ in 0..ROUNDS {
            let t = Instant::now();
            total = store.search(&query, 0, Order::Name)?.total;
            times[0].push(t.elapsed());
            let t = Instant::now();
            let _ = store.search(&query, CAP, Order::Name)?;
            times[1].push(t.elapsed());
            let t = Instant::now();
            (arena_total, ids) = arena.search(base.names, &base.entries, needle, CAP);
            times[2].push(t.elapsed());
            let t = Instant::now();
            (shared_total, shared_ids) = arena.search(&shared.names, &shared.entries, needle, CAP);
            times[3].push(t.elapsed());
        }
        let mid = |i: usize| {
            let mut t = times[i].clone();
            t.sort_unstable();
            ms(t[ROUNDS / 2])
        };
        let same = total == arena_total
            && total == shared_total
            && ids == shared_ids
            && store
                .search(&query, CAP, Order::Name)?
                .hits
                .iter()
                .map(|h| h.path.clone())
                .eq(ids.iter().map(|&i| store.full_path(i)));
        println!(
            "| `{needle}` | {total} | {:.2} | {:.2} | {:.2} | {:.2} | {} |",
            mid(0),
            mid(1),
            mid(2),
            mid(3),
            if same { "yes" } else { "NO" }
        );
    }

    // Turning 10,000 picked ids into a reply: `full_path` per hit, as `search` does, against one buffer.
    let (_, ids) = arena.search(base.names, &base.entries, "e", CAP);
    let (strings_ms, _) = median(|| ids.iter().map(|&i| store.full_path(i).len()).sum::<usize>());
    let mut buffer = Vec::new();
    let (buffer_ms, bytes) = median(|| {
        buffer.clear();
        write_paths(&store, &ids, &mut buffer);
        buffer.len()
    });
    println!(
        "\nPaths of {} hits: `full_path` per hit {strings_ms:.2} ms; written into one buffer {buffer_ms:.2} ms ({:.0} KiB)",
        ids.len(),
        bytes as f64 / 1024.0
    );

    println!(
        "\n| Other shapes through `search` | Matches | Count only | {CAP} hits |\n|---|---:|---:|---:|"
    );
    let shapes: Vec<(&str, Query, Order)> = vec![
        (
            "`windowsill apps scout src` (three path words, one name)",
            Query {
                kind: Kind::Any,
                terms: vec![
                    Term::path("windowsill"),
                    Term::path("apps"),
                    Term::path("scout"),
                    Term::name("src"),
                ],
                size: None,
            },
            Order::Name,
        ),
        (
            "`readme -windows`",
            Query {
                kind: Kind::Any,
                terms: vec![Term::name("readme"), Term::not_path("windows")],
                size: None,
            },
            Order::Name,
        ),
        (
            "`config -program -windows`",
            Query {
                kind: Kind::Any,
                terms: vec![
                    Term::name("config"),
                    Term::not_path("program"),
                    Term::not_path("windows"),
                ],
                size: None,
            },
            Order::Name,
        ),
        (
            "`users\\alex\\documents` (separator term)",
            name_query("users\\alex\\documents"),
            Order::Name,
        ),
        (
            "`folder` (recent first)",
            Query {
                kind: Kind::Folders,
                terms: vec![],
                size: None,
            },
            Order::RecentFirst,
        ),
        (
            "`folder scout`",
            Query {
                kind: Kind::Folders,
                terms: vec![Term::name("scout")],
                size: None,
            },
            Order::Name,
        ),
        (
            "`pdf` (recent first)",
            Query {
                kind: Kind::Extensions(vec!["pdf".into()]),
                terms: vec![],
                size: None,
            },
            Order::RecentFirst,
        ),
        (
            "`img` (recent first)",
            Query {
                kind: Kind::Extensions(IMAGE.iter().map(|s| s.to_string()).collect()),
                terms: vec![],
                size: None,
            },
            Order::RecentFirst,
        ),
        (
            "`img screenshot`",
            Query {
                kind: Kind::Extensions(IMAGE.iter().map(|s| s.to_string()).collect()),
                terms: vec![Term::name("screenshot")],
                size: None,
            },
            Order::Name,
        ),
    ];
    for (label, query, order) in &shapes {
        let (count_ms, total) = search(&store, query, 0, *order);
        let (hits_ms, _) = search(&store, query, CAP, *order);
        println!("| {label} | {total} | {count_ms:.2} | {hits_ms:.2} |");
    }

    let build = Instant::now();
    let extensions = Extensions::build(&base);
    println!(
        "\nExtension column: {} distinct, built in {:.0} ms, {:.1} MiB (2 B per entry)\n",
        extensions.ids.len(),
        ms(build.elapsed()),
        mib(extensions.of_entry.len() as u64 * 2)
    );
    println!(
        "| Type filter | Files | `search`, count only | Column scan | Same count |\n|---|---:|---:|---:|---|"
    );
    for (label, list) in [("pdf", &["pdf"][..]), ("img", IMAGE)] {
        let query = Query {
            kind: Kind::Extensions(list.iter().map(|s| s.to_string()).collect()),
            terms: vec![],
            size: None,
        };
        let (search_ms, total) = search(&store, &query, 0, Order::Name);
        let (column_ms, count) = median(|| extensions.count(list));
        println!(
            "| `{label}` | {total} | {search_ms:.2} | {column_ms:.2} | {} |",
            if total == count { "yes" } else { "NO" }
        );
    }

    println!("\n## Name arena mapped from a file\n");
    std::fs::write(&scratch, base.names)?;
    let file = std::fs::File::open(&scratch)?;
    // SAFETY: the scratch file was just written by this process and nothing else changes it while mapped.
    let mapped = unsafe { memmap2::Mmap::map(&file)? };
    println!("| | `readme` | `e` | Working set | Private |\n|---|---:|---:|---:|---:|");
    let report = |label: &str, readme: f64, e: f64| -> Result<()> {
        let m = process_memory()?;
        println!(
            "| {label} | {readme:.2} | {e:.2} | {:.0} MiB | {:.0} MiB |",
            mib(m.working_set),
            mib(m.private_bytes)
        );
        Ok(())
    };
    let once = |needle| {
        let t = Instant::now();
        let _ = arena.search(&mapped, &base.entries, needle, CAP);
        ms(t.elapsed())
    };
    report(
        "mapped, first scan (pages come from the file cache)",
        once("readme"),
        once("e"),
    )?;
    let pair = |needle| {
        let (mut heap, mut map) = (Vec::new(), Vec::new());
        for _ in 0..ROUNDS {
            let t = Instant::now();
            let _ = arena.search(base.names, &base.entries, needle, CAP);
            heap.push(t.elapsed());
            let t = Instant::now();
            let _ = arena.search(&mapped, &base.entries, needle, CAP);
            map.push(t.elapsed());
        }
        heap.sort_unstable();
        map.sort_unstable();
        (ms(heap[ROUNDS / 2]), ms(map[ROUNDS / 2]))
    };
    let (readme, e) = (pair("readme"), pair("e"));
    report(
        "heap arena, median (interleaved with mapped)",
        readme.0,
        e.0,
    )?;
    report("mapped, median", readme.1, e.1)?;
    trim_working_set()?;
    report(
        "after emptying the working set: nothing scanned yet",
        0.0,
        0.0,
    )?;
    report(
        "mapped, first scans after that (soft faults)",
        once("readme"),
        once("e"),
    )?;
    trim_working_set()?;
    let t = Instant::now();
    let _ = arena.search(base.names, &base.entries, "readme", CAP);
    report(
        "heap arena, first scan after emptying it again",
        ms(t.elapsed()),
        0.0,
    )?;
    drop(mapped);
    drop(file);
    std::fs::remove_file(&scratch)?;
    Ok(())
}
