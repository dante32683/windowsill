//! Where a preview's file list lives: an Explorer folder window or a file dialog. `app.rs` picks one with
//! `Source::find` and then asks it the same questions either way.

use crate::{
    dialog::DialogView,
    explorer::{Selection, View},
    hook::{EXPLORER_CLASS, class_of},
};
use std::path::Path;
use windows::{Win32::Foundation::HWND, core::Result};

#[derive(Clone)]
pub enum Source {
    Explorer(View),
    Dialog(DialogView),
}

impl Source {
    /// The source for the front `window` whose file `list` has the focus: Explorer, else (as the hook accepts
    /// only those two) a file dialog. An Explorer window that `IShellWindows` doesn't list (it can be empty for a few
    /// seconds around an Explorer restart) is read through UI Automation like a dialog, its folder from its tab.
    pub fn find(window: HWND, list: HWND) -> Result<Source> {
        if class_of(window) != EXPLORER_CLASS {
            return DialogView::find(window, list).map(Source::Dialog);
        }
        let shell = if skip_shell_windows() { Err(windows::core::Error::empty()) } else { View::find(window, list) };
        explorer_or_fallback(shell.map(Source::Explorer), || {
            let Some(tab) = crate::explorer::tab_of(list) else { return Err(windows::core::Error::empty()) };
            crate::app::log("explorer: no shell browser for this window; reading it through UI Automation");
            DialogView::explorer(window, list, tab).map(Source::Dialog)
        })
    }

    /// Which reader served the press, for the log.
    pub fn via(&self) -> &'static str {
        match self {
            Source::Explorer(_) => "shell",
            Source::Dialog(view) if view.is_explorer() => "ui automation (explorer fallback)",
            Source::Dialog(_) => "file dialog",
        }
    }

    /// Whether the next Space in the same window may reuse this source. The Explorer fallback is not kept, so the
    /// next press tries `IShellWindows` again and gets Explorer's full behavior back once it lists the window.
    pub fn reusable(&self) -> bool {
        !matches!(self, Source::Dialog(view) if view.is_explorer())
    }

    pub fn window(&self) -> HWND {
        match self {
            Source::Explorer(view) => view.window,
            Source::Dialog(view) => view.window,
        }
    }

    pub fn list(&self) -> HWND {
        match self {
            Source::Explorer(view) => view.list,
            Source::Dialog(view) => view.list,
        }
    }

    pub fn selection(&self) -> Result<Selection> {
        match self {
            Source::Explorer(view) => view.selection(),
            Source::Dialog(view) => view.selection(),
        }
    }

    /// A file dialog keeps the keyboard while its preview is up (it moves its own selection, and Peep follows),
    /// where over Explorer the card takes the keyboard and moves Explorer's selection itself.
    /// The Explorer fallback counts as a dialog: Explorer keeps the keyboard and Peep follows its selection.
    pub fn is_dialog(&self) -> bool {
        matches!(self, Source::Dialog(_))
    }

    /// Opens `path` in its default app. A dialog never opens it itself: that would pick the file in the dialog.
    pub fn open(&self, path: &Path) -> Result<()> {
        match self {
            Source::Explorer(view) => view.open(path),
            Source::Dialog(_) => crate::explorer::open_from_desktop(path),
        }
    }
}

/// Set to any value, Peep acts as if `IShellWindows` listed no Explorer window, so a journey can show the UI
/// Automation fallback on demand: the real outage (an Explorer restart under load) doesn't come on cue.
const SKIP_SHELL_WINDOWS_VARIABLE: &str = "PEEP_SKIP_SHELL_WINDOWS";

/// Read once: the variable belongs to the process, set before it starts.
fn skip_shell_windows() -> bool {
    static SKIP: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *SKIP.get_or_init(|| std::env::var_os(SKIP_SHELL_WINDOWS_VARIABLE).is_some())
}

/// The shell's answer when there is one, else the fallback's, else the shell's error (Peep then gives Space back,
/// as before the fallback existed). The fallback runs only when the shell found nothing.
fn explorer_or_fallback<T>(shell: Result<T>, fallback: impl FnOnce() -> Result<T>) -> Result<T> {
    match shell {
        Ok(found) => Ok(found),
        Err(error) => fallback().map_err(|_| error),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_shell_view_wins_and_the_fallback_is_not_tried() {
        let found = explorer_or_fallback(Ok("shell"), || panic!("the fallback must not run when the shell found the window"));
        assert_eq!(found.ok(), Some("shell"));
    }

    #[test]
    fn an_empty_shell_list_falls_back_to_ui_automation() {
        assert_eq!(explorer_or_fallback(Err(windows::core::Error::empty()), || Ok("ui automation")).ok(), Some("ui automation"));
    }

    #[test]
    fn when_both_fail_peep_gives_space_back() {
        let failed: Result<&str> =
            explorer_or_fallback(Err(windows::core::Error::empty()), || Err(windows::core::Error::empty()));
        assert!(failed.is_err());
    }
}
