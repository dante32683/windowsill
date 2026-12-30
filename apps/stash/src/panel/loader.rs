//! Row thumbnails, copied picture files' shell thumbnails, and shell icons, loaded off the window thread. Reading a
//! file, decoding a PNG, and the shell's icon and thumbnail calls (which can block on a slow disk or a dead share)
//! used to run inside draw; now draw asks for what it lacks, shows a placeholder, and picks up the pixels when the
//! worker's answer wakes the window.
//!
//! `Panel::prefetch` here picks which pictures to ask for: the rows in view and the ones scrolling into it.
//!
//! One worker thread runs only while requests are queued and ends when the queue is empty, so an idle panel
//! holds no thread. The panel makes Direct2D bitmaps from the pixels (`Panel::absorb`), since those need its
//! device context.

use super::{AHEAD_MAX, AHEAD_MIN, ICON_CACHE_MAX, LOOKAHEAD_S, Panel, cache_window};
use crate::rows::{self, FILE_THUMB_W, picture_height};
use crate::store::{Body, History};
use crate::{icons, image};
use std::{
    collections::{HashSet, VecDeque},
    path::PathBuf,
    sync::{Arc, Mutex, MutexGuard},
};
use windows::Win32::System::Com::{COINIT_APARTMENTTHREADED, CoInitializeEx, CoUninitialize};
use windows::Win32::{
    Foundation::{HWND, LPARAM, WPARAM},
    Graphics::Direct2D::ID2D1DeviceContext,
    UI::WindowsAndMessaging::{PostMessageW, WM_APP},
};

/// The loader's wake: a thumbnail or icon finished loading off the window thread (`loader.rs`).
pub const WM_LOADED: u32 = WM_APP + 16;

/// Posts `WM_LOADED` to `host`. The loader coalesces wakes, so one post covers every answer until the panel takes them.
fn post_loaded(host: isize) {
    // SAFETY: posting to a window handle is safe from any thread; a closed window just fails.
    if unsafe { PostMessageW(Some(HWND(host as *mut _)), WM_LOADED, WPARAM(0), LPARAM(0)) }.is_err() {
        // Nothing to wake; the next draw takes the answers anyway.
        crate::app::log("loader: couldn't wake the panel");
    }
}

/// The wake the loader calls from its worker: posts `WM_LOADED` to `host`.
pub fn wake(host: HWND) -> impl Fn() + Send + Sync + 'static {
    let host = host.0 as isize;
    move || post_loaded(host)
}

impl Panel {
    /// A thumbnail or icon finished loading: redraw to show it.
    pub fn loaded(&mut self) {
        self.dirty = true;
    }

    /// Takes the loader's answers into the bitmap caches. Runs in draw, which has the device context to make the
    /// bitmaps; the pixels are already decoded, so this is only an upload.
    pub(super) fn absorb(&mut self, dc: &ID2D1DeviceContext) {
        for (key, raw) in self.loader.take_done() {
            let bitmap = raw.and_then(|r| Self::bitmap(dc, r.width, r.height, &r.bgra));
            match key {
                Key::Thumb(hash) => {
                    self.thumbs.insert(hash, bitmap);
                }
                Key::File(key) => {
                    self.file_thumbs.insert(key, bitmap);
                }
                Key::Icon(path) => {
                    self.icons.insert(path, bitmap);
                }
            }
        }
    }

    /// Asks the loader for the thumbnails of the rows in view and of the rows the list is heading toward, nearest
    /// first, and drops the ones far from both.
    pub(super) fn prefetch(&mut self, history: &History) {
        let (shown, drawn) = (self.rows_at(self.scroll.target), self.rows_at(self.scroll.value));
        let n = ((self.scroll_speed.abs() * LOOKAHEAD_S).ceil() as usize).clamp(AHEAD_MIN, AHEAD_MAX);
        let up = self.scroll_speed < 0.0;
        let ahead = if up { shown.start.saturating_sub(n)..shown.start } else { shown.end..(shown.end + n).min(self.rows.len()) };
        let rows = &self.rows;
        let slot = self.file_thumb_px();
        let missing = &self.missing;
        let wish_at = |i: usize| {
            let e = history.get(rows[i].id)?;
            match &e.body {
                Body::Image { hash, .. } => Some(Wanted::Image(*hash)),
                // A file that's gone has no picture to ask for; its row shows the dimmed icon.
                Body::Files { paths } if rows::shows_thumbnail(paths) && missing.count(e.id) == 0 => {
                    let path = paths[0].clone();
                    Some(Wanted::File { key: file_key(&path, e.time, slot.0), path, width: slot.0, height: slot.1 })
                }
                _ => None,
            }
        };
        let mut order: Vec<usize> = shown.clone().collect();
        if up {
            order.extend(ahead.clone().rev());
        } else {
            order.extend(ahead.clone());
        }
        let wanted: Vec<Wanted> = order.into_iter().filter_map(wish_at).collect();
        let window = cache_window(&shown, &drawn, &ahead, rows.len());
        let (mut keep, mut keep_files) = (HashSet::new(), HashSet::new());
        for wish in window.clone().filter_map(wish_at) {
            match wish {
                Wanted::Image(hash) => keep.insert(hash),
                Wanted::File { key, .. } => keep_files.insert(key),
            };
        }
        // Text layouts follow the same window; rows still fading out keep theirs for their last frames.
        let near: HashSet<u64> = rows[window].iter().map(|row| row.id).chain(self.exiting.iter().map(|r| r.entry.id)).collect();
        self.texts.retain(|id, _| near.contains(id));
        self.thumbs.retain(|h, _| keep.contains(h));
        self.file_thumbs.retain(|k, _| keep_files.contains(k));
        if self.icons.len() > ICON_CACHE_MAX {
            self.icons.clear();
        }
        // The loader reads and decodes them off this thread, nearest first, and wakes the window as each arrives;
        // until then the row draws its image placeholder.
        let unloaded: Vec<Wanted> = wanted
            .into_iter()
            .filter(|wish| match wish {
                Wanted::Image(hash) => !self.thumbs.contains_key(hash),
                Wanted::File { key, .. } => !self.file_thumbs.contains_key(key),
            })
            .collect();
        self.loader.want_thumbs(&self.data_dir, unloaded);
    }

    /// A file row's picture slot in pixels at the panel's scale: the size the shell's thumbnail is asked to fit.
    pub(super) fn file_thumb_px(&self) -> (u32, u32) {
        let px = |dip: f32| (dip * self.scale).ceil() as u32;
        (px(FILE_THUMB_W), px(picture_height()))
    }
}

/// What a request is for. An icon's key is its lowercased path, as the panel's icon cache is keyed; a file
/// thumbnail's is `file_key`'s.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Key {
    Thumb(u64),
    File(String),
    Icon(String),
}

impl Key {
    /// Thumbnails (stored and shell) are asked for by the view; icons are asked for one by one by draw.
    fn is_picture(&self) -> bool {
        matches!(self, Key::Thumb(_) | Key::File(_))
    }
}

/// The file-thumbnail cache key: the lowercased path, the time the entry was last copied (copying a changed file
/// again gives it a fresh picture; the file's own modified time would need a disk read on the window thread), and
/// the slot's pixel width (a scale change asks again at the new size).
pub fn file_key(path: &std::path::Path, copied: u64, width: u32) -> String {
    format!("{}|{copied}|{width}", path.to_string_lossy().to_lowercase())
}

/// A picture the view wants, nearest first: a stored image's thumbnail, or the shell's thumbnail of a copied
/// picture file at the slot's pixel size.
pub enum Wanted {
    Image(u64),
    File { key: String, path: PathBuf, width: u32, height: u32 },
}

/// Premultiplied BGRA pixels, the layout Direct2D bitmaps take.
pub struct Raw {
    pub width: u32,
    pub height: u32,
    pub bgra: Vec<u8>,
}

struct Request {
    key: Key,
    source: Source,
}

/// Where a request's pixels come from.
enum Source {
    /// A stored image's thumbnail PNG.
    Png(PathBuf),
    /// The shell's thumbnail of a picture file, fitted to `width` by `height` pixels.
    Shell { path: PathBuf, width: u32, height: u32 },
    /// The shell icon for a path, as the panel was given it, and whether the file is known to exist.
    Icon { path: String, exists: bool },
}

#[derive(Default)]
struct Shared {
    queue: VecDeque<Request>,
    inflight: Option<Key>,
    done: Vec<(Key, Option<Raw>)>,
    running: bool,
    /// A wake is out and the panel hasn't taken `done` since, so the next answer needn't post another.
    notified: bool,
}

impl Shared {
    fn known(&self, key: &Key) -> bool {
        self.inflight.as_ref() == Some(key) || self.queue.iter().any(|r| r.key == *key) || self.done.iter().any(|(k, _)| k == key)
    }
}

/// The panel's handle on the worker.
pub struct Loader {
    shared: Arc<Mutex<Shared>>,
    /// Wakes the window thread after an answer arrives.
    wake: Arc<dyn Fn() + Send + Sync>,
}

impl Loader {
    pub fn new(wake: impl Fn() + Send + Sync + 'static) -> Self {
        Self { shared: Arc::default(), wake: Arc::new(wake) }
    }

    fn lock(&self) -> MutexGuard<'_, Shared> {
        self.shared.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Makes `wanted` (in order, nearest first) the pictures waiting to load, replacing any still queued: rows the
    /// list has scrolled away from aren't worth decoding. One already loading or answered stays.
    pub fn want_thumbs(&self, data_dir: &std::path::Path, wanted: Vec<Wanted>) {
        let mut shared = self.lock();
        shared.queue.retain(|r| !r.key.is_picture());
        for wish in wanted {
            let (key, source) = match wish {
                Wanted::Image(hash) => (Key::Thumb(hash), Source::Png(crate::store::thumb_path(data_dir, hash))),
                Wanted::File { key, path, width, height } => (Key::File(key), Source::Shell { path, width, height }),
            };
            if !shared.known(&key) {
                shared.queue.push_back(Request { key, source });
            }
        }
        self.start(&mut shared);
    }

    /// Queues the shell icon for `path` unless it is already queued, loading, or answered.
    pub fn want_icon(&self, path: &str, exists: bool) {
        let mut shared = self.lock();
        let key = Key::Icon(path.to_lowercase());
        if shared.known(&key) {
            return;
        }
        shared.queue.push_back(Request { key, source: Source::Icon { path: path.to_owned(), exists } });
        self.start(&mut shared);
    }

    /// The answers that arrived since the last call. A failed load is `None`.
    pub fn take_done(&self) -> Vec<(Key, Option<Raw>)> {
        let mut shared = self.lock();
        shared.notified = false;
        std::mem::take(&mut shared.done)
    }

    /// Forgets everything queued and answered (the panel released its caches). A load already running still
    /// answers once; the answer is a correct bitmap for its key and is kept or dropped like any other.
    pub fn clear(&self) {
        let mut shared = self.lock();
        shared.queue.clear();
        shared.done.clear();
    }

    /// Starts the worker if it isn't running. Called with the lock held, so a worker that just found the queue
    /// empty can't exit unseen.
    fn start(&self, shared: &mut Shared) {
        if shared.running || shared.queue.is_empty() {
            return;
        }
        shared.running = true;
        let (state, wake) = (self.shared.clone(), self.wake.clone());
        let spawned = std::thread::Builder::new().name("stash loader".into()).spawn(move || work(&state, &*wake));
        if spawned.is_err() {
            shared.running = false;
        }
    }
}

fn work(state: &Mutex<Shared>, wake: &(dyn Fn() + Send + Sync)) {
    // The shell's icon calls want an apartment; a failure to initialize only costs the icons.
    // SAFETY: paired with `CoUninitialize` below when it succeeded.
    let com = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) }.is_ok();
    loop {
        let request = {
            let mut shared = state.lock().unwrap_or_else(|e| e.into_inner());
            match shared.queue.pop_front() {
                Some(request) => {
                    shared.inflight = Some(request.key.clone());
                    request
                }
                None => {
                    shared.running = false;
                    break;
                }
            }
        };
        let raw = load(&request);
        let post = {
            let mut shared = state.lock().unwrap_or_else(|e| e.into_inner());
            shared.inflight = None;
            shared.done.push((request.key, raw));
            !std::mem::replace(&mut shared.notified, true)
        };
        if post {
            wake();
        }
    }
    if com {
        // SAFETY: this thread's successful `CoInitializeEx` above.
        unsafe { CoUninitialize() };
    }
}

fn load(request: &Request) -> Option<Raw> {
    match &request.source {
        Source::Png(file) => {
            let pixels = image::decode_png(&std::fs::read(file).ok()?)?;
            Some(Raw { width: pixels.width, height: pixels.height, bgra: pixels.premultiplied_bgra() })
        }
        Source::Shell { path, width, height } => {
            let thumb = icons::thumbnail(path, *width, *height)?;
            Some(Raw { width: thumb.width, height: thumb.height, bgra: thumb.bgra })
        }
        Source::Icon { path, exists } => {
            let icon = icons::for_path(std::path::Path::new(path), *exists)?;
            Some(Raw { width: icons::SIZE, height: icons::SIZE, bgra: icon.bgra })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        sync::atomic::{AtomicUsize, Ordering},
        time::{Duration, Instant},
    };

    /// Waits for `count` answers, collecting them.
    fn wait_for(loader: &Loader, count: usize) -> Vec<(Key, Option<Raw>)> {
        let mut got = Vec::new();
        let deadline = Instant::now() + crate::UNHURRIED;
        while got.len() < count && Instant::now() < deadline {
            got.extend(loader.take_done());
            std::thread::sleep(Duration::from_millis(5));
        }
        got
    }

    fn write_thumb(dir: &std::path::Path, hash: u64) {
        std::fs::create_dir_all(dir.join("images")).unwrap();
        let pixels = image::Pixels { width: 2, height: 1, rgba: vec![255, 0, 0, 255, 0, 255, 0, 128] };
        std::fs::write(crate::store::thumb_path(dir, hash), image::encode_png(&pixels).unwrap()).unwrap();
    }

    #[test]
    fn thumbnails_load_on_the_worker_and_wake_the_window_once_per_batch() {
        let dir = std::env::temp_dir().join(format!("stash-loader-test-{}", std::process::id()));
        write_thumb(&dir, 1);
        write_thumb(&dir, 2);
        let wakes = Arc::new(AtomicUsize::new(0));
        let loader = Loader::new({
            let wakes = wakes.clone();
            move || {
                wakes.fetch_add(1, Ordering::SeqCst);
            }
        });
        // 3 has no file: a failed load answers None rather than never answering.
        loader.want_thumbs(&dir, vec![Wanted::Image(1), Wanted::Image(2), Wanted::Image(3)]);
        let mut done = wait_for(&loader, 3);
        done.sort_by_key(|(key, _)| format!("{key:?}"));
        assert_eq!(done.len(), 3);
        let first = done[0].1.as_ref().unwrap();
        assert_eq!((first.width, first.height), (2, 1));
        // The second pixel is half transparent green, premultiplied.
        assert_eq!(first.bgra, vec![0, 0, 255, 255, 0, 128, 0, 128]);
        assert!(done[2].1.is_none());
        assert!(wakes.load(Ordering::SeqCst) >= 1);
        // Asked again, an answered key is requested again only once the panel has taken it.
        loader.want_thumbs(&dir, vec![Wanted::Image(1)]);
        assert_eq!(wait_for(&loader, 1).len(), 1);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_new_wish_list_replaces_thumbnails_still_queued_and_clear_forgets_answers() {
        let loader = Loader::new(|| {});
        {
            // Queue without a worker: hold the lock state directly.
            let mut shared = loader.lock();
            shared.running = true;
            let none = || Source::Png(PathBuf::new());
            for hash in [1, 2, 3] {
                shared.queue.push_back(Request { key: Key::Thumb(hash), source: none() });
            }
            shared.queue.push_back(Request { key: Key::File("c:\\old.png".into()), source: none() });
            shared.queue.push_back(Request { key: Key::Icon("c:\\a".into()), source: none() });
        }
        let file = |name: &str| Wanted::File { key: name.into(), path: PathBuf::from(name), width: 1, height: 1 };
        loader.want_thumbs(std::path::Path::new("none"), vec![Wanted::Image(3), file("c:\\new.png"), Wanted::Image(4)]);
        let keys: Vec<Key> = loader.lock().queue.iter().map(|r| r.key.clone()).collect();
        // Stored and file thumbnails share one nearest-first queue; icons stay queued.
        assert_eq!(keys, vec![Key::Icon("c:\\a".into()), Key::Thumb(3), Key::File("c:\\new.png".into()), Key::Thumb(4)]);
        // The same icon in another case is already queued.
        loader.want_icon("C:\\A", true);
        assert_eq!(loader.lock().queue.len(), 4);
        loader.clear();
        assert!(loader.lock().queue.is_empty());
    }

    #[test]
    fn file_keys_ignore_case_and_change_with_a_new_copy_or_a_new_size() {
        let key = |path: &str, copied, width| file_key(std::path::Path::new(path), copied, width);
        assert_eq!(key(r"C:\Photos\A.JPG", 5, 120), key(r"c:\photos\a.jpg", 5, 120));
        assert_ne!(key(r"C:\Photos\A.JPG", 5, 120), key(r"C:\Photos\A.JPG", 6, 120));
        assert_ne!(key(r"C:\Photos\A.JPG", 5, 120), key(r"C:\Photos\A.JPG", 5, 240));
    }
}
