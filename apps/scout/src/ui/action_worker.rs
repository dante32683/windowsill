//! File actions run off the window thread. `exists` and the Explorer launches (`sill::launch::run_with`, and
//! `folder_window`, which waits up to 5 s for the new window) touch the disk and the shell: a sleeping USB disk, a
//! dead mapped drive, or a hung DDE app would freeze the popup if they ran on it. One short thread per action
//! (actions are user-paced, at most one in flight) runs them in its own COM apartment and hands the reply back
//! through a mutex slot and a wake, as the icon loader does. A successful action also records its history pick
//! there, since the pick checks the file again and locks and syncs the history file.
use super::actions::{self, Action, Done};
use super::{host::UiWake, log};
use scout::{history::History, names};
use std::{
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};
use windows::Win32::System::Com::{
    COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE, CoInitializeEx, CoUninitialize,
};

/// A running action that hasn't answered this long is given up on, so one hung launch (a DDE app that never
/// replies) can't block every later action. Its late reply is then ignored.
const STUCK_AFTER: Duration = Duration::from_secs(30);

// One current action plus one timed-out action permits a retry without unbounded stuck disk/COM threads.
const MAX_LIVE_ACTIONS: usize = 2;

struct LiveAction(Arc<AtomicUsize>);
impl LiveAction {
    fn take(live: &Arc<AtomicUsize>) -> Option<Self> {
        live.try_update(Ordering::AcqRel, Ordering::Acquire, |count| {
            (count < MAX_LIVE_ACTIONS).then_some(count + 1)
        })
        .ok()
        .map(|_| Self(Arc::clone(live)))
    }
}
impl Drop for LiveAction {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

/// How an action failed, ready for the status slot.
pub struct Failed {
    pub notice: &'static str,
    /// For scout.log.
    pub detail: String,
}

pub struct Reply {
    pub token: u64,
    pub action: Action,
    pub path: String,
    pub result: Result<Done, Failed>,
    /// The history pick, recorded only when the action succeeded. For the copy actions it's recorded before the
    /// window thread's clipboard write, so a copy that then fails still leaves its pick (it only ranks the file).
    pub picked: Result<(), String>,
}

#[derive(Clone, Copy)]
pub struct InFlight {
    pub token: u64,
    pub action: Action,
    pub started: Instant,
    /// The "Opening"-style notice is on the status slot.
    pub label_shown: bool,
}

pub struct ActionWorker {
    wake: UiWake,
    replies: Arc<Mutex<Vec<Reply>>>,
    flight: Option<InFlight>,
    next_token: u64,
    live: Arc<AtomicUsize>,
}

/// Keeps the thread's COM apartment (the shell needs a single-threaded one) for the length of one action.
struct Apartment;
impl Apartment {
    fn enter() -> Option<Self> {
        // SAFETY: balanced by `Drop` on this thread.
        let started =
            unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE) };
        if started.is_err() {
            log(&format!("action worker: COM start failed ({started:?})"));
            return None;
        }
        Some(Self)
    }
}
impl Drop for Apartment {
    fn drop(&mut self) {
        // SAFETY: `enter` initialized COM on this thread.
        unsafe { CoUninitialize() };
    }
}

impl ActionWorker {
    pub fn new(wake: UiWake) -> Self {
        Self {
            wake,
            replies: Arc::default(),
            flight: None,
            next_token: 0,
            live: Arc::default(),
        }
    }

    /// Whether an action is running. One that outlived `STUCK_AFTER` is released (and logged) here.
    pub fn busy(&mut self) -> bool {
        if let Some(flight) = self.flight
            && flight.started.elapsed() >= STUCK_AFTER
        {
            log(&format!(
                "file action {:?} didn't answer in {STUCK_AFTER:?}; allowing the next one",
                flight.action.pending_label()
            ));
            self.flight = None;
        }
        self.flight.is_some()
    }

    pub fn in_flight(&self) -> Option<InFlight> {
        self.flight
    }

    pub fn mark_label_shown(&mut self) {
        if let Some(flight) = self.flight.as_mut() {
            flight.label_shown = true;
        }
    }

    /// Starts `action` on `path` on a thread of its own; the reply comes through `take` after a wake. `query` is
    /// the text in the box when the action started, for the history pick.
    pub fn start(&mut self, action: Action, path: String, query: String, history: History) {
        self.next_token += 1;
        let token = self.next_token;
        self.flight = Some(InFlight {
            token,
            action,
            started: Instant::now(),
            label_shown: false,
        });
        let Some(live) = LiveAction::take(&self.live) else {
            self.replies.lock().unwrap().push(Reply {
                token,
                action,
                path,
                result: Err(Failed {
                    notice: "Couldn't start this action: other actions are still waiting",
                    detail: format!("all {MAX_LIVE_ACTIONS} action workers are still running"),
                }),
                picked: Ok(()),
            });
            self.wake.post();
            return;
        };
        let replies = Arc::clone(&self.replies);
        let wake = self.wake.clone();
        let near = wake.window();
        std::thread::spawn(move || {
            let _live = live;
            // `path` is the result text; the file calls need the real name (a lone surrogate included).
            let target = PathBuf::from(names::to_os(&path));
            let target = target.as_path();
            let result = {
                let _apartment = Apartment::enter();
                actions::run(action, target, near).map_err(|error| Failed {
                    notice: action.failure(&error, target),
                    detail: format!("{error:#}"),
                })
            };
            let picked = match result {
                Ok(_) if !matches!(action, Action::EditSettings) => history
                    .pick(target, &query)
                    .map_err(|error| format!("{error:#}")),
                _ => Ok(()),
            };
            replies.lock().unwrap().push(Reply {
                token,
                action,
                path,
                result,
                picked,
            });
            wake.post();
        });
    }

    /// The reply of the action in flight, if it has come. A reply for an action already given up on is dropped.
    pub fn take(&mut self) -> Option<Reply> {
        let replies: Vec<Reply> = std::mem::take(&mut *self.replies.lock().unwrap());
        let current = self.flight?.token;
        let reply = replies.into_iter().find(|reply| reply.token == current)?;
        self.flight = None;
        Some(reply)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::Foundation::HWND;

    fn worker() -> ActionWorker {
        let wake = UiWake::new(HWND::default());
        wake.close(); // No window or input is involved in these scheduler tests.
        ActionWorker::new(wake)
    }

    #[test]
    fn timing_out_does_not_free_a_still_running_workers_slot() {
        let mut worker = worker();
        let first = LiveAction::take(&worker.live).unwrap();
        worker.flight = Some(InFlight {
            token: 0,
            action: Action::Open,
            started: Instant::now() - STUCK_AFTER,
            label_shown: false,
        });
        assert!(!worker.busy());
        let second = LiveAction::take(&worker.live).unwrap();
        let dir = tempfile::tempdir().unwrap();
        worker.start(
            Action::Open,
            "unused".into(),
            String::new(),
            History::new(dir.path().join("history.json")),
        );
        let reply = worker.take().unwrap();
        assert!(reply.result.is_err());
        assert_eq!(worker.live.load(Ordering::Acquire), MAX_LIVE_ACTIONS);
        drop(first);
        assert!(LiveAction::take(&worker.live).is_some());
        drop(second);
        assert_eq!(worker.live.load(Ordering::Acquire), 0);
    }

    #[test]
    fn settings_creation_failure_returns_from_the_worker_without_a_history_pick() {
        let mut worker = worker();
        let dir = tempfile::tempdir().unwrap();
        let blocked = dir.path().join("not-a-folder");
        std::fs::write(&blocked, b"file").unwrap();
        let history_path = dir.path().join("picks.json");
        worker.start(
            Action::EditSettings,
            names::from_os(&blocked.join("settings.json")),
            String::new(),
            History::new(history_path.clone()),
        );
        let deadline = Instant::now() + crate::UNHURRIED;
        let reply = loop {
            if let Some(reply) = worker.take() {
                break reply;
            }
            assert!(
                Instant::now() < deadline,
                "settings worker did not report its failure"
            );
            std::thread::sleep(Duration::from_millis(1));
        };
        assert_eq!(reply.result.err().unwrap().notice, "Couldn't open settings");
        assert!(reply.picked.is_ok());
        assert!(!history_path.exists());
    }
}
