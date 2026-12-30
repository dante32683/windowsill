//! The index and its pipe, run until told to stop: the same code as a service and in `console` mode
//! (plan.md stage 3, "Service lifecycle"). The pipe comes first, so clients get "building" instead of "no
//! service" while the first build or load runs on its own thread.
use crate::{
    log, scm,
    stop::{Deadline, Stop},
};
use anyhow::{Context, Result};
use scout_index::{
    follow::{Live, SavePolicy},
    os,
    reader::Cancelled,
    serve::{Limits, Server, live::LiveSource},
    settings::{self, Origin},
};
use std::{
    sync::mpsc,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

/// The one volume stage 3 indexes. Other volumes are stage 5.
pub const VOLUME: char = 'C';
/// While the server stops, how often the follower's blocking call is cancelled again: a cancel can land
/// before the follower blocks, so one isn't enough. Runs only during a stop.
const CANCEL_AGAIN: Duration = Duration::from_millis(50);
/// After a failed first build, the wait before the next try, doubling up to `MAX_START_RETRY`: a volume that
/// can't be read now (busy, dismounted) usually can be soon, and a hopeless one costs one try in five minutes.
const FIRST_START_RETRY: Duration = Duration::from_secs(10);
const MAX_START_RETRY: Duration = Duration::from_secs(300);
/// The longest a stop may take before the host exits the process anyway. A normal stop takes at most about
/// 2.2 s (`scm::STOP_WAIT_HINT`), but a search waiting on the store's read lock or a query slot, or a stalled
/// volume call (`LiveSource`'s journal query), doesn't see the stop. Exiting is safe: index.json is written
/// whole (`settings.rs`, through `os::replace_file`), and a save cut short leaves a generation the next start
/// rejects by its checksum, falling back to the older one it keeps until a newer is flushed (`follow/save.rs`,
/// `Saver::load`). With `LATE_REPORT_WAIT` it stays below the wait hint, so Windows never decides the stop hung
/// first.
pub const STOP_DEADLINE: Duration = Duration::from_secs(8);
/// How long a stop cut off at `STOP_DEADLINE` waits for its report to the SCM and its log line before exiting
/// anyway. Both normally take microseconds, but neither `SetServiceStatus` nor a log write stalled on the disk
/// can be cancelled, and the exit must happen whatever they do.
const LATE_REPORT_WAIT: Duration = Duration::from_secs(1);
const _: () = assert!(
    STOP_DEADLINE.as_millis() + LATE_REPORT_WAIT.as_millis() < scm::STOP_WAIT_HINT.as_millis()
);
/// The exit code of a stop cut off at `STOP_DEADLINE` (`console` mode shows it; the service reports a clean
/// stop to the SCM first, so its restart policy doesn't apply).
const EXIT_LATE_STOP: i32 = 1;

/// Optional test hooks for `console` mode.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Hooks {
    /// Inject a journal wrap this long after the index is up, to force a rebuild (`inject` feature only).
    pub rebuild_after: Option<Duration>,
}

/// Serve `pipe` until `stop` is set, asleep on it meanwhile: an idle host wakes for nothing but a stop. `running` is called once the pipe exists (the service reports
/// `SERVICE_RUNNING` then). As the `service` (SYSTEM, no console) the settings folder is only validated, and
/// the log moves from the exe's folder to `service.log` in it once that passes; in `console` mode (an elevated
/// administrator's run) the folder is prepared as the installer would, and the log is stderr. Fails only when
/// the pipe or the settings folder can't be set up; a volume that can't be indexed is reported to clients as
/// unavailable and tried again.
pub fn run(
    pipe: &str,
    stop: Arc<Stop>,
    hooks: Hooks,
    service: bool,
    running: impl FnOnce(),
) -> Result<()> {
    let folder = settings::settings_folder().context("finding %ProgramData%\\Scout")?;
    if service {
        // A failure here propagates before the folder is a log sink or anything is written to it.
        os::check_admin_only_folder(&folder)?;
        log::to_file(&folder);
    } else {
        os::prepare_admin_only_folder(&folder)?;
    }
    let (index_settings, origin) =
        settings::load_or_default().context("reading %ProgramData%\\Scout\\index.json")?;
    match origin {
        Origin::Existing => {}
        other => log!("settings: {other:?}; no folders excluded until index.json is written"),
    }
    let source = Arc::new(LiveSource::new(VOLUME));
    let server = Server::start(pipe, source.clone(), Limits::default(), log::line)
        .context("creating the pipe")?;
    running();
    log!("serving {VOLUME}: on {pipe}");
    let starter = {
        let (source, stop) = (source.clone(), stop.clone());
        let excludes = index_settings.excludes();
        std::thread::Builder::new()
            .name("scout-index start".into())
            .spawn(move || {
                let mut retry = FIRST_START_RETRY;
                while !stop.is_set() {
                    let started = Instant::now();
                    let live = SavePolicy::for_volume(VOLUME).and_then(|policy| {
                        Live::start_with_stop(VOLUME, excludes.clone(), Some(policy), stop.flag())
                    });
                    match live {
                        Ok(live) => {
                            let status = live.status();
                            match (&status.loaded, &status.load_rejected) {
                                (Some(loaded), _) => log!(
                                    "loaded the saved index in {:?} ({} bytes)",
                                    loaded.took,
                                    loaded.bytes
                                ),
                                (None, rejected) => log!(
                                    "built from $MFT in {:?}{}",
                                    started.elapsed(),
                                    rejected
                                        .as_ref()
                                        .map(|r| format!(" (saved index not used: {r})"))
                                        .unwrap_or_default()
                                ),
                            }
                            if let Some(problems) = status
                                .last_build
                                .as_ref()
                                .and_then(|build| build.problems())
                            {
                                log!("build: {problems}");
                            }
                            source.run(live);
                            run_hooks(&source, hooks, &stop);
                            return;
                        }
                        Err(e) if e.is::<Cancelled>() => {
                            log!("stopped during the first build");
                            return;
                        }
                        Err(e) => {
                            log!("can't index {VOLUME}: {e:#}; trying again in {retry:?}");
                            source.fail(format!("{e:#}"));
                        }
                    }
                    stop.wait_for(retry);
                    retry = (retry * 2).min(MAX_START_RETRY);
                }
            })
            .context("starting the index thread")?
    };
    stop.wait();
    let stopping = Instant::now();
    // Armed before anything that can block, this log line included.
    let report = service.then_some(scm::report_stopped as Report);
    let _deadline = Deadline::start(STOP_DEADLINE, move || {
        late_stop(report, |code| std::process::exit(code))
    })
    .context("starting the stop deadline")?;
    log!("stopping");
    // The flag is already set, so a build in progress ends within a chunk. Then no new connections, pipe I/O
    // cancelled (a query in progress finishes), the first build's thread, and the follower. The follower's
    // blocking calls are cancelled while the server stops, not after: a search waiting for the store behind
    // the follower's disk read under the write lock would hold `server.stop` up, and `live.stop` (which
    // cancels too) would never be reached (review, index stage 3).
    let server_stopped = AtomicBool::new(false);
    std::thread::scope(|scope| {
        scope.spawn(|| {
            while !server_stopped.load(Ordering::SeqCst) {
                source.with_live(|live| live.cancel_io());
                std::thread::sleep(CANCEL_AGAIN);
            }
        });
        server.stop();
        server_stopped.store(true, Ordering::SeqCst);
    });
    let _ = starter.join();
    if let Some(live) = source.take() {
        live.stop();
    }
    log!("stopped in {:?}", stopping.elapsed());
    Ok(())
}

/// Tells the SCM the service stopped (`scm::report_stopped`).
type Report = fn() -> windows::core::Result<()>;

/// A stop that overran `STOP_DEADLINE`: on a helper thread, `report` (the service only) and then a log line saying
/// so and whether the SCM took the report; then `exit`, after at most `LATE_REPORT_WAIT` whatever the helper is
/// stuck on. The log line is skipped rather than waited for when another thread holds the log, since a write
/// stalled on the disk may be what's holding the stop up.
fn late_stop(report: Option<Report>, exit: impl FnOnce(i32)) {
    let message =
        format!("the stop took over {STOP_DEADLINE:?}; exiting now (saves are crash-safe)");
    let (done, finished) = mpsc::channel();
    let helper_message = message.clone();
    let helper = std::thread::Builder::new()
        .name("scout-index late stop".into())
        .spawn(move || {
            let outcome = match report.map(|report| report()) {
                None | Some(Ok(())) => String::new(),
                // The SCM still shows STOP_PENDING, so it will count the exit as a failure and may restart the
                // service; nothing more can be done from here.
                Some(Err(e)) => format!(
                    "; telling the service manager it stopped failed ({e}), so it may restart the service"
                ),
            };
            log::try_line(&format!("{helper_message}{outcome}"));
            let _ = done.send(());
        });
    match helper {
        // A timeout means the report or the log write is stuck: exit without them.
        Ok(_) => {
            let _ = finished.recv_timeout(LATE_REPORT_WAIT);
        }
        Err(e) => {
            log::try_line(&format!(
                "{message}; the service manager wasn't told (no thread: {e})"
            ));
        }
    }
    exit(EXIT_LATE_STOP);
}

#[cfg(feature = "inject")]
fn run_hooks(source: &LiveSource, hooks: Hooks, stop: &Stop) {
    let Some(after) = hooks.rebuild_after else {
        return;
    };
    if stop.wait_for(after) {
        return;
    }
    log!("injecting a journal wrap to force a rebuild");
    source.with_live(|live| live.inject(scout_index::follow::Inject::Wrap));
}

#[cfg(not(feature = "inject"))]
fn run_hooks(_source: &LiveSource, _hooks: Hooks, _stop: &Stop) {}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::UNHURRIED;

    /// A stop deadline fires and exits while another thread holds the log (a write stalled on the disk) and the
    /// SCM report never returns.
    #[test]
    fn a_late_stop_exits_with_the_log_held_and_the_report_stuck() {
        const AFTER: Duration = Duration::from_millis(50);
        let _held = log::hold_for_test();
        let (exited, code) = mpsc::channel();
        let started = Instant::now();
        let stuck: Report = || loop {
            std::thread::park();
        };
        let _deadline = Deadline::start(AFTER, move || {
            late_stop(Some(stuck), |code| exited.send(code).unwrap())
        })
        .unwrap();
        let code = code
            .recv_timeout(AFTER + LATE_REPORT_WAIT + UNHURRIED)
            .expect("the late stop never exited");
        assert_eq!(code, EXIT_LATE_STOP);
        assert!(started.elapsed() >= AFTER + LATE_REPORT_WAIT);
    }

    /// A refused report is still followed by the exit, at once rather than after the wait.
    #[test]
    fn a_refused_report_still_exits() {
        let (exited, code) = mpsc::channel();
        let started = Instant::now();
        let refused: Report = || {
            Err(windows::core::Error::from_hresult(
                windows::Win32::Foundation::ERROR_ACCESS_DENIED.to_hresult(),
            ))
        };
        late_stop(Some(refused), |code| exited.send(code).unwrap());
        assert_eq!(code.try_recv(), Ok(EXIT_LATE_STOP));
        assert!(started.elapsed() < LATE_REPORT_WAIT + UNHURRIED);
    }
}
