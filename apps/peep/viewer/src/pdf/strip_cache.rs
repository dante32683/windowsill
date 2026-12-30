//! Small byte-bounded FIFO cache. Replaced entries become newest; old rows go first.
use std::collections::VecDeque;

pub(super) struct Cache<T> {
    entries: VecDeque<(usize, u64, T)>,
    cap: u64,
}

impl<T> Cache<T> {
    pub fn new(cap: u64) -> Self {
        Self { entries: VecDeque::new(), cap }
    }
    pub fn get(&self, page: usize) -> Option<&T> {
        self.entries.iter().find(|(p, _, _)| *p == page).map(|(_, _, value)| value)
    }
    pub fn room(&mut self, bytes: u64) -> bool {
        while self.used() + bytes > self.cap {
            if self.entries.pop_front().is_none() {
                return false;
            }
        }
        true
    }
    pub fn used(&self) -> u64 {
        self.entries.iter().map(|(_, bytes, _)| bytes).sum()
    }
    pub fn insert(&mut self, page: usize, bytes: u64, value: T) {
        self.entries.retain(|(p, _, _)| *p != page);
        if self.room(bytes) {
            self.entries.push_back((page, bytes, value));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn evicts_old_entries_and_reserves_space_for_inflight_pixels() {
        let mut cache = Cache::new(100);
        cache.insert(1, 40, ());
        cache.insert(2, 40, ());
        assert!(cache.room(50));
        assert!(cache.get(1).is_none());
        assert_eq!(cache.used(), 40);
        cache.insert(3, 50, ());
        cache.insert(3, 60, ());
        assert_eq!(cache.used(), 100);
        cache.insert(4, 101, ());
        assert!(cache.get(4).is_none());
        assert!(cache.used() <= 100);
    }
}
