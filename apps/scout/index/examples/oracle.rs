//! Oracle: builds the native index of C: and runs real Scout queries against it and against the installed
//! Everything, both through Scout's `FileIndex` trait, then reports match rates, scan times, build time, and
//! memory. Run elevated (reading `$MFT` needs it):
//!
//! `cargo run --release -p scout-index --example oracle -- [--follow-minutes N] [report.md]`
//!
//! With `--follow-minutes`, the index follows the change journal for that long before the comparison, which then
//! runs against the live store, delta and all, while the follower keeps applying changes. With `--saved`, the
//! live store starts from the saved index (`%ProgramData%\Scout\C.<generation>.index`) when it passes its checks, and is
//! caught up from the journal before the comparison.
//!
//! With `--service`, the native side of the comparison is the `ScoutIndex` service through its pipe (Scout's
//! own client, `scout::index::Native`), and the table adds the in-process store's times beside the pipe's, so
//! the pipe's cost reads off directly. `--rounds N` sets the timed rounds per query for every source.
use anyhow::Result;
use scout::{
    Candidate, DIRECTORY_ATTRIBUTE, MAX_POOL_SIZE,
    everything::{Order, Pool},
    index::{Everything, FileIndex},
    search::{Kind, Role, Search, parse, parse_search},
};
use scout_index::{
    Excludes, Store,
    follow::{Live, SavePolicy},
    os::process_memory,
    reader::{self, ReadStats},
    settings,
};
use std::{
    collections::{HashMap, HashSet},
    fmt::Write as _,
    sync::atomic::AtomicBool,
    time::{Duration, Instant},
};

/// The volume the prototype indexes.
const VOLUME: char = 'C';
/// Compare whole result sets up to this many matches; above it, compare Scout's capped pool only.
const FULL_COMPARE_LIMIT: u32 = 500_000;
/// Through the service, a search asks for at most the protocol's `MAX_CAP` rows (Scout's pool size), so whole
/// sets are compared only up to that.
const SERVICE_COMPARE_LIMIT: u32 = scout_index_protocol::MAX_CAP;
/// Timed repetitions per query and backend, at Scout's pool size, unless `--rounds` says otherwise.
const NATIVE_ROUNDS: usize = 25;
const EVERYTHING_ROUNDS: usize = 10;
/// Example paths shown per mismatch list.
const EXAMPLES: usize = 4;
/// How often a follow run prints the follower's status.
const STATUS_EVERY: Duration = Duration::from_secs(60);
/// How long a loaded index may take to catch up with the journal before the run gives up.
const CATCH_UP_TIMEOUT: Duration = Duration::from_secs(120);

#[path = "shared/queries.rs"]
mod queries;
use queries::QUERIES;

/// The native store behind Scout's trait: what stage 2's pipe client will do over IPC. Built once, or kept live
/// by the follower.
enum Native {
    Built(Box<Store>),
    Live(Live),
}

impl Native {
    fn with<R>(&self, f: impl FnOnce(&Store) -> R) -> R {
        match self {
            Self::Built(store) => f(store),
            Self::Live(live) => f(&live.store()),
        }
    }
}

impl std::fmt::Debug for Native {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let entries = self.with(|s| s.len());
        write!(f, "Native({entries} entries)")
    }
}

/// Scout's structured search in the native index's terms.
fn native_query(search: &Search) -> scout_index::Query {
    let kind = match search.kind {
        None => scout_index::Kind::Any,
        Some(Kind::Folders) => scout_index::Kind::Folders,
        Some(Kind::Extensions(list)) => {
            scout_index::Kind::Extensions(list.iter().map(|e| e.to_string()).collect())
        }
    };
    let terms = search
        .terms
        .iter()
        .map(|t| match t.role {
            Role::Path => scout_index::Term::path(&t.text),
            Role::Name => scout_index::Term::name(&t.text),
            Role::Excluded => scout_index::Term::not_path(&t.text),
        })
        .collect();
    scout_index::Query {
        kind,
        terms,
        size: None,
    }
}

impl FileIndex for Native {
    fn search(&self, search: &Search, cap: u32, order: Order) -> Result<Pool> {
        let order = match order {
            Order::Name => scout_index::Order::Name,
            Order::RecentFirst => scout_index::Order::RecentFirst,
        };
        let results = self.with(|s| s.search(&native_query(search), cap as usize, order))?;
        Ok(Pool {
            files: results
                .hits
                .into_iter()
                .map(|h| Candidate {
                    path: h.path,
                    name: h.name,
                    modified: h.modified,
                    attributes: if h.is_folder { DIRECTORY_ATTRIBUTE } else { 0 },
                    run_count: 0,
                })
                .collect(),
            total: results.total.min(u32::MAX as u64) as u32,
            note: None,
        })
    }
}

fn percentile(samples: &mut [f64], p: f64) -> f64 {
    samples.sort_by(f64::total_cmp);
    let rank = ((samples.len() as f64 - 1.0) * p).round() as usize;
    samples[rank]
}

/// A native failure with its detail: `IndexFailure` displays only the status slot's short message.
fn explained(error: anyhow::Error) -> anyhow::Error {
    match error.downcast::<scout::index::IndexFailure>() {
        Ok(failure) => anyhow::anyhow!("{failure}: {}", failure.detail),
        Err(other) => other,
    }
}

fn timed(
    index: &dyn FileIndex,
    search: &Search,
    order: Order,
    rounds: usize,
) -> Result<(f64, f64)> {
    let mut ms = Vec::with_capacity(rounds);
    for _ in 0..rounds {
        let start = Instant::now();
        index
            .search(search, MAX_POOL_SIZE, order)
            .map_err(explained)?;
        ms.push(start.elapsed().as_secs_f64() * 1000.0);
    }
    Ok((percentile(&mut ms, 0.5), percentile(&mut ms, 0.95)))
}

fn on_volume(path: &str) -> bool {
    path.get(..3)
        .is_some_and(|p| p.eq_ignore_ascii_case(&format!("{VOLUME}:\\")))
}

fn mib(bytes: u64) -> f64 {
    bytes as f64 / (1024.0 * 1024.0)
}

/// Characters a name can start with that `startwith:"c"` can select: printable ASCII without uppercase (matching
/// ignores case) and without the characters Windows forbids in names.
fn first_characters() -> impl Iterator<Item = char> {
    (' '..='~').filter(|c| !c.is_ascii_uppercase() && !"\"*/:<>?\\|".contains(*c))
}

/// Compare every entry on the volume, in slices by first character so neither side holds all paths at once.
/// Names starting outside ASCII are compared by count only.
fn whole_volume_diff(store: &Store, report: &mut String) -> Result<()> {
    let first_folded = |id: u32| {
        scout_index::fold::fold(store.name(&store.entry(id)))
            .chars()
            .next()
    };
    let firsts: Vec<(u32, Option<char>)> = store.ids().map(|id| (id, first_folded(id))).collect();
    let mut table = String::new();
    let (mut e_sum, mut n_sum, mut missing_sum, mut extra_sum) = (0usize, 0usize, 0usize, 0usize);
    // Whether each difference is still true on disk: a missing path that no longer exists is stale in
    // Everything; an extra path that exists is one Everything never indexed.
    let exists = |p: &str| std::fs::symlink_metadata(p).is_ok();
    let (mut missing_gone, mut extra_present) = (0usize, 0usize);
    let mut examples = String::new();
    for c in first_characters() {
        let syntax = format!("startwith:\"{c}\"");
        let total = scout::everything::query(&syntax, 1)?.total;
        let e_pool = scout::everything::query(&syntax, total.max(1))?;
        let e: HashSet<&str> = e_pool
            .files
            .iter()
            .map(|f| f.path.as_str())
            .filter(|p| on_volume(p))
            .collect();
        let n_paths: Vec<String> = firsts
            .iter()
            .filter(|(_, first)| *first == Some(c))
            .map(|&(id, _)| store.full_path(id))
            .collect();
        let n: HashSet<&str> = n_paths.iter().map(String::as_str).collect();
        let mut missing: Vec<&str> = e.difference(&n).copied().collect();
        let mut extra: Vec<&str> = n.difference(&e).copied().collect();
        missing.sort_unstable();
        extra.sort_unstable();
        e_sum += e.len();
        n_sum += n.len();
        missing_sum += missing.len();
        extra_sum += extra.len();
        missing_gone += missing.iter().filter(|p| !exists(p)).count();
        extra_present += extra.iter().filter(|p| exists(p)).count();
        if !missing.is_empty() || !extra.is_empty() {
            writeln!(
                table,
                "| `{c}` | {} | {} | {} | {} |",
                e.len(),
                n.len(),
                missing.len(),
                extra.len()
            )?;
            for p in missing.iter().take(2) {
                writeln!(examples, "- `{c}` missing: `{p}`")?;
            }
            for p in extra.iter().take(2) {
                writeln!(examples, "- `{c}` extra: `{p}`")?;
            }
        }
    }
    let e_all = scout::everything::query(&format!("path:\"{VOLUME}:\\\""), 1)?.total as usize;
    writeln!(
        report,
        "\n## Whole volume\n\nEvery entry under {VOLUME}:\\, compared in slices by first character (`startwith:`). \
         ASCII-initial names: Everything {e_sum}, native {n_sum}, missing {missing_sum}, extra {extra_sum}. \
         All names: Everything {e_all}, native {} (the rest start outside ASCII and are compared by count). \
         Checked on disk afterward: {missing_gone} of the missing paths no longer exist, and {extra_present} of \
         the extra paths do.\n",
        store.len() - 1
    )?;
    writeln!(
        report,
        "| First character | Everything | Native | Missing | Extra |\n|---|---:|---:|---:|---:|\n{table}"
    )?;
    writeln!(report, "{examples}")?;
    Ok(())
}

/// Follow the journal for `minutes`, printing the follower's status as it goes.
fn follow(live: &Live, minutes: u64) {
    let until = Instant::now() + Duration::from_secs(minutes * 60);
    while Instant::now() < until {
        std::thread::sleep(STATUS_EVERY.min(until.saturating_duration_since(Instant::now())));
        let s = live.status();
        let (len, delta) = {
            let store = live.store();
            (store.len(), store.delta_len())
        };
        eprintln!(
            "follow: {len} entries, delta {delta}, {} batches, {} records, lag {:?} (max {:?}), {} merges, {} errors {:?}",
            s.batches, s.records, s.last_lag, s.max_lag, s.merges, s.errors, s.last_error
        );
    }
}

fn main() -> Result<()> {
    let mut follow_minutes = None;
    let mut saved = false;
    let mut through_service = false;
    let mut rounds: Option<usize> = None;
    let mut out_path = std::env::temp_dir().join(r"scout-index\oracle.md");
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        if arg == "--follow-minutes" {
            follow_minutes = Some(args.next().unwrap_or_default().parse::<u64>()?);
        } else if arg == "--saved" {
            saved = true;
        } else if arg == "--service" {
            through_service = true;
        } else if arg == "--rounds" {
            rounds = Some(args.next().unwrap_or_default().parse::<usize>()?);
        } else {
            out_path = arg.into();
        }
    }
    if saved {
        follow_minutes.get_or_insert(0);
    }
    if let Some(dir) = out_path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let mut report = String::new();

    let before = process_memory()?;
    let (index_settings, origin) = settings::load_or_import()?;
    let excludes = index_settings.excludes();
    let everything_excludes = Excludes::from_everything_config()?;
    let start = Instant::now();
    let mut start_note = String::new();
    let (native, stats): (Native, ReadStats) = match follow_minutes {
        None => {
            let (store, stats) = reader::build(VOLUME, &excludes, &AtomicBool::new(false))?;
            (Native::Built(Box::new(store)), stats)
        }
        Some(_) => {
            let policy = saved.then(|| SavePolicy::for_volume(VOLUME)).transpose()?;
            let live = Live::start(VOLUME, excludes.clone(), policy)?;
            let status = live.status();
            if let Some(loaded) = &status.loaded {
                let caught_up = live.wait_until_current(CATCH_UP_TIMEOUT)?;
                writeln!(
                    start_note,
                    "- Started from the saved index: loaded {:.1} MiB in {:.0} ms, caught up from USN {} in {:.0} ms ({} records).",
                    mib(loaded.bytes),
                    loaded.took.as_secs_f64() * 1000.0,
                    loaded.position.next_usn,
                    caught_up.as_secs_f64() * 1000.0,
                    live.status().records
                )?;
            } else if saved {
                writeln!(
                    start_note,
                    "- The saved index wasn't used ({}); built from $MFT.",
                    status.load_rejected.as_deref().unwrap_or("no reason given")
                )?;
            }
            let stats = status.last_build.unwrap_or_default();
            (Native::Live(live), stats)
        }
    };
    let build_s = start.elapsed().as_secs_f64();
    let after = process_memory()?;
    writeln!(report, "# scout-index oracle, {VOLUME}:\n")?;
    report.push_str(&start_note);
    writeln!(
        report,
        "- Exclusions from `{}` ({origin:?}); {}.",
        settings::settings_path()?.display(),
        if excludes == everything_excludes {
            "the same as Everything's current list"
        } else {
            "DIFFERENT from Everything's current list, so differences below may come from that"
        }
    )?;
    // A start from the saved index read no `$MFT`; its line above has the times.
    if stats.records > 0 {
        writeln!(
            report,
            "- Cold build: {build_s:.2} s ({:.2} s reading and parsing {:.0} MiB of $MFT in {} records, {:.2} s tree and sort).",
            stats.read_and_parse.as_secs_f64(),
            mib(stats.mft_bytes),
            stats.records,
            stats.tree_and_sort.as_secs_f64()
        )?;
    }
    if let (Native::Live(live), Some(minutes)) = (&native, follow_minutes) {
        follow(live, minutes);
        let s = live.status();
        let (delta, garbage) = {
            let store = live.store();
            (store.delta_len(), store.garbage())
        };
        writeln!(
            report,
            "- Followed the journal for {minutes} min: {} batches, {} records ({} groups); {} files added, {} removed, {} dates changed; {} folders added, {} removed, {} moved, {} walked; {} removals kept for a new holder, {} unresolved moves, {} apply errors (last {:?}); {} merges (last {:?}); {} rebuilds; lag last {:?}, max {:?}; {} follower errors (last {:?}). Delta now {delta} entries; garbage {garbage:?}.",
            s.batches,
            s.records,
            s.applied.groups,
            s.applied.files_added,
            s.applied.files_removed,
            s.applied.dates_changed,
            s.applied.folders_added,
            s.applied.folders_removed,
            s.applied.folders_moved,
            s.applied.folders_walked,
            s.applied.kept_for_holder,
            s.applied.unresolved_moves,
            s.applied.errors,
            s.applied.last_error,
            s.merges,
            s.last_merge,
            s.rebuilds,
            s.last_lag,
            s.max_lag,
            s.errors,
            s.last_error
        )?;
    }
    let (entries, heap, name_bytes) =
        native.with(|s| (s.len() as u64, s.heap_bytes() as u64, s.names_len() as u64));
    let after_follow = process_memory()?;
    if stats.records > 0 {
        writeln!(
            report,
            "- Entries: {entries} ({} folders at build); {} names read, {} dropped ({} excluded folders and their contents, orphans, the root's `.`); {} corrupt records.",
            stats.build.folders,
            stats.build.links,
            stats.build.dropped_names,
            stats.build.excluded_folders,
            stats.corrupt_records
        )?;
    } else {
        writeln!(report, "- Entries: {entries} (loaded; no build).")?;
    }
    writeln!(
        report,
        "- Store arrays: {:.1} MiB ({:.1} B per entry: {:.1} B of names). Process after build: {:.1} MiB private, {:.1} MiB working set (peak during build {:.1} MiB); before build {:.1} MiB private. Before the queries: {:.1} MiB private, {:.1} MiB working set.",
        mib(heap),
        heap as f64 / entries as f64,
        name_bytes as f64 / entries as f64,
        mib(after.private_bytes),
        mib(after.working_set),
        mib(after.peak_working_set),
        mib(before.private_bytes),
        mib(after_follow.private_bytes),
        mib(after_follow.working_set)
    )?;
    let everything = Everything;
    let service = scout::index::Native::default();
    // The source compared with Everything: the service through its pipe, or this process's store.
    let compared: &dyn FileIndex = if through_service { &service } else { &native };
    let (native_rounds, everything_rounds) =
        rounds.map_or((NATIVE_ROUNDS, EVERYTHING_ROUNDS), |n| (n, n));
    if through_service {
        writeln!(
            report,
            "- Native is the ScoutIndex service through `{}`; \"In-process\" times this process's own store. {native_rounds} rounds per query and source.",
            scout_index_protocol::PIPE_NAME
        )?;
    }

    writeln!(
        report,
        "\n| Kind | Query | Everything | Native | Match | Missing | Extra | Dates off | Native p50/p95 ms | In-process p50/p95 ms | Everything p50/p95 ms |"
    )?;
    writeln!(
        report,
        "|---|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|"
    )?;
    let mut details = String::new();
    let mut native_all = Vec::new();
    for &(kind, text) in QUERIES {
        let search = parse_search(text);
        let order = if parse(text).ranking.trim().is_empty() {
            Order::RecentFirst
        } else {
            Order::Name
        };
        let e_capped = everything.search(&search, MAX_POOL_SIZE, order)?;
        let n_capped = compared
            .search(&search, MAX_POOL_SIZE, order)
            .map_err(explained)?;
        let limit = if through_service {
            SERVICE_COMPARE_LIMIT
        } else {
            FULL_COMPARE_LIMIT
        };
        let full = e_capped.total <= limit && n_capped.total <= limit;
        let (e_pool, n_pool) = if full {
            (
                everything.search(&search, e_capped.total.max(1), order)?,
                compared
                    .search(&search, n_capped.total.max(1), order)
                    .map_err(explained)?,
            )
        } else {
            (e_capped, n_capped)
        };
        let other_volumes = e_pool.files.iter().filter(|f| !on_volume(&f.path)).count();
        let e_files: HashMap<&str, &Candidate> = e_pool
            .files
            .iter()
            .filter(|f| on_volume(&f.path))
            .map(|f| (f.path.as_str(), f))
            .collect();
        let n_files: HashMap<&str, &Candidate> =
            n_pool.files.iter().map(|f| (f.path.as_str(), f)).collect();
        let e_set: HashSet<&str> = e_files.keys().copied().collect();
        let n_set: HashSet<&str> = n_files.keys().copied().collect();
        let mut missing: Vec<&str> = e_set.difference(&n_set).copied().collect();
        let mut extra: Vec<&str> = n_set.difference(&e_set).copied().collect();
        missing.sort_unstable();
        extra.sort_unstable();
        let both: Vec<&str> = e_set.intersection(&n_set).copied().collect();
        let dates_off: Vec<&str> = both
            .iter()
            .copied()
            .filter(|p| {
                let (e, n) = (e_files[p], n_files[p]);
                e.modified != n.modified || e.attributes != n.attributes
            })
            .collect();
        let rate = if e_set.is_empty() && n_set.is_empty() {
            100.0
        } else {
            100.0 * both.len() as f64 / e_set.union(&n_set).count() as f64
        };
        let (np50, np95) = timed(compared, &search, order, native_rounds)?;
        let in_process = if through_service {
            let (p50, p95) = timed(&native, &search, order, native_rounds)?;
            format!("{p50:.1} / {p95:.1}")
        } else {
            "same".to_owned()
        };
        let (ep50, ep95) = timed(&everything, &search, order, everything_rounds)?;
        native_all.push(np95);
        let scope = if full { "" } else { " (pool)" };
        writeln!(
            report,
            "| {kind} | `{text}` | {} | {} | {rate:.2}%{scope} | {} | {} | {} | {np50:.1} / {np95:.1} | {in_process} | {ep50:.1} / {ep95:.1} |",
            e_pool.total,
            n_pool.total,
            missing.len(),
            extra.len(),
            dates_off.len()
        )?;
        if !missing.is_empty() || !extra.is_empty() || !dates_off.is_empty() || other_volumes > 0 {
            writeln!(details, "\n### `{text}` → `{}`", search.everything_syntax())?;
            if other_volumes > 0 {
                writeln!(
                    details,
                    "- {other_volumes} Everything results on other volumes (not compared)"
                )?;
            }
            for (label, list) in [("missing", &missing), ("extra", &extra)] {
                for p in list.iter().take(EXAMPLES) {
                    writeln!(details, "- {label}: `{p}`")?;
                }
            }
            for p in dates_off.iter().take(EXAMPLES) {
                let (e, n) = (e_files[p], n_files[p]);
                writeln!(
                    details,
                    "- differs: `{p}` Everything modified={:?} attr={:#x}, native modified={:?} attr={:#x}",
                    e.modified, e.attributes, n.modified, n.attributes
                )?;
            }
        }
        if full || order == Order::Name {
            // Name order check on the shared prefix of the capped pools (same volume only).
            let e_order: Vec<&str> = e_pool
                .files
                .iter()
                .map(|f| f.path.as_str())
                .filter(|p| on_volume(p))
                .collect();
            let n_order: Vec<&str> = n_pool.files.iter().map(|f| f.path.as_str()).collect();
            if let Some(i) = e_order.iter().zip(&n_order).position(|(a, b)| a != b) {
                writeln!(
                    details,
                    "- `{text}`: order diverges at row {i}: Everything `{}`, native `{}`",
                    e_order[i], n_order[i]
                )?;
            }
        }
        eprintln!("{text}: {rate:.2}%");
    }
    writeln!(
        report,
        "\nNative p95 across queries: max {:.1} ms, median {:.1} ms.",
        native_all.iter().copied().fold(0.0, f64::max),
        percentile(&mut native_all, 0.5)
    )?;
    writeln!(report, "\n## Differences\n{details}")?;
    let after_queries = process_memory()?;
    writeln!(
        report,
        "\nProcess after all queries: {:.1} MiB private, {:.1} MiB working set.",
        mib(after_queries.private_bytes),
        mib(after_queries.working_set)
    )?;
    // The whole-volume pass holds the read lock throughout, so it compares one consistent store; the follower
    // waits and catches up after.
    native.with(|store| whole_volume_diff(store, &mut report))?;
    std::fs::write(&out_path, &report)?;
    println!("{report}");
    Ok(())
}
