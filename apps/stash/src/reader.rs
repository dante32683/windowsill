//! Reading a copy without freezing the UI: a copy waits for its writer to settle, then one reader thread reads
//! the clipboard. A slow or hung delayed-render owner can then block only that thread, never the panel or its keys.

use crate::clip::{self, Copied};
use std::sync::mpsc::{self, Receiver, Sender};
use windows::{
    Win32::{
        Foundation::{HWND, LPARAM, LRESULT, WPARAM},
        System::LibraryLoader::GetModuleHandleW,
        UI::WindowsAndMessaging::{
            CreateWindowExW, DefWindowProcW, HWND_MESSAGE, PostMessageW, RegisterClassW, WINDOW_EX_STYLE, WINDOW_STYLE, WNDCLASSW,
        },
    },
    core::{Result, w},
};

/// How long the clipboard must stay unchanged before it is read. Ditto defaults to 100 ms, and its users cured
/// Snipping Tool's 0 KB saves (Ditto #1050) by raising it to 500; 300 is the middle. Tune it from `stash.log`.
pub const COPY_SETTLE_MS: u32 = 300;

/// The newest clipboard update that hasn't been read yet. The source is recorded when the update arrives,
/// since the foreground app can change within the settle time.
#[derive(Clone)]
pub struct PendingCopy {
    pub source: String,
    pub time: u64,
    /// Private before its app closed (`copy_source::Credit`).
    pub private: bool,
}

/// At most one pending copy: each update replaces the last, so a burst is read once, after it ends.
#[derive(Default)]
pub struct Settle {
    pending: Option<PendingCopy>,
}

impl Settle {
    pub fn update(&mut self, copy: PendingCopy) {
        self.pending = Some(copy);
    }

    pub fn is_armed(&self) -> bool {
        self.pending.is_some()
    }

    /// The copy to read now, if any; a second call returns None.
    pub fn take(&mut self) -> Option<PendingCopy> {
        self.pending.take()
    }
}

pub struct Request {
    id: u64,
    seq: u32,
    copy: PendingCopy,
    /// Whether a failed read may arm the one background retry.
    may_retry: bool,
}

/// A finished read, posted to the host window as a boxed value in `LPARAM`.
pub struct Done {
    pub id: u64,
    pub seq: u32,
    pub copy: PendingCopy,
    pub may_retry: bool,
    /// The error is already text: it is only logged.
    pub result: std::result::Result<Option<Copied>, String>,
}

/// Request numbers; only the newest request's result is used.
#[derive(Default)]
struct Latest(u64);

impl Latest {
    fn next(&mut self) -> u64 {
        self.0 += 1;
        self.0
    }

    fn is_current(&self, id: u64) -> bool {
        id == self.0
    }
}

pub struct Reader {
    requests: Sender<Request>,
    latest: Latest,
    /// The newest request's read hasn't come back yet.
    waiting: bool,
}

impl Reader {
    /// Starts the reader thread. Each read ends in a `message` post to `host` carrying a `Box<Done>`.
    pub fn start(host: HWND, message: u32) -> Result<Self> {
        let (requests, queue) = mpsc::channel();
        let host = host.0 as isize;
        std::thread::Builder::new()
            .name("stash-clipboard".into())
            .spawn(move || serve(host, message, queue))
            .map_err(|error| windows::core::Error::new(windows::Win32::Foundation::E_FAIL, format!("{error}")))?;
        Ok(Self { requests, latest: Latest::default(), waiting: false })
    }

    /// Asks for a read of the clipboard as it is now. An older request still waiting is skipped.
    pub fn request(&mut self, seq: u32, copy: PendingCopy, may_retry: bool) {
        let id = self.latest.next();
        self.waiting = true;
        // The thread only ends with the process, so a send can't fail while the app runs.
        let _ = self.requests.send(Request { id, seq, copy, may_retry });
    }

    /// Drops the result of a read under way: the clipboard may have changed hands before the thread opened it.
    pub fn discard(&mut self) {
        self.latest.next();
        self.waiting = false;
    }

    /// False when a newer request was made after `done`'s, so its result must be dropped. The newest request's
    /// result ends the wait (`waiting`).
    pub fn is_current(&mut self, done: &Done) -> bool {
        let current = self.latest.is_current(done.id);
        self.waiting &= !current;
        current
    }

    /// A read was asked for and its result hasn't come back: a quiet restart now would lose that copy.
    pub fn waiting(&self) -> bool {
        self.waiting
    }
}

unsafe extern "system" fn owner_proc(hwnd: HWND, message: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    // The window never gets a message that matters: it only owns the open clipboard.
    unsafe { DefWindowProcW(hwnd, message, wparam, lparam) }
}

/// A message-only window to own the open clipboard. If Windows refuses one, a null owner still reads.
fn create_owner() -> HWND {
    let created = (|| unsafe {
        let module = GetModuleHandleW(None)?;
        let class = w!("StashClipboardReader");
        let wc =
            WNDCLASSW { lpfnWndProc: Some(owner_proc), hInstance: module.into(), lpszClassName: class, ..Default::default() };
        RegisterClassW(&wc);
        CreateWindowExW(
            WINDOW_EX_STYLE(0),
            class,
            None,
            WINDOW_STYLE(0),
            0,
            0,
            0,
            0,
            Some(HWND_MESSAGE),
            None,
            Some(module.into()),
            None,
        )
    })();
    created.unwrap_or_else(|error| {
        crate::app::log(&format!("clipboard reader window unavailable, reading without an owner: {error}"));
        HWND::default()
    })
}

fn serve(host: isize, message: u32, queue: Receiver<Request>) {
    let owner = create_owner();
    while let Ok(mut request) = queue.recv() {
        // Requests that piled up behind a slow read are stale: read only the newest.
        while let Ok(newer) = queue.try_recv() {
            request = newer;
        }
        let file = clip::exe_file_name(&request.copy.source);
        let result = clip::read(owner, HWND(host as *mut _), &file, request.copy.private).map_err(|error| error.to_string());
        let done = Box::into_raw(Box::new(Done {
            id: request.id,
            seq: request.seq,
            copy: request.copy,
            may_retry: request.may_retry,
            result,
        }));
        // SAFETY: on success the host takes the Box back (WM_COPY_READ in app.rs); on failure it is freed here.
        unsafe {
            if PostMessageW(Some(HWND(host as *mut _)), message, WPARAM(0), LPARAM(done as isize)).is_err() {
                drop(Box::from_raw(done));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_burst_of_updates_leaves_one_pending_copy_with_the_newest_source() {
        let mut settle = Settle::default();
        assert!(!settle.is_armed());
        let copy = |source: &str, time| PendingCopy { source: source.into(), time, private: false };
        settle.update(copy("a.exe", 1));
        settle.update(copy("b.exe", 2));
        assert!(settle.is_armed());
        let copy = settle.take().unwrap();
        assert_eq!((copy.source.as_str(), copy.time), ("b.exe", 2));
        assert!(!settle.is_armed());
        assert!(settle.take().is_none());
    }

    #[test]
    fn only_the_newest_request_is_current() {
        let mut latest = Latest::default();
        let first = latest.next();
        assert!(latest.is_current(first));
        let second = latest.next();
        assert!(!latest.is_current(first));
        assert!(latest.is_current(second));
    }
}
