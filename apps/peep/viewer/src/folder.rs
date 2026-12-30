//! Folder metadata stays in a reserved slot; scanning belongs to this preview and stops on drop.
use crate::{Click, Content, Gfx, NavKey, Scrollbar, Size, Slide, Span, fallback::Fallback, gfx, style};
use std::{
    cmp::Ordering,
    fs::{self, Metadata},
    os::windows::fs::MetadataExt,
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering as AtomicOrdering},
        mpsc::{self, Receiver},
    },
    time::{Duration, Instant},
};
use windows::{
    Win32::{
        Graphics::{
            Direct2D::{D2D1_ANTIALIAS_MODE_PER_PRIMITIVE, ID2D1DeviceContext},
            DirectWrite::{
                DWRITE_FONT_WEIGHT_NORMAL, DWRITE_PARAGRAPH_ALIGNMENT_CENTER, DWRITE_TEXT_ALIGNMENT_TRAILING, DWRITE_TRIMMING,
                DWRITE_TRIMMING_GRANULARITY_CHARACTER, DWRITE_WORD_WRAPPING_NO_WRAP, IDWriteTextFormat,
            },
        },
        Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT,
    },
    core::Result,
};
use windows_numerics::Matrix3x2;
const MAX_ROWS: usize = 200;
const MAX_ENTRIES: usize = 200_000;
const SCAN_TIME: Duration = Duration::from_secs(3);
const MAX_DEPTH: usize = 64;
const MAX_PENDING_BYTES: usize = 8 * 1024 * 1024;
const MAX_NAME_CHARS: usize = 512;
#[derive(Debug)]
struct Entry {
    name: String,
    directory: bool,
    size: Option<u64>,
}
fn order(a: &Entry, b: &Entry) -> Ordering {
    (!a.directory, a.name.to_lowercase(), &a.name).cmp(&(!b.directory, b.name.to_lowercase(), &b.name))
}
fn insert(rows: &mut Vec<Entry>, row: Entry) {
    let at = rows.binary_search_by(|other| order(other, &row)).unwrap_or_else(|at| at);
    if at < MAX_ROWS {
        rows.insert(at, row);
        rows.truncate(MAX_ROWS);
    }
}
fn display_name(path: &Path) -> String {
    let source = path.file_name().unwrap_or_default().to_string_lossy();
    let mut chars = source.chars().map(|c| if c.is_control() { ' ' } else { c });
    let mut name: String = chars.by_ref().take(MAX_NAME_CHARS).collect();
    if chars.next().is_some() {
        name.push('…');
    }
    name
}
fn reparse(m: &Metadata) -> bool {
    m.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0 || m.file_type().is_symlink()
}
#[derive(Default, Debug)]
struct Count {
    items: usize,
    bytes: u64,
    limited: bool,
    failed: bool,
}
impl Count {
    fn label(&self) -> String {
        // Nothing was read, so nothing is known: not a count of none (the list says why).
        if self.items == 0 && (self.failed || self.limited) {
            return style::UNKNOWN_VALUE.into();
        }
        let size = gfx::bytes(self.bytes);
        if self.limited {
            // Pending directories may be empty. Use a strict lower bound that is true even then.
            format!("More than {} items, at least {size}", self.items - 1)
        } else if self.failed {
            format!("At least {} items, {size} · Couldn't finish counting", self.items)
        } else {
            format!("{} {}, {size}", self.items, if self.items == 1 { "item" } else { "items" })
        }
    }
}
struct Listing {
    rows: Vec<Entry>,
    omitted: bool,
    failed: bool,
}
impl Listing {
    /// The entries plus a closing note when some are missing. With no entries, the one line is `empty_label`, which
    /// already says what failed or was left out.
    fn shown_rows(&self) -> usize {
        if self.rows.is_empty() { 1 } else { self.rows.len() + usize::from(self.omitted || self.failed) }
    }
    fn empty_label(&self) -> &'static str {
        if self.failed {
            "Couldn't read this folder"
        } else if self.omitted {
            "No items could be read"
        } else {
            "This folder is empty"
        }
    }
}
enum Message {
    Listing(Listing),
    Count(Count),
}
#[derive(Clone, Copy)]
struct Limits {
    entries: usize,
    time: Duration,
    depth: usize,
    pending_bytes: usize,
}
const LIMITS: Limits = Limits { entries: MAX_ENTRIES, time: SCAN_TIME, depth: MAX_DEPTH, pending_bytes: MAX_PENDING_BYTES };
fn scan(root: &Path, cancel: &AtomicBool, limits: Limits, listing_ready: impl FnOnce(Listing)) -> Count {
    let mut count = Count::default();
    // The root is what the user chose, so a junction or symlink there is followed, once: its target's first level
    // is listed. Everything below the root is checked for reparse points and never followed.
    if !fs::metadata(root).is_ok_and(|m| m.is_dir()) {
        listing_ready(Listing { rows: Vec::new(), omitted: false, failed: true });
        count.failed = true;
        return count;
    }
    let started = Instant::now();
    let mut inspected = 0;
    let mut pending = vec![(root.to_path_buf(), 0)];
    let mut pending_bytes = root.as_os_str().len() * size_of::<u16>();
    let mut rows = Vec::new();
    let mut direct_count = 0;
    let mut listing_ready = Some(listing_ready);
    while let Some((path, depth)) = pending.pop() {
        pending_bytes = pending_bytes.saturating_sub(path.as_os_str().len() * size_of::<u16>());
        if cancel.load(AtomicOrdering::Relaxed) {
            return count;
        }
        if started.elapsed() >= limits.time {
            count.limited = true;
            break;
        }
        // Recheck queued paths before opening; never deliberately enumerate a reparse point.
        let Ok(metadata) = fs::symlink_metadata(&path) else {
            count.failed = true;
            continue;
        };
        if depth > 0 && reparse(&metadata) {
            continue;
        }
        let directory = match fs::read_dir(&path) {
            Ok(directory) => directory,
            Err(_) => {
                count.failed = true;
                continue;
            }
        };
        for next in directory {
            if cancel.load(AtomicOrdering::Relaxed) {
                return count;
            }
            if inspected == limits.entries || started.elapsed() >= limits.time {
                count.limited = true;
                break;
            }
            inspected += 1;
            let Ok(entry) = next else {
                count.failed = true;
                continue;
            };
            let path = entry.path();
            let Ok(metadata) = fs::symlink_metadata(&path) else {
                count.failed = true;
                continue;
            };
            if reparse(&metadata) {
                continue;
            }
            let directory = metadata.is_dir();
            if !directory && !metadata.is_file() {
                continue;
            }
            count.items += 1;
            if !directory {
                count.bytes = count.bytes.saturating_add(metadata.len());
            }
            if depth == 0 {
                direct_count += 1;
                insert(&mut rows, Entry { name: display_name(&path), directory, size: (!directory).then_some(metadata.len()) });
            }
            if directory {
                let bytes = path.as_os_str().len() * size_of::<u16>();
                if depth >= limits.depth || pending_bytes.saturating_add(bytes) > limits.pending_bytes {
                    count.limited = true;
                } else {
                    pending_bytes += bytes;
                    pending.push((path, depth + 1));
                }
            }
        }
        if depth == 0
            && let Some(send) = listing_ready.take()
        {
            send(Listing {
                rows: std::mem::take(&mut rows),
                omitted: direct_count > MAX_ROWS || count.limited,
                failed: count.failed,
            });
        }
        if inspected == limits.entries || started.elapsed() >= limits.time {
            count.limited |= !pending.is_empty();
            break;
        }
    }
    if let Some(send) = listing_ready {
        send(Listing { rows, omitted: count.limited, failed: count.failed });
    }
    count
}
/// The list's text styles, the same as the archive tree's: body names, small dim details, a right-aligned size
/// column, and the icon font for the row glyphs.
struct Formats {
    name: IDWriteTextFormat,
    detail: IDWriteTextFormat,
    number: IDWriteTextFormat,
    icon: IDWriteTextFormat,
}
pub struct Folder {
    fallback: Fallback,
    receiver: Option<Receiver<Message>>,
    cancel: Arc<AtomicBool>,
    listing: Option<Listing>,
    count: Option<Count>,
    formats: Option<Formats>,
    top: f32,
    glide: crate::wheel::Glide,
    bar: Scrollbar,
    next_poll: Instant,
    pointer: Option<(f32, f32)>,
}
impl Folder {
    pub fn open(gfx: &Gfx, path: &Path) -> Self {
        let (sender, receiver) = mpsc::channel();
        let cancel = Arc::new(AtomicBool::new(false));
        let worker_cancel = cancel.clone();
        let path_owned = path.to_path_buf();
        let worker = std::thread::Builder::new().name("peep-folder".into()).spawn(move || {
            let count = scan(&path_owned, &worker_cancel, LIMITS, |listing| {
                let _ = sender.send(Message::Listing(listing));
            });
            if !worker_cancel.load(AtomicOrdering::Relaxed) {
                let _ = sender.send(Message::Count(count));
            }
        });
        let failed = worker.is_err();
        let mut folder = Self {
            fallback: Fallback::new(gfx, path),
            receiver: (!failed).then_some(receiver),
            cancel,
            listing: None,
            count: failed.then_some(Count { failed: true, ..Default::default() }),
            formats: None,
            top: 0.0,
            glide: crate::wheel::Glide::default(),
            bar: Scrollbar::default(),
            next_poll: Instant::now() + Duration::from_millis(style::LOAD_POLL_MS),
            pointer: None,
        };
        // Wait briefly for the first-level listing so the card is sized to it (see `fit`). A folder that is slower
        // than this fills in later.
        let first =
            folder.receiver.as_ref().and_then(|r| r.recv_timeout(Duration::from_millis(style::FOLDER_LISTING_WAIT_MS)).ok());
        if let Some(message) = first
            && folder.take(message)
        {
            folder.receiver = None;
        }
        folder
    }
    /// Stores one message from the scan; true once the scan has finished.
    fn take(&mut self, message: Message) -> bool {
        match message {
            Message::Listing(listing) => {
                self.listing = Some(listing);
                false
            }
            Message::Count(count) => {
                self.count = Some(count);
                true
            }
        }
    }
    fn poll(&mut self) {
        self.next_poll = Instant::now() + Duration::from_millis(style::LOAD_POLL_MS);
        let Some(receiver) = self.receiver.take() else { return };
        let mut finished = false;
        loop {
            match receiver.try_recv() {
                Ok(message) => finished |= self.take(message),
                Err(mpsc::TryRecvError::Empty) => break,
                Err(mpsc::TryRecvError::Disconnected) => {
                    if self.count.is_none() {
                        self.count = Some(Count { failed: true, ..Default::default() });
                    }
                    finished = true;
                    break;
                }
            }
        }
        if !finished {
            self.receiver = Some(receiver);
        }
    }
    fn fallback_size(size: Size) -> Size {
        Size { w: size.w, h: style::FOLDER_FALLBACK_H }
    }
    fn list_top() -> f32 {
        style::FOLDER_FALLBACK_H + style::FOLDER_SUMMARY_H + style::FOLDER_LIST_HEADER_H
    }
    fn rows(&self) -> usize {
        self.listing.as_ref().map_or(1, Listing::shown_rows)
    }
    fn height(&self) -> f32 {
        Self::list_top() + self.rows() as f32 * style::FOLDER_ROW_H + style::TEXT_PAD
    }
    fn scroll(&mut self, top: f32, size: Size) -> bool {
        let next = top.clamp(0.0, (self.height() - size.h).max(0.0));
        if next == self.top {
            return false;
        }
        self.top = next;
        self.fallback.hover(self.pointer.map(|(x, y)| (x, y + self.top)), Self::fallback_size(size));
        self.bar.poke();
        true
    }
    fn make_formats(gfx: &Gfx) -> Result<Formats> {
        let name = gfx.format(style::UI_FONT, style::BODY_SIZE, DWRITE_FONT_WEIGHT_NORMAL)?;
        let detail = gfx.format(style::UI_FONT, style::SMALL_SIZE, DWRITE_FONT_WEIGHT_NORMAL)?;
        let number = gfx.format(style::UI_FONT, style::SMALL_SIZE, DWRITE_FONT_WEIGHT_NORMAL)?;
        let icon = gfx.format(style::ICON_FONT, style::SMALL_SIZE, DWRITE_FONT_WEIGHT_NORMAL)?;
        // SAFETY: valid COM resources; the name format retains the ellipsis object.
        unsafe {
            for format in [&name, &detail, &number, &icon] {
                format.SetWordWrapping(DWRITE_WORD_WRAPPING_NO_WRAP)?;
                format.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_CENTER)?;
            }
            number.SetTextAlignment(DWRITE_TEXT_ALIGNMENT_TRAILING)?;
            let ellipsis = gfx.dwrite.CreateEllipsisTrimmingSign(&name)?;
            name.SetTrimming(
                &DWRITE_TRIMMING { granularity: DWRITE_TRIMMING_GRANULARITY_CHARACTER, ..Default::default() },
                &ellipsis,
            )?;
        }
        Ok(Formats { name, detail, number, icon })
    }
    /// What every draw starts with: takes in what the reader sent and advances the wheel's glide by a frame.
    fn begin_frame(&mut self, gfx: &Gfx, size: Size) -> Result<()> {
        self.poll();
        if self.formats.is_none() {
            self.formats = Some(Self::make_formats(gfx)?);
        }
        let gliding = self.glide.step(self.top.into());
        self.scroll(gliding.map_or(self.top, |y| y as f32), size);
        Ok(())
    }
    /// Draws the stretch `span` of the page (everything here scrolls: the icon card, the summary, and the list),
    /// with the content at `span.top` at the top of the drawing.
    fn draw_span(&mut self, gfx: &Gfx, dc: &ID2D1DeviceContext, size: Size, span: Span) -> Result<()> {
        let mut base = Matrix3x2::identity();
        // SAFETY: restore host transform and clip even when rendering fails.
        unsafe {
            dc.GetTransform(&mut base);
            dc.PushAxisAlignedClip(&gfx::rect(0.0, 0.0, size.w, span.height), D2D1_ANTIALIAS_MODE_PER_PRIMITIVE);
            dc.SetTransform(&(Matrix3x2::translation(0.0, -span.top as f32) * base));
        }
        let result = self.body(gfx, dc, size, span);
        unsafe {
            dc.SetTransform(&base);
            dc.PopAxisAlignedClip();
        }
        result
    }
    /// The page in its own coordinates (DIPs from its top); only the list rows inside `span` are drawn.
    fn body(&mut self, gfx: &Gfx, dc: &ID2D1DeviceContext, size: Size, span: Span) -> Result<()> {
        let (span_top, span_bottom) = (span.top as f32, span.top as f32 + span.height);
        self.fallback.draw(gfx, dc, Self::fallback_size(size))?;
        let formats = self.formats.as_ref().expect("formats initialized");
        let left = style::FOLDER_PAD_X;
        let right = size.w - left;
        let split = (right - style::FOLDER_SIZE_COL_W).max(left);
        let summary = self.count.as_ref().map(Count::label).unwrap_or_else(|| "Counting…".into());
        gfx::text(
            dc,
            &summary,
            &formats.detail,
            gfx::rect(left, style::FOLDER_FALLBACK_H, right, Self::list_top() - style::FOLDER_LIST_HEADER_H),
            style::TEXT_DIM,
        )?;
        let header_top = Self::list_top() - style::FOLDER_LIST_HEADER_H;
        gfx::text(dc, "Name", &formats.detail, gfx::rect(left, header_top, split, Self::list_top()), style::TEXT_DIM)?;
        gfx::text(dc, "Size", &formats.number, gfx::rect(split, header_top, right, Self::list_top()), style::TEXT_DIM)?;
        let first = ((span_top - Self::list_top()).max(0.0) / style::FOLDER_ROW_H).floor() as usize;
        let last = (((span_bottom - Self::list_top()).max(0.0) / style::FOLDER_ROW_H).ceil() as usize + 1).min(self.rows());
        for index in first..last {
            let y = Self::list_top() + index as f32 * style::FOLDER_ROW_H;
            let row = y + style::FOLDER_ROW_H;
            match &self.listing {
                Some(listing) if index < listing.rows.len() => {
                    let entry = &listing.rows[index];
                    let glyph = if entry.directory { style::LIST_FOLDER_GLYPH } else { style::LIST_FILE_GLYPH };
                    gfx::text(dc, glyph, &formats.icon, gfx::rect(left, y, left + style::LIST_ICON_W, row), style::TEXT_DIM)?;
                    gfx::text(
                        dc,
                        &entry.name,
                        &formats.name,
                        gfx::rect(left + style::LIST_ICON_W, y, split - style::TABLE_CELL_PAD_X, row),
                        style::TEXT,
                    )?;
                    let bytes = entry.size.map_or_else(|| style::UNKNOWN_VALUE.into(), gfx::bytes);
                    gfx::text(dc, &bytes, &formats.number, gfx::rect(split, y, right, row), style::TEXT_DIM)?;
                }
                // Status lines (empty, partial, still reading) take the name column without a glyph.
                Some(listing) => {
                    let note = if listing.rows.is_empty() && index == 0 {
                        listing.empty_label()
                    } else if listing.failed {
                        "Couldn't read some items"
                    } else {
                        "Only part of this folder is shown"
                    };
                    gfx::text(dc, note, &formats.name, gfx::rect(left, y, right, row), style::TEXT_DIM)?;
                }
                None => {
                    let note = if self.receiver.is_some() { "Reading folder…" } else { "Couldn't read this folder" };
                    gfx::text(dc, note, &formats.name, gfx::rect(left, y, right, row), style::TEXT_DIM)?;
                }
            }
        }
        Ok(())
    }
}
impl Drop for Folder {
    fn drop(&mut self) {
        self.cancel.store(true, AtomicOrdering::Relaxed);
    }
}
impl Content for Folder {
    fn kind(&self) -> crate::Kind {
        crate::Kind::Folder
    }
    fn set_name(&mut self, name: &str) {
        self.fallback.set_name(name);
    }
    fn fit(&self, room: Size, _: f32) -> Size {
        // Without the listing yet (a slow folder) the card takes the full height, since it doesn't resize when the
        // listing arrives.
        let h =
            if self.listing.is_some() { self.height().clamp(style::LIST_CARD_MIN_H, style::FOLDER_H) } else { style::FOLDER_H };
        Size { w: room.w.min(style::FOLDER_W), h: h.min(room.h) }
    }
    fn draw(&mut self, gfx: &Gfx, dc: &ID2D1DeviceContext, size: Size) -> Result<()> {
        self.begin_frame(gfx, size)?;
        self.draw_span(gfx, dc, size, Span { top: self.top.into(), height: size.h })?;
        self.bar.draw(dc, gfx::rect(0.0, 0.0, size.w, size.h), size.h, self.height(), self.top)
    }
    fn slide(&self) -> Option<Slide> {
        // A listing or count still arriving would change the page under the slide.
        if self.receiver.is_some() || self.formats.is_none() {
            return None;
        }
        self.glide.slide(self.top.into(), 0.0, 0.0)
    }
    fn draw_page(&mut self, gfx: &Gfx, dc: &ID2D1DeviceContext, size: Size, span: Span) -> Result<bool> {
        self.draw_span(gfx, dc, size, span).map(|()| true)
    }
    fn draw_overlay(&mut self, gfx: &Gfx, dc: &ID2D1DeviceContext, size: Size) -> Result<()> {
        self.begin_frame(gfx, size)?;
        self.bar.draw(dc, gfx::rect(0.0, 0.0, size.w, size.h), size.h, self.height(), self.top)
    }
    fn wheel(&mut self, n: f32, size: Size) -> bool {
        let (at, max) = (f64::from(self.top), f64::from((self.height() - size.h).max(0.0)));
        let turned = self.glide.target(at) - f64::from(crate::wheel::distance(n, style::FOLDER_ROW_H, size.h));
        match self.glide.turn(at, turned.clamp(0.0, max)) {
            crate::wheel::Turn::Still => false,
            crate::wheel::Turn::Jump(to) => self.scroll(to as f32, size),
            crate::wheel::Turn::Glide => true,
        }
    }
    fn key(&mut self, key: NavKey, size: Size) -> bool {
        let target = match key {
            NavKey::PageUp => self.top - size.h,
            NavKey::PageDown => self.top + size.h,
            NavKey::Home => 0.0,
            NavKey::End => f32::MAX,
            _ => return false,
        };
        self.scroll(target, size)
    }
    fn pointer_down(&mut self, x: f32, y: f32, size: Size) -> bool {
        self.fallback.pointer_down(x, y + self.top, Self::fallback_size(size))
    }
    fn pointer_up(&mut self, x: f32, y: f32, size: Size) -> Click {
        self.fallback.pointer_up(x, y + self.top, Self::fallback_size(size))
    }
    fn cancel_pointer(&mut self) -> bool {
        self.fallback.cancel_pointer()
    }
    fn double_click(&self, x: f32, y: f32, size: Size) -> bool {
        self.fallback.double_click(x, y + self.top, Self::fallback_size(size))
    }
    fn hover(&mut self, at: Option<(f32, f32)>, size: Size) -> bool {
        self.pointer = at;
        let changed = self.fallback.hover(at.map(|(x, y)| (x, y + self.top)), Self::fallback_size(size));
        let bar = at.is_some() && self.bar.poke();
        changed || bar
    }
    fn due(&self) -> Option<Instant> {
        [self.receiver.as_ref().map(|_| self.next_poll), self.bar.due(), self.glide.due()].into_iter().flatten().min()
    }
    fn facts(&self) -> Option<String> {
        // The dash of a folder that couldn't be read says nothing beside the name.
        self.count.as_ref().map(Count::label).filter(|label| label != style::UNKNOWN_VALUE)
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    /// The real limits but the time, for tests of what a scan finds: a loaded machine must not cut them short. The
    /// tests of each cap set that cap on top of these, so it is the one that stops the scan.
    const UNHURRIED_LIMITS: Limits = Limits { time: style::UNHURRIED, ..LIMITS };
    use std::sync::atomic::AtomicUsize;
    struct Fixture(PathBuf);
    impl Fixture {
        fn new() -> Self {
            static NEXT: AtomicUsize = AtomicUsize::new(0);
            let root = std::env::temp_dir().join(format!(
                "peep-folder-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, AtomicOrdering::Relaxed)
            ));
            fs::create_dir_all(&root).unwrap();
            Self(root)
        }
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
    #[test]
    fn sorted_prefix_is_folder_first_and_bounded() {
        let mut rows = Vec::new();
        for i in (0..MAX_ROWS + 10).rev() {
            insert(&mut rows, Entry { name: format!("{i:03}"), directory: false, size: Some(0) });
        }
        insert(&mut rows, Entry { name: "Folder".into(), directory: true, size: None });
        assert_eq!(rows.len(), MAX_ROWS);
        assert_eq!(rows[0].name, "Folder");
        assert_eq!(rows[1].name, "000");
    }
    #[test]
    fn scan_counts_recursive_bytes_and_empty_folders() {
        let root = Fixture::new();
        fs::create_dir(root.0.join("sub")).unwrap();
        fs::write(root.0.join("sub/a"), b"abc").unwrap();
        let count = scan(&root.0, &AtomicBool::new(false), UNHURRIED_LIMITS, |_| {});
        assert_eq!((count.items, count.bytes), (2, 3));
        assert!(!count.failed && !count.limited);
        assert_eq!(count.label(), "2 items, 3 bytes");
    }
    #[test]
    fn cancellation_entry_time_depth_and_frontier_caps_stop_work() {
        let root = Fixture::new();
        fs::create_dir(root.0.join("sub")).unwrap();
        fs::write(root.0.join("sub/a"), b"abc").unwrap();
        assert_eq!(scan(&root.0, &AtomicBool::new(true), UNHURRIED_LIMITS, |_| {}).items, 0);
        for limits in [
            Limits { entries: 1, ..UNHURRIED_LIMITS },
            Limits { time: Duration::ZERO, ..UNHURRIED_LIMITS },
            Limits { depth: 0, ..UNHURRIED_LIMITS },
            Limits { pending_bytes: 0, ..UNHURRIED_LIMITS },
        ] {
            assert!(scan(&root.0, &AtomicBool::new(false), limits, |_| {}).limited);
        }
    }
    #[test]
    fn symlinks_and_reparse_roots_are_not_followed() {
        let root = Fixture::new();
        let target = Fixture::new();
        fs::write(target.0.join("secret"), b"data").unwrap();
        // Windows Developer Mode or symlink privilege is needed; the gate's account may lack it.
        if std::os::windows::fs::symlink_dir(&target.0, root.0.join("link")).is_err() {
            return;
        }
        let count = scan(&root.0, &AtomicBool::new(false), UNHURRIED_LIMITS, |_| {});
        assert_eq!(count.items, 0);
        // A link as the chosen folder is followed once, to the target's own files.
        let count = scan(&root.0.join("link"), &AtomicBool::new(false), UNHURRIED_LIMITS, |_| {});
        assert_eq!((count.items, count.bytes, count.failed), (1, 4, false));
    }
    #[test]
    fn a_junction_root_lists_its_target_but_links_below_it_stay_unfollowed() {
        let root = Fixture::new();
        let target = Fixture::new();
        let beyond = Fixture::new();
        fs::write(target.0.join("a"), b"abc").unwrap();
        fs::write(beyond.0.join("hidden"), b"data").unwrap();
        // Junctions need no privilege, unlike symlinks. A failed mklink skips the test.
        let junction = |link: &Path, to: &Path| {
            std::process::Command::new("cmd")
                .args(["/C", "mklink", "/J"])
                .arg(link)
                .arg(to)
                .output()
                .is_ok_and(|o| o.status.success())
        };
        if !junction(&root.0.join("link"), &target.0) || !junction(&target.0.join("deeper"), &beyond.0) {
            return;
        }
        let mut listing = None;
        let count = scan(&root.0.join("link"), &AtomicBool::new(false), UNHURRIED_LIMITS, |l| listing = Some(l));
        assert_eq!((count.items, count.bytes, count.failed), (1, 3, false));
        let listing = listing.unwrap();
        assert!(!listing.failed);
        assert_eq!(listing.rows.iter().map(|r| r.name.as_str()).collect::<Vec<_>>(), ["a"]);
    }
    #[test]
    fn empty_missing_names_and_partial_facts_remain_truthful() {
        let root = Fixture::new();
        let count = scan(&root.0, &AtomicBool::new(false), UNHURRIED_LIMITS, |_| {});
        assert_eq!(count.label(), "0 items, 0 bytes");
        let mut listing = None;
        let count = scan(&root.0.join("missing"), &AtomicBool::new(false), UNHURRIED_LIMITS, |l| listing = Some(l));
        assert!(count.failed);
        let listing = listing.unwrap();
        assert_eq!(listing.empty_label(), "Couldn't read this folder");
        assert_eq!(listing.shown_rows(), 1, "an unreadable folder says so once");
        assert_eq!(count.label(), style::UNKNOWN_VALUE, "an unreadable folder isn't an empty one");
        assert_eq!(Count { limited: true, ..Count::default() }.label(), style::UNKNOWN_VALUE);
        let partly = Count { items: 2, bytes: 3, failed: true, limited: false };
        assert_eq!(partly.label(), "At least 2 items, 3 bytes · Couldn't finish counting");
        assert!(Count { items: 10, bytes: 1024, limited: true, failed: false }.label().contains("More than 9 items"));
        assert!(display_name(Path::new(&"é".repeat(MAX_NAME_CHARS + 1))).ends_with('…'));
        let mut limited_listing = None;
        scan(&root.0, &AtomicBool::new(false), Limits { time: Duration::ZERO, ..UNHURRIED_LIMITS }, |listing| {
            limited_listing = Some(listing)
        });
        assert_eq!(limited_listing.unwrap().empty_label(), "No items could be read");
    }
}
