//! One replaceable page of icon work; shell calls never run on the UI thread.
use super::{host::UiWake, icons};
use scout::names;
use std::{
    collections::{HashMap, VecDeque},
    path::PathBuf,
    sync::{Arc, Condvar, Mutex},
};

// Fixed 48 x 48 BGRA icons use 9 KiB each, including cached misses in the entry cap.
// These caps bound CPU type pixels to 1.125 MiB and GPU pixels to 2.25 MiB.
const TYPE_CACHE_ENTRIES: usize = 128;
pub(super) const GPU_CACHE_ENTRIES: usize = 256;
const PAGE_ENTRIES: usize = 64;

type Request = (String, bool);
type Pixels = (String, Option<icons::Icon>);

enum Work<'a> {
    Load(&'a str, bool),
    ClearCache,
}

pub(super) struct Cache<T> {
    entries: HashMap<String, (u64, T)>,
    clock: u64,
    capacity: usize,
}
impl<T> Cache<T> {
    pub(super) fn new(capacity: usize) -> Self {
        assert!(capacity > 0);
        Self {
            entries: HashMap::new(),
            clock: 0,
            capacity,
        }
    }
    pub(super) fn get(&self, key: &str) -> Option<&T> {
        self.entries.get(key).map(|(_, value)| value)
    }
    pub(super) fn contains_key(&mut self, key: &str) -> bool {
        self.clock += 1;
        if let Some((used, _)) = self.entries.get_mut(key) {
            *used = self.clock;
            true
        } else {
            false
        }
    }
    pub(super) fn insert(&mut self, key: String, value: T) {
        if !self.entries.contains_key(&key) && self.entries.len() == self.capacity {
            let oldest = self
                .entries
                .iter()
                .min_by_key(|(_, (used, _))| used)
                .unwrap()
                .0
                .clone();
            self.entries.remove(&oldest);
        }
        self.clock += 1;
        self.entries.insert(key, (self.clock, value));
    }
    pub(super) fn clear(&mut self) {
        self.entries = HashMap::new();
    }
}

#[derive(Default)]
struct State {
    generation: u64,
    pending: VecDeque<Request>,
    completed: Vec<Pixels>,
    clear_cache: bool,
    stopped: bool,
}
pub(super) struct IconLoader {
    state: Arc<(Mutex<State>, Condvar)>,
}
impl IconLoader {
    pub(super) fn new(wake: UiWake) -> Self {
        let mut by_type = Cache::new(TYPE_CACHE_ENTRIES);
        Self::spawn(
            move |request| {
                let Work::Load(path, folder) = request else {
                    by_type.clear();
                    return None;
                };
                let file = &PathBuf::from(names::to_os(path));
                match icons::type_key(file, folder) {
                    Some(key) => {
                        if !by_type.contains_key(&key) {
                            by_type.insert(key.clone(), icons::for_path(file, false, folder));
                        }
                        by_type.get(&key).unwrap().clone()
                    }
                    None => icons::for_path(file, true, folder),
                }
            },
            move || wake.post(),
        )
    }
    fn spawn(
        mut load: impl FnMut(Work<'_>) -> Option<icons::Icon> + Send + 'static,
        wake_ui: impl Fn() + Send + 'static,
    ) -> Self {
        let state = Arc::new((Mutex::new(State::default()), Condvar::new()));
        let shared = state.clone();
        std::thread::spawn(move || {
            let initialized = unsafe { windows::Win32::System::Ole::OleInitialize(None) }.is_ok();
            let (lock, wake) = &*shared;
            loop {
                let mut state = lock.lock().unwrap();
                while state.pending.is_empty() && !state.clear_cache && !state.stopped {
                    state = wake.wait(state).unwrap();
                }
                if state.stopped {
                    break;
                }
                if state.clear_cache {
                    state.clear_cache = false;
                    drop(state);
                    // ClearCache has no icon payload; its return value is deliberately unused.
                    let _ = load(Work::ClearCache);
                    continue;
                }
                let generation = state.generation;
                let (path, folder) = state.pending.pop_front().unwrap();
                drop(state);
                let pixels = load(Work::Load(&path, folder));
                let mut state = lock.lock().unwrap();
                if !state.stopped && state.generation == generation {
                    state.completed.push((path, pixels));
                    wake_ui();
                }
            }
            if initialized {
                unsafe {
                    windows::Win32::System::Ole::OleUninitialize();
                }
            }
        });
        Self { state }
    }
    /// Replace queued work with one nearest-first page. Old in-flight replies
    /// cannot enter this page, even for a path shared by both queries.
    pub(super) fn replace(&self, requests: impl IntoIterator<Item = Request>) {
        let mut state = self.state.0.lock().unwrap();
        state.generation += 1;
        state.pending = requests.into_iter().take(PAGE_ENTRIES).collect();
        state.completed.clear();
        self.state.1.notify_one();
    }
    pub(super) fn take(&self) -> Vec<Pixels> {
        std::mem::take(&mut self.state.0.lock().unwrap().completed)
    }
    /// Discard queued and completed icons, then clear the worker's type pixels.
    /// An in-flight shell call may finish, but its old generation cannot publish.
    pub(super) fn release_cache(&self) {
        let mut state = self.state.0.lock().unwrap();
        state.generation += 1;
        state.pending = VecDeque::new();
        state.completed = Vec::new();
        state.clear_cache = true;
        self.state.1.notify_one();
    }
}
impl Drop for IconLoader {
    fn drop(&mut self) {
        let mut state = self.state.0.lock().unwrap();
        state.stopped = true;
        state.pending.clear();
        state.completed.clear();
        self.state.1.notify_one();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    #[test]
    fn cache_evicts_least_recently_requested_entry_at_insert() {
        let mut cache = Cache::new(2);
        cache.insert("a".into(), 1);
        cache.insert("b".into(), 2);
        assert!(cache.contains_key("a"));
        cache.insert("c".into(), 3);
        assert_eq!(cache.entries.len(), 2);
        assert_eq!(cache.get("a"), Some(&1));
        assert!(cache.get("b").is_none());
        for i in 0..1000 {
            cache.insert(i.to_string(), i);
            assert_eq!(cache.entries.len(), 2);
        }
    }

    #[test]
    fn slow_old_icon_is_discarded_and_new_page_is_bounded_and_nearest_first() {
        let (started_tx, started_rx) = mpsc::channel();
        let (finish_tx, finish_rx) = mpsc::channel();
        let (ready_tx, ready_rx) = mpsc::channel();
        let loader = IconLoader::spawn(
            move |request| {
                let Work::Load(path, _) = request else {
                    return None;
                };
                if path == "old" {
                    started_tx.send(()).unwrap();
                    finish_rx.recv().unwrap();
                }
                None
            },
            move || {
                // The test receiver may have exited; the notification owns no resources.
                let _ = ready_tx.send(());
            },
        );
        loader.replace([("old".into(), false)]);
        started_rx.recv_timeout(crate::UNHURRIED).unwrap();
        loader.replace((0..1000).map(|i| (format!("new-{i}"), false)));
        assert_eq!(loader.state.0.lock().unwrap().pending.len(), PAGE_ENTRIES);
        finish_tx.send(()).unwrap();
        for _ in 0..PAGE_ENTRIES {
            ready_rx.recv_timeout(crate::UNHURRIED).unwrap();
        }
        let replies = loader.take();
        assert_eq!(replies.len(), PAGE_ENTRIES);
        assert_eq!(replies[0].0, "new-0");
        assert_eq!(replies.last().unwrap().0, "new-63");
        assert!(!replies.iter().any(|(path, _)| path == "old"));
    }

    #[test]
    fn idle_release_clears_after_in_flight_work_and_can_load_again() {
        let (started_tx, started_rx) = mpsc::channel();
        let (finish_tx, finish_rx) = mpsc::channel();
        let (cleared_tx, cleared_rx) = mpsc::channel();
        let (ready_tx, ready_rx) = mpsc::channel();
        let loader = IconLoader::spawn(
            move |request| {
                let Work::Load(path, _) = request else {
                    cleared_tx.send(()).unwrap();
                    return None;
                };
                if path == "old" {
                    started_tx.send(()).unwrap();
                    finish_rx.recv().unwrap();
                }
                None
            },
            move || {
                // The test receiver may have exited; the notification owns no resources.
                let _ = ready_tx.send(());
            },
        );
        loader.replace([("old".into(), false), ("queued".into(), false)]);
        started_rx.recv_timeout(crate::UNHURRIED).unwrap();
        loader.release_cache();
        finish_tx.send(()).unwrap();
        cleared_rx.recv_timeout(crate::UNHURRIED).unwrap();
        assert!(loader.take().is_empty());
        assert!(ready_rx.try_recv().is_err());
        loader.replace([("new".into(), false)]);
        ready_rx.recv_timeout(crate::UNHURRIED).unwrap();
        assert_eq!(loader.take()[0].0, "new");
    }
}
