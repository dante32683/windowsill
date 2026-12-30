//! The persistence test, `churn restart [report.md]`, elevated, on C:.
//!
//! 1. A host process (`churn host`) starts C:'s index with a saving policy that saves every couple of seconds,
//!    to the real saved index (`%ProgramData%\Scout\C.<generation>.index`).
//! 2. This process churns the scratch folder (creates, renames, moves, deletes) without pause and kills the host
//!    (`TerminateProcess`) once a checkpoint's new generation file holds some bytes but not all, so the kill
//!    lands in the middle of writing it. Churn goes on for a while after the kill, so the journal holds changes
//!    no host saw.
//! 3. A new `Live` in this process starts from the saved files: it must reject the cut-short generation, load
//!    the one before it (the kill left it whole), catch up from its journal position, and then show the scratch
//!    folder as the disk has it. A second `Live` built fresh from `$MFT` at the same moment is compared with it,
//!    entry by entry.
use super::{Run, disk_view, index_view, write};
use anyhow::{Context, Result, bail};
use scout_index::{
    Store,
    follow::{Live, SavePolicy},
    os::process_memory,
    persist, settings,
};
use std::{
    collections::HashSet,
    fmt::Write as _,
    fs,
    hash::{DefaultHasher, Hash, Hasher},
    io::{BufRead, BufReader},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
        mpsc,
    },
    time::{Duration, Instant},
};

/// The host saves this often, so a save is under way within a few seconds of churn.
const HOST_SAVE_EVERY: Duration = Duration::from_secs(2);
/// The host saves once the journal has moved this far past its file (one record is enough), so under churn
/// it saves every `HOST_SAVE_EVERY`.
const HOST_SAVE_DISTANCE: u64 = 1;
/// How often the host reports its status on stdout.
const HOST_REPORT_EVERY: Duration = Duration::from_millis(100);
/// A fresh host builds C: in about 8 s; allow for a loaded machine.
const HOST_READY_TIMEOUT: Duration = Duration::from_secs(180);
/// Churn before waiting for the kill, so the saved file and the journal both hold some of it.
const CHURN_BEFORE: Duration = Duration::from_secs(3);
/// How long to watch for a save's temporary file before killing the host anyway.
const KILL_WAIT: Duration = Duration::from_secs(30);
/// Churn after the kill, which only the journal holds, unless `--after` says otherwise.
const CHURN_AFTER: Duration = Duration::from_secs(3);
/// Catching up even half a journal takes about a second; allow for a loaded machine.
const CATCH_UP_TIMEOUT: Duration = Duration::from_secs(60);
/// Pause between churn operations.
const CHURN_PAUSE: Duration = Duration::from_millis(3);
/// Every this many passes a new folder is made and the previous one moved into it, so moved subtrees nest.
const FOLDER_EVERY: usize = 10;
/// Nesting starts over after this many folders, keeping paths far below `MAX_PATH`.
const NEST_DEPTH: usize = 8;
/// Differences between the loaded and the fresh store printed in the report.
const EXAMPLES: usize = 10;

/// The child: start the index with a fast saving policy and report on stdout until killed.
pub fn host() -> Result<()> {
    let (index_settings, _) = settings::load_or_import()?;
    let policy = SavePolicy {
        min_interval: HOST_SAVE_EVERY,
        journal_distance: Some(HOST_SAVE_DISTANCE),
        ..SavePolicy::for_volume('C')?
    };
    let live = Live::start('C', index_settings.excludes(), Some(policy))?;
    live.wait_until_current(CATCH_UP_TIMEOUT)?;
    let s = live.status();
    println!(
        "ready loaded={:?} rejected={:?}",
        s.loaded.map(|l| l.took),
        s.load_rejected
    );
    let mut saves = 0;
    loop {
        std::thread::sleep(HOST_REPORT_EVERY);
        let s = live.status();
        if s.saves != saves {
            saves = s.saves;
            if let Some(save) = &s.last_save {
                println!(
                    "saved usn={} bytes={} locked_ms={:.0} total_ms={:.0} private_mib={:.0}",
                    save.position.next_usn,
                    save.bytes,
                    save.locked.as_secs_f64() * 1000.0,
                    save.took.as_secs_f64() * 1000.0,
                    process_memory()?.private_bytes as f64 / 1048576.0
                );
            }
        }
        if let Some(e) = &s.last_save_error {
            println!("save error: {e}");
        }
    }
}

/// Churn the scratch folder until `stop`: each pass creates a file, renames the previous one, deletes the one
/// before, and every `FOLDER_EVERY` passes makes a folder with a file and moves the previous folder, with its
/// nested subtree, into it.
fn churn(scratch: &Path, stop: &AtomicBool, operations: &AtomicUsize) -> Result<()> {
    let mut i = 0usize;
    while !stop.load(Ordering::SeqCst) {
        let file = |n: usize| scratch.join(format!("f{n:06}.txt"));
        let renamed = |n: usize| scratch.join(format!("r{n:06}.txt"));
        write(&file(i), "churn")?;
        if i >= 1 {
            fs::rename(file(i - 1), renamed(i - 1))?;
        }
        if i >= 2 {
            fs::remove_file(renamed(i - 2))?;
        }
        if i.is_multiple_of(FOLDER_EVERY) {
            let folder = scratch.join(format!("d{i:06}"));
            fs::create_dir(&folder)?;
            write(&folder.join("inner.txt"), "inner")?;
            let generation = i / FOLDER_EVERY;
            if !generation.is_multiple_of(NEST_DEPTH) {
                let previous = scratch.join(format!("d{:06}", i - FOLDER_EVERY));
                fs::rename(previous, folder.join("moved"))?;
            }
        }
        i += 1;
        operations.store(i, Ordering::SeqCst);
        std::thread::sleep(CHURN_PAUSE);
    }
    Ok(())
}

/// One hash per entry of (full path, kind, date), sorted, so two stores of 3 M entries compare in about 50 MB.
fn fingerprints(store: &Store) -> Vec<u64> {
    let mut all: Vec<u64> = store.ids().map(|id| entry_hash(store, id)).collect();
    all.sort_unstable();
    all
}

fn entry_hash(store: &Store, id: u32) -> u64 {
    let e = store.entry(id);
    let mut hasher = DefaultHasher::new();
    (store.full_path(id), e.is_directory(), e.filetime()).hash(&mut hasher);
    hasher.finish()
}

/// Entries of `store` whose hash is in `only`: (full path, description).
fn describe(store: &Store, only: &HashSet<u64>) -> Vec<(String, String)> {
    store
        .ids()
        .filter(|&id| only.contains(&entry_hash(store, id)))
        .map(|id| {
            let e = store.entry(id);
            let path = store.full_path(id);
            let text = format!(
                "`{path}` (folder {}, date {:?})",
                e.is_directory(),
                e.unix_seconds()
            );
            (path, text)
        })
        .collect()
}

fn mib(bytes: u64) -> f64 {
    bytes as f64 / 1048576.0
}

/// `args`: `[--after SECONDS] [report.md]`.
pub fn run(args: Vec<String>) -> Result<()> {
    let (mut churn_after, mut out) = (CHURN_AFTER, None);
    let mut args = args.into_iter();
    while let Some(arg) = args.next() {
        if arg == "--after" {
            let seconds = args.next().context("--after needs a number of seconds")?;
            churn_after = Duration::from_secs(seconds.parse().context("--after's seconds")?);
        } else {
            out = Some(PathBuf::from(arg));
        }
    }
    let scratch = PathBuf::from(std::env::var("USERPROFILE")?).join("scout-index-churn");
    if scratch.exists() {
        fs::remove_dir_all(&scratch)?;
    }
    let (index_settings, _) = settings::load_or_import()?;
    let excludes = index_settings.excludes();
    let files = persist::Generations::for_volume('C')?;
    let mut report = String::from("# scout-index restart test, C:\n\n");

    // 1. The host.
    let mut child = Command::new(std::env::current_exe()?)
        .arg("host")
        .stdout(Stdio::piped())
        .spawn()
        .context("starting the host")?;
    let stdout = child.stdout.take().context("the host's stdout")?;
    let (lines, from_host) = mpsc::channel::<String>();
    std::thread::spawn(move || {
        for line in BufReader::new(stdout).lines().map_while(Result::ok) {
            if lines.send(line).is_err() {
                break;
            }
        }
    });
    let started = Instant::now();
    let ready = from_host
        .recv_timeout(HOST_READY_TIMEOUT)
        .context("the host never became ready")?;
    println!("host: {ready}");
    writeln!(
        report,
        "Host ready after {:.1} s: {ready}.\n",
        started.elapsed().as_secs_f64()
    )?;

    // 2. Churn, then kill the host while it writes a save.
    fs::create_dir(&scratch)?;
    let stop = Arc::new(AtomicBool::new(false));
    let operations = Arc::new(AtomicUsize::new(0));
    let churner = {
        let (scratch, stop, operations) = (scratch.clone(), stop.clone(), operations.clone());
        std::thread::spawn(move || churn(&scratch, &stop, &operations))
    };
    std::thread::sleep(CHURN_BEFORE);
    // A checkpoint's new generation grows to about the size of the one before it; the kill waits until it holds
    // part of that, so it cuts the write itself, not the moment after the file was created.
    let length = |generation: u64| fs::metadata(files.path(generation)).map_or(0, |m| m.len());
    let watch = Instant::now();
    let mut written_at_kill = None;
    while watch.elapsed() < KILL_WAIT {
        let generations = files.list().unwrap_or_default();
        if let [.., previous, newest] = generations[..] {
            let (whole, written) = (length(previous), length(newest));
            if written > 0 && written < whole {
                written_at_kill = Some((newest, written, whole));
                break;
            }
        }
        std::thread::sleep(Duration::from_millis(1));
    }
    child.kill().context("killing the host")?;
    let _ = child.wait();
    let cut_short = written_at_kill.map(|(generation, ..)| generation);
    let temp_after_kill = cut_short
        .and_then(|generation| fs::metadata(files.path(generation)).ok())
        .map(|m| m.len());
    let killed_at = operations.load(Ordering::SeqCst);
    let host_lines: Vec<String> = from_host.try_iter().collect();
    for line in &host_lines {
        println!("host: {line}");
    }
    let saves = host_lines.iter().filter(|l| l.starts_with("saved")).count();
    writeln!(
        report,
        "Killed the host after {killed_at} churn passes and {saves} saves; {}. After the kill the cut-short generation {}.\n",
        match written_at_kill {
            Some((generation, bytes, whole)) => format!(
                "the kill came while a checkpoint was writing generation {generation}, at {bytes} of the previous generation's {whole} bytes"
            ),
            None => "no save was seen writing, so the kill came between saves".into(),
        },
        match temp_after_kill {
            Some(bytes) => format!("was left, {bytes} bytes long"),
            None => "was gone".into(),
        }
    )?;
    for line in host_lines.iter().filter(|l| l.starts_with("saved")) {
        writeln!(report, "- host {line}")?;
    }
    std::thread::sleep(churn_after);
    stop.store(true, Ordering::SeqCst);
    churner
        .join()
        .map_err(|_| anyhow::anyhow!("the churn thread panicked"))??;
    let total = operations.load(Ordering::SeqCst);
    writeln!(
        report,
        "\n{} more churn passes after the kill ({total} in all).\n",
        total - killed_at
    )?;

    // 3. Restart from the saved file.
    let before = process_memory()?;
    let start = Instant::now();
    let live = Live::start('C', excludes.clone(), Some(SavePolicy::for_volume('C')?))?;
    let started_in = start.elapsed();
    let status = live.status();
    let Some(loaded) = status.loaded.clone() else {
        bail!(
            "the restart rebuilt instead of loading: {:?}",
            status.load_rejected
        );
    };
    if cut_short == Some(loaded.generation) {
        bail!(
            "the restart loaded generation {}, which the kill cut short",
            loaded.generation
        );
    }
    let caught_up = live.wait_until_current(CATCH_UP_TIMEOUT)?;
    let after = live.status();
    let memory = process_memory()?;
    let journal_bytes = after
        .position
        .map_or(0, |p| p.next_usn - loaded.position.next_usn);
    writeln!(
        report,
        "Restart: loaded generation {} ({:.1} MiB) in {:.0} ms (Live::start {:.0} ms), from USN {}, with the cut-short generation {}; caught up in {:.0} ms: {:.1} MiB of journal, {} records, {} groups, {} files added, {} removed, {} folders added, {} moved. Process {:.1} MiB private, peak working set {:.1} MiB (before the start {:.1} MiB private).\n",
        loaded.generation,
        mib(loaded.bytes),
        loaded.took.as_secs_f64() * 1000.0,
        started_in.as_secs_f64() * 1000.0,
        loaded.position.next_usn,
        match cut_short {
            Some(generation) if files.path(generation).exists() => "still there",
            Some(_) => "removed by the load",
            None => "absent (no kill mid-write)",
        },
        caught_up.as_secs_f64() * 1000.0,
        mib(journal_bytes as u64),
        after.records,
        after.applied.groups,
        after.applied.files_added,
        after.applied.files_removed,
        after.applied.folders_added,
        after.applied.folders_moved,
        mib(memory.private_bytes),
        mib(memory.peak_working_set),
        mib(before.private_bytes)
    )?;
    let root = scratch.to_string_lossy().into_owned();
    let mut run = Run {
        live,
        excludes: excludes.clone(),
        scratch: scratch.clone(),
        root: root.clone(),
        report: String::new(),
        gaps: String::new(),
        worst: Duration::ZERO,
        failures: 0,
    };
    writeln!(
        run.report,
        "| Step | Entries | Change to searchable | Polls |\n|---|---:|---:|---:|"
    )?;
    run.check("the scratch folder after the restart")?;
    let view_entries = disk_view(&scratch, &excludes).len();
    let index_entries = index_view(&run.live, &root)?.len();
    report.push_str(&run.report);
    writeln!(
        report,
        "\nScratch folder: {view_entries} entries on disk, {index_entries} in the index.\n"
    )?;

    // The whole volume against a fresh build, both current with the journal at about the same moment.
    let fresh = Live::start('C', excludes.clone(), None)?;
    fresh.wait_until_current(CATCH_UP_TIMEOUT)?;
    run.live.wait_until_current(CATCH_UP_TIMEOUT)?;
    // Both read guards are held through the comparison, so both followers wait and each side is one snapshot.
    let (restarted_store, fresh_store) = (run.live.store(), fresh.store());
    let (a, b) = (fingerprints(&restarted_store), fingerprints(&fresh_store));
    let (sa, sb): (HashSet<u64>, HashSet<u64>) =
        (a.iter().copied().collect(), b.iter().copied().collect());
    let only_loaded: HashSet<u64> = sa.difference(&sb).copied().collect();
    let only_fresh: HashSet<u64> = sb.difference(&sa).copied().collect();
    writeln!(
        report,
        "Whole volume: the restarted store has {} entries, a fresh `$MFT` build followed to the same moment {}; {} only in the restarted one, {} only in the fresh one.\n",
        a.len(),
        b.len(),
        only_loaded.len(),
        only_fresh.len()
    )?;
    let restarted_only = describe(&restarted_store, &only_loaded);
    let fresh_only = describe(&fresh_store, &only_fresh);
    drop((restarted_store, fresh_store));
    let fresh_paths: HashSet<&str> = fresh_only.iter().map(|(p, _)| p.as_str()).collect();
    let same_path = restarted_only
        .iter()
        .filter(|(p, _)| fresh_paths.contains(p.as_str()))
        .count();
    writeln!(
        report,
        "{same_path} of the {} differences are the same path with another date (files written through a handle kept open, whose date the journal reports only at close, `stage1-report.md`); examples:\n",
        restarted_only.len()
    )?;
    for (_, line) in restarted_only.iter().take(EXAMPLES) {
        writeln!(report, "- only restarted: {line}")?;
    }
    for (_, line) in fresh_only.iter().take(EXAMPLES) {
        writeln!(report, "- only fresh: {line}")?;
    }
    fresh.stop();
    let failures = run.failures;
    run.live.stop();
    fs::remove_dir_all(&scratch)?;
    if let Some(out) = out {
        fs::write(out, &report)?;
    }
    println!("{report}");
    if failures > 0 {
        bail!("the restarted index didn't match the disk");
    }
    Ok(())
}
