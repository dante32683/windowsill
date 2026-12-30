//! Pictures beside the one shown, opened and decoded while the card rests, so an arrow to one shows it at once
//! instead of waiting 30 to 95 ms for its decode (Peep over Explorer names them, `Card::read_ahead`). At most
//! `MAX_AHEAD` are held, one decoding at a time at below-normal priority (`peep_viewer::open_ahead`); each goes
//! when the host stops naming it, and all of them with the card. A file that changed since it was read ahead opens
//! fresh.

use super::Card;
use crate::watch;
use peep_viewer::Content;
use std::{
    path::{Path, PathBuf},
    time::Instant,
};

/// Pictures read ahead at most: the next and the previous one. Each holds its decoded pixels (about 7 MiB for a
/// photo fitted to a 1549-pixel card, `peep_viewer`'s `AHEAD_MAX_BYTES` at most) while the card is open.
pub(crate) const MAX_AHEAD: usize = 2;

#[derive(Default)]
pub(crate) struct Ahead {
    /// The files the host named, nearest first.
    wanted: Vec<PathBuf>,
    opened: Vec<Entry>,
}

struct Entry {
    path: PathBuf,
    /// The file's stamp as it was read, so a change since makes it open fresh.
    stamp: Option<watch::Stamp>,
    /// None for a file that isn't a still picture: it is looked at once and opens when shown.
    content: Option<Box<dyn Content>>,
}

impl Ahead {
    /// Names the files an arrow may show next, nearest first; any read ahead for files no longer named go.
    fn want(&mut self, mut paths: Vec<PathBuf>) {
        paths.truncate(MAX_AHEAD);
        self.opened.retain(|entry| paths.contains(&entry.path));
        self.wanted = paths;
    }

    /// The content read ahead for `path`, if its file hasn't changed since. Only a file that was read ahead is
    /// looked at again (its stamp), so a step to anything else touches no file here.
    fn take(&mut self, path: &Path) -> Option<Box<dyn Content>> {
        let at = self.opened.iter().position(|entry| entry.path == path)?;
        let entry = self.opened.remove(at);
        let content = entry.content?;
        (entry.stamp.is_some() && entry.stamp == watch::stamp_of(path)).then_some(content)
    }

    /// Whether a read-ahead decode is still running (`Content::decoding`: still on its worker, however long the card
    /// would hold for it).
    fn decoding(&self) -> bool {
        self.opened.iter().filter_map(|entry| entry.content.as_ref()).any(|content| content.decoding())
    }

    /// The next file named but not yet looked at, if no decode is running.
    fn next_to_open(&self) -> Option<PathBuf> {
        if self.decoding() {
            return None;
        }
        self.wanted.iter().find(|path| !self.opened.iter().any(|entry| &entry.path == *path)).cloned()
    }

    /// When a running read-ahead decode should be looked at again.
    fn due(&self) -> Option<Instant> {
        self.opened
            .iter()
            .filter_map(|entry| entry.content.as_ref())
            .filter(|content| content.decoding())
            .filter_map(|c| c.due())
            .min()
    }
}

impl<T> Card<T> {
    /// Names the files an arrow may show next, nearest first (at most `MAX_AHEAD` are used). While the card rests on
    /// a complete frame, the still pictures among them are opened and decoded one at a time, and a step to one of
    /// them (`set_content` with its file) takes that content instead of opening the file again. An empty list drops
    /// them all.
    pub fn read_ahead(&mut self, paths: Vec<PathBuf>) {
        self.ahead.want(paths);
    }

    /// The content read ahead for the file a step goes to, if any (`set_content`).
    pub(super) fn take_ahead(&mut self, file: Option<&Path>) -> Option<Box<dyn Content>> {
        self.ahead.take(file?)
    }

    /// Called each turn: opens the next named picture once the card shows a complete frame and is otherwise idle
    /// (no step waiting, no edit or trim, not closing), so reading ahead never competes with what is on screen.
    pub(super) fn read_ahead_when_idle(&mut self) {
        let idle = self.shown
            && self.cloaked_until_ready.is_none()
            && self.close_at.is_none()
            && self.next.is_none()
            && self.editing.is_none()
            && self.trimming.is_none()
            && self.content.ready();
        if !idle {
            return;
        }
        let Some(path) = self.ahead.next_to_open() else { return };
        // Anything but a local picture (a network path above all) is only noted, never touched on this thread.
        let (stamp, content) = if peep_viewer::reads_ahead(&path) {
            let stamp = watch::stamp_of(&path);
            (stamp, peep_viewer::open_ahead(&self.gfx, &path, self.room_for_next(), self.layout.scale))
        } else {
            (None, None)
        };
        self.ahead.opened.push(Entry { path, stamp, content });
    }

    /// When a read-ahead decode needs a look (`tick`'s turns).
    pub(super) fn ahead_due(&self) -> Option<Instant> {
        self.ahead.due()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use peep_viewer::{Gfx, Size};
    use windows::{Win32::Graphics::Direct2D::ID2D1DeviceContext, core::Result};

    /// Content that has decoded (true) or is still decoding (false), as a picture read ahead is. A picture still
    /// decoding stays `ready` false only until the host's hold ends, so `decoding` is what counts.
    struct Picture(bool);

    impl Content for Picture {
        fn fit(&self, room: Size, _scale: f32) -> Size {
            room
        }
        fn draw(&mut self, _gfx: &Gfx, _dc: &ID2D1DeviceContext, _size: Size) -> Result<()> {
            Ok(())
        }
        fn ready(&self) -> bool {
            true
        }
        fn decoding(&self) -> bool {
            !self.0
        }
    }

    fn entry(path: &Path, ready: bool) -> Entry {
        Entry { path: path.to_path_buf(), stamp: watch::stamp_of(path), content: Some(Box::new(Picture(ready))) }
    }

    #[test]
    fn names_at_most_two_and_drops_the_rest() {
        let mut ahead = Ahead::default();
        let (a, b, c) = (PathBuf::from("a.jpg"), PathBuf::from("b.jpg"), PathBuf::from("c.jpg"));
        ahead.want(vec![a.clone(), b.clone(), c.clone()]);
        assert_eq!(ahead.wanted, vec![a.clone(), b.clone()]);
        ahead.opened.push(entry(&a, true));
        ahead.opened.push(entry(&b, true));
        // A step to `b`: its neighbors are `c` and `a`; `b` itself is no longer wanted.
        ahead.want(vec![c.clone(), a.clone()]);
        let left: Vec<_> = ahead.opened.iter().map(|e| e.path.clone()).collect();
        assert_eq!(left, vec![a]);
        assert_eq!(ahead.next_to_open(), Some(c));
    }

    #[test]
    fn opens_one_at_a_time() {
        let mut ahead = Ahead::default();
        let (a, b) = (PathBuf::from("a.jpg"), PathBuf::from("b.jpg"));
        ahead.want(vec![a.clone(), b.clone()]);
        assert_eq!(ahead.next_to_open(), Some(a.clone()));
        ahead.opened.push(entry(&a, false));
        assert_eq!(ahead.next_to_open(), None, "the first is still decoding");
        ahead.opened[0].content = Some(Box::new(Picture(true)));
        assert_eq!(ahead.next_to_open(), Some(b));
    }

    #[test]
    fn a_changed_file_opens_fresh() {
        let dir = std::env::temp_dir().join(format!("preview-card-ahead-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("photo.jpg");
        std::fs::write(&file, b"one").unwrap();
        let mut ahead = Ahead::default();
        ahead.want(vec![file.clone()]);
        ahead.opened.push(entry(&file, true));
        assert!(ahead.take(&file).is_some(), "unchanged: the read-ahead content is used");
        ahead.opened.push(entry(&file, true));
        std::fs::write(&file, b"changed, longer").unwrap();
        assert!(ahead.take(&file).is_none(), "changed since: opened again");
        assert!(ahead.take(Path::new("never-read.jpg")).is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
