//! `loadgen <profile> [--seconds N] [--dir PATH] [--threads N] [--file-mib N] [--leave-mib N] [--stop-file PATH]`:
//! loads the machine the way a developer's day does while a perf run times the apps
//! (`docs/performance.md`, Interaction latency). Profiles:
//!
//! - `idle`: nothing, for the same runner flow with no load.
//! - `build`: every logical core busy at normal priority with compiler-like work (hash tables, sorting, and pointer
//!   chasing over a few MiB each), plus memory churn (blocks of 4 KiB to 1 MiB made and dropped) and many small
//!   files written, read back, and deleted on `BUILD_FILE_THREADS` threads of their own, as a build's object files
//!   and dependency scans are.
//! - `disk`: sustained random 4 KiB reads and writes on a test file, unbuffered and written through (DiskSpd's
//!   `-Sh` with `-r -b4K`), from `DISK_RANDOM_THREADS` threads, plus a sequential 1 MiB writer, on the apps' volume.
//! - `build-disk`: both.
//! - `memory`: commits memory and keeps touching it until Windows reports less than `--leave-mib` available, so
//!   it trims the apps' working sets; it gives some back if the machine sinks further, and never takes commit past
//!   `COMMIT_HEADROOM_MIB` from the limit, so the machine stays usable.
//!
//! It runs until `--seconds` pass or `--stop-file` appears, then stops every thread, deletes its files, frees its
//! memory, and prints one summary line. Nothing is downloaded; the files go in `--dir` (default: a `loadgen`
//! folder in the temp folder, which is on the apps' volume on the test machines).

use std::{
    alloc::{Layout, alloc_zeroed, dealloc},
    collections::HashMap,
    fs,
    io::{Read, Seek, SeekFrom, Write},
    os::windows::fs::OpenOptionsExt,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

use windows::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};

/// `CreateFile` flags for I/O that skips the file cache and reaches the disk before it returns (fileapi.h; the
/// same as DiskSpd's `-Sh`). Unbuffered I/O needs sector-aligned buffers, offsets, and sizes: `SECTOR` covers 4K
/// drives.
const FILE_FLAG_NO_BUFFERING: u32 = 0x2000_0000;
const FILE_FLAG_WRITE_THROUGH: u32 = 0x8000_0000;
const SECTOR: usize = 4096;
/// Random I/O size and threads: DiskSpd's usual small-block random test (`-b4K -r -t4`).
const RANDOM_BLOCK: usize = 4096;
const DISK_RANDOM_THREADS: usize = 4;
/// Share of random operations that write (DiskSpd `-w30`).
const DISK_WRITE_PERCENT: u64 = 30;
/// The sequential writer's block.
const SEQUENTIAL_BLOCK: usize = 1024 * 1024;
/// Each build thread's working set for its hash table and arrays: past the per-core caches, as a compiler's is.
const BUILD_WORKING_SET: usize = 4 * 1024 * 1024;
/// Memory churn: each build thread makes and drops blocks between these sizes.
const CHURN_MIN: usize = 4 * 1024;
const CHURN_MAX: usize = 1024 * 1024;
/// Small files a file thread writes, reads back, and deletes per round, and their size range. The files have
/// threads of their own, beside one compute thread per logical core: on a desktop PC, Defender's scan of each new file
/// made a thread that did both spend nearly all its time waiting, leaving the cores half idle.
const SMALL_FILES_PER_ROUND: usize = 16;
const BUILD_FILE_THREADS: usize = 2;
const SMALL_FILE_MIN: usize = 2 * 1024;
const SMALL_FILE_MAX: usize = 64 * 1024;
/// Memory profile: committed in chunks of this size, and touched a page at a time.
const MEMORY_CHUNK: usize = 64 * 1024 * 1024;
const PAGE: usize = 4096;
/// Commit kept free below the system's limit, so nothing else fails to allocate.
const COMMIT_HEADROOM_MIB: u64 = 1024;
/// How often the memory profile looks at what Windows has available.
const MEMORY_POLL: Duration = Duration::from_millis(250);
/// How often the stop watcher looks for the deadline and the stop file.
const STOP_POLL: Duration = Duration::from_millis(100);
const MIB: u64 = 1024 * 1024;

struct Options {
    profile: String,
    seconds: u64,
    dir: PathBuf,
    threads: usize,
    file_mib: u64,
    leave_mib: u64,
    stop_file: Option<PathBuf>,
}

fn usage() -> ! {
    eprintln!(
        "usage: loadgen <idle|build|disk|build-disk|memory> [--seconds N] [--dir PATH] [--threads N] [--file-mib N] \
         [--leave-mib N] [--stop-file PATH]"
    );
    std::process::exit(2);
}

fn parse() -> Options {
    let mut args = std::env::args().skip(1);
    let profile = args.next().unwrap_or_else(|| usage());
    if !["idle", "build", "disk", "build-disk", "memory"].contains(&profile.as_str()) {
        usage();
    }
    let mut options = Options {
        profile,
        seconds: 60,
        dir: std::env::temp_dir().join("loadgen"),
        threads: thread::available_parallelism().map_or(4, |n| n.get()),
        file_mib: 1024,
        leave_mib: 300,
        stop_file: None,
    };
    while let Some(flag) = args.next() {
        let value = args.next().unwrap_or_else(|| usage());
        let number = || value.parse::<u64>().unwrap_or_else(|_| usage());
        match flag.as_str() {
            "--seconds" => options.seconds = number(),
            "--dir" => options.dir = PathBuf::from(&value),
            "--threads" => options.threads = number().max(1) as usize,
            "--file-mib" => options.file_mib = number().max(16),
            "--leave-mib" => options.leave_mib = number(),
            "--stop-file" => options.stop_file = Some(PathBuf::from(&value)),
            _ => usage(),
        }
    }
    options
}

/// A small, fast generator (xorshift64*): the load needs variety, not quality.
struct Rng(u64);

impl Rng {
    fn new(seed: u64) -> Self {
        Self(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1)
    }
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }
    fn below(&mut self, n: u64) -> u64 {
        self.next() % n.max(1)
    }
}

/// A buffer aligned for unbuffered I/O.
struct Aligned {
    ptr: *mut u8,
    layout: Layout,
}

impl Aligned {
    fn new(len: usize) -> Self {
        let layout = Layout::from_size_align(len, SECTOR).expect("a sector-aligned layout");
        // SAFETY: the layout has a nonzero size; a null result is handled below.
        let ptr = unsafe { alloc_zeroed(layout) };
        assert!(!ptr.is_null(), "out of memory for an I/O buffer");
        Self { ptr, layout }
    }
    fn bytes(&mut self) -> &mut [u8] {
        // SAFETY: `ptr` owns `layout.size()` initialized bytes for this value's lifetime.
        unsafe { std::slice::from_raw_parts_mut(self.ptr, self.layout.size()) }
    }
}

impl Drop for Aligned {
    fn drop(&mut self) {
        // SAFETY: allocated with this layout in `new`.
        unsafe { dealloc(self.ptr, self.layout) };
    }
}

/// What every worker counts, for the summary line.
#[derive(Default)]
struct Counts {
    cpu_rounds: AtomicU64,
    small_files: AtomicU64,
    random_ios: AtomicU64,
    sequential_mib: AtomicU64,
    memory_mib: AtomicU64,
}

fn main() {
    let options = parse();
    let stop = Arc::new(AtomicBool::new(false));
    let counts = Arc::new(Counts::default());
    let started = Instant::now();
    let _ = fs::create_dir_all(&options.dir);
    let mut workers = Vec::new();
    let build = matches!(options.profile.as_str(), "build" | "build-disk");
    let disk = matches!(options.profile.as_str(), "disk" | "build-disk");
    if build {
        for i in 0..options.threads {
            let (stop, counts) = (stop.clone(), counts.clone());
            workers.push(thread::spawn(move || {
                build_worker(i as u64, &stop, &counts)
            }));
        }
        for i in 0..BUILD_FILE_THREADS {
            let (stop, counts, dir) = (
                stop.clone(),
                counts.clone(),
                options.dir.join(format!("build-{i}")),
            );
            workers.push(thread::spawn(move || {
                small_file_worker(i as u64, &dir, &stop, &counts)
            }));
        }
    }
    if disk {
        let file = options.dir.join("random.dat");
        let bytes = options.file_mib * MIB;
        if let Err(error) = prepare_file(&file, bytes) {
            eprintln!(
                "loadgen: couldn't make the test file {}: {error}",
                file.display()
            );
            std::process::exit(1);
        }
        for i in 0..DISK_RANDOM_THREADS {
            let (stop, counts, file) = (stop.clone(), counts.clone(), file.clone());
            workers.push(thread::spawn(move || {
                random_worker(i as u64, &file, bytes, &stop, &counts)
            }));
        }
        let (stop, counts, file) = (
            stop.clone(),
            counts.clone(),
            options.dir.join("sequential.dat"),
        );
        workers.push(thread::spawn(move || {
            sequential_worker(&file, bytes, &stop, &counts)
        }));
    }
    if options.profile == "memory" {
        let (stop, counts, leave) = (stop.clone(), counts.clone(), options.leave_mib);
        workers.push(thread::spawn(move || memory_worker(leave, &stop, &counts)));
    }
    println!(
        "loadgen: {} running, {} threads",
        options.profile,
        workers.len()
    );
    let deadline = started + Duration::from_secs(options.seconds);
    while Instant::now() < deadline && !options.stop_file.as_deref().is_some_and(Path::exists) {
        thread::sleep(STOP_POLL);
    }
    stop.store(true, Ordering::Relaxed);
    for worker in workers {
        let _ = worker.join();
    }
    let _ = fs::remove_dir_all(&options.dir);
    println!(
        "loadgen: {} stopped after {:.1} s: cpu rounds {}, small files {}, random I/Os {}, sequential {} MiB, \
         memory held {} MiB at most",
        options.profile,
        started.elapsed().as_secs_f64(),
        counts.cpu_rounds.load(Ordering::Relaxed),
        counts.small_files.load(Ordering::Relaxed),
        counts.random_ios.load(Ordering::Relaxed),
        counts.sequential_mib.load(Ordering::Relaxed),
        counts.memory_mib.load(Ordering::Relaxed),
    );
}

/// One core's compiler-like work: hash-table inserts and lookups, a sort, and a pointer chase over
/// `BUILD_WORKING_SET`, then memory churn and a round of small files.
fn build_worker(seed: u64, stop: &AtomicBool, counts: &Counts) {
    let mut rng = Rng::new(seed + 1);
    let slots = BUILD_WORKING_SET / size_of::<u64>();
    let mut chase: Vec<u32> = (0..slots as u32).collect();
    for i in (1..slots).rev() {
        chase.swap(i, rng.below(i as u64 + 1) as usize);
    }
    while !stop.load(Ordering::Relaxed) {
        let mut table: HashMap<u64, u64> = HashMap::with_capacity(slots / 8);
        for _ in 0..slots / 8 {
            let key = rng.next();
            *table.entry(key % (slots as u64)).or_default() += key;
        }
        let mut sorted: Vec<u64> = table.values().copied().collect();
        sorted.sort_unstable();
        let mut at = 0usize;
        for _ in 0..slots / 4 {
            at = chase[at] as usize;
        }
        std::hint::black_box((sorted.len(), at));
        let blocks: Vec<Vec<u8>> = (0..16)
            .map(|_| vec![1u8; CHURN_MIN + rng.below((CHURN_MAX - CHURN_MIN) as u64) as usize])
            .collect();
        std::hint::black_box(blocks.iter().map(Vec::len).sum::<usize>());
        drop(blocks);
        counts.cpu_rounds.fetch_add(1, Ordering::Relaxed);
    }
}

/// A build's object files and dependency scans: small files written, read back, and deleted.
fn small_file_worker(seed: u64, dir: &Path, stop: &AtomicBool, counts: &Counts) {
    let _ = fs::create_dir_all(dir);
    let mut rng = Rng::new(seed + 1_000);
    let mut buffer = vec![0u8; SMALL_FILE_MAX];
    while !stop.load(Ordering::Relaxed) {
        for n in 0..SMALL_FILES_PER_ROUND {
            let len = SMALL_FILE_MIN + rng.below((SMALL_FILE_MAX - SMALL_FILE_MIN) as u64) as usize;
            let path = dir.join(format!("{n}.o"));
            if fs::write(&path, &buffer[..len]).is_ok()
                && let Ok(mut file) = fs::File::open(&path)
            {
                let _ = file.read(&mut buffer);
            }
            let _ = fs::remove_file(&path);
        }
        counts
            .small_files
            .fetch_add(SMALL_FILES_PER_ROUND as u64, Ordering::Relaxed);
    }
}

/// Writes the random test file once, so reads hit real blocks.
fn prepare_file(path: &Path, bytes: u64) -> std::io::Result<()> {
    if fs::metadata(path).is_ok_and(|meta| meta.len() == bytes) {
        return Ok(());
    }
    let mut file = unbuffered(path, true)?;
    let mut block = Aligned::new(SEQUENTIAL_BLOCK);
    block.bytes().fill(0x5A);
    for _ in 0..bytes / SEQUENTIAL_BLOCK as u64 {
        file.write_all(block.bytes())?;
    }
    Ok(())
}

fn unbuffered(path: &Path, create: bool) -> std::io::Result<fs::File> {
    fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(create)
        .truncate(create)
        .custom_flags(FILE_FLAG_NO_BUFFERING | FILE_FLAG_WRITE_THROUGH)
        .open(path)
}

fn random_worker(seed: u64, path: &Path, bytes: u64, stop: &AtomicBool, counts: &Counts) {
    let Ok(mut file) = unbuffered(path, false) else {
        eprintln!("loadgen: couldn't open {} for random I/O", path.display());
        return;
    };
    let mut rng = Rng::new(seed + 101);
    let mut block = Aligned::new(RANDOM_BLOCK);
    let blocks = bytes / RANDOM_BLOCK as u64;
    while !stop.load(Ordering::Relaxed) {
        let offset = rng.below(blocks) * RANDOM_BLOCK as u64;
        if file.seek(SeekFrom::Start(offset)).is_err() {
            continue;
        }
        let done = if rng.below(100) < DISK_WRITE_PERCENT {
            file.write_all(block.bytes()).is_ok()
        } else {
            file.read_exact(block.bytes()).is_ok()
        };
        if done {
            counts.random_ios.fetch_add(1, Ordering::Relaxed);
        }
    }
}

fn sequential_worker(path: &Path, bytes: u64, stop: &AtomicBool, counts: &Counts) {
    let Ok(mut file) = unbuffered(path, true) else {
        eprintln!(
            "loadgen: couldn't open {} for the sequential writer",
            path.display()
        );
        return;
    };
    let mut block = Aligned::new(SEQUENTIAL_BLOCK);
    block.bytes().fill(0xA5);
    let mut written = 0u64;
    while !stop.load(Ordering::Relaxed) {
        if written >= bytes {
            written = 0;
            let _ = file.seek(SeekFrom::Start(0));
        }
        if file.write_all(block.bytes()).is_ok() {
            written += SEQUENTIAL_BLOCK as u64;
            counts.sequential_mib.fetch_add(1, Ordering::Relaxed);
        }
    }
}

/// What Windows has: available physical memory and commit left before the limit, in MiB.
fn memory_status() -> Option<(u64, u64)> {
    let mut status = MEMORYSTATUSEX {
        dwLength: size_of::<MEMORYSTATUSEX>() as u32,
        ..Default::default()
    };
    // SAFETY: `status` is a live, sized MEMORYSTATUSEX.
    unsafe { GlobalMemoryStatusEx(&mut status) }.ok()?;
    Some((status.ullAvailPhys / MIB, status.ullAvailPageFile / MIB))
}

/// Takes memory until less than `leave_mib` is available, touching every page it holds again and again so Windows
/// trims others first, and gives a chunk back when availability sinks below half of `leave_mib`.
fn memory_worker(leave_mib: u64, stop: &AtomicBool, counts: &Counts) {
    let mut chunks: Vec<Vec<u8>> = Vec::new();
    let mut last_poll = Instant::now() - MEMORY_POLL;
    let mut touch = 0usize;
    while !stop.load(Ordering::Relaxed) {
        if last_poll.elapsed() >= MEMORY_POLL {
            last_poll = Instant::now();
            if let Some((available, commit_left)) = memory_status() {
                let chunk_mib = MEMORY_CHUNK as u64 / MIB;
                if available > leave_mib + chunk_mib
                    && commit_left > COMMIT_HEADROOM_MIB + chunk_mib
                {
                    let mut chunk = vec![0u8; MEMORY_CHUNK];
                    for page in chunk.iter_mut().step_by(PAGE) {
                        *page = 1;
                    }
                    chunks.push(chunk);
                } else if available < leave_mib / 2 && !chunks.is_empty() {
                    chunks.pop();
                }
                let held = chunks.len() as u64 * chunk_mib;
                counts.memory_mib.fetch_max(held, Ordering::Relaxed);
            }
        }
        // Touch one chunk per pass, round-robin, so every page stays recently used.
        if !chunks.is_empty() {
            touch = (touch + 1) % chunks.len();
            for page in chunks[touch].iter_mut().step_by(PAGE) {
                *page = page.wrapping_add(1);
            }
        } else {
            thread::sleep(MEMORY_POLL);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_generator_stays_in_range() {
        let mut rng = Rng::new(7);
        assert!((0..1000).all(|_| rng.below(10) < 10));
    }

    #[test]
    fn an_aligned_buffer_is_aligned_for_unbuffered_io() {
        let mut block = Aligned::new(RANDOM_BLOCK);
        assert_eq!(block.bytes().as_ptr() as usize % SECTOR, 0);
        assert_eq!(block.bytes().len(), RANDOM_BLOCK);
    }

    #[test]
    fn unbuffered_io_round_trips_a_block() {
        let dir = std::env::temp_dir().join(format!("loadgen-test-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("t.dat");
        prepare_file(&path, 2 * SEQUENTIAL_BLOCK as u64).unwrap();
        let mut file = unbuffered(&path, false).unwrap();
        let mut block = Aligned::new(RANDOM_BLOCK);
        file.seek(SeekFrom::Start(RANDOM_BLOCK as u64)).unwrap();
        file.read_exact(block.bytes()).unwrap();
        assert!(block.bytes().iter().all(|b| *b == 0x5A));
        drop(file);
        fs::remove_dir_all(&dir).unwrap();
    }
}
