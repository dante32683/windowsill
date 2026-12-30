//! Crash restart for the resident apps. An app's `main` calls `run` first on its resident path: the process
//! becomes a supervisor that launches its own exe again as the real app (the child, marked with `CHILD_FLAG`),
//! waits for it, and relaunches it after a crash.
//!
//! Exit code 0 is a clean quit (tray Quit, `<app> quit`, a second copy finding the first): the supervisor exits 0
//! too. `NO_RESTART_EXIT_CODE` is a startup failure the app already told the user about. Any other code is a
//! crash (a panic exits 101, an abort 0xC0000409, an access violation 0xC0000005, `taskkill /F` 1). After
//! `RESTART_LIMIT` restarts inside `RESTART_WINDOW`, the next crash makes the supervisor stop: it writes
//! `stopped-after-crashes.txt` beside the app's log and shows one message box.
//!
//! `RECYCLE_EXIT_CODE` is a quiet restart the app asked for (`sill::recycle`: idle after GPU use, to give back
//! the driver's memory). After at least `RECYCLE_MIN_RUN` it is relaunched at once with `RECYCLED_FLAG`, spending
//! none of the restart budget; sooner, it counts as a crash, so a recycle loop meets the same limit.
//!
//! The supervisor holds the app's single-instance claim (every app but Banners takes it before `run`), so a second
//! start during a restart's gap finds the app running instead of starting another copy. It lets go of the claim when
//! it gives up, so the app can be started again while the message is still open.
//!
//! Why the app supervises itself instead of Task Scheduler's restart settings or `RegisterApplicationRestart`:
//! `docs/decisions.md`, crash restart.
//!
//! The child starts through `uiaccess::start` (`ShellExecuteExW`), not `Command`: in an installed app the
//! supervisor is the uiAccess resident copy, and `CreateProcess` refuses to start that exe (error 740). One path
//! for dev and installed builds.
//!
//! `run` hands the loop a `Setup` holding the real constants, start, notice, and folder; the process tests
//! (`supervise/process_tests.rs`) hand it a short window, a windowless start of the test executable as the child,
//! and a temporary folder, so the same loop runs against real crashing processes without a desktop.

use std::{
    cell::Cell,
    env,
    ffi::OsString,
    fmt::Write as _,
    fs,
    path::PathBuf,
    sync::{
        OnceLock,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};
use windows::Win32::{
    Foundation::{CloseHandle, HANDLE, WAIT_OBJECT_0},
    System::{
        JobObjects::{
            AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
            JOB_OBJECT_LIMIT_SILENT_BREAKAWAY_OK, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
            JobObjectExtendedLimitInformation, SetInformationJobObject,
        },
        SystemInformation::GetLocalTime,
        Threading::{
            GetExitCodeProcess, INFINITE, SetProcessShutdownParameters, TerminateProcess,
            WaitForSingleObject,
        },
    },
    UI::WindowsAndMessaging::{GetSystemMetrics, SM_SHUTTINGDOWN},
};

/// Added to the child's command line so it knows it is the real app. A flag rather than an environment variable:
/// programs the app starts would inherit a variable and wrongly skip their own supervisor.
pub const CHILD_FLAG: &str = "--supervised";
/// Restarts allowed inside `RESTART_WINDOW` (decided 2026-11-13); the next crash stops the app.
pub const RESTART_LIMIT: usize = 3;
/// The span the restart limit counts over (decided 2026-11-13).
pub const RESTART_WINDOW: Duration = Duration::from_secs(10 * 60);
/// `RESTART_WINDOW` in the words the log line, the marker file, and the message box use.
const RESTART_WINDOW_MINUTES: u64 = RESTART_WINDOW.as_secs() / 60;
/// Rust's own exit code after a panic. The panic hook uses it so a panic on any thread restarts the app.
pub const PANIC_EXIT_CODE: i32 = 101;
/// A child that couldn't start and already told the user exits with this (Scout's existing startup-failure code);
/// restarting would only repeat the same failure and its message.
pub const NO_RESTART_EXIT_CODE: i32 = 2;
/// Starts the supervisor's lines in an app's log, so they stand apart from the app's own.
pub const LOG_TAG: &str = "supervisor:";
/// A clean exit that asks for an immediate relaunch (`sill::recycle`). The apps otherwise exit 0, 1, 2, or 101.
/// "SY" (sill) in the high bytes, so no runtime or Windows status produces it by chance; a small code would not do,
/// since the C runtime's `abort()` exits with 3 and a crash must never pass for a recycle.
pub const RECYCLE_EXIT_CODE: i32 = 0x5359_0003;
/// A recycle sooner than this after the child started counts as a crash, which bounds a recycle loop by the
/// restart limit. Shorter than any real recycle, which needs `recycle::QUIET_BEFORE_RECYCLE` of idle after use.
pub const RECYCLE_MIN_RUN: Duration = Duration::from_secs(60);
/// A child's start (`ShellExecuteExW` for a uiAccess exe) that takes longer than this gets a log line. Scout's
/// took 710 s once at sign-in (2026-12-09) with nothing logged, leaving the popup unable to open; a normal start
/// takes well under a second.
const SLOW_START: Duration = Duration::from_secs(5);
/// Added, with `CHILD_FLAG`, to the one spawn after a recycle, so that child can log it and skip startup notices.
pub const RECYCLED_FLAG: &str = "--recycled";
/// Added, with `CHILD_FLAG`, to a child started after a crash, so that child doesn't repeat what the person asked
/// of the first one (Scout's Start menu shortcut opens the popup once, not again after each crash).
pub const RESTARTED_FLAG: &str = "--restarted";
/// Set by `request_recycle`; the app's `main` reads it after its loop returns.
static RECYCLE_REQUESTED: AtomicBool = AtomicBool::new(false);
/// The app's place in the shutdown order, where higher ends first: above the default 0x280 its supervisor keeps, at
/// the bottom of the range applications may use to end early (Microsoft Learn, `SetProcessShutdownParameters`).
const SHUTDOWN_LEVEL: u32 = 0x300;
/// The file the supervisor leaves when it stops restarting; the next normal start deletes it.
const MARKER_FILE: &str = "stopped-after-crashes.txt";
/// Windows always reports an exit code; this stands in if it ever didn't, and is the code `kill` ends a child with.
const GENERIC_FAILURE: i32 = 1;
/// How many of the latest exit codes the marker file lists.
const MARKER_CODES: usize = 3;

/// Why the supervisor starts a child.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Launch {
    First,
    AfterCrash,
    AfterRecycle,
}

/// What `run` decided this process is.
pub enum Role {
    /// The real app: carry on with `main`.
    Child,
    /// The supervisor has finished; exit the process with this code and run nothing else.
    Supervisor(i32),
}

/// What to do after a crash.
#[derive(Debug, PartialEq, Eq)]
pub enum Decision {
    Restart,
    GiveUp,
}

/// Records a crash at `now` in `crashes` and decides. Crashes older than `RESTART_WINDOW` no longer count. The
/// crash that makes more than `RESTART_LIMIT` inside the window gives up.
pub fn decide(crashes: &mut Vec<(Instant, i32)>, now: Instant, code: i32) -> Decision {
    decide_within(crashes, now, code, RESTART_WINDOW)
}

/// `decide` over a given window; the process tests shorten it.
fn decide_within(
    crashes: &mut Vec<(Instant, i32)>,
    now: Instant,
    code: i32,
    window: Duration,
) -> Decision {
    crashes.push((now, code));
    crashes.retain(|(at, _)| now.saturating_duration_since(*at) < window);
    if crashes.len() > RESTART_LIMIT {
        Decision::GiveUp
    } else {
        Decision::Restart
    }
}

/// Whether this process is a supervisor's child. False in the unsupervised fallback, so that never recycles. The
/// arguments never change, so they are read once (`recycle` asks on every idle turn).
pub fn supervised() -> bool {
    static SUPERVISED: OnceLock<bool> = OnceLock::new();
    *SUPERVISED.get_or_init(|| env::args_os().any(|arg| arg == CHILD_FLAG))
}

/// Whether this child was started right after a recycle of the one before it.
pub fn recycled() -> bool {
    supervised() && env::args_os().any(|arg| arg == RECYCLED_FLAG)
}

/// Whether this child replaces an earlier one, after a crash or a recycle: nobody just asked for this start.
pub fn restarted() -> bool {
    recycled() || (supervised() && env::args_os().any(|arg| arg == RESTARTED_FLAG))
}

/// Asks for a quiet restart: after the app's loop returns, `main` exits with `RECYCLE_EXIT_CODE`.
pub fn request_recycle() {
    RECYCLE_REQUESTED.store(true, Ordering::Relaxed);
}

pub fn recycle_requested() -> bool {
    RECYCLE_REQUESTED.load(Ordering::Relaxed)
}

/// Whether an exit is a recycle to relaunch at once, rather than a crash (`min_run` is `RECYCLE_MIN_RUN` outside
/// the process tests).
fn is_recycle(code: i32, ran: Duration, min_run: Duration) -> bool {
    code == RECYCLE_EXIT_CODE && ran >= min_run
}

/// Everything the supervisor loop takes from outside. `run` fills it with the real values; the process tests
/// shorten the spans and start the test executable instead.
struct Setup<'a> {
    app: &'a str,
    log: fn(&str),
    /// Where the give-up marker goes: `app_dir(app)`.
    dir: PathBuf,
    /// `RESTART_WINDOW`.
    window: Duration,
    /// `RECYCLE_MIN_RUN`.
    recycle_min_run: Duration,
    /// Starts one child, given why, and returns its process handle for the loop to own.
    start: &'a dyn Fn(Launch) -> Result<HANDLE, String>,
    /// Shows the give-up message (title, text): `message_box`.
    notify: fn(&str, &str),
    /// Runs once when the app is gone without a clean quit and won't be restarted (`run_with`).
    on_stop: fn(),
}

/// Call first on an app's resident path. In the child (`CHILD_FLAG` present) it installs the panic hook and
/// returns `Child`. Otherwise it supervises until the app quits or is given up on. If the child can't be started,
/// it returns `Child` so the app still runs, just without restarts.
pub fn run(app: &str, log: fn(&str)) -> Role {
    run_with(app, log, || {})
}

/// `run` for an app that changes Windows while it runs: `on_stop` undoes that in the supervisor when the app died
/// and won't be restarted (given up on after crashes, or ended by the sign-out), since the app can't any more. It
/// runs before the give-up message, which waits for the user. A clean quit doesn't call it.
pub fn run_with(app: &str, log: fn(&str), on_stop: fn()) -> Role {
    if supervised() {
        install_panic_hook(log);
        end_session_before_supervisor(log);
        if recycled() {
            log("recycle: started after recycle");
        }
        return Role::Child;
    }
    supervise(&Setup {
        app,
        log,
        dir: app_dir(app),
        window: RESTART_WINDOW,
        recycle_min_run: RECYCLE_MIN_RUN,
        start: &start_self,
        notify: message_box,
        on_stop,
    })
}

/// Asks Windows to end this process before the supervisor at a sign-out or shutdown. Both otherwise sit at the same
/// level, in an undefined order, and the job would end the app before its `WM_ENDSESSION` if the supervisor went
/// first.
fn end_session_before_supervisor(log: fn(&str)) {
    // SAFETY: sets only this process's own shutdown order.
    if let Err(error) = unsafe { SetProcessShutdownParameters(SHUTDOWN_LEVEL, 0) } {
        log(&format!("couldn't set the shutdown order: {error}"));
    }
}

/// The supervisor loop: start the child, wait, and restart, recycle, or stop by its exit code.
fn supervise(setup: &Setup) -> Role {
    let Setup { app, log, .. } = *setup;
    // A normal start clears the note from an earlier give-up.
    let _ = fs::remove_file(setup.dir.join(MARKER_FILE));
    let Some(job) = Job::new() else {
        log(&format!(
            "{LOG_TAG} couldn't create the job object; running without restarts"
        ));
        return Role::Child;
    };
    let mut crashes = Vec::new();
    let mut launch = Launch::First;
    loop {
        let started = Instant::now();
        let child = match spawn_child(&job, setup.start, launch) {
            Ok(child) => child,
            Err(error) => {
                log(&format!(
                    "{LOG_TAG} couldn't start the app ({error}); running without restarts"
                ));
                return Role::Child;
            }
        };
        if let Some(line) = slow_start_line(app, started.elapsed()) {
            log(&line);
        }
        let code = match child.wait() {
            Ok(code) => code,
            Err(error) => {
                log(&format!("{LOG_TAG} couldn't wait for the app: {error}"));
                return Role::Supervisor(1);
            }
        };
        if code == 0 || code == NO_RESTART_EXIT_CODE {
            // A child that ends on its own undoes its changes as it quits, but one started after a crash may have
            // ended before it got that far. Not without a crash: a second start's child ends at once, with 0, while
            // the running app's changes stand.
            if !crashes.is_empty() {
                (setup.on_stop)();
            }
            return Role::Supervisor(code);
        }
        if is_recycle(code, started.elapsed(), setup.recycle_min_run) && !shutting_down() {
            // The child logged its own "recycle:" lines; the budget and the supervisor's log stay untouched.
            launch = Launch::AfterRecycle;
            continue;
        }
        launch = Launch::AfterCrash;
        let ran = started.elapsed().as_secs();
        if shutting_down() {
            log(&format!(
                "{LOG_TAG} {app} exited with {} after {ran} s during shutdown; not restarting",
                hex(code)
            ));
            (setup.on_stop)();
            return Role::Supervisor(code);
        }
        if decide_within(&mut crashes, Instant::now(), code, setup.window) == Decision::GiveUp {
            log(&format!(
                "{LOG_TAG} {app} exited with {} after {ran} s; giving up",
                hex(code)
            ));
            (setup.on_stop)();
            crate::single::release();
            give_up(setup, &crashes);
            return Role::Supervisor(code);
        }
        log(&format!(
            "{LOG_TAG} {app} exited with {} after {ran} s; restarting ({} of {RESTART_LIMIT} in the last {RESTART_WINDOW_MINUTES} minutes)",
            hex(code),
            crashes.len()
        ));
    }
}

/// The log line for a child whose start took `took`, or None when that's ordinary.
fn slow_start_line(app: &str, took: Duration) -> Option<String> {
    (took > SLOW_START).then(|| format!("{LOG_TAG} starting {app} took {} s", took.as_secs()))
}

fn hex(code: i32) -> String {
    format!("{:#010X}", code as u32)
}

/// The child's command line: `base` (this process's own arguments, in production) with `CHILD_FLAG` and, for a
/// replacement, `RECYCLED_FLAG` or `RESTARTED_FLAG`.
fn child_args(base: impl IntoIterator<Item = OsString>, launch: Launch) -> Vec<OsString> {
    let mut args: Vec<OsString> = base.into_iter().collect();
    args.push(CHILD_FLAG.into());
    match launch {
        Launch::First => {}
        Launch::AfterCrash => args.push(RESTARTED_FLAG.into()),
        Launch::AfterRecycle => args.push(RECYCLED_FLAG.into()),
    }
    args
}

/// `Setup::start` in production: this exe again, through `uiaccess::start`.
fn start_self(launch: Launch) -> Result<HANDLE, String> {
    let exe = env::current_exe().map_err(|error| error.to_string())?;
    crate::uiaccess::start(&exe, &child_args(env::args_os().skip(1), launch))
}

fn spawn_child(
    job: &Job,
    start: &dyn Fn(Launch) -> Result<HANDLE, String>,
    launch: Launch,
) -> std::io::Result<Process> {
    let child = start(launch).map(Process).map_err(std::io::Error::other)?;
    // The child runs a moment before it joins the job; it starts no processes of its own that early.
    if let Err(error) = job.add(&child) {
        // Without the job, killing the supervisor would leave the child running; end it and run unsupervised.
        child.kill();
        return Err(std::io::Error::other(error));
    }
    Ok(child)
}

/// A started child's process handle, closed on drop.
struct Process(HANDLE);

impl Process {
    /// Waits for the process to end and returns its exit code.
    fn wait(&self) -> windows::core::Result<i32> {
        // SAFETY: the handle is owned here and valid until drop; the code is a u32 the call fills.
        unsafe {
            if WaitForSingleObject(self.0, INFINITE) != WAIT_OBJECT_0 {
                return Err(windows::core::Error::from_thread());
            }
            let mut code = GENERIC_FAILURE as u32;
            GetExitCodeProcess(self.0, &mut code)?;
            // Exit codes are u32 on Windows; an NTSTATUS such as 0xC0000005 reads back as a negative i32.
            Ok(code as i32)
        }
    }

    fn kill(&self) {
        // SAFETY: the handle is owned here. A child already gone makes this fail harmlessly.
        unsafe {
            let _ = TerminateProcess(self.0, GENERIC_FAILURE as u32);
        }
    }
}

impl Drop for Process {
    fn drop(&mut self) {
        // SAFETY: the handle is owned here and closed once.
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}

fn shutting_down() -> bool {
    // SAFETY: GetSystemMetrics only reads a system value.
    unsafe { GetSystemMetrics(SM_SHUTTINGDOWN) != 0 }
}

thread_local! {
    /// Set while `catch_panic` runs its closure on this thread, so the panic hook lets that panic unwind to it.
    static CATCHING: Cell<bool> = const { Cell::new(false) };
}

/// `std::panic::catch_unwind` for code that expects to survive its own panics (a check that may panic on a
/// malformed file). The panic hook runs before any unwinding and would otherwise end the process, so plain
/// `catch_unwind` never gets the panic in a supervised app. The panic is still logged.
pub fn catch_panic<R>(work: impl FnOnce() -> R) -> std::thread::Result<R> {
    let outer = CATCHING.replace(true);
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(work));
    CATCHING.set(outer);
    result
}

/// Makes a panic on any thread end the process with `PANIC_EXIT_CODE` after logging it, so the supervisor
/// restarts the app. Without it a worker thread's panic would kill only that thread and leave the app half
/// working with nothing in the log. A panic inside `catch_panic` is logged and left to unwind.
fn install_panic_hook(log: fn(&str)) {
    std::panic::set_hook(Box::new(move |info| {
        let thread = std::thread::current();
        let caught = CATCHING.get();
        let text = format!(
            "panic on thread {}{}: {info}",
            thread.name().unwrap_or("unnamed"),
            if caught { " (caught)" } else { "" }
        );
        log(&text.replace(['\r', '\n'], " "));
        if !caught {
            std::process::exit(PANIC_EXIT_CODE);
        }
    }));
}

/// `%LOCALAPPDATA%\<App>`, where each app keeps its log.
fn app_dir(app: &str) -> PathBuf {
    env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(env::temp_dir)
        .join(app)
}

fn give_up(setup: &Setup, crashes: &[(Instant, i32)]) {
    let (app, dir) = (setup.app, &setup.dir);
    let log_path = dir.join(format!("{}.log", app.to_lowercase()));
    // SAFETY: GetLocalTime only fills the returned struct.
    let t = unsafe { GetLocalTime() };
    let mut note = format!(
        "{app} stopped restarting after {} crashes in {RESTART_WINDOW_MINUTES} minutes.\r\nTime: {:04}-{:02}-{:02} {:02}:{:02}:{:02}\r\nLast exit codes:",
        RESTART_LIMIT + 1,
        t.wYear,
        t.wMonth,
        t.wDay,
        t.wHour,
        t.wMinute,
        t.wSecond
    );
    for (_, code) in crashes.iter().rev().take(MARKER_CODES).rev() {
        let _ = write!(note, " {}", hex(*code));
    }
    note.push_str("\r\n");
    // Best effort: the message box below carries the same news.
    let _ = fs::create_dir_all(dir);
    let _ = fs::write(dir.join(MARKER_FILE), note);
    let text = format!(
        "{app} stopped after crashing {} times in {RESTART_WINDOW_MINUTES} minutes. The log is in {}.",
        RESTART_LIMIT + 1,
        log_path.display()
    );
    (setup.notify)(app, &text);
}

/// `Setup::notify` in production: one warning box, which blocks until dismissed.
fn message_box(title: &str, text: &str) {
    crate::message::show(title, text, crate::message::Icon::Warning);
}

/// A job object that ends every process in it when the supervisor's handle closes (the supervisor exits or is
/// killed), so the child never outlives it. Programs the child starts leave the job (`SILENT_BREAKAWAY_OK`): a
/// file Scout opens must survive Scout.
struct Job(HANDLE);

impl Job {
    fn new() -> Option<Job> {
        // SAFETY: plain Win32 calls on a handle this struct owns; the info struct outlives its call.
        unsafe {
            let handle = CreateJobObjectW(None, None).ok()?;
            let mut info = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
            info.BasicLimitInformation.LimitFlags =
                JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE | JOB_OBJECT_LIMIT_SILENT_BREAKAWAY_OK;
            let set = SetInformationJobObject(
                handle,
                JobObjectExtendedLimitInformation,
                (&raw const info).cast(),
                size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            );
            if set.is_err() {
                let _ = CloseHandle(handle);
                return None;
            }
            Some(Job(handle))
        }
    }

    fn add(&self, child: &Process) -> windows::core::Result<()> {
        // SAFETY: the child's handle is valid while `child` is borrowed.
        unsafe { AssignProcessToJobObject(self.0, child.0) }
    }
}

impl Drop for Job {
    fn drop(&mut self) {
        // SAFETY: the handle is owned here; closing it is what kills any child still running.
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}

#[cfg(test)]
mod process_tests;

#[cfg(test)]
mod tests {
    use super::*;

    const CRASH: i32 = 1;

    fn at(start: Instant, seconds: u64) -> Instant {
        start + Duration::from_secs(seconds)
    }

    #[test]
    fn the_first_three_crashes_restart_and_the_fourth_gives_up() {
        let start = Instant::now();
        let mut crashes = Vec::new();
        for n in 0..RESTART_LIMIT as u64 {
            assert_eq!(
                decide(&mut crashes, at(start, n * 10), CRASH),
                Decision::Restart
            );
        }
        assert_eq!(decide(&mut crashes, at(start, 60), CRASH), Decision::GiveUp);
    }

    #[test]
    fn crashes_older_than_the_window_do_not_count() {
        let start = Instant::now();
        let mut crashes = Vec::new();
        for n in 0..RESTART_LIMIT as u64 {
            decide(&mut crashes, at(start, n), CRASH);
        }
        // Past the window the three old crashes are forgotten, so this is the first of a new run.
        let later = at(start, RESTART_WINDOW.as_secs() + RESTART_LIMIT as u64);
        assert_eq!(decide(&mut crashes, later, CRASH), Decision::Restart);
        assert_eq!(crashes.len(), 1);
    }

    #[test]
    fn a_crash_exactly_one_window_old_no_longer_counts() {
        let start = Instant::now();
        let mut crashes = Vec::new();
        for _ in 0..RESTART_LIMIT {
            decide(&mut crashes, start, CRASH);
        }
        assert_eq!(
            decide(&mut crashes, start + RESTART_WINDOW, CRASH),
            Decision::Restart
        );
    }

    #[test]
    fn a_slow_trickle_never_gives_up() {
        let start = Instant::now();
        let mut crashes = Vec::new();
        let gap = RESTART_WINDOW.as_secs() / RESTART_LIMIT as u64 + 1;
        for n in 0..20 {
            assert_eq!(
                decide(&mut crashes, at(start, n * gap), CRASH),
                Decision::Restart
            );
        }
    }

    #[test]
    fn a_recycle_relaunches_only_after_the_minimum_run() {
        let recycle = |code, ran| is_recycle(code, ran, RECYCLE_MIN_RUN);
        assert!(recycle(RECYCLE_EXIT_CODE, RECYCLE_MIN_RUN));
        assert!(recycle(
            RECYCLE_EXIT_CODE,
            RECYCLE_MIN_RUN + Duration::from_secs(1)
        ));
        // Sooner, it goes through `decide` like a crash.
        assert!(!recycle(
            RECYCLE_EXIT_CODE,
            RECYCLE_MIN_RUN - Duration::from_millis(1)
        ));
        assert!(!recycle(CRASH, RECYCLE_MIN_RUN));
        assert!(!recycle(PANIC_EXIT_CODE, RECYCLE_MIN_RUN));
    }

    #[test]
    fn the_recycle_code_is_none_of_the_other_codes() {
        // The C runtime's `abort()` exit code.
        const CRT_ABORT: i32 = 3;
        for code in [
            0,
            GENERIC_FAILURE,
            NO_RESTART_EXIT_CODE,
            PANIC_EXIT_CODE,
            CRT_ABORT,
        ] {
            assert_ne!(RECYCLE_EXIT_CODE, code);
        }
    }

    #[test]
    fn catch_panic_returns_the_panic_and_restores_the_flag() {
        assert!(catch_panic(|| panic!("expected in this test")).is_err());
        assert!(!CATCHING.get());
        assert_eq!(catch_panic(|| catch_panic(|| 1).unwrap()).unwrap(), 1);
        assert!(!CATCHING.get());
    }

    #[test]
    fn only_a_slow_start_is_logged() {
        assert_eq!(slow_start_line("Scout", Duration::from_millis(300)), None);
        assert_eq!(slow_start_line("Scout", SLOW_START), None);
        assert_eq!(
            slow_start_line("Scout", Duration::from_secs(710)).as_deref(),
            Some(format!("{LOG_TAG} starting Scout took 710 s").as_str())
        );
    }

    #[test]
    fn exit_codes_print_as_unsigned_hex() {
        assert_eq!(hex(0xC000_0005_u32 as i32), "0xC0000005");
        assert_eq!(hex(1), "0x00000001");
    }
}
