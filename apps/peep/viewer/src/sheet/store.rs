//! The session's thumbnail store for the index sheet: the shell's pixels for each file at each tile size, kept for
//! the session so the sheet opens with them already there (and opens again with them), the queue of what is still to
//! load, and the one worker thread that loads it (`thumbs.rs`). A `SheetThumbs` is cheap to clone, and the worker
//! ends when the last clone is dropped. Peep makes one when a preview of several files starts and drops it with the
//! session (or with the kept card that took the files).
//!
//! Who asks, and what stays: a sheet (or the preload) says which cells it wants, in order, and the store's queue
//! becomes exactly those cells that aren't cached or already loading, so a cell that scrolled away is never loaded
//! and a cell two askers want is loaded once. The pixels are kept under `CACHE_BUDGET`; past it the cells farthest
//! from the wanted range go first.

use std::{
    collections::{HashMap, HashSet, VecDeque},
    path::PathBuf,
    sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError},
};

/// The most pixel data the store keeps, in bytes. A 280 px tile (a 224 DIP tile at 125% scale) is 280 * 280 * 4
/// bytes, about 0.3 MB, so this holds some 80 of them: a few screens of the grid, a long selection's rows around the
/// view, and the way back to the first screen. Peep sits near 50 MiB private idle (`docs/performance.md`), and a
/// sheet that was opened adds at most this much on top, released when the session ends.
pub(super) const CACHE_BUDGET: usize = 24 * 1024 * 1024;

/// A range of cell indexes, first and last, inclusive.
pub(super) type Cells = (usize, usize);

/// What the cache is keyed by: a file at a tile size (physical pixels), so a card at another scale or a resized
/// grid is a separate entry.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(super) struct Key {
    pub path: PathBuf,
    pub pixels: i32,
}

/// A thumbnail's premultiplied BGRA pixels, `width * 4` bytes a row. Empty when the shell had none.
#[derive(Default)]
pub(super) struct Pixels {
    pub width: u32,
    pub height: u32,
    pub bgra: Vec<u8>,
}

/// A thumbnail to load, for cell `cell` of the sheet that asked.
pub(super) struct Job {
    pub key: Key,
    pub cell: usize,
}

struct Entry {
    pixels: Arc<Pixels>,
    /// The cell it was loaded for: its distance from the wanted range says what goes first.
    cell: usize,
}

struct State {
    cache: HashMap<Key, Entry>,
    bytes: usize,
    budget: usize,
    queue: VecDeque<Job>,
    /// The key the worker is loading now.
    active: Option<Key>,
    /// What the last ask wanted: the cells, and the tile size they are wanted at.
    wanted: Cells,
    pixels: i32,
    closed: bool,
}

impl State {
    fn new(budget: usize) -> State {
        State {
            cache: HashMap::new(),
            bytes: 0,
            budget,
            queue: VecDeque::new(),
            active: None,
            wanted: (0, 0),
            pixels: 0,
            closed: false,
        }
    }

    /// Makes the queue the cells of `wanted` (a range of `items`) at `pixels` that aren't cached or loading, those of
    /// `view` first and the rest by their distance from it. True when there is something to load.
    fn want(&mut self, items: &[PathBuf], pixels: i32, view: Cells, wanted: Cells) -> bool {
        self.wanted = wanted;
        self.pixels = pixels;
        self.queue.clear();
        let Some(last_item) = items.len().checked_sub(1) else { return false };
        let mut missing: Vec<usize> = (wanted.0..=wanted.1.min(last_item))
            .filter(|&cell| {
                let key = Key { path: items[cell].clone(), pixels };
                !self.cache.contains_key(&key) && self.active.as_ref() != Some(&key)
            })
            .collect();
        // Stable, so the view's cells keep their order.
        missing.sort_by_key(|&cell| (distance(cell, view), cell));
        let mut seen = HashSet::new();
        for cell in missing {
            let key = Key { path: items[cell].clone(), pixels };
            if seen.insert(key.clone()) {
                self.queue.push_back(Job { key, cell });
            }
        }
        !self.queue.is_empty()
    }

    /// The pixels for `key`, once loaded.
    fn get(&self, key: &Key) -> Option<Arc<Pixels>> {
        self.cache.get(key).map(|entry| entry.pixels.clone())
    }

    /// Keeps a loaded thumbnail, then evicts down to the budget.
    fn insert(&mut self, job: Job, pixels: Pixels) {
        self.bytes += pixels.bgra.len();
        let entry = Entry { pixels: Arc::new(pixels), cell: job.cell };
        if let Some(old) = self.cache.insert(job.key, entry) {
            self.bytes -= old.pixels.bgra.len();
        }
        self.evict();
    }

    /// Drops entries until the cache fits its budget: those at another tile size first, then those farthest from the
    /// wanted range. Cells inside it stay even over budget, as the sheet is about to draw them.
    fn evict(&mut self) {
        while self.bytes > self.budget {
            let farthest = self
                .cache
                .iter()
                .filter_map(|(key, entry)| self.staleness(key, entry).map(|far| (far, key)))
                .max_by_key(|(far, _)| *far)
                .map(|(_, key)| key.clone());
            let Some(key) = farthest else { break };
            if let Some(entry) = self.cache.remove(&key) {
                self.bytes -= entry.pixels.bgra.len();
            }
        }
    }

    /// How far an entry is from being wanted: `None` inside the wanted range at the wanted tile size.
    fn staleness(&self, key: &Key, entry: &Entry) -> Option<usize> {
        if key.pixels != self.pixels {
            return Some(usize::MAX);
        }
        Some(distance(entry.cell, self.wanted)).filter(|&far| far > 0)
    }
}

/// How many cells `cell` lies outside `range` (0 inside).
fn distance(cell: usize, range: Cells) -> usize {
    cell.saturating_sub(range.1).max(range.0.saturating_sub(cell))
}

pub(super) struct Shared {
    state: Mutex<State>,
    wake: Condvar,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The worker's next job, waiting for one; None once the store is dropped.
    pub(super) fn next_job(&self) -> Option<Job> {
        let mut state = self.lock();
        loop {
            if state.closed {
                return None;
            }
            if let Some(job) = state.queue.pop_front() {
                state.active = Some(job.key.clone());
                return Some(job);
            }
            state = self.wake.wait(state).unwrap_or_else(PoisonError::into_inner);
        }
    }

    /// The worker's result for `job`.
    pub(super) fn finish(&self, job: Job, pixels: Pixels) {
        let mut state = self.lock();
        state.active = None;
        state.insert(job, pixels);
    }
}

/// Ends the worker when the last `SheetThumbs` clone goes.
struct Handle(Arc<Shared>);

impl Drop for Handle {
    fn drop(&mut self) {
        self.0.lock().closed = true;
        self.0.wake.notify_all();
    }
}

/// The thumbnails of a session's files for its index sheet: loaded in the background and kept.
#[derive(Clone)]
pub struct SheetThumbs(Arc<Handle>);

impl SheetThumbs {
    /// An empty store with its worker thread.
    pub fn new() -> SheetThumbs {
        let shared = Arc::new(Shared { state: Mutex::new(State::new(CACHE_BUDGET)), wake: Condvar::new() });
        super::thumbs::spawn(shared.clone());
        SheetThumbs(Arc::new(Handle(shared)))
    }

    fn shared(&self) -> &Shared {
        &self.0.0
    }

    /// Queues the cells `wanted` of `items` at `pixels`, `view` (the ones on screen) first; see the module notes.
    pub(super) fn want(&self, items: &[PathBuf], pixels: i32, view: Cells, wanted: Cells) {
        if self.shared().lock().want(items, pixels, view, wanted) {
            self.shared().wake.notify_one();
        }
    }

    /// The pixels of `path` at `pixels`, once loaded (empty when the shell had none).
    pub(super) fn get(&self, path: &std::path::Path, pixels: i32) -> Option<Arc<Pixels>> {
        self.shared().lock().get(&Key { path: path.to_path_buf(), pixels })
    }

    /// Whether every cell of `cells` in `items` is loaded at `pixels`.
    pub(super) fn has_all(&self, items: &[PathBuf], pixels: i32, cells: Cells) -> bool {
        let state = self.shared().lock();
        (cells.0..=cells.1.min(items.len().saturating_sub(1)))
            .all(|cell| state.cache.contains_key(&Key { path: items[cell].clone(), pixels }))
    }
}

impl Default for SheetThumbs {
    fn default() -> Self {
        SheetThumbs::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn items(count: usize) -> Vec<PathBuf> {
        (0..count).map(|n| PathBuf::from(format!(r"C:\p\{n}.png"))).collect()
    }

    fn pixels(bytes: usize) -> Pixels {
        Pixels { width: 1, height: 1, bgra: vec![0; bytes] }
    }

    fn job(items: &[PathBuf], cell: usize, pixels: i32) -> Job {
        Job { key: Key { path: items[cell].clone(), pixels }, cell }
    }

    fn queued(state: &State) -> Vec<usize> {
        state.queue.iter().map(|job| job.cell).collect()
    }

    #[test]
    fn the_view_loads_first_then_the_rest_by_distance() {
        let items = items(20);
        let mut state = State::new(usize::MAX);
        state.want(&items, 100, (5, 7), (3, 10));
        assert_eq!(queued(&state), [5, 6, 7, 4, 8, 3, 9, 10]);
    }

    #[test]
    fn a_cell_is_never_queued_twice() {
        let items = items(10);
        let mut state = State::new(usize::MAX);
        state.want(&items, 100, (0, 3), (0, 3));
        // A second ask for the same cells replaces the queue, not extends it.
        state.want(&items, 100, (0, 3), (0, 3));
        assert_eq!(queued(&state), [0, 1, 2, 3]);
        // Cell 0 is loading, cell 1 is cached: neither is asked for again.
        let loading = state.queue.pop_front().unwrap();
        state.active = Some(loading.key);
        state.insert(job(&items, 1, 100), pixels(4));
        state.want(&items, 100, (0, 3), (0, 3));
        assert_eq!(queued(&state), [2, 3]);
        // A file listed twice is loaded once.
        let twice = vec![items[8].clone(), items[8].clone()];
        state.want(&twice, 100, (0, 1), (0, 1));
        assert_eq!(queued(&state), [0]);
    }

    #[test]
    fn a_tile_size_is_its_own_entry() {
        let items = items(3);
        let mut state = State::new(usize::MAX);
        state.insert(job(&items, 0, 100), pixels(4));
        let key = |pixels| Key { path: items[0].clone(), pixels };
        assert!(state.get(&key(100)).is_some());
        assert!(state.get(&key(140)).is_none());
        assert!(state.want(&items, 140, (0, 0), (0, 0)), "another size is loaded again");
        state.insert(job(&items, 0, 140), pixels(8));
        assert_eq!(state.bytes, 12);
    }

    #[test]
    fn over_budget_the_farthest_cells_go_first() {
        let items = items(10);
        let mut state = State::new(30);
        state.want(&items, 100, (4, 5), (4, 5));
        for cell in [0, 8, 4, 5, 6] {
            state.insert(job(&items, cell, 100), pixels(10));
        }
        // 50 bytes against 30: cell 0 (4 from the range) goes, then cell 8 (3 away); cell 6 (1 away) stays.
        let mut kept: Vec<usize> = state.cache.values().map(|entry| entry.cell).collect();
        kept.sort();
        assert_eq!(kept, [4, 5, 6]);
        assert_eq!(state.bytes, 30);
    }

    #[test]
    fn a_stale_tile_size_goes_before_any_distance_and_the_wanted_range_stays() {
        let items = items(6);
        let mut state = State::new(20);
        state.want(&items, 100, (0, 2), (0, 2));
        state.insert(job(&items, 5, 100), pixels(10));
        state.insert(job(&items, 0, 80), pixels(10));
        state.insert(job(&items, 1, 100), pixels(10));
        let mut kept: Vec<(usize, i32)> = state.cache.iter().map(|(key, entry)| (entry.cell, key.pixels)).collect();
        kept.sort();
        assert_eq!(kept, [(1, 100), (5, 100)]);
        // Wanted cells are never evicted, even when they alone are over budget.
        state.want(&items, 100, (1, 5), (1, 5));
        state.insert(job(&items, 2, 100), pixels(30));
        assert!(state.get(&Key { path: items[2].clone(), pixels: 100 }).is_some());
    }
}
