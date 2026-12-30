//! Live churn test: starts the follower on C:, changes a scratch folder step by step (creates, renames, moves,
//! deletes, deep trees, hard links, folders moved in from the excluded Temp folder), and after each step waits
//! until the index's view of the scratch folder equals the disk's, timing how long that took. Then it injects
//! each journal gap and checks that queries keep answering during the rebuild. Run elevated:
//!
//! `cargo run --release -p scout-index --example churn -- [report.md]`
//!
//! It writes only inside `%USERPROFILE%\scout-index-churn` and `%TEMP%\scout-index-churn-src` (the move-in
//! source), and removes both at the end. The scratch folder can't sit in `%TEMP%`, which is excluded, nor in a
//! new folder under `%LOCALAPPDATA%`: an MSIX-packaged caller (the Claude desktop app's shell) has those writes
//! redirected into its package's `LocalCache`, so the disk and the index would disagree about where it is.
//!
//! `churn restart [--after SECONDS] [report.md]` is the persistence test (`churn/restart.rs`): a host process
//! saving the index every few seconds is killed mid-churn, partway through writing a save, and a new host loads
//! the saved file, catches up from its journal position, and must match the disk. `--after` sets how long churn
//! goes on after the kill (3 s by default; about 100 s puts half of C:'s 32 MB journal between file and restart).
use anyhow::{Context, Result, bail};
use scout_index::{
    Excludes, Kind, Order, Query, Term,
    edit::folder_excluded,
    follow::{Inject, Live},
    os::process_memory,
    settings,
};
use std::{
    collections::BTreeMap,
    fmt::Write as _,
    fs,
    path::{Path, PathBuf},
    time::{Duration, Instant, UNIX_EPOCH},
};

#[path = "churn/restart.rs"]
mod restart;

/// The change-to-searchable target from the plan.
const TARGET: Duration = Duration::from_millis(500);
/// Give up on a step after this long; a step this slow is a bug, not latency.
const STEP_TIMEOUT: Duration = Duration::from_secs(10);
/// A rebuild of C: takes about 8 s; allow for a loaded machine.
const REBUILD_TIMEOUT: Duration = Duration::from_secs(180);
/// Hits fetched for the scratch folder's view; far more than it ever holds.
const VIEW_CAP: usize = 10_000;
/// Files in the burst step.
const BURST: usize = 300;

/// (path below the scratch folder, is folder, modified in Unix seconds)
type View = BTreeMap<String, (bool, Option<u64>)>;

fn index_view(live: &Live, root: &str) -> Result<View> {
    let query = Query {
        kind: Kind::Any,
        terms: vec![Term::path(root)],
        size: None,
    };
    let results = live.store().search(&query, VIEW_CAP, Order::Name)?;
    let prefix = root.to_lowercase();
    Ok(results
        .hits
        .into_iter()
        .filter(|h| {
            h.path.to_lowercase() == prefix
                || h.path.to_lowercase().starts_with(&format!("{prefix}\\"))
        })
        .map(|h| (h.path[root.len()..].to_string(), (h.is_folder, h.modified)))
        .collect())
}

fn unix_seconds(path: &Path) -> Option<u64> {
    let modified = fs::symlink_metadata(path).ok()?.modified().ok()?;
    Some(modified.duration_since(UNIX_EPOCH).ok()?.as_secs())
}

/// The scratch folder as the index should see it: everything below it, minus excluded folders.
fn disk_view(root: &Path, excludes: &Excludes) -> View {
    let mut view = View::new();
    if !root.exists() {
        return view;
    }
    view.insert(String::new(), (true, unix_seconds(root)));
    let mut stack = vec![(root.to_path_buf(), String::new())];
    while let Some((folder, relative)) = stack.pop() {
        let Ok(entries) = fs::read_dir(&folder) else {
            continue;
        };
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            let path = entry.path();
            let is_folder = entry.file_type().is_ok_and(|t| t.is_dir());
            if is_folder && folder_excluded(excludes, &folder.to_string_lossy(), &name) {
                continue;
            }
            let child = format!("{relative}\\{name}");
            view.insert(child.clone(), (is_folder, unix_seconds(&path)));
            if is_folder {
                stack.push((path, child));
            }
        }
    }
    view
}

struct Run {
    live: Live,
    excludes: Excludes,
    scratch: PathBuf,
    root: String,
    report: String,
    /// Rows of the gap table, written after the steps.
    gaps: String,
    worst: Duration,
    failures: usize,
}

impl Run {
    /// Wait until the index shows the disk's state of the scratch folder; record how long it took.
    fn check(&mut self, step: &str) -> Result<()> {
        let start = Instant::now();
        let mut polls = 0;
        loop {
            let disk = disk_view(&self.scratch, &self.excludes);
            let index = index_view(&self.live, &self.root)?;
            polls += 1;
            if disk == index {
                let took = start.elapsed();
                self.worst = self.worst.max(took);
                let mark = if took <= TARGET { "" } else { " (over target)" };
                writeln!(
                    self.report,
                    "| {step} | {} | {:.0} ms{mark} | {polls} |",
                    disk.len(),
                    took.as_secs_f64() * 1000.0
                )?;
                println!("{step}: {:.0} ms", took.as_secs_f64() * 1000.0);
                return Ok(());
            }
            if start.elapsed() > STEP_TIMEOUT {
                self.failures += 1;
                writeln!(
                    self.report,
                    "| {step} | {} | FAILED after {:?} | {polls} |",
                    disk.len(),
                    STEP_TIMEOUT
                )?;
                let only_disk: Vec<_> = disk
                    .iter()
                    .filter(|(k, v)| index.get(*k) != Some(v))
                    .collect();
                let only_index: Vec<_> = index
                    .iter()
                    .filter(|(k, v)| disk.get(*k) != Some(v))
                    .collect();
                println!(
                    "{step}: FAILED\n  disk only: {only_disk:?}\n  index only: {only_index:?}"
                );
                writeln!(
                    self.report,
                    "\n  disk only: `{only_disk:?}`; index only: `{only_index:?}`\n"
                )?;
                return Ok(());
            }
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    fn path(&self, relative: &str) -> PathBuf {
        self.scratch.join(relative)
    }

    /// Inject a gap, query while the rebuild runs, and wait for the new store.
    fn gap(&mut self, inject: Inject) -> Result<()> {
        let before = self.live.status().rebuilds;
        self.live.inject(inject);
        let start = Instant::now();
        let probe = Query {
            kind: Kind::Any,
            terms: vec![Term::name("cargo.toml")],
            size: None,
        };
        let (mut during, mut slowest) = (0u64, Duration::ZERO);
        while self.live.status().rebuilds == before {
            if start.elapsed() > REBUILD_TIMEOUT {
                bail!("no rebuild after {inject:?}: {:?}", self.live.status());
            }
            if self.live.status().rebuilding {
                let t = Instant::now();
                let total = self.live.store().search(&probe, 100, Order::Name)?.total;
                slowest = slowest.max(t.elapsed());
                if total > 0 {
                    during += 1;
                }
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        let s = self.live.status();
        writeln!(
            self.gaps,
            "| {inject:?} | {:?} | {} | {:.1} s | {during} answered, slowest {:.0} ms | {:.1} MiB peak working set |",
            s.last_gap,
            s.injected_read.unwrap_or_default(),
            start.elapsed().as_secs_f64(),
            slowest.as_secs_f64() * 1000.0,
            process_memory()?.peak_working_set as f64 / 1048576.0
        )?;
        Ok(())
    }
}

fn write(path: &Path, text: &str) -> Result<()> {
    fs::write(path, text).with_context(|| format!("writing {}", path.display()))
}

fn steps(run: &mut Run, source: &Path) -> Result<()> {
    fs::create_dir(&run.scratch)?;
    // Everything below reads the folder's real case from the index, as the disk has it.
    run.check("create the scratch folder")?;
    write(&run.path("a.txt"), "a")?;
    write(&run.path("b.txt"), "b")?;
    fs::create_dir(run.path("sub"))?;
    run.check("create two files and a folder")?;
    // A new second, so the date change is visible at the index's resolution.
    std::thread::sleep(Duration::from_millis(1100));
    write(&run.path("a.txt"), "a, longer")?;
    run.check("write a file (date)")?;
    {
        // While another handle keeps the file open, a second write adds no journal record (the reasons are
        // already set) until the last handle closes, so the check comes after that close.
        let reader = fs::File::open(run.path("a.txt"))?;
        std::thread::sleep(Duration::from_millis(1100));
        let mut writer = fs::OpenOptions::new()
            .append(true)
            .open(run.path("a.txt"))?;
        std::io::Write::write_all(&mut writer, b", more")?;
        std::thread::sleep(Duration::from_millis(1100));
        std::io::Write::write_all(&mut writer, b", and more")?;
        drop(writer);
        drop(reader);
        run.check("write a file another handle keeps open (date)")?;
    }
    fs::rename(run.path("a.txt"), run.path("renamed.txt"))?;
    run.check("rename a file")?;
    fs::rename(run.path("b.txt"), run.path("B.txt"))?;
    run.check("rename a file, case only")?;
    fs::rename(run.path("B.txt"), run.path(r"sub\B.txt"))?;
    run.check("move a file across folders")?;
    fs::hard_link(run.path("renamed.txt"), run.path(r"sub\link.txt"))?;
    run.check("add a hard link")?;
    fs::remove_file(run.path("renamed.txt"))?;
    run.check("remove the first link")?;
    fs::create_dir_all(run.path(r"sub\d1\d2\d3"))?;
    write(&run.path(r"sub\d1\d2\d3\deep.txt"), "deep")?;
    write(&run.path(r"sub\d1\mid.txt"), "mid")?;
    run.check("create a deep tree")?;
    fs::rename(run.path("sub"), run.path("Sub2"))?;
    run.check("rename a folder with its subtree")?;
    fs::rename(run.path(r"Sub2\d1"), run.path("d1"))?;
    run.check("move a folder across folders")?;
    fs::create_dir_all(source.join(r"in\a\b"))?;
    write(&source.join(r"in\a\b\c.txt"), "c")?;
    write(&source.join(r"in\x.txt"), "x")?;
    fs::rename(source.join("in"), run.path("in"))?;
    run.check("move a folder in from Temp (excluded)")?;
    fs::rename(run.path("in"), run.path("node_modules"))?;
    run.check("rename a folder to an excluded name")?;
    fs::rename(run.path("node_modules"), run.path("in2"))?;
    run.check("rename it back (walked again)")?;
    write(&run.path(r"in2\x.txt.tmp"), "saved")?;
    fs::remove_file(run.path(r"in2\x.txt"))?;
    fs::rename(run.path(r"in2\x.txt.tmp"), run.path(r"in2\x.txt"))?;
    run.check("save by delete and rename")?;
    write(&run.path(r"in2\y.txt"), "y")?;
    write(&run.path(r"in2\y.txt.tmp"), "y saved")?;
    fs::rename(run.path(r"in2\y.txt.tmp"), run.path(r"in2\y.txt"))?;
    run.check("save by rename over")?;
    fs::rename(run.path("in2"), source.join("in2"))?;
    run.check("move a folder out to Temp")?;
    fs::create_dir(run.path("burst"))?;
    for i in 0..BURST {
        write(&run.path(&format!(r"burst\f{i:04}.txt")), "burst")?;
    }
    run.check("create a burst of files")?;
    fs::remove_dir_all(run.path("burst"))?;
    run.check("delete the burst folder")?;
    fs::remove_dir_all(&run.scratch)?;
    run.check("delete everything")?;
    Ok(())
}

fn main() -> Result<()> {
    match std::env::args().nth(1).as_deref() {
        Some("host") => return restart::host(),
        Some("restart") => return restart::run(std::env::args().skip(2).collect()),
        _ => {}
    }
    let out = std::env::args().nth(1).map(PathBuf::from);
    let scratch = PathBuf::from(std::env::var("USERPROFILE")?).join("scout-index-churn");
    let source = std::env::temp_dir().join("scout-index-churn-src");
    for folder in [&scratch, &source] {
        if folder.exists() {
            fs::remove_dir_all(folder)?;
        }
    }
    fs::create_dir_all(&source)?;
    let (index_settings, _) = settings::load_or_import()?;
    let excludes = index_settings.excludes();
    let start = Instant::now();
    let live = Live::start('C', excludes.clone(), None)?;
    let built = start.elapsed();
    let root = scratch.to_string_lossy().into_owned();
    let mut run = Run {
        live,
        excludes,
        scratch: scratch.clone(),
        root,
        report: String::new(),
        gaps: String::new(),
        worst: Duration::ZERO,
        failures: 0,
    };
    writeln!(
        run.report,
        "# scout-index churn, C:\n\nBuilt in {:.1} s.\n",
        built.as_secs_f64()
    )?;
    writeln!(
        run.report,
        "| Step | Entries | Change to searchable | Polls |\n|---|---:|---:|---:|"
    )?;
    let result = steps(&mut run, &source);
    writeln!(
        run.report,
        "\nWorst step: {:.0} ms (target {} ms); {} failed.\n",
        run.worst.as_secs_f64() * 1000.0,
        TARGET.as_millis(),
        run.failures
    )?;
    let result = result.and_then(|()| {
        writeln!(
            run.report,
            "Gaps, each followed by a create and a delete step:\n"
        )?;
        writeln!(
            run.report,
            "| Step | Entries | Change to searchable | Polls |\n|---|---:|---:|---:|"
        )?;
        for inject in [Inject::Wrap, Inject::Replace, Inject::Rollback] {
            run.gap(inject)?;
            fs::create_dir(&run.scratch)?;
            write(&run.path("after.txt"), "after")?;
            run.check(&format!("follows after the {inject:?} rebuild"))?;
            fs::remove_dir_all(&run.scratch)?;
            run.check(&format!("and deletes after the {inject:?} rebuild"))?;
        }
        Ok(())
    });
    let gaps = std::mem::take(&mut run.gaps);
    writeln!(
        run.report,
        "\n| Gap | Seen as | Read answered | Rebuild | Queries during | Memory |\n|---|---|---|---:|---|---:|\n{gaps}"
    )?;
    let s = run.live.status();
    writeln!(
        run.report,
        "\nFollower: {:?}\n\nApplied: {:?}",
        (
            s.batches,
            s.records,
            s.max_lag,
            s.merges,
            s.rebuilds,
            s.errors,
            &s.last_error
        ),
        s.applied
    )?;
    for folder in [&scratch, &source] {
        if folder.exists() {
            let _ = fs::remove_dir_all(folder);
        }
    }
    if let Some(out) = out {
        fs::write(out, &run.report)?;
    }
    println!("{}", run.report);
    run.live.stop();
    result?;
    if run.failures > 0 || run.worst > TARGET {
        bail!("{} steps failed; worst {:?}", run.failures, run.worst);
    }
    Ok(())
}
