//! Single coalescing worker: at most one pending request. No keystroke backlog.
//! SDK calls already in progress finish; obsolete replies are discarded. A query that reads many pages (a date
//! word) asks `superseded` between pages and stops once a newer request, an invalidate, or a stop has made it moot.
use crate::{Engine, SearchResults};
use std::{
    path::PathBuf,
    sync::{Arc, Condvar, Mutex, mpsc::TryRecvError},
};

struct State {
    generation: u64,
    pending: Option<(u64, String, usize, Option<PathBuf>)>,
    stopped: bool,
    completed: Option<Reply>,
}
pub struct Reply {
    pub generation: u64,
    pub result: anyhow::Result<SearchResults>,
}
pub struct QueryWorker {
    state: Arc<(Mutex<State>, Condvar)>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl QueryWorker {
    pub fn new(engine: Engine) -> Self {
        Self::with_wake(engine, || {})
    }

    /// Wake the UI after publishing a current reply. The callback runs on the
    /// worker thread while holding the reply lock. It must be quick, must not
    /// call this worker, and must not touch thread-owned UI objects directly.
    pub fn with_wake(engine: Engine, wake_ui: impl Fn() + Send + 'static) -> Self {
        Self::with_media(engine, wake_ui, Arc::default)
    }

    /// The snapshot is sampled once per request. No lock is held during retrieval or ranking.
    pub fn with_media(
        engine: Engine,
        wake_ui: impl Fn() + Send + 'static,
        current: impl Fn() -> Arc<crate::media::Catalog> + Send + 'static,
    ) -> Self {
        Self::spawn(
            move |text, limit, folder, superseded| {
                engine.query_with_media(text, limit, folder, superseded, &current())
            },
            wake_ui,
        )
    }

    fn spawn(
        query: impl Fn(
            &str,
            usize,
            Option<&std::path::Path>,
            &dyn Fn() -> bool,
        ) -> anyhow::Result<SearchResults>
        + Send
        + 'static,
        wake_ui: impl Fn() + Send + 'static,
    ) -> Self {
        let state = Arc::new((
            Mutex::new(State {
                generation: 0,
                pending: None,
                stopped: false,
                completed: None,
            }),
            Condvar::new(),
        ));
        let shared = Arc::clone(&state);
        let thread = std::thread::spawn(move || {
            let (lock, wake) = &*shared;
            loop {
                let mut state = lock.lock().unwrap();
                while state.pending.is_none() && !state.stopped {
                    state = wake.wait(state).unwrap();
                }
                if state.stopped {
                    break;
                }
                let (generation, text, limit, folder) = state.pending.take().unwrap();
                drop(state);
                let superseded = || {
                    let state = lock.lock().unwrap();
                    state.stopped || state.generation != generation
                };
                let result = query(&text, limit, folder.as_deref(), &superseded);
                let mut state = lock.lock().unwrap();
                if !state.stopped && state.generation == generation {
                    state.completed = Some(Reply { generation, result });
                    // stop() synchronizes with this callback before the UI is destroyed.
                    wake_ui();
                }
            }
        });
        Self {
            state,
            thread: Some(thread),
        }
    }

    /// Returns the generation the UI must retain alongside its current input.
    pub fn submit(&self, text: impl Into<String>, limit: usize) -> u64 {
        self.submit_scoped(text, limit, None)
    }

    /// Same coalescing and stale-reply protection for disk listings and scoped index queries.
    pub fn submit_scoped(
        &self,
        text: impl Into<String>,
        limit: usize,
        folder: Option<PathBuf>,
    ) -> u64 {
        let (lock, wake) = &*self.state;
        let mut state = lock.lock().unwrap();
        state.generation += 1;
        state.completed = None;
        let generation = state.generation;
        state.pending = Some((generation, text.into(), limit, folder));
        wake.notify_one();
        generation
    }

    /// Drops queued work and any unread reply, and returns a new generation no reply will ever carry: the popup
    /// takes it while a content search owns the list, so a name search still in flight can't paint over it.
    pub fn invalidate(&self) -> u64 {
        let (lock, _) = &*self.state;
        let mut state = lock.lock().unwrap();
        state.generation += 1;
        state.pending = None;
        state.completed = None;
        state.generation
    }

    pub fn try_recv(&self) -> Result<Reply, TryRecvError> {
        self.state
            .0
            .lock()
            .unwrap()
            .completed
            .take()
            .ok_or(TryRecvError::Empty)
    }
    /// Cancel queued work and prevent further callbacks without waiting for an
    /// uninterruptible SDK query. An in-flight query owns only its engine and state.
    pub fn stop(&mut self) {
        let (lock, wake) = &*self.state;
        let mut state = lock.lock().unwrap();
        state.stopped = true;
        state.pending = None;
        state.completed = None;
        wake.notify_one();
        drop(state);
        if self
            .thread
            .as_ref()
            .is_some_and(|thread| thread.is_finished())
        {
            // Shutdown has already canceled work and callbacks; a finished worker panic needs no recovery here.
            let _ = self.thread.take().unwrap().join();
        }
    }
}

impl Drop for QueryWorker {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{sync::mpsc, time::Duration};

    #[test]
    fn an_invalidated_generation_gets_no_reply_even_from_a_query_in_flight() {
        let (started_tx, started_rx) = mpsc::channel();
        let (finish_tx, finish_rx) = mpsc::channel::<()>();
        let (woke_tx, woke_rx) = mpsc::channel();
        let worker = QueryWorker::spawn(
            move |_, _, _, _| {
                started_tx.send(()).unwrap();
                // The test drops the sender at its end; either way the query then finishes.
                let _ = finish_rx.recv();
                anyhow::bail!("test query finished")
            },
            move || {
                // The test receiver may already be gone; this notification is optional.
                let _ = woke_tx.send(());
            },
        );
        let first = worker.submit("first", 8);
        started_rx.recv_timeout(crate::UNHURRIED).unwrap();
        worker.submit("queued", 8);
        let content = worker.invalidate();
        assert!(content > first);
        finish_tx.send(()).unwrap();
        // The in-flight query finishes without publishing, and the queued one never runs.
        assert!(woke_rx.recv_timeout(Duration::from_millis(300)).is_err());
        assert!(started_rx.try_recv().is_err());
        assert!(worker.try_recv().is_err());
        drop(finish_tx);
    }

    #[test]
    fn stopping_during_query_cancels_pending_work_and_wakes() {
        let (started_tx, started_rx) = mpsc::channel();
        let (finish_tx, finish_rx) = mpsc::channel();
        let (woke_tx, woke_rx) = mpsc::channel();
        let mut worker = QueryWorker::spawn(
            move |_, _, _, _| {
                started_tx.send(()).unwrap();
                finish_rx.recv().unwrap();
                anyhow::bail!("test query finished")
            },
            move || {
                // The test receiver may close during shutdown; this notification is optional.
                let _ = woke_tx.send(());
            },
        );
        worker.submit("first", 8);
        started_rx.recv_timeout(crate::UNHURRIED).unwrap();
        worker.submit("pending", 8);
        worker.stop();
        // stop returns even though the SDK query has not finished.
        finish_tx.send(()).unwrap();
        worker.thread.take().unwrap().join().unwrap();
        assert!(woke_rx.try_recv().is_err());
        assert!(started_rx.try_recv().is_err());
        assert!(worker.try_recv().is_err());
    }

    #[test]
    fn a_newer_request_supersedes_the_query_in_flight() {
        let (started_tx, started_rx) = mpsc::channel();
        let (moot_tx, moot_rx) = mpsc::channel();
        let worker = QueryWorker::spawn(
            move |text, _, _, superseded| {
                if text == "first" {
                    started_tx.send(()).unwrap();
                    // A paged read polls between pages; this one polls until a newer request lands.
                    while !superseded() {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    moot_tx.send(()).unwrap();
                }
                anyhow::bail!("test query finished")
            },
            || {},
        );
        worker.submit("first", 8);
        started_rx.recv_timeout(crate::UNHURRIED).unwrap();
        worker.submit("second", 8);
        moot_rx.recv_timeout(crate::UNHURRIED).unwrap();
    }
}
