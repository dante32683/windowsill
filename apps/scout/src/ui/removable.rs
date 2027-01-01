//! At most one walk, even across a burst of device changes. The UI never joins
//! a thread or performs volume I/O. Only the UI installs the finished snapshot.
use super::*;
use scout::media::Catalog;
use std::sync::Mutex;

#[derive(Default)]
struct State {
    generation: u64,
    wanted: bool,
    folder: Option<PathBuf>,
    running: bool,
    ready: Option<Catalog>,
}

#[derive(Default)]
pub(super) struct Removable {
    pub(super) enabled: bool,
    state: Arc<Mutex<State>>,
    pub(super) catalog: Arc<Mutex<Arc<Catalog>>>,
}

impl Removable {
    pub(super) fn scanning(&self) -> bool {
        let state = self.state.lock().unwrap();
        state.running && state.wanted
    }

    pub(super) fn incomplete(&self) -> bool {
        self.catalog.lock().unwrap().partial()
    }

    pub(super) fn clear(&self) -> Arc<Catalog> {
        let mut state = self.state.lock().unwrap();
        state.generation += 1;
        state.wanted = false;
        state.folder = None;
        state.ready = None;
        std::mem::take(&mut *self.catalog.lock().unwrap())
    }

    pub(super) fn start(&self, wake: host::UiWake, folder: Option<&Path>) {
        if !self.enabled {
            return;
        }
        let mut state = self.state.lock().unwrap();
        if state.wanted && state.folder.as_deref() == folder {
            return;
        }
        state.generation += 1;
        state.ready = None;
        state.folder = folder.map(Path::to_owned);
        *self.catalog.lock().unwrap() = Arc::default();
        state.wanted = true;
        if state.running {
            return;
        }
        state.running = true;
        let shared = self.state.clone();
        let spawn = std::thread::Builder::new()
            .name("scout-media".into())
            .spawn(move || {
                load(
                    shared,
                    |folder, stop| Catalog::scan(folder, stop),
                    || wake.post(),
                );
            });
        if spawn.is_err() {
            state.running = false;
            state.wanted = false;
            log("Couldn't start removable drive discovery");
        }
    }

    pub(super) fn publish(&self) -> bool {
        let Some(snapshot) = self.state.lock().unwrap().ready.take() else {
            return false;
        };
        if snapshot.is_empty() {
            return false;
        }
        *self.catalog.lock().unwrap() = Arc::new(snapshot);
        true
    }
}

impl Drop for Removable {
    fn drop(&mut self) {
        self.clear();
    }
}

fn load(
    shared: Arc<Mutex<State>>,
    scan: impl Fn(Option<&Path>, &dyn Fn() -> bool) -> Catalog,
    wake: impl FnOnce(),
) {
    loop {
        let (generation, folder) = {
            let mut state = shared.lock().unwrap();
            if !state.wanted {
                state.running = false;
                return;
            }
            (state.generation, state.folder.clone())
        };
        let snapshot = scan(folder.as_deref(), &|| {
            shared.lock().unwrap().generation != generation
        });
        let mut state = shared.lock().unwrap();
        // A change invalidates the whole set, even if another drive got the same letter.
        if state.generation != generation {
            continue;
        }
        state.ready = Some(snapshot);
        state.running = false;
        drop(state);
        wake();
        return;
    }
}

impl Popup {
    pub(super) fn searching_names(&self) -> bool {
        let text = self.field.query();
        !self.devices.active
            && !text.trim().is_empty()
            && matches!(
                content::mode(&text, self.browse.path.as_deref(), self.index.backend()),
                content::Mode::Name
            )
    }

    pub(super) fn drives_changed(&mut self) {
        if !self.removable.enabled {
            return;
        }
        let had_media = !self.removable.clear().is_empty();
        if self.browse.path.is_some() && self.field.query().trim().is_empty() {
            self.rows.clear();
            self.submit();
        } else if self.searching_names() {
            if had_media {
                self.rows.clear();
                self.submit();
            } else {
                self.removable
                    .start(self.wake_endpoint.clone(), self.browse.path.as_deref());
            }
        }
    }

    pub(super) fn media_ready(&mut self) {
        if self.removable.publish() && self.searching_names() {
            // Preserve even the first highlighted path so Enter still opens the file the user saw.
            let keep = self.selected_path();
            self.submit();
            self.keep_path = keep;
        } else if self.notice == super::results::CHECKING_DRIVES && !self.removable.scanning() {
            self.notice = "No matches".into();
            self.dirty = true;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    #[test]
    fn replacing_a_drive_discards_the_old_read_and_coalesces_changes() {
        let shared = Arc::new(Mutex::new(State {
            wanted: true,
            running: true,
            ..Default::default()
        }));
        let runs = Cell::new(0);
        let wakes = Cell::new(0);
        load(
            shared.clone(),
            |_, cancelled| {
                runs.set(runs.get() + 1);
                if runs.get() == 1 {
                    shared.lock().unwrap().generation += 2;
                    assert!(cancelled());
                } else {
                    assert!(!cancelled());
                }
                Catalog::default()
            },
            || wakes.set(wakes.get() + 1),
        );
        assert_eq!((runs.get(), wakes.get()), (2, 1));
        let state = shared.lock().unwrap();
        assert!(!state.running && state.ready.is_some());
    }

    #[test]
    fn closing_stops_publication_without_waiting_for_a_disk() {
        let session = Removable::default();
        session.state.lock().unwrap().wanted = true;
        load(
            session.state.clone(),
            |_, cancelled| {
                session.clear();
                assert!(cancelled());
                Catalog::default()
            },
            || panic!("stale wake"),
        );
        assert!(!session.publish());
        assert!(!session.state.lock().unwrap().running);
    }
}
