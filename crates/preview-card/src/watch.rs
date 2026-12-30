//! Noticing that the file in an open preview changed on disk. No thread and no file-system notifications: while a
//! card is open, the run loop asks `Watch::poll` for a change about once a second, and a poll costs one `stat`.
//! A file that keeps changing (a log being written) is looked at less often, so the card isn't reloaded every
//! second. Nothing runs when no card is open.

use peep_viewer::style;
use std::{
    fs,
    path::Path,
    time::{Duration, Instant, SystemTime},
};

/// What the file looked like at one look: enough to notice a write without reading the file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Stamp {
    len: u64,
    modified: Option<SystemTime>,
}

/// The file's stamp, or None when it can't be found (or read).
pub fn stamp_of(path: &Path) -> Option<Stamp> {
    let meta = fs::metadata(path).ok()?;
    Some(Stamp { len: meta.len(), modified: meta.modified().ok() })
}

/// What a look at the file means for the preview.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Change {
    /// Same as before (or still missing): leave the preview alone.
    None,
    /// Written to, or back after being gone: load it again.
    Reload,
    /// Just disappeared: keep the last content and say so.
    Gone,
}

/// Compares the last stamp with this one (None = no file).
fn decide(last: Option<Stamp>, seen: Option<Stamp>) -> Change {
    match (last, seen) {
        (Some(before), Some(now)) if before == now => Change::None,
        (_, Some(_)) => Change::Reload,
        (Some(_), None) => Change::Gone,
        (None, None) => Change::None,
    }
}

pub struct Watch {
    last: Option<Stamp>,
    next_look: Instant,
    /// The wait after the look just made: `EVERY`, doubled by each look that found a change, up to `MAX_EVERY`.
    interval: Duration,
}

impl Watch {
    const EVERY: Duration = Duration::from_millis(style::FILE_WATCH_MS);
    /// The longest wait between looks at a file that keeps changing (chosen 2026-11-14).
    const MAX_EVERY: Duration = Duration::from_secs(10);

    /// Starts watching with `stamp`, taken before the preview read the file, so a write during the read is
    /// noticed at the first look.
    pub fn new(stamp: Option<Stamp>, now: Instant) -> Watch {
        Watch { last: stamp, next_look: now + Self::EVERY, interval: Self::EVERY }
    }

    /// When the file is next due a look.
    pub fn due(&self) -> Instant {
        self.next_look
    }

    /// Looks at the file if the wait since the last look is over (`stat` is only called then). A look that finds a
    /// change doubles the next wait, so a growing file reloads less and less often; any look that finds none
    /// goes back to every second.
    pub fn poll(&mut self, now: Instant, stat: impl FnOnce() -> Option<Stamp>) -> Change {
        if now < self.next_look {
            return Change::None;
        }
        let seen = stat();
        let change = decide(self.last, seen);
        self.last = seen;
        self.interval = if change == Change::Reload { (self.interval * 2).min(Self::MAX_EVERY) } else { Self::EVERY };
        self.next_look = now + self.interval;
        change
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stamp(len: u64, seconds: u64) -> Option<Stamp> {
        Some(Stamp { len, modified: Some(SystemTime::UNIX_EPOCH + Duration::from_secs(seconds)) })
    }

    #[test]
    fn a_write_changes_the_stamp_through_either_size_or_time() {
        assert_eq!(decide(stamp(10, 1), stamp(10, 1)), Change::None);
        assert_eq!(decide(stamp(10, 1), stamp(11, 1)), Change::Reload);
        assert_eq!(decide(stamp(10, 1), stamp(10, 2)), Change::Reload);
    }

    #[test]
    fn a_vanished_file_is_reported_once_and_a_returning_one_reloads() {
        assert_eq!(decide(stamp(10, 1), None), Change::Gone);
        assert_eq!(decide(None, None), Change::None);
        assert_eq!(decide(None, stamp(10, 1)), Change::Reload);
    }

    #[test]
    fn a_filesystem_without_times_still_sees_size_changes() {
        let bare = |len| Some(Stamp { len, modified: None });
        assert_eq!(decide(bare(1), bare(1)), Change::None);
        assert_eq!(decide(bare(1), bare(2)), Change::Reload);
    }

    #[test]
    fn looks_happen_at_most_once_a_second() {
        let start = Instant::now();
        let mut watch = Watch::new(stamp(1, 1), start);
        let mut looks = 0;
        let mut look = |watch: &mut Watch, at: Instant, seen: Option<Stamp>| {
            watch.poll(at, || {
                looks += 1;
                seen
            })
        };
        // Before the first second is up: no stat at all.
        assert_eq!(look(&mut watch, start + Duration::from_millis(999), stamp(2, 2)), Change::None);
        assert_eq!(watch.due(), start + Watch::EVERY);
        assert_eq!(look(&mut watch, start + Watch::EVERY, stamp(1, 1)), Change::None);
        // A change right after a look waits for the next one.
        assert_eq!(look(&mut watch, start + Watch::EVERY + Duration::from_millis(500), stamp(3, 3)), Change::None);
        assert_eq!(look(&mut watch, start + Watch::EVERY * 2, stamp(3, 3)), Change::Reload);
        assert_eq!(look(&mut watch, start + Watch::EVERY * 4, stamp(3, 3)), Change::None);
        assert_eq!(look(&mut watch, start + Watch::EVERY * 5, None), Change::Gone);
        assert_eq!(look(&mut watch, start + Watch::EVERY * 6, None), Change::None);
        assert_eq!(look(&mut watch, start + Watch::EVERY * 7, stamp(3, 4)), Change::Reload);
        assert_eq!(looks, 6);
    }

    #[test]
    fn a_file_that_keeps_changing_is_looked_at_less_often_until_it_stops() {
        let start = Instant::now();
        let mut watch = Watch::new(stamp(0, 0), start);

        let mut waits = Vec::new();
        for len in 1..=7 {
            let at = watch.due();
            assert_eq!(watch.poll(at, || stamp(len, len)), Change::Reload);
            waits.push((watch.due() - at).as_secs());
        }
        // 1 s doubles to 2, 4, 8, then stops at the 10 s ceiling.
        assert_eq!(waits, vec![2, 4, 8, 10, 10, 10, 10]);
        // Once a look finds no change, the next wait is a second again, and a change after that doubles from 1 s.
        let at = watch.due();
        assert_eq!(watch.poll(at, || stamp(7, 7)), Change::None);
        assert_eq!(watch.due() - at, Watch::EVERY);
        let at = watch.due();
        assert_eq!(watch.poll(at, || stamp(8, 8)), Change::Reload);
        assert_eq!(watch.due() - at, Watch::EVERY * 2);
    }

    #[test]
    fn stamps_come_from_the_real_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("log.txt");
        assert_eq!(stamp_of(&path), None);
        fs::write(&path, "one").unwrap();
        let first = stamp_of(&path).unwrap();
        fs::write(&path, "one two").unwrap();
        assert_ne!(stamp_of(&path), Some(first));
        fs::remove_file(&path).unwrap();
        assert_eq!(stamp_of(&path), None);
    }
}
