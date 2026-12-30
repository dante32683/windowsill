//! The About card: `flipw about`, which the Start menu's "Flip" shortcut starts (`scripts/install.ps1`). It is the
//! conversion card's window with the suite's settings row and About group as rows, in the other apps' menu order:
//! the version line on top, then Edit settings (`settings.rs`), Open log, Copy diagnostics (`sill::about`), and the
//! undo history line with Clear (`flip::undo::totals` and `clear_all`, the store Peep, Scout, and Stash show the
//! same line for). Flip has no keyboard shortcuts, so it has no shortcut row.
//! The card stays until its body or close chip is clicked, like a failure card.

use crate::{
    Presentation, app, settings,
    view::{Hit, Label, Progress, RowDetail, RowView, UndoButton, View},
};
use flip::undo::{self, StoreOptions, Totals};
use sill::about::{self, About};
use std::{
    path::PathBuf,
    sync::atomic::{AtomicBool, Ordering},
    time::{Duration, Instant},
};
use windows::Win32::{Foundation::HWND, UI::WindowsAndMessaging::*};

/// The header's second line, under "Flip 0.1.0".
const LINE: &str = "Right-click files to convert them";

const SETTINGS_ROW: usize = 0;
const LOG_ROW: usize = 1;
const DIAGNOSTICS_ROW: usize = 2;
const HISTORY_ROW: usize = 3;

const SETTINGS_NAME: &str = "Settings";
/// What `settings.json` holds (design.md, Flip settings).
const SETTINGS_DETAIL: &str = "File types, video codecs, and sharing size";
const LOG_NAME: &str = "Log";
const LOG_DETAIL: &str = "The latest conversion's details";
const NO_LOG: &str = "No log yet";
const DIAGNOSTICS_NAME: &str = "Diagnostics";
const DIAGNOSTICS_DETAIL: &str = "Version, Windows build, and the log";
/// How long Copy reads "Copied" after a copy: long enough to read, short enough that the button is back before
/// the next press.
pub const COPIED_FOR: Duration = Duration::from_secs(2);
const HISTORY_DETAIL: &str = "Originals that Undo can bring back";
const CLEARED: &str = "Cleared";

/// Set by Explorer's launch thread when it couldn't open the log; the UI thread shows it on the card.
static OPEN_FAILED: AtomicBool = AtomicBool::new(false);
/// The same for the settings file.
static SETTINGS_OPEN_FAILED: AtomicBool = AtomicBool::new(false);

/// The Settings row's second line: what the file holds, or that Flip is using the defaults because the file is
/// there but unusable (the reason goes to the log).
fn settings_detail() -> String {
    match flip::settings::load().problem {
        Some(problem) => {
            // `problem` names the file already ("settings.json: ..." or its path).
            app::log(&format!("{}: {problem}", settings::UNREADABLE));
            settings::UNREADABLE.into()
        }
        None => SETTINGS_DETAIL.into(),
    }
}

fn flip_about() -> About {
    About {
        app: "Flip",
        log: app::log_path().unwrap_or_default(),
    }
}

/// The store `flipw` converts into: the test root when `FLIP_UNDO_ROOT` is set, as in `outcome.rs`.
fn store() -> StoreOptions {
    StoreOptions {
        root: std::env::var_os("FLIP_UNDO_ROOT").map(PathBuf::from),
        ..Default::default()
    }
}

/// What the card shows: the four rows' second lines and the store's totals (`None` when unreadable).
struct State {
    settings: String,
    log: String,
    diagnostics: String,
    history: String,
    totals: Option<Totals>,
    /// Until when Copy reads "Copied".
    copied_until: Option<Instant>,
}

impl State {
    fn read() -> Self {
        Self {
            settings: settings_detail(),
            log: LOG_DETAIL.into(),
            diagnostics: DIAGNOSTICS_DETAIL.into(),
            history: HISTORY_DETAIL.into(),
            totals: read_totals(),
            copied_until: None,
        }
    }

    /// How long until the view changes by itself (Copy's label going back), for the message wait.
    fn next_change(&self, now: Instant) -> Option<Duration> {
        self.copied_until
            .map(|until| until.saturating_duration_since(now))
    }

    fn view(&self, now: Instant) -> View {
        let copy = if self.copied_until.is_some_and(|until| now < until) {
            Label::Copied
        } else {
            Label::Copy
        };
        let row = |name: String, detail: &str, ready: bool, label| RowView {
            name,
            detail: RowDetail::Text(detail.into()),
            undo: if ready {
                UndoButton::Ready
            } else {
                UndoButton::Disabled
            },
            label,
        };
        let history = self
            .totals
            .map_or_else(|| undo::UNREADABLE_LINE.to_owned(), |t| t.line());
        let clearable = self.totals.is_some_and(|t| t.clearable());
        View {
            title: flip_about().label(),
            line: LINE.into(),
            progress: Progress::None,
            busy: false,
            sticky: true,
            action: UndoButton::Absent,
            rows: vec![
                row(SETTINGS_NAME.into(), &self.settings, true, Label::Edit),
                row(LOG_NAME.into(), &self.log, true, Label::Open),
                row(DIAGNOSTICS_NAME.into(), &self.diagnostics, true, copy),
                row(history, &self.history, clearable, Label::Clear),
            ],
        }
    }

    /// Runs the button of row `index`; `owner` is the card's window, for the clipboard and the question.
    fn press(&mut self, index: usize, owner: HWND) {
        match index {
            SETTINGS_ROW => match settings::file() {
                Ok(path) => {
                    sill::launch::open(&path, |error| {
                        app::log(&format!("{}: {error}", about::OPEN_SETTINGS_FAILED));
                        SETTINGS_OPEN_FAILED.store(true, Ordering::Release);
                        app::wake();
                    });
                    // Read again now, as the editor opens; a fix made there shows once it's saved (`run`'s watch).
                    self.settings = settings_detail();
                }
                Err(error) => {
                    app::log(&format!("{}: {error:#}", about::OPEN_SETTINGS_FAILED));
                    self.settings = about::OPEN_SETTINGS_FAILED.into();
                }
            },
            LOG_ROW => {
                let opened = flip_about().open_log(|error| {
                    app::log(&format!("{}: {error}", about::OPEN_LOG_FAILED));
                    OPEN_FAILED.store(true, Ordering::Release);
                    app::wake();
                });
                self.log = match opened {
                    Ok(()) => LOG_DETAIL.into(),
                    Err(_) => NO_LOG.into(),
                };
            }
            DIAGNOSTICS_ROW => match about::copy_text(owner, &flip_about().diagnostics()) {
                Ok(()) => {
                    self.diagnostics = DIAGNOSTICS_DETAIL.into();
                    self.copied_until = Some(Instant::now() + COPIED_FOR);
                }
                Err(error) => {
                    app::log(&format!("{}: {error}", about::COPY_DIAGNOSTICS_FAILED));
                    self.diagnostics = about::COPY_DIAGNOSTICS_FAILED.into();
                    self.copied_until = None;
                }
            },
            HISTORY_ROW => {
                // The question's own button names the action in full, as the Clear button's tooltip does.
                match about::confirm(owner, "Flip", undo::CLEAR_QUESTION, Label::Clear.tooltip()) {
                    Ok(true) => {}
                    Ok(false) => return,
                    Err(error) => {
                        app::log(&format!("the clear question wouldn't open: {error}"));
                        self.history = undo::CLEAR_FAILED.into();
                        return;
                    }
                }
                self.history = match undo::clear_all(&store()) {
                    Ok(_) => CLEARED.into(),
                    Err(error) => {
                        app::log(&format!("clearing the undo history: {error:#}"));
                        undo::CLEAR_FAILED.into()
                    }
                };
                self.totals = read_totals();
            }
            _ => {}
        }
    }
}

fn read_totals() -> Option<Totals> {
    undo::totals(&store())
        .map_err(|error| app::log(&format!("undo history: {error:#}")))
        .ok()
}

/// Shows the About card until it is dismissed. The caller has set up DPI awareness, OLE, the dispatcher queue,
/// and the UI thread's message queue, as for a conversion card.
pub fn run(owner: HWND) {
    // The log holds the last conversion; the About card's own lines go after it.
    app::append_to_log();
    let mut state = State::read();
    let mut watch = settings::Watch::new();
    let mut presentation = Presentation::new(owner);
    let mut shown = state.view(Instant::now());
    presentation.update(&shown);
    loop {
        unsafe {
            let mut msg = MSG::default();
            while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                if msg.message == WM_QUIT {
                    return;
                }
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
        if OPEN_FAILED.swap(false, Ordering::Acquire) {
            state.log = about::OPEN_LOG_FAILED.into();
        }
        if SETTINGS_OPEN_FAILED.swap(false, Ordering::Acquire) {
            state.settings = about::OPEN_SETTINGS_FAILED.into();
        }
        match watch.as_ref().map(settings::Watch::changed) {
            Some(Ok(true)) => state.settings = settings_detail(),
            Some(Err(error)) => {
                app::log(&format!("settings watch stopped: {error}"));
                watch = None;
            }
            Some(Ok(false)) | None => {}
        }
        presentation.collect_chip_click();
        for event in app::take() {
            match event {
                app::Event::CardClick(Hit::Row(index)) => {
                    state.press(index, presentation.hwnd());
                    // Edit makes the settings folder when it's missing, so the watch can start now.
                    if index == SETTINGS_ROW && watch.is_none() {
                        watch = settings::Watch::new();
                    }
                }
                app::Event::CardClick(Hit::Body) | app::Event::Dismiss => presentation.dismiss(),
                _ => {}
            }
        }
        let now = Instant::now();
        if state.copied_until.is_some_and(|until| now >= until) {
            state.copied_until = None;
        }
        let view = state.view(now);
        if view != shown {
            presentation.update(&view);
            shown = view;
        }
        if !presentation.tick() {
            return;
        }
        let wait = match state.next_change(now) {
            Some(left) => presentation
                .wait_ms()
                .min(u32::try_from(left.as_millis()).unwrap_or(u32::MAX)),
            None => presentation.wait_ms(),
        };
        let handles = watch.as_ref().map(|w| [w.handle()]);
        // SAFETY: the handle array lives through the wait; the result only says what woke it, and the loop checks
        // every source anyway.
        unsafe {
            let _ = MsgWaitForMultipleObjectsEx(
                handles.as_ref().map(|h| h.as_slice()),
                wait,
                QS_ALLINPUT,
                MWMO_INPUTAVAILABLE,
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn state(totals: Option<Totals>) -> State {
        State {
            settings: SETTINGS_DETAIL.into(),
            log: LOG_DETAIL.into(),
            diagnostics: DIAGNOSTICS_DETAIL.into(),
            history: HISTORY_DETAIL.into(),
            totals,
            copied_until: None,
        }
    }

    #[test]
    fn the_card_lists_the_version_then_settings_log_diagnostics_and_undo_history() {
        let view = state(Some(Totals {
            files: 12,
            bytes: 3_400_000,
        }))
        .view(Instant::now());
        assert_eq!(view.title, format!("Flip {}", sill::update::SUITE_VERSION));
        assert!(view.sticky && !view.busy && view.action == UndoButton::Absent);
        let rows: Vec<_> = view
            .rows
            .iter()
            .map(|r| (r.name.as_str(), r.label, r.undo))
            .collect();
        assert_eq!(
            rows,
            [
                (SETTINGS_NAME, Label::Edit, UndoButton::Ready),
                (LOG_NAME, Label::Open, UndoButton::Ready),
                (DIAGNOSTICS_NAME, Label::Copy, UndoButton::Ready),
                (
                    "Undo history: 12 files, 3.4 MB",
                    Label::Clear,
                    UndoButton::Ready
                ),
            ]
        );
        assert_eq!(Label::Edit.tooltip(), "Edit settings…");
        assert_eq!(Label::Open.tooltip(), about::OPEN_LOG);
        assert_eq!(Label::Copy.tooltip(), about::COPY_DIAGNOSTICS);
    }

    #[test]
    fn copy_reads_copied_for_two_seconds_then_copy_again() {
        let now = Instant::now();
        let mut copied = state(None);
        copied.copied_until = Some(now + COPIED_FOR);
        assert_eq!(copied.view(now).rows[DIAGNOSTICS_ROW].label, Label::Copied);
        assert_eq!(copied.next_change(now), Some(COPIED_FOR));
        assert_eq!(
            copied.view(now + COPIED_FOR).rows[DIAGNOSTICS_ROW].label,
            Label::Copy
        );
        // The detail line keeps its words, so the card's text doesn't change size.
        assert_eq!(
            copied.view(now).rows[DIAGNOSTICS_ROW].detail,
            RowDetail::Text(DIAGNOSTICS_DETAIL.into())
        );
        assert_eq!(Label::Copied.tooltip(), Label::Copy.tooltip());
    }

    /// Clear's question is `sill::about::confirm`'s task dialog, which exists only in Common Controls 6; without
    /// the dependency flipw fails to start.
    #[test]
    fn the_manifest_asks_for_common_controls_6() {
        assert!(include_str!("../../assets/app.manifest").contains(about::COMMON_CONTROLS_6));
    }

    #[test]
    fn clear_is_disabled_when_there_is_nothing_to_clear_or_the_store_is_unreadable() {
        let empty = state(Some(Totals::default())).view(Instant::now());
        assert_eq!(empty.rows[HISTORY_ROW].undo, UndoButton::Disabled);
        let unreadable = state(None).view(Instant::now());
        assert_eq!(unreadable.rows[HISTORY_ROW].name, undo::UNREADABLE_LINE);
        assert_eq!(unreadable.rows[HISTORY_ROW].undo, UndoButton::Disabled);
    }
}
