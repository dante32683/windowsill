//! Opening `settings.json` (design.md, Flip settings): `flipw settings`, which the Start menu's "Flip settings"
//! shortcut runs, and the About card's Settings row (`about.rs`). Both write the file with the defaults when there
//! is none, then open it in the default `.json` app through the desktop's Explorer (`sill::launch`), as the suite's
//! other "Edit settings…" commands do. `flipw settings` has no window of its own, so its failure is a message box in
//! the suite's wording (`sill::about::OPEN_SETTINGS_FAILED`) with the reason in the log.

use crate::app;
use anyhow::Context;
use std::{ffi::OsStr, path::PathBuf};
use windows::{
    Win32::{
        Foundation::{HANDLE, WAIT_OBJECT_0},
        Storage::FileSystem::{
            FILE_NOTIFY_CHANGE_FILE_NAME, FILE_NOTIFY_CHANGE_LAST_WRITE,
            FindCloseChangeNotification, FindFirstChangeNotificationW, FindNextChangeNotification,
        },
        System::Threading::WaitForSingleObject,
    },
    core::HSTRING,
};

/// The Settings row's second line when the file is there but unusable (design.md, Flip settings).
pub const UNREADABLE: &str = "Couldn't read settings. Using defaults";

/// Opens the settings file, saying so when it can't.
pub fn run() {
    // The log holds the last conversion; a failure here goes after it, as the About card's lines do.
    app::append_to_log();
    let opened = file().and_then(|path| {
        // The process exits right after, so this waits for Explorer to take the request (`run_with`, not `open`).
        sill::launch::run_with("open", path.as_os_str(), OsStr::new(""))
            .with_context(|| format!("opening {}", path.display()))
    });
    if let Err(error) = opened {
        app::log(&format!("{}: {error:#}", sill::about::OPEN_SETTINGS_FAILED));
        app::error_box(sill::about::OPEN_SETTINGS_FAILED);
    }
}

/// A change watch on the settings file's folder, so the About card's Settings row follows edits made in the editor
/// Edit opened (cohesion rule 7: a fixed file must not keep "Couldn't read settings" on the card). It watches
/// names and writes, which covers an editor that saves in place and one that saves by renaming a temporary file.
/// The folder holds only the settings, so other changes there are rare and cost one small read each.
pub struct Watch(HANDLE);

impl Watch {
    /// Watches the settings file's folder, or None (logged) when it isn't there yet or Windows refuses; Edit
    /// makes the folder, so the caller tries again after it.
    pub fn new() -> Option<Watch> {
        let path = flip::settings::path()?;
        let folder = path.parent()?;
        if !folder.is_dir() {
            return None;
        }
        // SAFETY: Windows copies the path; the handle is this watch's and closes on drop.
        let watch = unsafe {
            FindFirstChangeNotificationW(
                &HSTRING::from(folder.as_os_str()),
                false,
                FILE_NOTIFY_CHANGE_FILE_NAME | FILE_NOTIFY_CHANGE_LAST_WRITE,
            )
        };
        watch
            .map(Watch)
            .map_err(|error| {
                app::log(&format!(
                    "watching {} for changes: {error}",
                    folder.display()
                ));
            })
            .ok()
    }

    /// The handle a message wait can add, so a change wakes the card's loop.
    pub fn handle(&self) -> HANDLE {
        self.0
    }

    /// Whether the folder changed since the last call, arming the watch for the next change. Err (to log) when the
    /// watch can't be armed again; the caller drops it, and the row then reads again only on Edit.
    pub fn changed(&self) -> windows::core::Result<bool> {
        // SAFETY: a zero-timeout wait on this watch's live handle.
        if unsafe { WaitForSingleObject(self.0, 0) } != WAIT_OBJECT_0 {
            return Ok(false);
        }
        // SAFETY: the same live handle.
        unsafe { FindNextChangeNotification(self.0) }?;
        Ok(true)
    }
}

impl Drop for Watch {
    fn drop(&mut self) {
        // SAFETY: the handle is this watch's, closed once here. A failed close only leaks it until exit.
        let _ = unsafe { FindCloseChangeNotification(self.0) };
    }
}

/// The settings file, written with the defaults first when it's absent, ready to open.
pub fn file() -> anyhow::Result<PathBuf> {
    let path = flip::settings::path().context("APPDATA is unavailable")?;
    flip::settings::write_defaults(&path)
        .with_context(|| format!("writing the defaults to {}", path.display()))?;
    Ok(path)
}
