//! Measures per-user visibility on C:, elevated, for `docs/performance.md` (Visibility): the folder check's
//! rate, then each of Scout's real queries (`shared/queries.rs`) through `serve::write_results` with every
//! folder shown (the cost before visibility), with this process's token warm (every folder decided) and cold
//! (a fresh client's first search, which checks at most `SEARCH_CHECKS` folders itself), and the same for the
//! unelevated half of its token when it has one (what a standard window of the same user sees). First, the
//! warm-up: how long deciding every folder takes in the background, and the decisions' memory; then a census
//! of the store's folder security IDs, each checked against the folder's file record.
//!
//! `cargo build --release -p scout-index --example visibility`, then, elevated,
//! `target\release\examples\visibility.exe [--volume D] [--throughput]`: C: unless `--volume` names another NTFS
//! volume; `--throughput` stops after the check rates and the census. The elevated warm-up runs first, while
//! the volume's file records are as cold as this process finds them.
use anyhow::Result;
use scout::{MAX_POOL_SIZE, everything::Order, search::parse_search};
use scout_index::{
    Store,
    os::{self, ClientToken},
    reader,
    serve::{
        self, Access, Client, Folder, Visibility,
        pipe::{VolumeChecks, token_client},
        visible::DECISIONS_MAX_AGE,
    },
    settings,
};
use scout_index_protocol::{self as protocol, HEADER_BYTES, Header, Results, State};
use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

#[path = "shared/queries.rs"]
mod queries;
use queries::QUERIES;

/// Warm runs per query; the median is reported.
const ROUNDS: usize = 9;
/// Cold runs per query (each a fresh client); the median is reported.
const COLD_ROUNDS: usize = 3;
/// Folders each check-rate run checks.
const RATE_CHECKS: usize = 20_000;
/// How long to wait for a warm-up to end.
const WARM_UP_LIMIT: Duration = Duration::from_secs(600);

/// Shows every folder: the server before visibility.
struct Everything;

impl Access for Everything {
    fn may_list(&self, _: Folder) -> Result<bool, String> {
        Ok(true)
    }
}

/// Counts the checks another access makes.
struct Counted {
    inner: Arc<dyn Access>,
    checks: Arc<AtomicU64>,
}

impl Access for Counted {
    fn may_list(&self, folder: Folder) -> Result<bool, String> {
        self.checks.fetch_add(1, Ordering::Relaxed);
        self.inner.may_list(folder)
    }
}

fn counted(client: Client) -> (Client, Arc<AtomicU64>) {
    let checks = Arc::new(AtomicU64::new(0));
    let client = Client {
        identity: client.identity,
        admin: client.admin,
        unshared: client.unshared,
        access: Arc::new(Counted {
            inner: client.access,
            checks: checks.clone(),
        }),
    };
    (client, checks)
}

/// Set when a warm-up logs its end.
static WARMED: AtomicBool = AtomicBool::new(false);

fn log(line: &str) {
    if line.contains("decided in") {
        WARMED.store(true, Ordering::SeqCst);
    }
    eprintln!("{line}");
}

/// One search: its time in ms, its total, and whether its view decided every folder it met.
fn run(
    store: &Store,
    visibility: &Visibility,
    client: &Client,
    search: &protocol::Search,
) -> (f64, u64, bool) {
    let mut frame = Vec::new();
    let start = Instant::now();
    let view = visibility.view(client, store, true);
    serve::write_results(store, search, &view, None, State::Ready, 0, &mut frame).unwrap();
    let ms = start.elapsed().as_secs_f64() * 1000.0;
    let header = Header::from_bytes(frame[..HEADER_BYTES].try_into().unwrap()).unwrap();
    let results = Results::decode(header.flags, &frame[HEADER_BYTES..]).unwrap();
    (ms, results.total, view.complete())
}

fn median(mut samples: Vec<f64>) -> f64 {
    samples.sort_by(f64::total_cmp);
    samples[samples.len() / 2]
}

struct Measured {
    warm: f64,
    total: u64,
    cold: f64,
    cold_checks: u64,
    cold_complete: bool,
}

/// A fresh client's first search without a warm-up, then the warm median and total through `warm`, whose
/// folders are all decided.
fn measure(
    store: &Store,
    make: &dyn Fn() -> Client,
    warm: &(Visibility, Client),
    search: &protocol::Search,
) -> Measured {
    let mut cold = Vec::new();
    let (mut cold_checks, mut cold_complete) = (0, true);
    for _ in 0..COLD_ROUNDS {
        let visibility = Visibility::with(log, DECISIONS_MAX_AGE, false);
        let (client, count) = counted(make());
        let (ms, _, complete) = run(store, &visibility, &client, search);
        cold.push(ms);
        cold_checks = count.load(Ordering::Relaxed);
        cold_complete = complete;
    }
    let (visibility, client) = warm;
    let (_, total, _) = run(store, visibility, client, search);
    let warm = (0..ROUNDS)
        .map(|_| run(store, visibility, client, search).0)
        .collect();
    Measured {
        warm: median(warm),
        total,
        cold: median(cold),
        cold_checks,
        cold_complete,
    }
}

fn every_folder() -> protocol::Search {
    protocol::Search {
        wait_current: false,
        order: protocol::Order::Name,
        kind: protocol::Kind::Folders,
        cap: 1,
        terms: Vec::new(),
        size: None,
    }
}

fn main() -> Result<()> {
    // The service reads folders' descriptors with the backup privilege on (`Live::start`); so does this.
    os::enable_backup_privilege()?;
    let excludes = settings::load_or_import()?.0.excludes();
    let built = Instant::now();
    let (store, _) = reader::build(volume_letter(), &excludes, &AtomicBool::new(false))?;
    let built = built.elapsed();
    let volume = Arc::new(VolumeChecks::default());
    let elevated = || {
        let token = ClientToken::of_this_thread().unwrap();
        token_client(token, volume.clone()).unwrap()
    };
    // An SSH session's admin token isn't split by UAC, so it has no standard half: those columns are skipped.
    let split = match ClientToken::of_this_thread()?.linked() {
        Ok(_) => true,
        Err(e) => {
            eprintln!("no standard columns: {e:#}");
            false
        }
    };
    let standard = || {
        let token = ClientToken::of_this_thread().unwrap().linked().unwrap();
        token_client(token, volume.clone()).unwrap()
    };
    let everything = || Client {
        identity: b"everything".as_slice().into(),
        admin: false,
        unshared: false,
        access: Arc::new(Everything),
    };
    println!(
        "# Visibility on {}: ({} entries, {} folders, built in {:.1} s)\n",
        volume_letter(),
        store.len(),
        store.folder_count(),
        built.as_secs_f64()
    );
    let elevated_warm = warmed(&store, "elevated", &elevated);
    rates(&store, &elevated);
    security_ids(&store)?;
    if std::env::args().any(|a| a == "--throughput") {
        return Ok(());
    }
    let standard_warm = split.then(|| warmed(&store, "standard", &standard));
    let everything_warm = warmed(&store, "every folder shown", &everything);
    println!(
        "Median ms. Cold is a fresh client's first search, with the checks it made itself and whether that \
         decided every folder it met (`no`: the reply said CatchingUp and hid the rest).\n"
    );
    println!(
        "| Query | Total | Before | Elevated warm | Elevated cold (checks, complete) | Standard total | Standard warm | Standard cold (checks, complete) |"
    );
    println!("|---|---:|---:|---:|---:|---:|---:|---:|");
    let yes = |b: bool| if b { "yes" } else { "no" };
    for (_, text) in QUERIES {
        let search = scout::index::request(&parse_search(text), MAX_POOL_SIZE, Order::Name);
        let before = measure(&store, &everything, &everything_warm, &search);
        let e = measure(&store, &elevated, &elevated_warm, &search);
        let standard = if let Some(warm) = &standard_warm {
            let s = measure(&store, &standard, warm, &search);
            format!(
                "{} | {:.2} | {:.2} ({}, {})",
                s.total,
                s.warm,
                s.cold,
                s.cold_checks,
                yes(s.cold_complete)
            )
        } else {
            "n/a | n/a | n/a".to_owned()
        };
        println!(
            "| `{text}` | {} | {:.2} | {:.2} | {:.2} ({}, {}) | {standard} |",
            before.total,
            before.warm,
            e.warm,
            e.cold,
            e.cold_checks,
            yes(e.cold_complete)
        );
    }
    Ok(())
}

/// A client of `make`'s token whose folders are all decided: the first search starts the warm-up, which this
/// waits for and reports.
fn warmed(store: &Store, who: &str, make: &dyn Fn() -> Client) -> (Visibility, Client) {
    WARMED.store(false, Ordering::SeqCst);
    let visibility = Visibility::new(log);
    let (client, checks) = counted(make());
    let start = Instant::now();
    run(store, &visibility, &client, &every_folder());
    while !WARMED.load(Ordering::SeqCst) && start.elapsed() < WARM_UP_LIMIT {
        std::thread::sleep(Duration::from_millis(20));
    }
    println!(
        "Warm-up, {who}: every folder decided in {:.1} s with {} checks (the first search's included); \
         decisions {} bytes\n",
        start.elapsed().as_secs_f64(),
        checks.load(Ordering::Relaxed),
        visibility.bytes()
    );
    (visibility, client)
}

/// Folder checks per second, on one thread and on every core, over two disjoint stretches of folders, each
/// check with a fresh client (so the security-ID cache starts empty) and then again warm (one client).
fn rates(store: &Store, make: &dyn Fn() -> Client) {
    use rayon::prelude::*;
    let folders: Vec<Folder> = (0..store.folder_slots() as u32)
        .filter(|&s| store.folder_is_live(s))
        .map(|s| Folder {
            volume: volume_letter(),
            reference: store.folder_reference_of(s),
            security: store.folder_security_of(s),
        })
        .collect();
    let serial = &folders[..RATE_CHECKS.min(folders.len())];
    let parallel = &folders[serial.len()..(2 * RATE_CHECKS).min(folders.len())];
    let client = make();
    let time = |what: &str, f: &dyn Fn() -> usize, n: usize| {
        let start = Instant::now();
        let listable = f();
        let took = start.elapsed().as_secs_f64();
        println!(
            "- {what}: {n} folders in {:.0} ms, {:.1} µs each, {listable} listable",
            took * 1000.0,
            took * 1e6 / n.max(1) as f64
        );
    };
    let allowed = |c: &Client, f: &Folder| c.access.may_list(*f) == Ok(true);
    time(
        "one thread, by security ID",
        &|| serial.iter().filter(|f| allowed(&client, f)).count(),
        serial.len(),
    );
    time(
        "one thread, again (every ID known)",
        &|| serial.iter().filter(|f| allowed(&client, f)).count(),
        serial.len(),
    );
    time(
        &format!("{} threads, by security ID", rayon::current_num_threads()),
        &|| parallel.par_iter().filter(|f| allowed(&client, f)).count(),
        parallel.len(),
    );
    println!();
}

/// The store's folder security IDs: how many distinct ones (each one `AccessCheck` per client) and how many
/// folders have none, then each folder's file record read once on one thread (what the warm-up did before the
/// store kept the IDs) to count the store's IDs that disagree with the record.
fn security_ids(store: &Store) -> Result<()> {
    let live: Vec<u32> = (0..store.folder_slots() as u32)
        .filter(|&s| store.folder_is_live(s))
        .collect();
    let ids: std::collections::HashSet<u32> =
        live.iter().map(|&s| store.folder_security_of(s)).collect();
    let none = live
        .iter()
        .filter(|&&s| store.folder_security_of(s) == 0)
        .count();
    let volume = os::VolumeSecurity::open(volume_letter())?;
    let start = Instant::now();
    let (mut differ, mut gone) = (0u64, 0u64);
    for &slot in &live {
        let held = store.folder_security_of(slot);
        match volume.security(store.folder_reference_of(slot))? {
            os::FolderSecurity::Shared { id, .. } if id == held => {}
            os::FolderSecurity::Own if held == 0 => {}
            os::FolderSecurity::Gone => gone += 1,
            _ => differ += 1,
        }
    }
    let took = start.elapsed().as_secs_f64();
    println!(
        "Security IDs: {} folders, {} distinct IDs in the store, {none} without one; reading every folder's \
         record took {took:.1} s ({:.1} µs each): {differ} differ from the store, {gone} gone since the build\n",
        live.len(),
        ids.len(),
        took * 1e6 / live.len().max(1) as f64,
    );
    Ok(())
}

/// The volume to measure: `--volume X`, or C:.
fn volume_letter() -> char {
    let args: Vec<String> = std::env::args().collect();
    args.iter()
        .position(|a| a == "--volume")
        .and_then(|i| args.get(i + 1))
        .and_then(|v| v.chars().next())
        .map_or('C', |c| c.to_ascii_uppercase())
}
