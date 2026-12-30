//! The seam a private build uses to add a feature to Stash without Stash knowing it: `stash::main(Some(..))` with
//! an [`Extension`]. The public `stash.exe` runs with none and is complete without one.
//!
//! An extension lives on the window thread. Stash calls it at start, at each shareable copy, for its ⋯ menu items
//! and notice, and at quit. Its own threads reach the window thread through a [`Mailbox`]: Stash hands each piece
//! of mail back to [`Extension::deliver`] with a [`Stash`], the only way an extension changes history or the
//! clipboard.

use serde_json::Value;
use std::{any::Any, io, path::Path};
use windows::Win32::{
    Foundation::{HWND, LPARAM, WPARAM},
    UI::WindowsAndMessaging::{PostMessageW, WM_APP},
};

pub use crate::app::{PreparedImage, Stash, log, now_ms, prepare_image, show_message};
pub use crate::config::{random_bytes, random_id};
pub use crate::image::dimensions_allowed;
pub use crate::keys::is_key;

/// The host window's message for mail (a `Box<Mail>` in LPARAM); `app.rs` turns it into an event.
pub(crate) const WM_EXTENSION: u32 = WM_APP + 3;

/// Whatever an extension's threads send its window-thread half; [`Extension::deliver`] downcasts it.
pub type Mail = Box<dyn Any + Send>;

/// A copy that may leave this PC: not a key, not a copy its app marked as local only, and for an image, still the
/// clipboard's current content when it finished storing.
pub enum Shared<'a> {
    Text {
        text: &'a str,
        time: u64,
    },
    /// The stored PNG in Stash's data folder.
    Image {
        png: &'a Path,
        width: u32,
        height: u32,
        time: u64,
    },
}

/// A line the extension adds to the ⋯ menu, after Clear history…: a command with its own `id`, or with None a grayed
/// line (a status).
pub struct MenuItem {
    pub id: Option<u16>,
    pub label: String,
}

/// What an extension gets at start.
pub struct Start<'a> {
    /// settings.json as read at start, after [`Extension::fill_settings`]; None when it couldn't be read, in which
    /// case Stash runs on its defaults and the panel says so.
    pub settings: Option<&'a Value>,
    /// Stash's data folder (`%LOCALAPPDATA%\Stash`), where history and its images live.
    pub data_dir: &'a Path,
    pub mailbox: Mailbox,
}

/// Every method but `start` has a default that does nothing.
pub trait Extension {
    /// Adds the extension's missing settings to settings.json as Stash reads it; true when it changed something, so
    /// Stash saves the file. Leave unknown keys alone.
    fn fill_settings(&self, _settings: &mut Value) -> bool {
        false
    }

    /// `stash <verb>` for a verb Stash doesn't know, before any window exists. Some(exit code) when the verb is the
    /// extension's; None lets Stash start as usual.
    fn command(&mut self, _verb: &str, _settings: Option<&Value>) -> Option<i32> {
        None
    }

    /// Called once on the window thread (COM initialized), after history loads and before the first copy. An error
    /// stops Stash's start, so keep it for what Stash can't run without; report the rest through `notice`.
    fn start(&mut self, start: Start<'_>) -> io::Result<()>;

    /// A problem to show when the panel opens, after Stash's own (save and settings failures).
    fn notice(&self) -> Option<String> {
        None
    }

    /// The extension's lines in the ⋯ menu, read each time it opens.
    fn menu(&self) -> Vec<MenuItem> {
        Vec::new()
    }

    /// The user chose the menu item with this id.
    fn menu_chosen(&mut self, _id: u16, _stash: &mut Stash<'_>) {}

    /// A new copy that may leave this PC (see [`Shared`]), after it is in history.
    fn shared(&mut self, _copy: Shared<'_>) {}

    /// Mail an extension's thread posted, on the window thread.
    fn deliver(&mut self, _mail: Mail, _stash: &mut Stash<'_>) {}

    /// Quit: end the extension's threads. Mail still queued afterward is dropped unread.
    fn stop(&mut self) {}
}

/// The way from an extension's threads to its window-thread half. Cheap to clone; usable from any thread.
#[derive(Clone)]
pub struct Mailbox {
    /// The host window, as a number so the mailbox is `Send`; the window outlives every post (`app::run`).
    host: isize,
}

impl Mailbox {
    pub(crate) fn new(host: HWND) -> Self {
        Self { host: host.0 as isize }
    }

    /// Queues `mail` for [`Extension::deliver`]. Gives it back when Windows refuses the post (the window is gone or
    /// its queue is full).
    pub fn post(&self, mail: Mail) -> Result<(), Mail> {
        // A `Box<dyn Any>` is two words; boxing it again gives one pointer for LPARAM.
        let raw = Box::into_raw(Box::new(mail));
        // SAFETY: the host takes back exactly this Box from WM_EXTENSION (`app.rs`, `host_proc`); a failed post
        // never reaches it, so it is reclaimed here.
        unsafe {
            if PostMessageW(Some(HWND(self.host as *mut _)), WM_EXTENSION, WPARAM(0), LPARAM(raw as isize)).is_err() {
                return Err(*Box::from_raw(raw));
            }
        }
        Ok(())
    }
}
