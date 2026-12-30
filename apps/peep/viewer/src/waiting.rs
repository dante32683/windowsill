//! Slow-file admission happens before sniffing or opening content. Windows cloud hydration cannot reliably be
//! cancelled: dropping this content abandons its private reply channel, never waits for the worker, and never
//! calls CancelSynchronousIo. Each reply also carries the request generation.

use crate::{Content, Gfx, Kind, Size, failure, gfx, shared_file, style};
use std::{
    io::{self, Read},
    path::{Component, Path, PathBuf, Prefix},
    sync::{
        atomic::{AtomicU64, Ordering},
        mpsc::{self, Receiver},
    },
    time::Instant,
};
use windows::{
    Win32::{
        Graphics::{
            Direct2D::ID2D1DeviceContext,
            DirectWrite::{DWRITE_FONT_WEIGHT_NORMAL, DWRITE_PARAGRAPH_ALIGNMENT_CENTER, DWRITE_TEXT_ALIGNMENT_CENTER},
        },
        Storage::FileSystem::{
            FILE_ATTRIBUTE_OFFLINE, FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS, GetDriveTypeW, GetFileAttributesW,
            INVALID_FILE_ATTRIBUTES,
        },
        System::WindowsProgramming::DRIVE_REMOTE,
    },
    core::HSTRING,
};

/// What a card says while its file is on its way (a network read, a slow SVG).
pub(crate) const LOADING: &str = "Loading…";
static NEXT_REQUEST: AtomicU64 = AtomicU64::new(1);
// A bounded stack buffer keeps warming independent of the file's advertised size.
const READ_CHUNK: usize = 64 * 1024;
/// How much of a video or audio file to read before opening it. The media engine opens and streams on its own
/// threads (`IMFMediaEngine::Load` is asynchronous), so it never blocks the card; this only gets a slow file
/// started, and covers the container header of a typical file. Reading a whole multi-gigabyte video over a share
/// would keep the card waiting for minutes.
const MEDIA_WARM_BYTES: u64 = 8 * 1024 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Wait {
    Download,
    Network,
}

/// File attribute flags: https://learn.microsoft.com/windows/win32/fileio/file-attribute-constants.
/// INVALID_FILE_ATTRIBUTES is an error sentinel, not a file with every flag set.
fn from_attributes(attributes: u32) -> Option<Wait> {
    (attributes != INVALID_FILE_ATTRIBUTES
        && attributes & (FILE_ATTRIBUTE_OFFLINE.0 | FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS.0) != 0)
        .then_some(Wait::Download)
}

fn network_path(path: &Path, drive_type: impl FnOnce(&Path) -> u32) -> bool {
    match path.components().next() {
        Some(Component::Prefix(prefix)) => match prefix.kind() {
            Prefix::UNC(..) | Prefix::VerbatimUNC(..) => true,
            Prefix::Disk(drive) | Prefix::VerbatimDisk(drive) => {
                drive_type(Path::new(&format!("{}:\\", char::from(drive)))) == DRIVE_REMOTE
            }
            _ => false,
        },
        _ => false,
    }
}

/// Checks paths before attributes: a dead UNC share must not be probed on the UI thread.
pub(crate) fn is_network(path: &Path) -> bool {
    network_path(path, |root| unsafe { GetDriveTypeW(&HSTRING::from(root.as_os_str())) })
}

pub fn needs_wait(path: &Path) -> Option<Wait> {
    if is_network(path) {
        return Some(Wait::Network);
    }
    let path = shared_file::extended(path);
    // SAFETY: the call only reads directory-entry attributes; it does not open file data or hydrate placeholders.
    from_attributes(unsafe { GetFileAttributesW(&HSTRING::from(path.as_os_str())) })
}

struct Reply {
    generation: u64,
    result: io::Result<()>,
}

pub(crate) struct Waiting {
    path: PathBuf,
    wait: Wait,
    generation: u64,
    reply: Option<Receiver<Reply>>,
    facts: Option<String>,
    max_zoom: Option<f32>,
    name: Option<String>,
}

impl Waiting {
    pub fn new(path: &Path, wait: Wait) -> Self {
        // Cloud metadata doesn't hydrate. A remote stat, however, can itself block.
        let facts = if wait == Wait::Download { std::fs::metadata(path).ok().map(|m| gfx::bytes(m.len())) } else { None };
        Self {
            path: path.to_path_buf(),
            wait,
            generation: NEXT_REQUEST.fetch_add(1, Ordering::Relaxed),
            reply: None,
            facts,
            max_zoom: None,
            name: None,
        }
    }
}

/// Reads once without retaining bytes. Text-like inputs use their viewer's cap, including its truncation byte.
/// Random-access viewers keep their existing total read budget; media reads `MEDIA_WARM_BYTES` and streams the
/// rest; image codecs and PDFs, which read synchronously, may read the whole file.
fn warm(path: &Path) -> io::Result<()> {
    if path.is_dir() {
        return Ok(());
    }
    let mut file = std::fs::File::open(path)?;
    let limit = match crate::kind_of(path) {
        Kind::Text => crate::text::MAX_BYTES as u64 + 1,
        Kind::Markdown => crate::markdown::MAX_BYTES as u64 + 1,
        Kind::Table => crate::table::MAX_BYTES as u64 + 1,
        Kind::Svg => crate::svg::MAX_SOURCE_BYTES as u64 + 1,
        Kind::IntelHex => crate::intel_hex::MAX_SCAN_BYTES,
        Kind::Font if crate::extension(path) == "woff" => crate::font::MAX_WEB_FONT_BYTES,
        Kind::Font => crate::font::MAX_FILE_BYTES,
        Kind::Hex => crate::hex::MAX_WINDOW_ROWS * crate::hex::ROW_BYTES as u64,
        Kind::Program | Kind::Object | Kind::Package | Kind::Archive | Kind::Apk | Kind::Sqlite => crate::capped::MAX_TOTAL_BYTES,
        Kind::Certificate => crate::certificate::MAX_FILE_BYTES + 1,
        Kind::Other | Kind::Folder => 0,
        Kind::Media => MEDIA_WARM_BYTES,
        Kind::Image | Kind::Pdf => u64::MAX,
    };
    let mut left = limit;
    let mut buffer = [0; READ_CHUNK];
    while left != 0 {
        let want = left.min(buffer.len() as u64) as usize;
        let read = file.read(&mut buffer[..want])?;
        if read == 0 {
            break;
        }
        left -= read as u64;
    }
    Ok(())
}

/// The dim centered line a card shows while its file loads.
pub(crate) fn draw_note(gfx: &Gfx, dc: &ID2D1DeviceContext, size: Size, text: &str) -> windows::core::Result<()> {
    let format = gfx.format(style::UI_FONT, style::FALLBACK_DETAIL_SIZE, DWRITE_FONT_WEIGHT_NORMAL)?;
    unsafe {
        format.SetTextAlignment(DWRITE_TEXT_ALIGNMENT_CENTER)?;
        format.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_CENTER)?;
    }
    gfx::text(dc, text, &format, gfx::rect(0.0, 0.0, size.w, size.h), style::TEXT_DIM)
}

impl Content for Waiting {
    fn pending(&self) -> bool {
        true
    }
    fn start_loading(&mut self, wake: Box<dyn FnOnce() + Send>) {
        if self.reply.is_some() {
            return;
        }
        let (send, receive) = mpsc::channel();
        self.reply = Some(receive);
        let path = self.path.clone();
        let generation = self.generation;
        let spawned = std::thread::Builder::new().name("preview-file-read".into()).spawn(move || {
            let result = warm(&path);
            if send.send(Reply { generation, result }).is_ok() {
                wake();
            }
        });
        // A failed spawn disconnects the channel; take_loaded uses the normal read failure card.
        drop(spawned);
    }
    fn take_loaded(&mut self, gfx: &Gfx) -> Option<Box<dyn Content>> {
        let result = match self.reply.as_ref()?.try_recv() {
            Ok(reply) if reply.generation == self.generation => reply.result,
            Ok(_) | Err(mpsc::TryRecvError::Empty) => return None,
            Err(mpsc::TryRecvError::Disconnected) => Err(io::Error::other("file worker stopped")),
        };
        let mut content =
            if result.is_ok() { crate::open_ready(gfx, &self.path) } else { crate::failed(gfx, &self.path, failure::READ) };
        if let Some(zoom) = self.max_zoom {
            content.set_max_zoom(zoom);
        }
        if let Some(name) = &self.name {
            content.set_name(name);
        }
        Some(content)
    }
    fn fit(&self, room: Size, _scale: f32) -> Size {
        Size { w: style::FALLBACK_W.min(room.w), h: style::FALLBACK_H.min(room.h) }
    }
    fn draw(&mut self, gfx: &Gfx, dc: &ID2D1DeviceContext, size: Size) -> windows::core::Result<()> {
        let text = match self.wait {
            Wait::Download => "Downloading…",
            Wait::Network => LOADING,
        };
        draw_note(gfx, dc, size, text)
    }
    fn facts(&self) -> Option<String> {
        self.facts.clone()
    }
    fn set_max_zoom(&mut self, zoom: f32) {
        self.max_zoom = Some(zoom);
    }
    fn max_zoom(&self) -> f32 {
        self.max_zoom.unwrap_or(1.0)
    }
    fn set_name(&mut self, name: &str) {
        self.name = Some(name.to_owned());
    }
    // Also poll at the existing file-watch cadence if a wake message could not be posted.
    fn due(&self) -> Option<Instant> {
        Some(Instant::now() + std::time::Duration::from_millis(style::FILE_WATCH_MS))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn cloud_attributes_do_not_confuse_errors_or_hydrated_reparse_points() {
        assert_eq!(from_attributes(0x401620), Some(Wait::Download));
        assert_eq!(from_attributes(FILE_ATTRIBUTE_OFFLINE.0), Some(Wait::Download));
        assert_eq!(from_attributes(FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS.0), Some(Wait::Download));
        assert_eq!(from_attributes(0x420), None);
        assert_eq!(from_attributes(INVALID_FILE_ATTRIBUTES), None);
    }
    #[test]
    fn unc_and_mapped_drives_include_extended_paths() {
        for name in [r"\\server\share\file", r"\\?\UNC\server\share\file"] {
            assert!(network_path(Path::new(name), |_| panic!("UNC needs no drive query")));
        }
        for name in [r"Z:\file", r"\\?\Z:\file"] {
            assert!(network_path(Path::new(name), |root| {
                assert_eq!(root, Path::new(r"Z:\"));
                DRIVE_REMOTE
            }));
            assert!(!network_path(Path::new(name), |_| windows::Win32::System::WindowsProgramming::DRIVE_FIXED));
        }
        assert!(!network_path(Path::new("relative.txt"), |_| panic!("no drive")));
    }
    #[test]
    fn an_abandoned_reply_cannot_replace_a_new_request() {
        let (old_send, old_receive) = mpsc::channel();
        let mut current = Waiting::new(Path::new("new.txt"), Wait::Network);
        let (new_send, new_receive) = mpsc::channel();
        current.reply = Some(new_receive);
        drop(old_receive);
        assert!(old_send.send(Reply { generation: current.generation - 1, result: Ok(()) }).is_err());
        assert!(matches!(current.reply.as_ref().unwrap().try_recv(), Err(mpsc::TryRecvError::Empty)));
        drop(new_send);
    }
}
