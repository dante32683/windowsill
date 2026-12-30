//! The index service under load, through its pipe (stage 3, `docs/plan.md` step 6). `--clients` threads run the
//! oracle's queries in a loop for `--seconds` while a poller reads the status reply every `POLL` and notes when
//! the service is rebuilding or has just saved. With `--churn`, a scratch folder also changes step by step:
//! each step is timed until a search through the pipe sees it, without `WAIT_CURRENT`, and the next pass checks
//! each step once with it. The report gives query latency overall and inside the rebuild and save windows, every
//! error, the churn times, the follower's lag, and the service's memory across the run.
//!
//! `target\release\examples\service.exe [--pipe NAME] [--seconds S] [--clients K] [--churn] [report.md]`
//!
//! Point it at the installed service (the default pipe) or at `scout-index console --pipe NAME` (it trusts a
//! pipe owned by its own user, as console mode's is). Churn writes only inside `%USERPROFILE%\scout-index-service`
//! (not `%TEMP%`, which the index excludes) and removes it at the end.
use anyhow::{Context, Result, bail};
use scout::{MAX_POOL_SIZE, everything::Order, search::parse_search};
use scout_index_protocol::{
    self as protocol, PIPE_NAME,
    client::{Client, QUERY_DEADLINE},
};
use serde_json::Value;
use std::{
    fmt::Write as _,
    fs,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

#[path = "shared/queries.rs"]
mod queries;
use queries::QUERIES;

const DEFAULT_SECONDS: u64 = 60;
const DEFAULT_CLIENTS: usize = 8;
/// How often the poller reads the status reply.
const POLL: Duration = Duration::from_millis(250);
/// The plan's change-to-searchable target without `WAIT_CURRENT`.
const TARGET: Duration = Duration::from_millis(500);
/// How long a churn step may take to show up before it counts as lost.
const STEP_TIMEOUT: Duration = Duration::from_secs(5);
/// How often a churn step is searched for while it isn't visible yet.
const STEP_POLL: Duration = Duration::from_millis(10);
/// Files in each folder a churn step creates, so a step also moves and deletes a small tree.
const TREE_FILES: usize = 20;
/// The status reply is checked again this long after the load stops, for memory after the run.
const SETTLE: Duration = Duration::from_secs(5);
/// Error messages kept in the report.
const ERRORS_SHOWN: usize = 8;

/// One query's time, from the start of the run.
struct Sample {
    at: Duration,
    ms: f64,
}

#[derive(Default)]
struct Queries {
    samples: Vec<Sample>,
    errors: Vec<(Duration, String)>,
}

/// What the poller read from one status reply.
struct Status {
    at: Duration,
    rebuilding: bool,
    saves: u64,
    save_took_ms: f64,
    last_lag_ms: f64,
    state: String,
    private_bytes: u64,
    working_set: u64,
}

fn status_of(client: &mut Client, at: Duration) -> Result<Status> {
    let json: Value = serde_json::from_str(&client.status(QUERY_DEADLINE)?)?;
    let volume = &json["volumes"][0];
    let follow = &volume["follow"];
    Ok(Status {
        at,
        rebuilding: follow["rebuilding"].as_bool().unwrap_or(false),
        saves: follow["saves"].as_u64().unwrap_or(0),
        save_took_ms: follow["last_save"]["took_ms"].as_f64().unwrap_or(0.0),
        last_lag_ms: follow["last_lag_ms"].as_f64().unwrap_or(0.0),
        state: volume["state"].as_str().unwrap_or("?").to_owned(),
        private_bytes: json["private_bytes"].as_u64().unwrap_or(0),
        working_set: json["working_set"].as_u64().unwrap_or(0),
    })
}

/// A stretch of the run, from and to, as offsets from its start.
type Window = (Duration, Duration);

/// The windows the status marks: polls that saw a rebuild running, and the stretch before each poll that found
/// one more save (the save's own duration plus a poll interval, since it ended somewhere in that interval).
fn windows(polls: &[Status]) -> (Vec<Window>, Vec<Window>) {
    let mut rebuilding = Vec::new();
    let mut saving = Vec::new();
    for pair in polls.windows(2) {
        let (before, after) = (&pair[0], &pair[1]);
        if before.rebuilding || after.rebuilding {
            rebuilding.push((before.at, after.at));
        }
        if after.saves > before.saves {
            let took = Duration::from_secs_f64(after.save_took_ms / 1000.0);
            saving.push((before.at.saturating_sub(took), after.at));
        }
    }
    (rebuilding, saving)
}

fn inside(at: Duration, windows: &[Window]) -> bool {
    windows.iter().any(|&(from, to)| at >= from && at <= to)
}

fn percentile(sorted: &[f64], p: f64) -> f64 {
    if sorted.is_empty() {
        return f64::NAN;
    }
    sorted[((sorted.len() - 1) as f64 * p).round() as usize]
}

fn latency_row(label: &str, samples: &[&Sample]) -> String {
    let mut ms: Vec<f64> = samples.iter().map(|s| s.ms).collect();
    ms.sort_by(f64::total_cmp);
    format!(
        "| {label} | {} | {:.1} | {:.1} | {:.1} | {:.1} |",
        ms.len(),
        percentile(&ms, 0.5),
        percentile(&ms, 0.95),
        percentile(&ms, 0.99),
        ms.last().copied().unwrap_or(f64::NAN)
    )
}

/// One client: the oracle's queries in turn, Scout's pool size, until `stop`.
fn run_client(pipe: &str, start: Instant, stop: &AtomicBool, out: &Mutex<Queries>) {
    let mut client = Client::trusting_own_user(pipe);
    let requests: Vec<protocol::Search> = QUERIES
        .iter()
        .map(|(_, text)| scout::index::request(&parse_search(text), MAX_POOL_SIZE, Order::Name))
        .collect();
    let mut i = 0;
    while !stop.load(Ordering::Relaxed) {
        let began = Instant::now();
        let answer = client.search(&requests[i % requests.len()], QUERY_DEADLINE);
        let at = began - start;
        let mut out = out.lock().unwrap();
        match answer {
            Ok(_) => out.samples.push(Sample {
                at,
                ms: began.elapsed().as_secs_f64() * 1000.0,
            }),
            Err(e) => out.errors.push((at, e.to_string())),
        }
        i += 1;
    }
}

/// The paths under `root` whose name holds `token`, lowercased and sorted: what a search for it should return.
fn on_disk(root: &Path, token: &str) -> Vec<String> {
    let mut found = Vec::new();
    let mut folders = vec![root.to_path_buf()];
    while let Some(folder) = folders.pop() {
        let Ok(entries) = fs::read_dir(&folder) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if entry
                .file_name()
                .to_string_lossy()
                .to_lowercase()
                .contains(token)
            {
                found.push(path.to_string_lossy().to_lowercase());
            }
            if entry.file_type().is_ok_and(|t| t.is_dir()) {
                folders.push(path);
            }
        }
    }
    found.sort();
    found
}

/// What the index returns for `token` under `root`, in the same form as `on_disk`.
fn in_index(
    client: &mut Client,
    root: &Path,
    token: &str,
    wait_current: bool,
) -> Result<Vec<String>> {
    let search = protocol::Search {
        wait_current,
        order: protocol::Order::Name,
        kind: protocol::Kind::Any,
        cap: protocol::MAX_CAP,
        terms: vec![
            protocol::Term {
                role: protocol::Role::Path,
                text: root.to_string_lossy().into_owned(),
            },
            protocol::Term {
                role: protocol::Role::Name,
                text: token.to_owned(),
            },
        ],
        size: None,
    };
    let results = client.search(&search, QUERY_DEADLINE)?;
    let mut paths: Vec<String> = results.rows.iter().map(|r| r.path.to_lowercase()).collect();
    paths.sort();
    Ok(paths)
}

/// The churn steps, in order, on names holding `token`: a file created, renamed, and its folder's tree created,
/// moved, and deleted, then the file deleted.
fn churn_step(root: &Path, token: &str, step: usize) -> Result<&'static str> {
    let file_a = root.join(format!("a-{token}.txt"));
    let file_b = root.join(format!("b-{token}.txt"));
    let tree = root.join(format!("tree-{token}"));
    let moved = root.join("moved").join(format!("tree-{token}"));
    Ok(match step {
        0 => {
            fs::write(&file_a, b"churn")?;
            "create a file"
        }
        1 => {
            fs::rename(&file_a, &file_b)?;
            "rename it"
        }
        2 => {
            fs::create_dir(&tree)?;
            for i in 0..TREE_FILES {
                fs::write(tree.join(format!("f{i}-{token}.txt")), b"churn")?;
            }
            "create a folder of 20 files"
        }
        3 => {
            fs::create_dir_all(root.join("moved"))?;
            fs::rename(&tree, &moved)?;
            "move the folder"
        }
        4 => {
            fs::remove_dir_all(&moved)?;
            "delete the folder"
        }
        _ => {
            fs::remove_file(&file_b)?;
            "delete the file"
        }
    })
}
const CHURN_STEPS: usize = 6;

#[derive(Default)]
struct Churn {
    /// Without `WAIT_CURRENT`: each step's time until the index matched the disk, or None when it never did.
    unwaited: Vec<(&'static str, Option<Duration>)>,
    /// With `WAIT_CURRENT`: whether the first search after each step matched.
    waited: Vec<(&'static str, bool)>,
    errors: Vec<String>,
}

/// Churn passes until `stop`: a pass without `WAIT_CURRENT`, then one with it, each on a fresh token.
fn run_churn(pipe: &str, root: &Path, stop: &AtomicBool, out: &Mutex<Churn>) {
    let mut client = Client::trusting_own_user(pipe);
    let mut pass = 0usize;
    while !stop.load(Ordering::Relaxed) {
        let token = format!("svcchurn{}x{pass}", std::process::id());
        let wait_current = pass % 2 == 1;
        for step in 0..CHURN_STEPS {
            let result = (|| -> Result<()> {
                let label = churn_step(root, &token, step)?;
                let expected = on_disk(root, &token);
                let changed = Instant::now();
                if wait_current {
                    let matched = in_index(&mut client, root, &token, true)? == expected;
                    out.lock().unwrap().waited.push((label, matched));
                    return Ok(());
                }
                let seen = loop {
                    if in_index(&mut client, root, &token, false)? == expected {
                        break Some(changed.elapsed());
                    }
                    if changed.elapsed() > STEP_TIMEOUT {
                        break None;
                    }
                    thread::sleep(STEP_POLL);
                };
                out.lock().unwrap().unwaited.push((label, seen));
                Ok(())
            })();
            if let Err(e) = result {
                out.lock().unwrap().errors.push(format!("{e:#}"));
            }
        }
        pass += 1;
    }
}

fn mib(bytes: u64) -> f64 {
    bytes as f64 / 1048576.0
}

fn main() -> Result<()> {
    let mut pipe = PIPE_NAME.to_owned();
    let mut seconds = DEFAULT_SECONDS;
    let mut clients = DEFAULT_CLIENTS;
    let mut churn = false;
    let mut out_path = std::env::temp_dir().join(r"scout-index\service.md");
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--pipe" => pipe = args.next().context("--pipe needs a name")?,
            "--seconds" => seconds = args.next().context("--seconds needs a number")?.parse()?,
            "--clients" => clients = args.next().context("--clients needs a number")?.parse()?,
            "--churn" => churn = true,
            _ => out_path = arg.into(),
        }
    }
    let start = Instant::now();
    let mut poll_client = Client::trusting_own_user(&pipe);
    let first = status_of(&mut poll_client, Duration::ZERO)
        .context("the service didn't answer its status")?;
    if first.state != "ready" {
        bail!("the index is {}, not ready", first.state);
    }

    let root = PathBuf::from(std::env::var("USERPROFILE")?).join("scout-index-service");
    if churn {
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root)?;
    }
    let stop = Arc::new(AtomicBool::new(false));
    let queries = Arc::new(Mutex::new(Queries::default()));
    let churned = Arc::new(Mutex::new(Churn::default()));
    let mut threads = Vec::new();
    for _ in 0..clients {
        let (pipe, stop, queries) = (pipe.clone(), stop.clone(), queries.clone());
        threads.push(thread::spawn(move || {
            run_client(&pipe, start, &stop, &queries)
        }));
    }
    if churn {
        let (pipe, root, stop, churned) =
            (pipe.clone(), root.clone(), stop.clone(), churned.clone());
        threads.push(thread::spawn(move || {
            run_churn(&pipe, &root, &stop, &churned)
        }));
    }
    let mut polls = vec![first];
    let mut poll_errors = Vec::new();
    let until = start + Duration::from_secs(seconds);
    while Instant::now() < until {
        thread::sleep(POLL);
        match status_of(&mut poll_client, start.elapsed()) {
            Ok(s) => polls.push(s),
            Err(e) => poll_errors.push(format!("{e:#}")),
        }
    }
    stop.store(true, Ordering::Relaxed);
    for t in threads {
        t.join().ok();
    }
    if churn {
        fs::remove_dir_all(&root).ok();
    }
    thread::sleep(SETTLE);
    let settled = status_of(&mut poll_client, start.elapsed())?;

    let queries = queries.lock().unwrap();
    let churned = churned.lock().unwrap();
    let (rebuilding, saving) = windows(&polls);
    let mut report = String::new();
    writeln!(report, "# scout-index service load, `{pipe}`\n")?;
    writeln!(
        report,
        "- {clients} clients for {seconds} s running the oracle's {} queries at Scout's pool size{}; status every {} ms.",
        QUERIES.len(),
        if churn { ", with churn" } else { "" },
        POLL.as_millis()
    )?;
    writeln!(
        report,
        "- {} queries answered, {} failed; status polls failed: {}.",
        queries.samples.len(),
        queries.errors.len(),
        poll_errors.len()
    )?;
    for (at, e) in queries.errors.iter().take(ERRORS_SHOWN) {
        writeln!(report, "  - at {:.1} s: {e}", at.as_secs_f64())?;
    }
    for e in poll_errors.iter().take(ERRORS_SHOWN) {
        writeln!(report, "  - status: {e}")?;
    }
    writeln!(
        report,
        "\n| Queries | Count | p50 ms | p95 ms | p99 ms | Max ms |\n|---|---:|---:|---:|---:|---:|"
    )?;
    let all: Vec<&Sample> = queries.samples.iter().collect();
    let during = |w: &[Window]| -> Vec<&Sample> {
        queries.samples.iter().filter(|s| inside(s.at, w)).collect()
    };
    let quiet: Vec<&Sample> = queries
        .samples
        .iter()
        .filter(|s| !inside(s.at, &rebuilding) && !inside(s.at, &saving))
        .collect();
    writeln!(report, "{}", latency_row("All", &all))?;
    writeln!(
        report,
        "{}",
        latency_row("Outside rebuilds and saves", &quiet)
    )?;
    writeln!(
        report,
        "{}",
        latency_row("During a rebuild", &during(&rebuilding))
    )?;
    writeln!(report, "{}", latency_row("During a save", &during(&saving)))?;

    let states: std::collections::BTreeSet<&str> = polls.iter().map(|p| p.state.as_str()).collect();
    let max_lag = polls.iter().map(|p| p.last_lag_ms).fold(0.0, f64::max);
    let peak_private = polls.iter().map(|p| p.private_bytes).max().unwrap_or(0);
    let peak_ws = polls.iter().map(|p| p.working_set).max().unwrap_or(0);
    let last = polls.last().unwrap();
    let rebuild_seconds: f64 = rebuilding
        .iter()
        .map(|(from, to)| to.saturating_sub(*from).as_secs_f64())
        .sum();
    writeln!(
        report,
        "\n- States seen: {states:?}; {rebuild_seconds:.1} s of the run rebuilding; saves during the run: {}.",
        last.saves - polls[0].saves
    )?;
    writeln!(
        report,
        "- The follower's lag, largest `last_lag_ms` the polls saw: {max_lag:.1} ms."
    )?;
    writeln!(
        report,
        "- Service memory: private {:.1} MiB at the start, peak {:.1} MiB, {:.1} MiB {} s after; working set {:.1}, peak {:.1}, after {:.1} MiB.",
        mib(polls[0].private_bytes),
        mib(peak_private),
        mib(settled.private_bytes),
        SETTLE.as_secs(),
        mib(polls[0].working_set),
        mib(peak_ws),
        mib(settled.working_set)
    )?;
    if churn {
        let mut seen: Vec<f64> = churned
            .unwaited
            .iter()
            .filter_map(|(_, t)| t.map(|t| t.as_secs_f64() * 1000.0))
            .collect();
        seen.sort_by(f64::total_cmp);
        let lost = churned.unwaited.iter().filter(|(_, t)| t.is_none()).count();
        let over = churned
            .unwaited
            .iter()
            .filter(|(_, t)| t.is_some_and(|t| t > TARGET))
            .collect::<Vec<_>>();
        writeln!(
            report,
            "- Churn without WAIT_CURRENT: {} steps, searchable after p50 {:.0} ms, p95 {:.0} ms, max {:.0} ms; {} over {} ms, {lost} never seen within {} s.",
            churned.unwaited.len(),
            percentile(&seen, 0.5),
            percentile(&seen, 0.95),
            seen.last().copied().unwrap_or(f64::NAN),
            over.len(),
            TARGET.as_millis(),
            STEP_TIMEOUT.as_secs()
        )?;
        for (label, t) in over.iter().take(ERRORS_SHOWN) {
            writeln!(report, "  - {label}: {:?}", t.unwrap())?;
        }
        let first_try = churned.waited.iter().filter(|(_, ok)| *ok).count();
        writeln!(
            report,
            "- Churn with WAIT_CURRENT: {first_try} of {} steps matched on the first search.",
            churned.waited.len()
        )?;
        for (label, _) in churned
            .waited
            .iter()
            .filter(|(_, ok)| !ok)
            .take(ERRORS_SHOWN)
        {
            writeln!(report, "  - missed: {label}")?;
        }
        for e in churned.errors.iter().take(ERRORS_SHOWN) {
            writeln!(report, "  - churn error: {e}")?;
        }
    }
    if let Some(dir) = out_path.parent() {
        fs::create_dir_all(dir)?;
    }
    fs::write(&out_path, &report)?;
    println!("{report}");
    Ok(())
}
