//! The About group every windowsill app's menu carries: "Open log", "Copy diagnostics", and a grayed line with the
//! app's name and version. Each app passes its own name, version, and log path, and draws the items in its own menu
//! (a tray menu, Scout's More menu, Stash's drawn menu), so only the actions and the wording live here.
//!
//! Diagnostics are what a bug report needs and nothing private: the app and version, the Windows version and build,
//! the log path, and the last lines of the log. They never include settings, clipboard contents, or keys.
//!
//! A host can add one more group of its own to the menu: a grayed line of state and a clearing action
//! ([`Row`]), such as the undo history Peep, Scout, and Stash show. The host builds the row and draws it; `sill`
//! only owns the asking and the running, so it needs to know nothing about what the row is about.

use std::{
    fs,
    path::{Path, PathBuf},
};
use windows::{
    Win32::{
        Foundation::{ERROR_FILE_NOT_FOUND, HWND},
        System::Registry::{HKEY_LOCAL_MACHINE, RRF_RT_REG_DWORD, RegGetValueW},
        UI::{
            Controls::{
                TASKDIALOG_BUTTON, TASKDIALOGCONFIG, TDF_ALLOW_DIALOG_CANCELLATION,
                TaskDialogIndirect,
            },
            WindowsAndMessaging::IDCANCEL,
        },
    },
    core::{Error, HSTRING, PCWSTR, Result},
};

/// Copies the diagnostics; every app's menu calls it with [`About::diagnostics`].
pub use crate::clipboard::copy_text;
use crate::update::SUITE_VERSION;

/// The menu item that opens the log.
pub const OPEN_LOG: &str = "Open log";
/// The menu item that copies the diagnostics.
pub const COPY_DIAGNOSTICS: &str = "Copy diagnostics";
/// What an app shows or logs when the log won't open.
pub const OPEN_LOG_FAILED: &str = "Couldn't open the log";
/// The menu item (or Flip's tooltip) that opens the app's settings file in its default editor (root `AGENTS.md`,
/// Conventions).
pub const EDIT_SETTINGS: &str = "Edit settings…";
/// What every app shows when its "Edit settings…" can't open the settings file, whatever the reason (the log keeps
/// it); cohesion rule 10.
pub const OPEN_SETTINGS_FAILED: &str = "Couldn't open settings";
/// What an app shows or logs when the diagnostics won't copy.
pub const COPY_DIAGNOSTICS_FAILED: &str = "Couldn't copy diagnostics";
/// What an app with a surface of its own shows after the diagnostics are copied (Scout's and Stash's panels). The
/// tray apps show nothing, as a tray command that worked needs no word.
pub const DIAGNOSTICS_COPIED: &str = "Diagnostics copied";
/// The manifest text that gives an exe Common Controls 6, which `confirm` needs: each app's tests check that its
/// `assets/app.manifest` holds it.
pub const COMMON_CONTROLS_6: &str = r#"name="Microsoft.Windows.Common-Controls" version="6.0.0.0""#;
/// The button that answers no on `confirm`'s question, and what Esc picks.
const CANCEL: &str = "Cancel";
/// The task dialog's own ID for the verb button: custom IDs start above the standard dialog IDs (IDOK to IDCONTINUE).
const VERB_ID: i32 = 100;

/// How many lines from the end of the log the diagnostics carry.
pub const LOG_TAIL_LINES: usize = 200;

/// Where Windows keeps its version: `DisplayVersion` ("25H2"), `CurrentBuildNumber`, and `UBR` (the revision).
const VERSION_KEY: &str = r"SOFTWARE\Microsoft\Windows NT\CurrentVersion";
/// What the diagnostics say in place of a log that doesn't exist.
const NO_LOG: &str = "No log yet";

/// An app's identity for its About items.
pub struct About {
    /// The name shown in the menu, such as "Glimpse".
    pub app: &'static str,
    /// The file the app appends its log lines to.
    pub log: PathBuf,
}

impl About {
    /// The menu's grayed version line, with the suite's release version, so a bug report names the release the user
    /// downloaded: "Glimpse 1.0.0-beta.1".
    pub fn label(&self) -> String {
        format!("{} {}", self.app, SUITE_VERSION)
    }

    /// Opens the log in the user's default app, through Explorer (`launch::open`: the apps are uiAccess residents,
    /// and a file they opened themselves could inherit that). A missing log fails here; Explorer failing later
    /// reaches `failed`.
    pub fn open_log(&self, failed: impl FnOnce(Error) + Send + 'static) -> Result<()> {
        if !self.log.is_file() {
            return Err(Error::from(ERROR_FILE_NOT_FOUND.to_hresult()));
        }
        crate::launch::open(&self.log, failed);
        Ok(())
    }

    /// The text "Copy diagnostics" puts on the clipboard.
    pub fn diagnostics(&self) -> String {
        diagnostics_text(
            &self.label(),
            windows_line(),
            &self.log,
            fs::read_to_string(&self.log).ok().as_deref(),
        )
    }
}

/// A host's own About row: a grayed `line` of state and an `action` that clears it, run after the user picks the
/// item's verb in answer to `question`. The host passes in the strings and the callback, and draws the two menu
/// items itself, graying the item when `enabled` is false.
pub struct Row {
    /// The grayed line, such as "Undo history: 12 files, 3.4 MB".
    pub line: String,
    /// The menu item that starts the action, such as "Clear undo history…" (the dots say a question follows).
    pub item: &'static str,
    /// Whether the action can run: false when there is known to be nothing to clear or the state couldn't be
    /// read, so the host grays the item (cohesion rule 7).
    pub enabled: bool,
    /// What the confirmation asks, such as "Clear the undo history?".
    pub question: String,
    /// What the host shows when the action fails, such as "Couldn't clear the undo history": plain words, while the
    /// error's details go to the log (cohesion rule 10).
    pub failed: &'static str,
    /// Does the clearing; the error is its details, for the log.
    pub action: Box<dyn Fn() -> std::result::Result<(), String>>,
}

impl Row {
    /// The question's own button: the item without its dots ("Clear undo history"), as cohesion rule 10 says.
    pub fn verb(&self) -> &'static str {
        self.item.trim_end_matches('\u{2026}')
    }

    /// Asks `question` in a dialog titled `title` over `owner`, and runs the action only when the user picks the
    /// verb. `None` is no answer (Cancel or Esc); `Some` is the action's result, or the dialog's own failure to
    /// open, so a click never ends in nothing happening. An error is details for the host's log; the host shows
    /// `failed`.
    pub fn ask_and_run(&self, owner: HWND, title: &str) -> Option<std::result::Result<(), String>> {
        match confirm(owner, title, &self.question, self.verb()) {
            Ok(true) => Some((self.action)()),
            Ok(false) => None,
            Err(error) => Some(Err(format!("the question wouldn't open: {error}"))),
        }
    }
}

/// Asks `question` in a task dialog titled `title` over `owner`, with two buttons: `verb` (the action itself, such
/// as "Clear history") and Cancel, the default and what Esc and the close box answer. Microsoft's dialog guidance
/// asks for commit buttons that answer the main instruction rather than Yes and No, with the safe choice the
/// default for a risky action (https://learn.microsoft.com/en-us/windows/win32/uxguide/win-dialog-box,
/// https://learn.microsoft.com/en-us/windows/win32/uxguide/mess-confirm). `TaskDialogIndirect` exists only in
/// Common Controls 6, so every app's manifest declares that dependency (`apps/<app>/assets/app.manifest`); an exe
/// that calls this without it fails to start. `Ok(true)` when the user picks `verb`; an error when the dialog
/// wouldn't open, which the caller logs.
pub fn confirm(owner: HWND, title: &str, question: &str, verb: &str) -> Result<bool> {
    let title = HSTRING::from(title);
    let question = HSTRING::from(question);
    let verb = HSTRING::from(verb);
    let cancel = HSTRING::from(CANCEL);
    let buttons = [
        TASKDIALOG_BUTTON {
            nButtonID: VERB_ID,
            pszButtonText: PCWSTR(verb.as_ptr()),
        },
        TASKDIALOG_BUTTON {
            nButtonID: IDCANCEL.0,
            pszButtonText: PCWSTR(cancel.as_ptr()),
        },
    ];
    let config = TASKDIALOGCONFIG {
        cbSize: size_of::<TASKDIALOGCONFIG>() as u32,
        hwndParent: owner,
        dwFlags: TDF_ALLOW_DIALOG_CANCELLATION,
        pszWindowTitle: PCWSTR(title.as_ptr()),
        pszMainInstruction: PCWSTR(question.as_ptr()),
        cButtons: buttons.len() as u32,
        pButtons: buttons.as_ptr(),
        nDefaultButton: IDCANCEL.0,
        ..Default::default()
    };
    let mut chosen = IDCANCEL.0;
    // SAFETY: the strings and the button array outlive this synchronous, owned dialog.
    unsafe { TaskDialogIndirect(&config, Some(&mut chosen), None, None) }?;
    Ok(chosen == VERB_ID)
}

/// The diagnostics from their parts: the app line, the Windows line when it could be read, the log path, a blank
/// line, then the last [`LOG_TAIL_LINES`] lines of `log_text` (all of them if fewer), or "No log yet" when the log
/// doesn't exist.
pub fn diagnostics_text(
    app_line: &str,
    windows_line: Option<String>,
    log_path: &Path,
    log_text: Option<&str>,
) -> String {
    let mut text = String::from(app_line);
    if let Some(line) = windows_line {
        text.push('\n');
        text.push_str(&line);
    }
    text.push_str(&format!("\nLog: {}\n\n", log_path.display()));
    match log_text {
        None => text.push_str(NO_LOG),
        Some(log) => {
            let lines: Vec<&str> = log.lines().collect();
            text.push_str(&lines[lines.len().saturating_sub(LOG_TAIL_LINES)..].join("\n"));
        }
    }
    text
}

/// "Windows 25H2 (build 26300.1234)", leaving out any value the registry doesn't give.
fn windows_line() -> Option<String> {
    let text = |name| crate::startup::value_in(HKEY_LOCAL_MACHINE, VERSION_KEY, name);
    windows_text(
        text("DisplayVersion"),
        text("CurrentBuildNumber"),
        build_revision(),
    )
}

/// The Windows line from whichever of its three values were read; none read gives `None`.
fn windows_text(
    version: Option<String>,
    build: Option<String>,
    revision: Option<u32>,
) -> Option<String> {
    let build = match (build, revision) {
        (Some(build), Some(revision)) => Some(format!("{build}.{revision}")),
        (build, _) => build,
    };
    match (version, build) {
        (None, None) => None,
        (Some(version), None) => Some(format!("Windows {version}")),
        (None, Some(build)) => Some(format!("Windows (build {build})")),
        (Some(version), Some(build)) => Some(format!("Windows {version} (build {build})")),
    }
}

/// The `UBR` value, the build's update revision.
fn build_revision() -> Option<u32> {
    let mut value = 0u32;
    let mut bytes = size_of::<u32>() as u32;
    // SAFETY: `value` is a DWORD-sized buffer and `bytes` is its size, as RRF_RT_REG_DWORD requires.
    unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            &HSTRING::from(VERSION_KEY),
            &HSTRING::from("UBR"),
            RRF_RT_REG_DWORD,
            None,
            Some((&raw mut value).cast()),
            Some(&mut bytes),
        )
        .ok()
        .ok()?;
    }
    Some(value)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Any label will do here: the real one follows `SUITE_VERSION`.
    const APP: &str = "Glimpse 1.0.0-beta.1";

    #[test]
    fn shared_failures_are_one_plain_sentence_each() {
        // Cohesion rule 10: "Couldn't" first, no app's own tail, no closing period.
        for failure in [
            OPEN_LOG_FAILED,
            COPY_DIAGNOSTICS_FAILED,
            OPEN_SETTINGS_FAILED,
            crate::startup::CHANGE_FAILED,
            crate::update::TOGGLE_FAILED,
            crate::launch::OPEN_FAILED,
        ] {
            assert!(
                failure.starts_with("Couldn't ") && !failure.contains('.'),
                "{failure}"
            );
        }
    }

    #[test]
    fn label_is_the_name_and_version() {
        let about = About {
            app: "Glimpse",
            log: PathBuf::from("glimpse.log"),
        };
        assert_eq!(about.label(), format!("Glimpse {SUITE_VERSION}"));
    }

    #[test]
    fn diagnostics_start_with_the_header_lines_then_a_blank_line_and_the_log() {
        let text = diagnostics_text(
            APP,
            Some("Windows 25H2 (build 26300.1)".into()),
            Path::new(r"C:\logs\glimpse.log"),
            Some("one\ntwo\n"),
        );
        assert_eq!(
            text,
            "Glimpse 1.0.0-beta.1\nWindows 25H2 (build 26300.1)\nLog: C:\\logs\\glimpse.log\n\none\ntwo"
        );
    }

    #[test]
    fn diagnostics_keep_only_the_last_200_lines() {
        let log: String = (1..=250).map(|n| format!("line {n}\n")).collect();
        let text = diagnostics_text(APP, None, Path::new("a.log"), Some(&log));
        let tail = text.split_once("\n\n").unwrap().1;
        let lines: Vec<&str> = tail.lines().collect();
        assert_eq!(lines.len(), LOG_TAIL_LINES);
        assert_eq!(lines[0], "line 51");
        assert_eq!(lines[LOG_TAIL_LINES - 1], "line 250");
    }

    #[test]
    fn a_short_log_is_kept_whole() {
        let text = diagnostics_text(APP, None, Path::new("a.log"), Some("only\n"));
        assert!(text.ends_with("\n\nonly"));
    }

    #[test]
    fn a_missing_log_says_so_and_a_missing_windows_line_is_skipped() {
        let text = diagnostics_text(APP, None, Path::new("a.log"), None);
        assert_eq!(text, "Glimpse 1.0.0-beta.1\nLog: a.log\n\nNo log yet");
    }

    #[test]
    fn the_windows_line_leaves_out_what_it_could_not_read() {
        let s = |text: &str| Some(text.to_string());
        assert_eq!(
            windows_text(s("25H2"), s("26300"), Some(7)),
            s("Windows 25H2 (build 26300.7)")
        );
        assert_eq!(
            windows_text(s("25H2"), s("26300"), None),
            s("Windows 25H2 (build 26300)")
        );
        assert_eq!(
            windows_text(None, s("26300"), Some(7)),
            s("Windows (build 26300.7)")
        );
        assert_eq!(windows_text(s("25H2"), None, Some(7)), s("Windows 25H2"));
        assert_eq!(windows_text(None, None, None), None);
    }

    #[test]
    fn the_question_button_is_the_item_without_its_dots() {
        let row = Row {
            line: String::new(),
            item: "Clear undo history\u{2026}",
            enabled: true,
            question: String::new(),
            failed: "",
            action: Box::new(|| Ok(())),
        };
        assert_eq!(row.verb(), "Clear undo history");
    }

    #[test]
    fn a_missing_log_does_not_open() {
        let about = About {
            app: "Glimpse",
            log: PathBuf::from(r"C:\no\such\glimpse.log"),
        };
        assert!(about.open_log(|_| {}).is_err());
    }
}
