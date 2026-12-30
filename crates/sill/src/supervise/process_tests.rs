//! The supervisor loop (`supervise`) against real child processes, without a desktop. The child is this test
//! executable started again, windowless, running only `child_process`; `CHILD_FLAG` and the launch flags go after
//! `--`, where libtest reads them as test-name filters that match nothing under `--exact`, so the child sees the
//! same command-line flags a real app's child does and takes the real child path (`run` and its panic hook).
//!
//! Each child plays one step of a script the test writes (sleep, then panic or exit with a code), counting its
//! start in a file, so a test can make the first child panic and the second quit. Only the start (`Command`
//! instead of `uiaccess::start`, which would open a console), the window, the recycle minimum, the marker folder,
//! and the give-up notice differ from production.

use super::*;
use std::{
    cell::RefCell,
    os::windows::{io::IntoRawHandle, process::CommandExt},
    process::{Command, Stdio},
    thread,
};
use windows::Win32::System::Threading::CREATE_NO_WINDOW;

/// The test the child runs: libtest's name for `child_process` below.
const CHILD_TEST: &str = "supervise::process_tests::child_process";
/// Tells the child where its script, start count, and log are; absent, `child_process` does nothing.
const DIR_VAR: &str = "SILL_SUPERVISE_TEST_DIR";
/// One step per line: `<milliseconds to sleep> <panic | exit code>`; line n is the nth child's.
const SCRIPT_FILE: &str = "script.txt";
/// One line per child start: `first`, `recycled`, or `restarted`, from the flags the child saw.
const STARTS_FILE: &str = "starts.txt";
/// The child's own log (`run`'s `log`, which the panic hook writes to).
const CHILD_LOG_FILE: &str = "child.log";
/// The app name the tests supervise.
const APP: &str = "Test";
/// The message the scripted panic carries.
const PANIC_TEXT: &str = "scripted panic";
/// The worker thread the scripted panic happens on, to show a panic off the main thread ends the process too.
const PANIC_THREAD: &str = "scripted-worker";

thread_local! {
    /// The supervisor's log lines for the test running on this thread (the loop runs on the caller's thread).
    static LINES: RefCell<Vec<String>> = const { RefCell::new(Vec::new()) };
    /// The give-up notices (title, text) shown instead of a message box.
    static NOTICES: RefCell<Vec<(String, String)>> = const { RefCell::new(Vec::new()) };
    /// How often `on_stop` ran.
    static STOPS: Cell<usize> = const { Cell::new(0) };
}

fn record_line(line: &str) {
    LINES.with_borrow_mut(|lines| lines.push(line.to_owned()));
}

fn record_notice(title: &str, text: &str) {
    NOTICES.with_borrow_mut(|notices| notices.push((title.to_owned(), text.to_owned())));
}

/// One child's part.
enum Step {
    Exit(i32),
    Panic,
}

/// A step after `ms` milliseconds of running.
fn after(ms: u64, step: Step) -> String {
    match step {
        Step::Exit(code) => format!("{ms} {code}"),
        Step::Panic => format!("{ms} panic"),
    }
}

fn now(step: Step) -> String {
    after(0, step)
}

/// What a supervised run left behind.
struct Outcome {
    /// `Some(code)` for `Role::Supervisor(code)`, `None` for `Role::Child`.
    code: Option<i32>,
    lines: Vec<String>,
    notices: Vec<(String, String)>,
    stops: usize,
    /// Each child start, in order, as `STARTS_FILE` records it.
    starts: Vec<String>,
    child_log: String,
    dir: tempfile::TempDir,
}

impl Outcome {
    fn restarts(&self) -> Vec<&String> {
        self.lines
            .iter()
            .filter(|l| l.contains("restarting"))
            .collect()
    }
}

/// Runs the real supervisor loop over `script`, one step per child, and returns what happened. A child started
/// past the script's end exits `NO_RESTART_EXIT_CODE`, so a supervisor that wrongly keeps going still stops.
fn supervise_script(script: &[String], window: Duration, recycle_min_run: Duration) -> Outcome {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join(SCRIPT_FILE), script.join("\n")).unwrap();
    fs::write(dir.path().join(MARKER_FILE), "left by an earlier give-up").unwrap();
    let exe = env::current_exe().unwrap();
    let start = |launch: Launch| -> Result<HANDLE, String> {
        let base = ["--exact", CHILD_TEST, "--ignored", "--"].map(OsString::from);
        let child = Command::new(&exe)
            .args(child_args(base, launch))
            .env(DIR_VAR, dir.path())
            .creation_flags(CREATE_NO_WINDOW.0)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|error| error.to_string())?;
        Ok(HANDLE(child.into_raw_handle()))
    };
    LINES.with_borrow_mut(Vec::clear);
    NOTICES.with_borrow_mut(Vec::clear);
    STOPS.set(0);
    let role = supervise(&Setup {
        app: APP,
        log: record_line,
        dir: dir.path().to_path_buf(),
        window,
        recycle_min_run,
        start: &start,
        notify: record_notice,
        on_stop: || STOPS.set(STOPS.get() + 1),
    });
    let read = |name| fs::read_to_string(dir.path().join(name)).unwrap_or_default();
    Outcome {
        code: match role {
            Role::Supervisor(code) => Some(code),
            Role::Child => None,
        },
        lines: LINES.take(),
        notices: NOTICES.take(),
        stops: STOPS.take(),
        starts: read(STARTS_FILE).lines().map(str::to_owned).collect(),
        child_log: read(CHILD_LOG_FILE),
        dir,
    }
}

/// The child's `log`: appends to `CHILD_LOG_FILE` in the test's folder.
fn child_log(line: &str) {
    if let Some(dir) = env::var_os(DIR_VAR) {
        append(&PathBuf::from(dir).join(CHILD_LOG_FILE), line);
    }
}

fn append(path: &std::path::Path, line: &str) {
    use std::io::Write as _;
    let mut file = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .unwrap();
    writeln!(file, "{line}").unwrap();
}

/// The child process the tests start. Run on its own it does nothing (no `DIR_VAR`).
#[test]
#[ignore = "the child process the supervisor tests start; does nothing on its own"]
fn child_process() {
    let Some(dir) = env::var_os(DIR_VAR).map(PathBuf::from) else {
        return;
    };
    // CHILD_FLAG is on this command line, so this is the real child path: it installs the panic hook.
    assert!(matches!(run(APP, child_log), Role::Child));
    let starts = fs::read_to_string(dir.join(STARTS_FILE)).unwrap_or_default();
    let index = starts.lines().count();
    append(
        &dir.join(STARTS_FILE),
        match (recycled(), restarted()) {
            (true, _) => "recycled",
            (false, true) => "restarted",
            (false, false) => "first",
        },
    );
    let script = fs::read_to_string(dir.join(SCRIPT_FILE)).unwrap();
    let Some((ms, action)) = script.lines().nth(index).and_then(|l| l.split_once(' ')) else {
        std::process::exit(NO_RESTART_EXIT_CODE);
    };
    thread::sleep(Duration::from_millis(ms.parse().unwrap()));
    if action == "panic" {
        let worker = thread::Builder::new()
            .name(PANIC_THREAD.into())
            .spawn(|| panic!("{PANIC_TEXT}"))
            .unwrap();
        // The hook ends the process before the join returns; reaching the line below means it didn't.
        let _ = worker.join();
        std::process::exit(0);
    }
    std::process::exit(action.parse().unwrap());
}

#[test]
fn a_panic_on_a_worker_thread_exits_101_and_restarts() {
    let out = supervise_script(
        &[now(Step::Panic), now(Step::Exit(0))],
        RESTART_WINDOW,
        RECYCLE_MIN_RUN,
    );
    assert_eq!(out.code, Some(0), "{:?}", out.lines);
    assert_eq!(out.starts, ["first", "restarted"]);
    assert_eq!(out.lines.len(), 1, "{:?}", out.lines);
    assert!(
        out.lines[0].contains("exited with 0x00000065"),
        "{}",
        out.lines[0]
    );
    assert!(
        out.lines[0].contains("restarting (1 of 3"),
        "{}",
        out.lines[0]
    );
    assert!(
        out.child_log
            .contains(&format!("panic on thread {PANIC_THREAD}: "))
            && out.child_log.contains(PANIC_TEXT),
        "{}",
        out.child_log
    );
    assert!(out.notices.is_empty());
    // A normal start cleared the earlier give-up's note.
    assert!(!out.dir.path().join(MARKER_FILE).exists());
}

#[test]
fn the_fourth_crash_inside_the_window_gives_up() {
    const ACCESS_VIOLATION: i32 = 0xC000_0005_u32 as i32;
    let out = supervise_script(
        &[
            now(Step::Exit(GENERIC_FAILURE)),
            now(Step::Exit(ACCESS_VIOLATION)),
            now(Step::Panic),
            now(Step::Exit(GENERIC_FAILURE)),
            // Never reached: the supervisor stops after the fourth crash.
            now(Step::Exit(0)),
        ],
        RESTART_WINDOW,
        RECYCLE_MIN_RUN,
    );
    assert_eq!(out.code, Some(GENERIC_FAILURE), "{:?}", out.lines);
    assert_eq!(out.starts.len(), RESTART_LIMIT + 1);
    let restarts = out.restarts();
    assert_eq!(restarts.len(), RESTART_LIMIT, "{:?}", out.lines);
    for (n, line) in restarts.iter().enumerate() {
        assert!(
            line.contains(&format!("({} of 3 in the last 10 minutes)", n + 1)),
            "{line}"
        );
    }
    assert!(
        out.lines.last().unwrap().ends_with("giving up"),
        "{:?}",
        out.lines
    );
    let [(title, text)] = &out.notices[..] else {
        panic!("one notice expected: {:?}", out.notices)
    };
    assert_eq!(title, APP);
    assert_eq!(out.stops, 1);
    assert!(text.contains("crashing 4 times in 10 minutes"), "{text}");
    let marker = fs::read_to_string(out.dir.path().join(MARKER_FILE)).unwrap();
    assert!(
        marker.starts_with("Test stopped restarting after 4 crashes in 10 minutes."),
        "{marker}"
    );
    assert!(
        marker.contains("Last exit codes: 0xC0000005 0x00000065 0x00000001\r\n"),
        "{marker}"
    );
}

#[test]
fn crashes_older_than_the_window_stop_counting() {
    // Generous next to a child's start (tens of ms), so the first three crashes land inside one window.
    const WINDOW: Duration = Duration::from_secs(4);
    const PAST_WINDOW_MS: u64 = 4_500;
    let out = supervise_script(
        &[
            now(Step::Exit(GENERIC_FAILURE)),
            now(Step::Exit(GENERIC_FAILURE)),
            now(Step::Exit(GENERIC_FAILURE)),
            // Inside the window this fourth crash would give up; past it, the three before no longer count.
            after(PAST_WINDOW_MS, Step::Exit(GENERIC_FAILURE)),
            now(Step::Exit(0)),
        ],
        WINDOW,
        RECYCLE_MIN_RUN,
    );
    assert_eq!(out.code, Some(0), "{:?}", out.lines);
    assert_eq!(out.starts.len(), 5);
    assert!(out.notices.is_empty());
    let restarts = out.restarts();
    assert_eq!(restarts.len(), 4, "{:?}", out.lines);
    assert!(restarts[2].contains("(3 of 3"), "{}", restarts[2]);
    assert!(restarts[3].contains("(1 of 3"), "{}", restarts[3]);
}

#[test]
fn quit_from_the_restarted_child_ends_the_supervisor() {
    // `<app> quit` during a restart's gap waits for the new child's host window (`single::OWN_COPY_START_GRACE`)
    // and closes it; the supervisor sees that child exit 0 and must not start another.
    let out = supervise_script(
        &[
            now(Step::Exit(GENERIC_FAILURE)),
            now(Step::Exit(0)),
            now(Step::Exit(GENERIC_FAILURE)),
        ],
        RESTART_WINDOW,
        RECYCLE_MIN_RUN,
    );
    assert_eq!(out.code, Some(0), "{:?}", out.lines);
    assert_eq!(out.starts.len(), 2);
    assert_eq!(out.restarts().len(), 1);
    // The child may have ended before it got to undo what the crashed one left.
    assert_eq!(out.stops, 1);
}

#[test]
fn a_startup_failure_after_a_restart_ends_the_supervisor() {
    let out = supervise_script(
        &[now(Step::Panic), now(Step::Exit(NO_RESTART_EXIT_CODE))],
        RESTART_WINDOW,
        RECYCLE_MIN_RUN,
    );
    assert_eq!(out.code, Some(NO_RESTART_EXIT_CODE), "{:?}", out.lines);
    assert_eq!(out.starts.len(), 2);
}

#[test]
fn a_recycle_relaunches_with_the_flag_and_spends_no_budget() {
    // No minimum, so the recycle is never too soon, however slowly the machine runs the child.
    let out = supervise_script(
        &[now(Step::Exit(RECYCLE_EXIT_CODE)), now(Step::Exit(0))],
        RESTART_WINDOW,
        Duration::ZERO,
    );
    assert_eq!(out.code, Some(0), "{:?}", out.lines);
    assert_eq!(out.starts, ["first", "recycled"]);
    assert!(out.lines.is_empty(), "{:?}", out.lines);
    assert!(
        out.child_log.contains("recycle: started after recycle"),
        "{}",
        out.child_log
    );
}

#[test]
fn a_recycle_before_the_minimum_run_counts_as_a_crash() {
    // A minimum no child here reaches, however slowly the machine runs it.
    const NEVER_REACHED: Duration = Duration::from_secs(60 * 60);
    let out = supervise_script(
        &[now(Step::Exit(RECYCLE_EXIT_CODE)), now(Step::Exit(0))],
        RESTART_WINDOW,
        NEVER_REACHED,
    );
    assert_eq!(out.code, Some(0), "{:?}", out.lines);
    assert_eq!(out.starts, ["first", "restarted"]);
    assert_eq!(out.lines.len(), 1, "{:?}", out.lines);
    assert!(
        out.lines[0].contains("exited with 0x53590003"),
        "{}",
        out.lines[0]
    );
    assert!(
        out.lines[0].contains("restarting (1 of 3"),
        "{}",
        out.lines[0]
    );
}
