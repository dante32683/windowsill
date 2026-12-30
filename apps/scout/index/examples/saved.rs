//! Measures C:'s saved index (`persist.rs`), elevated: build C: from `$MFT`, save it to `SCRATCH_FILE` in
//! `%ProgramData%\Scout` (a name the service's generations ignore), load it back and compare it with the built
//! store entry by entry, then load it
//! in a fresh process (load time, peak memory, and a save from the loaded store), and finally damage copies of
//! the real file (flipped bytes, with and without a fixed-up checksum, and truncations), none of which may panic
//! the loader.
//!
//! `cargo build --release -p scout-index --example saved`, then `target\release\examples\saved.exe [report.md]`.
use anyhow::{Context, Result, bail};
use scout_index::{
    Kind, Order, Query, Store, Term,
    os::{self, ProcessMemory, Volume, process_memory},
    persist::{self, Expected, Identity},
    reader, settings,
};
use std::{
    fmt::Write as _,
    process::Command,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    thread::JoinHandle,
    time::{Duration, Instant},
};

const VOLUME: char = 'C';
/// How often the sampler reads the process's memory while a save or load runs.
const SAMPLE_EVERY: Duration = Duration::from_millis(2);
/// Rounds of each kind of damage over the real file; each round reads the whole file (about 0.3 s).
const FLIP_ROUNDS: usize = 20;
const RESEALED_ROUNDS: usize = 30;
const TRUNCATE_ROUNDS: usize = 20;
/// The most bytes one round changes.
const MAX_FLIPS: usize = 8;
/// Bytes of the CRC-32 at the end of the file (`persist.rs` layout).
const CHECKSUM_BYTES: usize = 4;
/// The file this measurement saves to, beside the service's `C.<generation>.index` files; not a generation's
/// name, so a running service neither loads nor deletes it.
const SCRATCH_FILE: &str = "C.saved-test.index";
/// Where the fresh process saves its loaded store: its store maps `SCRATCH_FILE`, which can't be replaced while
/// mapped.
const CHILD_SCRATCH_FILE: &str = "C.saved-test-child.index";

fn scratch_path(name: &str) -> Result<std::path::PathBuf> {
    Ok(persist::Generations::for_volume(VOLUME)?.folder.join(name))
}

fn mib(bytes: u64) -> f64 {
    bytes as f64 / 1048576.0
}

/// The highest working set and private bytes seen while it runs.
struct Sampler {
    stop: Arc<AtomicBool>,
    peak_working_set: Arc<AtomicU64>,
    peak_private: Arc<AtomicU64>,
    thread: JoinHandle<()>,
}

impl Sampler {
    fn start() -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let peak_working_set = Arc::new(AtomicU64::new(0));
        let peak_private = Arc::new(AtomicU64::new(0));
        let thread = {
            let (stop, ws, private) =
                (stop.clone(), peak_working_set.clone(), peak_private.clone());
            std::thread::spawn(move || {
                while !stop.load(Ordering::SeqCst) {
                    if let Ok(m) = process_memory() {
                        ws.fetch_max(m.working_set, Ordering::SeqCst);
                        private.fetch_max(m.private_bytes, Ordering::SeqCst);
                    }
                    std::thread::sleep(SAMPLE_EVERY);
                }
            })
        };
        Self {
            stop,
            peak_working_set,
            peak_private,
            thread,
        }
    }

    /// (peak working set, peak private bytes)
    fn stop(self) -> (u64, u64) {
        self.stop.store(true, Ordering::SeqCst);
        let _ = self.thread.join();
        (
            self.peak_working_set.load(Ordering::SeqCst),
            self.peak_private.load(Ordering::SeqCst),
        )
    }
}

fn identity() -> Result<Identity> {
    Ok(Identity {
        guid_path: os::volume_guid_path(VOLUME)?,
        serial: Volume::open(VOLUME)?.ntfs_geometry()?.serial,
    })
}

struct Saved {
    locked: Duration,
    total: Duration,
    bytes: u64,
    before: ProcessMemory,
    peak_working_set: u64,
    peak_private: u64,
}

fn timed_save(
    path: &std::path::Path,
    store: &Store,
    identity: &Identity,
    exclusions: u32,
) -> Result<Saved> {
    let before = process_memory()?;
    let sampler = Sampler::start();
    let start = Instant::now();
    let written = persist::write_file(path, store, identity, exclusions)?;
    let locked = start.elapsed();
    let bytes = written.flush()?;
    let total = start.elapsed();
    let (peak_working_set, peak_private) = sampler.stop();
    Ok(Saved {
        locked,
        total,
        bytes,
        before,
        peak_working_set,
        peak_private,
    })
}

fn describe_save(s: &Saved) -> String {
    format!(
        "{:.1} MiB in {:.0} ms ({:.0} ms writing the file, the part under the store's read lock; the rest FlushFileBuffers). Working set {:.1} MiB before, at most {:.1} MiB during (+{:.1}); private bytes {:.1} MiB before, at most {:.1} MiB during (+{:.1}).",
        mib(s.bytes),
        s.total.as_secs_f64() * 1000.0,
        s.locked.as_secs_f64() * 1000.0,
        mib(s.before.working_set),
        mib(s.peak_working_set),
        mib(s.peak_working_set.saturating_sub(s.before.working_set)),
        mib(s.before.private_bytes),
        mib(s.peak_private),
        mib(s.peak_private.saturating_sub(s.before.private_bytes)),
    )
}

/// Compare two stores entry by entry in name order: full path, kind, and date. Returns the first difference.
fn first_difference(a: &Store, b: &Store) -> Option<String> {
    if a.len() != b.len() {
        return Some(format!("{} entries against {}", a.len(), b.len()));
    }
    for (x, y) in a.ids().zip(b.ids()) {
        let (ex, ey) = (a.entry(x), b.entry(y));
        let (px, py) = (a.full_path(x), b.full_path(y));
        if px != py || ex.is_directory() != ey.is_directory() || ex.filetime() != ey.filetime() {
            return Some(format!("`{px}` against `{py}`"));
        }
    }
    None
}

/// The fresh process: load the saved file, then save from the loaded store, and print one result line.
fn child() -> Result<()> {
    let (index_settings, _) = settings::load_or_import()?;
    let exclusions = index_settings.excludes().fingerprint();
    let identity = identity()?;
    let journal = Volume::open(VOLUME)?.query_journal()?;
    let before = process_memory()?;
    let start = Instant::now();
    let store = persist::load(
        &scratch_path(SCRATCH_FILE)?,
        &Expected {
            identity: &identity,
            exclusions,
            journal,
        },
    )
    .map_err(|e| anyhow::anyhow!("{e}"))?;
    let took = start.elapsed();
    let loaded = process_memory()?;
    let child_path = scratch_path(CHILD_SCRATCH_FILE)?;
    let saved = timed_save(&child_path, &store, &identity, exclusions)?;
    std::fs::remove_file(&child_path)
        .with_context(|| format!("removing {}", child_path.display()))?;
    println!(
        "RESULT load_ms={:.0} entries={} before_private={} private={} working_set={} peak_working_set={} heap={} | {}",
        took.as_secs_f64() * 1000.0,
        store.len(),
        before.private_bytes,
        loaded.private_bytes,
        loaded.working_set,
        loaded.peak_working_set,
        store.heap_bytes(),
        describe_save(&saved)
    );
    Ok(())
}

struct Rng(u64);

impl Rng {
    /// xorshift64* (Vigna 2014): deterministic, so a failure reproduces.
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }
    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }
}

fn reseal(bytes: &mut [u8]) {
    let body = bytes.len() - CHECKSUM_BYTES;
    let crc = crc32fast::hash(&bytes[..body]);
    bytes[body..].copy_from_slice(&crc.to_le_bytes());
}

/// Damage copies of the real file and load each; a panic ends the run. Returns a summary line.
fn fuzz(bytes: &[u8], expected: &Expected) -> Result<String> {
    let mut rng = Rng(0x9E37_79B9_7F4A_7C15);
    let (mut loaded, mut rejected) = (0usize, 0usize);
    let mut reasons = std::collections::BTreeMap::<String, usize>::new();
    let probe = Query {
        kind: Kind::Any,
        terms: vec![Term::name("cargo")],
        size: None,
    };
    let start = Instant::now();
    for round in 0..FLIP_ROUNDS + RESEALED_ROUNDS + TRUNCATE_ROUNDS {
        let mut bad = bytes.to_vec();
        if round >= FLIP_ROUNDS + RESEALED_ROUNDS {
            bad.truncate(rng.below(bytes.len()));
        } else {
            for _ in 0..1 + rng.below(MAX_FLIPS) {
                let at = rng.below(bad.len());
                bad[at] ^= 1 << rng.below(8);
            }
            if round >= FLIP_ROUNDS {
                reseal(&mut bad);
            }
        }
        match persist::read(Arc::new(bad), expected) {
            Ok(mut store) => {
                loaded += 1;
                // Use it as queries and the follower would.
                for order in [Order::Name, Order::RecentFirst] {
                    store.search(&probe, 100, order)?;
                }
                let merged = store.merged()?;
                store.install(merged);
            }
            Err(e) => {
                rejected += 1;
                // The variant's name: `Checksum`, `Corrupt("...")`, `Length { .. }`.
                let debug = format!("{e:?}");
                let kind = debug.split(['(', ' ', '{']).next().unwrap_or_default();
                *reasons.entry(kind.to_string()).or_default() += 1;
            }
        }
    }
    Ok(format!(
        "{} rounds in {:.1} s ({FLIP_ROUNDS} flips, {RESEALED_ROUNDS} flips with the checksum fixed up, {TRUNCATE_ROUNDS} truncations): {loaded} loaded (flips in unchecked fields such as dates), {rejected} rejected, no panic. Rejections: {reasons:?}.",
        FLIP_ROUNDS + RESEALED_ROUNDS + TRUNCATE_ROUNDS,
        start.elapsed().as_secs_f64()
    ))
}

fn main() -> Result<()> {
    if std::env::args().nth(1).as_deref() == Some("load-child") {
        return child();
    }
    let out = std::env::args().nth(1);
    let mut report = String::from("# scout-index saved index, C:\n\n");
    let (index_settings, _) = settings::load_or_import()?;
    let exclusions = index_settings.excludes().fingerprint();
    let identity = identity()?;
    let path = scratch_path(SCRATCH_FILE)?;
    let folder = path.parent().context("no folder")?;
    os::prepare_admin_only_folder(folder)?;

    let start = Instant::now();
    let (built, _, position) = reader::build_live(
        VOLUME,
        &index_settings.excludes(),
        &std::sync::atomic::AtomicBool::new(false),
    )?;
    let build = start.elapsed();
    let after_build = process_memory()?;
    writeln!(
        report,
        "- Built {} entries ({} folders) in {:.1} s; store arrays {:.1} MiB; process {:.1} MiB private, peak working set {:.1} MiB (the build's). Journal position {position:?}. Volume {} serial {:#x}.",
        built.len(),
        built.folder_count(),
        build.as_secs_f64(),
        mib(built.heap_bytes() as u64),
        mib(after_build.private_bytes),
        mib(after_build.peak_working_set),
        identity.guid_path,
        identity.serial
    )?;
    let saved = timed_save(&path, &built, &identity, exclusions)?;
    writeln!(
        report,
        "- Save of the built store: {}",
        describe_save(&saved)
    )?;
    // What the follower's `os::release_free_heap` after a rebuild or checkpoint gives back: the build's and the
    // save's buffers are freed by now, as they are in the service at those points.
    let (heaps, private) = (os::heap_totals(), process_memory()?.private_bytes);
    os::release_free_heap();
    let (released, released_private) = (os::heap_totals(), process_memory()?.private_bytes);
    writeln!(
        report,
        "- Heaps after the build and save: {:.1} MiB allocated, {:.1} committed, process {:.1} MiB private; after `release_free_heap`: {:.1} committed, {:.1} private.",
        mib(heaps.allocated),
        mib(heaps.committed),
        mib(private),
        mib(released.committed),
        mib(released_private)
    )?;

    let journal = Volume::open(VOLUME)?.query_journal()?;
    let expected = Expected {
        identity: &identity,
        exclusions,
        journal,
    };
    let start = Instant::now();
    let loaded = persist::load(&path, &expected).map_err(|e| anyhow::anyhow!("{e}"))?;
    let load = start.elapsed();
    let same = first_difference(&built, &loaded);
    writeln!(
        report,
        "- Loaded back in this process in {:.0} ms; compared entry by entry (path, kind, date) with the built store: {}.",
        load.as_secs_f64() * 1000.0,
        same.as_deref().unwrap_or("identical")
    )?;
    if let Some(difference) = same {
        bail!("the loaded store differs from the built one: {difference}");
    }
    drop(loaded);
    drop(built);

    let child = Command::new(std::env::current_exe()?)
        .arg("load-child")
        .output()?;
    let text = String::from_utf8_lossy(&child.stdout);
    let line = text
        .lines()
        .find(|l| l.starts_with("RESULT"))
        .with_context(|| {
            format!(
                "the child printed no result: {text} {}",
                String::from_utf8_lossy(&child.stderr)
            )
        })?;
    writeln!(report, "- Fresh process (file in the OS cache): `{line}`")?;

    let bytes = std::fs::read(&path)?;
    // The scratch file is about the size of the service's own; don't leave a second copy in the folder.
    std::fs::remove_file(&path).with_context(|| format!("removing {}", path.display()))?;
    writeln!(
        report,
        "- Fuzz over the real file: {}",
        fuzz(&bytes, &expected)?
    )?;
    if let Some(out) = out {
        std::fs::write(out, &report)?;
    }
    println!("{report}");
    Ok(())
}
