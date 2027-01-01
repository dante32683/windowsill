#![cfg_attr(windows, windows_subsystem = "windows")]
mod config;
mod grep_command;
mod grep_worker;
#[cfg(windows)]
mod portable;
#[cfg(windows)]
mod ui;

/// Every positive wait in a test takes this bound: it exists only to end a hang, so it is long enough for a loaded
/// gate machine (`docs/testing.md`, intro). The same name and value as `peep_viewer::style::UNHURRIED`; the
/// library's own copy is `cfg(test)` there, so this binary's tests can't reach it.
#[cfg(test)]
pub(crate) const UNHURRIED: std::time::Duration = std::time::Duration::from_secs(60);

use anyhow::{Context, Result, ensure};
use clap::{Parser, Subcommand};
use scout::{Engine, MAX_POOL_SIZE, everything, history::History};
use std::{
    io::{self, Write},
    path::PathBuf,
    time::Instant,
};

// Original CLI/benchmark defaults: one eight-row page, sampled thirty times per query.
const DEFAULT_QUERY_LIMIT: usize = 8;
const DEFAULT_BENCH_ROUNDS: usize = 30;
/// `scout files`' default: `ff -m` asks for this many and filters them itself (plan.md stage 3, step 5).
const DEFAULT_FILES_LIMIT: u32 = 4_000;
/// Exit codes for the index commands (plan.md stage 3, "Failure handling"): 2 is any other error, as before.
const EXIT_ERROR: i32 = 2;
const EXIT_INDEX_UNAVAILABLE: i32 = 3;
const EXIT_INDEX_TIMEOUT: i32 = 4;

/// An error that ends the CLI with a specific exit code instead of 2.
#[derive(Debug)]
struct ExitWith {
    code: i32,
    message: String,
}

impl std::fmt::Display for ExitWith {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for ExitWith {}

#[derive(Parser)]
#[command(version, about = "Personal file search over Everything 1.5")]
struct Cli {
    #[command(subcommand)]
    command: Option<Command>,
    /// Override pick history (useful for isolated experiments).
    #[arg(long, global = true)]
    history: Option<PathBuf>,
    /// Set by Scout's own supervisor on the real app's command line (`sill::supervise`); never typed.
    #[arg(long = "supervised", global = true, hide = true)]
    _supervised: bool,
    /// Added by the supervisor when it starts the app again after a quiet restart (`sill::supervise::RECYCLED_FLAG`);
    /// never typed. A copy that refuses it exits with clap's code 2, which the supervisor reads as "don't restart".
    #[arg(long = "recycled", global = true, hide = true)]
    _recycled: bool,
    /// Added by the supervisor when it starts the app again after a crash (`sill::supervise::RESTARTED_FLAG`);
    /// never typed.
    #[arg(long = "restarted", global = true, hide = true)]
    _restarted: bool,
    /// Set by the front copy when it starts the uiAccess resident (`sill::uiaccess::HANDED_OFF_FLAG`); never typed.
    #[arg(long = "handed-off", global = true, hide = true)]
    _handed_off: bool,
}

impl Cli {
    /// Whether this command line asks to see the popup. Sign-in's plain `daemon` doesn't.
    fn asks_for_popup(&self) -> bool {
        match self.command {
            None | Some(Command::Show) => true,
            Some(Command::Daemon { show }) => show,
            _ => false,
        }
    }
}

#[derive(Subcommand)]
enum Command {
    /// Search a snapshot of USB phones and cameras. Only file names and metadata are read.
    #[cfg(windows)]
    Devices {
        #[arg(default_value = "*")]
        text: String,
        /// Return only aggregate counts. Never print a device or file name.
        #[arg(long)]
        count: bool,
    },
    /// Toggle the resident search popup.
    Show,
    /// Start the resident with the global key, without showing the popup (used at sign-in).
    Daemon {
        /// Also open the popup, or ask the running Scout to (used by the Start menu shortcut).
        #[arg(long)]
        show: bool,
    },
    /// Quit the resident Scout process.
    Quit,
    EnableStartup,
    DisableStartup,
    /// Set popup input for diagnostics; Scout must have keyboard focus.
    DebugQuery {
        text: String,
    },
    /// Find files and folders. Earlier words narrow the path; the last matches the name.
    Query {
        text: String,
        #[arg(short = 'n', default_value_t = DEFAULT_QUERY_LIMIT)]
        limit: usize,
        /// Also enumerate attached removable media as the current user (one-shot).
        #[arg(long, conflicts_with = "baseline")]
        removable: bool,
        #[arg(long, conflicts_with_all = ["plain", "baseline"])]
        explain: bool,
        /// Print only absolute paths, one per line (diagnostics on stderr).
        #[arg(long)]
        plain: bool,
        /// Show Everything's name-ascending order without Scout ranking.
        #[arg(long)]
        baseline: bool,
        /// Candidate limit (1..=10000).
        #[arg(long, default_value_t = MAX_POOL_SIZE)]
        pool: u32,
    },
    /// Record a successful open; this command does not open the file.
    Pick {
        path: PathBuf,
        #[arg(long)]
        query: String,
    },
    /// List files and folders from the native index service, in name order, one path per line. Earlier
    /// words must appear in the path, the last in the name (anywhere in the path when it holds a \ or /).
    /// Exit 3 when the index isn't available, 4 when it doesn't answer in time.
    Files {
        /// Folders only.
        #[arg(long, conflicts_with_all = ["files", "ext"])]
        folders: bool,
        /// Files only.
        #[arg(long)]
        files: bool,
        /// Only files with these extensions (comma-separated, no dots needed).
        #[arg(long, value_delimiter = ',')]
        ext: Vec<String>,
        /// At most this many paths (1..=10000).
        #[arg(short = 'n', default_value_t = DEFAULT_FILES_LIMIT)]
        limit: u32,
        /// Catch up with every change made before this call first (at most about a second).
        #[arg(long)]
        wait: bool,
        /// A word that must appear in the path (repeatable); with only these, everything under the path.
        #[arg(long = "in", value_name = "WORD")]
        inside: Vec<String>,
        /// Path words, then the name: the last word is in the name, the rest anywhere in the path.
        #[arg(required_unless_present = "inside")]
        words: Vec<String>,
    },
    /// Search inside files (prototype). QUERY is the search box's text with the content marker:
    /// `"code windowsill > idle release"` reads the code files whose path holds "windowsill" for the literal
    /// text "idle release". Prints `path:line: text` per matching file, newest file first.
    Grep(grep_command::Arguments),
    /// The popup's content search helper (`src/grep_worker.rs`); the popup starts it, never a person.
    #[command(hide = true)]
    GrepWorker(grep_worker::Arguments),
    /// The native index service (`ScoutIndex`).
    Index {
        #[command(subcommand)]
        command: IndexCommand,
    },
    /// Benchmark a resident engine. One query per nonempty, non-comment line.
    Bench {
        queries: PathBuf,
        #[arg(long, default_value_t = DEFAULT_BENCH_ROUNDS)]
        rounds: usize,
        #[arg(long, default_value_t = MAX_POOL_SIZE)]
        pool: u32,
    },
}

#[derive(Subcommand)]
enum IndexCommand {
    /// Print the running service's status as JSON. Exit 3 when it isn't available, 4 when it doesn't answer.
    Status,
}

/// `scout files`: the index's rows in name order, unranked. Notes on stderr; stdout holds only paths.
#[cfg(windows)]
fn files(request: &scout_index_protocol::Search) -> Result<()> {
    use scout_index_protocol::{ClientError, State};
    let results = match scout::index::Native::default().request(request) {
        Ok(results) => results,
        Err(error) => {
            let failure = scout::index::failure(&error);
            let code = match failure.problem {
                scout::index::Problem::TooSlow => EXIT_INDEX_TIMEOUT,
                // A refused or broken request: a bug to see, not an outage to route around.
                scout::index::Problem::Failed => EXIT_ERROR,
                _ => EXIT_INDEX_UNAVAILABLE,
            };
            let message = match error {
                ClientError::Refused(reply) => format!("index unavailable: {}", reply.message),
                other => other.to_string(),
            };
            return Err(ExitWith { code, message }.into());
        }
    };
    match results.state {
        State::Rebuilding => {
            eprintln!("scout: the index is rebuilding; these come from the last build")
        }
        State::Stale => eprintln!("scout: the index may be out of date"),
        State::Ready | State::CatchingUp => {}
    }
    let mut out = io::BufWriter::new(io::stdout().lock());
    for row in &results.rows {
        writeln!(out, "{}", row.path)?;
    }
    out.flush()?;
    if results.more {
        eprintln!(
            "scout: showing {} of {}; narrow the words or raise -n",
            results.rows.len(),
            results.total
        );
    }
    Ok(())
}

/// `scout index status`.
#[cfg(windows)]
fn index_status() -> Result<()> {
    use scout_index_protocol::ClientError;
    match scout::index::Native::default().status() {
        Ok(json) => {
            let pretty = serde_json::from_str::<serde_json::Value>(&json)
                .and_then(|value| serde_json::to_string_pretty(&value))
                .unwrap_or(json);
            println!("{pretty}");
            Ok(())
        }
        Err(error) => {
            let code = match error {
                ClientError::Timeout => EXIT_INDEX_TIMEOUT,
                _ => EXIT_INDEX_UNAVAILABLE,
            };
            Err(ExitWith {
                code,
                message: error.to_string(),
            }
            .into())
        }
    }
}

fn percentile(values: &[f64], fraction: f64) -> f64 {
    values[((values.len() as f64 * fraction).ceil() as usize).saturating_sub(1)]
}

/// Passes on the result of the popup's run, after destroying a menu still fading out (a Quit picked from More) and
/// waiting for the PDF render workers of its closed previews: a process that ends under either dies in Direct3D.
#[cfg(windows)]
fn shut_down_after(result: Result<()>) -> Result<()> {
    sill::dropdown::shutdown();
    preview_card::shutdown();
    result
}

/// For the commands that become the resident: whether this process is now it. With one running, that one is asked to
/// show itself (`show_now`) and the answer is false. With none, the installed front copy hands off to the uiAccess
/// copy and this process exits, so a front copy never goes on to the claim, even when the running Scout quits
/// meanwhile.
#[cfg(windows)]
fn become_resident(show_now: bool) -> Result<bool> {
    if ui::another_is_running(show_now)? {
        return Ok(false);
    }
    if let Some(code) = sill::uiaccess::enter_resident("Scout", ui::log).exit_code() {
        std::process::exit(code);
    }
    ui::claim_single(show_now)
}

fn run() -> Result<()> {
    let args = Cli::parse();
    #[cfg(windows)]
    match &args.command {
        None | Some(Command::Show) => {
            if !become_resident(true)? {
                return Ok(());
            }
            return shut_down_after(ui::run(ui::Start::Popup, args.history.clone()));
        }
        Some(Command::Daemon { show }) => {
            // The supervisor claims the single instance and holds it for its whole life, so a start during a crash
            // or recycle restart finds Scout running instead of starting a second copy; its child skips both the
            // hand-off and the claim (`ui::claim_single`).
            if !sill::supervise::supervised() && !become_resident(*show)? {
                return Ok(());
            }
            // Only the sign-in daemon restarts after a crash; `scout`, `scout show`, and the CLI run as they are.
            if let sill::supervise::Role::Supervisor(code) = sill::supervise::run("Scout", ui::log)
            {
                std::process::exit(code);
            }
            // A child replacing one that crashed or recycled comes back hidden: the click was for the first.
            let start = ui::Start::Daemon {
                open: *show && !sill::supervise::restarted(),
            };
            let result = shut_down_after(ui::run(start, args.history.clone()));
            if result.is_ok() && sill::supervise::recycle_requested() {
                ui::log("recycle: exiting");
                std::process::exit(sill::supervise::RECYCLE_EXIT_CODE);
            }
            return result;
        }
        Some(Command::Quit) => return ui::quit(),
        Some(Command::EnableStartup) => return ui::startup::set(true),
        Some(Command::DisableStartup) => return ui::startup::set(false),
        Some(Command::DebugQuery { text }) => return ui::debug_query(text),
        Some(Command::Index {
            command: IndexCommand::Status,
        }) => return index_status(),
        #[cfg(windows)]
        Some(Command::Devices { text, count }) => return portable::list(text, *count),
        Some(Command::Grep(arguments)) => return grep_command::run(arguments),
        Some(Command::GrepWorker(arguments)) => return grep_worker::run(arguments),
        Some(Command::Files {
            folders,
            files: files_only,
            ext,
            limit,
            wait,
            inside,
            words,
        }) => {
            ensure!((1..=MAX_POOL_SIZE).contains(limit), "-n must be 1..=10000");
            let kind = if *folders {
                scout_index_protocol::Kind::Folders
            } else if !ext.is_empty() {
                scout_index_protocol::Kind::Extensions(
                    ext.iter()
                        .map(|e| e.trim_start_matches('.').to_owned())
                        .collect(),
                )
            } else if *files_only {
                scout_index_protocol::Kind::Files
            } else {
                scout_index_protocol::Kind::Any
            };
            return files(&scout::index::files_request(
                inside, words, kind, *limit, *wait,
            ));
        }
        _ => {}
    }
    let mut engine = Engine::local()?;
    if let Some(path) = args.history {
        engine.history = History::new(path);
    }
    // The CLI searches through the index settings.json names, as the popup does.
    #[cfg(windows)]
    let settings = config::load();
    #[cfg(windows)]
    {
        if let Some(folders) = &settings.preferred_folders {
            engine.ranker.set_preferred(folders);
        }
        engine.index = std::sync::Arc::new(scout::index::Switch::new(settings.index));
    }
    let mut out = io::BufWriter::new(io::stdout().lock());
    match args.command.context("Scout's popup requires Windows")? {
        Command::Show
        | Command::Daemon { .. }
        | Command::Quit
        | Command::EnableStartup
        | Command::DisableStartup
        | Command::DebugQuery { .. } => anyhow::bail!("Scout's popup requires Windows"),
        Command::Index { .. }
        | Command::Files { .. }
        | Command::Grep(_)
        | Command::GrepWorker(_) => {
            anyhow::bail!("the index service requires Windows")
        }
        #[cfg(windows)]
        Command::Devices { .. } => unreachable!("handled before loading the index"),
        Command::Pick { path, query } => engine.history.pick(&path, &query)?,
        Command::Query {
            text,
            limit,
            explain,
            plain: _,
            removable,
            baseline,
            pool,
        } => {
            ensure!(
                (1..=MAX_POOL_SIZE).contains(&pool),
                "pool must be 1..=10000"
            );
            engine.pool_size = pool;
            if baseline {
                if !text.trim().is_empty() && limit > 0 {
                    let result = everything::query(
                        &everything::literal_query(&text)?,
                        limit.min(MAX_POOL_SIZE as usize) as u32,
                    )?;
                    for file in &result.files {
                        writeln!(out, "{}", file.path)?;
                    }
                    eprintln!(
                        "Everything name ascending: {} returned, {} total",
                        result.files.len(),
                        result.total
                    );
                }
            } else {
                let mut catalog = scout::media::Catalog::default();
                if removable && !text.trim().is_empty() && limit > 0 {
                    #[cfg(windows)]
                    {
                        ensure!(
                            settings.index == scout::index::Backend::Native,
                            "--removable requires the native index"
                        );
                        catalog = scout::media::Catalog::scan(None, || false);
                        if catalog.partial() {
                            eprintln!("scout: removable drive results may be incomplete");
                        }
                    }
                    #[cfg(not(windows))]
                    anyhow::bail!("--removable requires Windows");
                }
                let result = engine.query_with_media(&text, limit, None, &|| false, &catalog)?;
                for warning in &result.warnings {
                    eprintln!("scout: {warning}");
                }
                if let Some(note) = &result.index_note {
                    eprintln!("scout: {}", note.log_line());
                }
                for item in result.results {
                    if explain {
                        let s = &item.score;
                        writeln!(
                            out,
                            "{:.2}\t{}\n  name={:.2} context={:.2} personal={:.2} modified={:.2} picked={:.2} same_query={:.2} penalty={:.2}",
                            s.total(),
                            item.file.path,
                            s.name,
                            s.context,
                            s.personal,
                            s.modified,
                            s.picked,
                            s.same_query,
                            s.penalty
                        )?;
                    } else {
                        writeln!(out, "{}", item.file.path)?;
                    }
                }
                eprintln!(
                    "{:.3} ms, {} candidates{}",
                    result.elapsed_ms,
                    result.candidates,
                    if result.truncated {
                        ", pool capped; narrow the query or raise --pool"
                    } else {
                        ""
                    }
                );
            }
        }
        Command::Bench {
            queries,
            rounds,
            pool,
        } => {
            ensure!(rounds > 0, "rounds must be positive");
            engine.pool_size = pool;
            let input = std::fs::read_to_string(&queries)
                .with_context(|| format!("read {}", queries.display()))?;
            let queries: Vec<_> = input
                .lines()
                .map(str::trim)
                .filter(|q| !q.is_empty() && !q.starts_with('#'))
                .collect();
            ensure!(!queries.is_empty(), "query file contains no queries");
            eprintln!("index: {:?}", config::load().index);
            for q in &queries {
                let result = engine.query(q, DEFAULT_QUERY_LIMIT)?;
                for warning in result.warnings {
                    eprintln!("scout: {warning}");
                }
                if let Some(note) = result.index_note {
                    eprintln!("scout: {q}: {}", note.log_line());
                }
            }
            let mut all = Vec::new();
            for q in queries {
                let mut times = Vec::new();
                let mut retrieval = Vec::new();
                let mut local = Vec::new();
                let mut candidates = 0;
                let mut truncated = false;
                for _ in 0..rounds {
                    let start = Instant::now();
                    let result = engine.query(q, DEFAULT_QUERY_LIMIT)?;
                    times.push(start.elapsed().as_secs_f64() * 1000.0);
                    retrieval.push(result.retrieval_ms);
                    local.push(result.local_ms);
                    candidates = result.candidates;
                    truncated = result.truncated;
                }
                times.sort_by(f64::total_cmp);
                retrieval.sort_by(f64::total_cmp);
                local.sort_by(f64::total_cmp);
                writeln!(
                    out,
                    "{q}\tp50={:.3} ms\tp95={:.3} ms\tcandidates={candidates}\tcapped={truncated}\tretrieval_p95={:.3} ms\tlocal_p95={:.3} ms",
                    percentile(&times, 0.50),
                    percentile(&times, 0.95),
                    percentile(&retrieval, 0.95),
                    percentile(&local, 0.95)
                )?;
                out.flush()?;
                all.extend(times);
            }
            all.sort_by(f64::total_cmp);
            writeln!(
                out,
                "ALL\tp50={:.3} ms\tp95={:.3} ms\tn={}\tpool={pool}",
                percentile(&all, 0.50),
                percentile(&all, 0.95),
                all.len()
            )?;
        }
    }
    out.flush()?;
    Ok(())
}

fn main() {
    // The content search helper's stdout is the popup's pipe; a console attached here could take its place.
    #[cfg(windows)]
    if std::env::args_os().len() > 1
        && std::env::args_os().nth(1).as_deref() != Some("grep-worker".as_ref())
    {
        unsafe extern "system" {
            fn AttachConsole(process: u32) -> i32;
        }
        // Win32 AttachConsole sentinel for the invoking process's console.
        const ATTACH_PARENT_PROCESS: u32 = u32::MAX;
        // GUI launches stay windowless; explicit CLI commands reuse their shell.
        unsafe {
            AttachConsole(ATTACH_PARENT_PROCESS);
        }
    }
    if let Err(error) = run() {
        if error
            .downcast_ref::<io::Error>()
            .is_some_and(|e| e.kind() == io::ErrorKind::BrokenPipe)
        {
            return;
        }
        if let Some(exit) = error.downcast_ref::<ExitWith>() {
            eprintln!("scout: {exit}");
            std::process::exit(exit.code);
        }
        eprintln!("scout: {error:#}");
        #[cfg(windows)]
        ui::log(&format!("startup: {error:#}"));
        #[cfg(windows)]
        if Cli::try_parse().is_ok_and(|cli| cli.asks_for_popup()) {
            sill::message::show(
                "Scout",
                "Couldn't start Scout. Try opening it again",
                sill::message::Icon::Error,
            );
        }
        std::process::exit(2);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hand_off_and_supervisor_flags_parse_after_each_resident_command() {
        for command in [&[][..], &["show"], &["daemon"], &["daemon", "--show"]] {
            let line = ["scout"]
                .iter()
                .chain(command)
                .chain(&[
                    sill::uiaccess::HANDED_OFF_FLAG,
                    sill::supervise::CHILD_FLAG,
                    sill::supervise::RECYCLED_FLAG,
                    sill::supervise::RESTARTED_FLAG,
                ])
                .copied();
            assert!(Cli::try_parse_from(line).is_ok(), "{command:?}");
        }
    }

    #[test]
    fn only_a_start_someone_asked_for_opens_the_popup() {
        let asks = |line: &[&str]| {
            Cli::try_parse_from([&["scout"], line].concat())
                .unwrap()
                .asks_for_popup()
        };
        assert!(asks(&[]));
        assert!(asks(&["show"]));
        // The Start menu shortcut, also after the hand-off to the uiAccess copy adds its flag.
        assert!(asks(&["daemon", "--show"]));
        assert!(asks(&["daemon", "--show", sill::uiaccess::HANDED_OFF_FLAG]));
        assert!(asks(&[sill::uiaccess::HANDED_OFF_FLAG]));
        // Sign-in's Run value and the install's own start stay silent.
        assert!(!asks(&["daemon"]));
        assert!(!asks(&["daemon", sill::uiaccess::HANDED_OFF_FLAG]));
        assert!(!asks(&["quit"]));
    }

    /// The installer writes the shortcut's command line as text, so a renamed flag would break it unseen.
    #[test]
    fn the_start_menu_shortcut_asks_for_the_popup() {
        let script = include_str!("../../../scripts/uiaccess-install.psm1");
        let arguments = script
            .split_once("$script:ShortcutArguments = @{ Scout = '")
            .and_then(|(_, rest)| rest.split_once('\''))
            .expect("the installer names Scout's shortcut arguments")
            .0;
        let cli = Cli::try_parse_from(["scout"].into_iter().chain(arguments.split(' '))).unwrap();
        assert!(cli.asks_for_popup(), "{arguments}");
        assert!(matches!(cli.command, Some(Command::Daemon { .. })));
    }
}
