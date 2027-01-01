#![windows_subsystem = "windows"]
mod about;
mod app;
mod capture;
mod card;
mod outcome;
mod paint;
mod rows;
mod settings;
mod spring;
mod strip_outcome;
mod surface;
mod theme;
mod tip;
mod track_finish;
mod view;

use clap::{Parser, Subcommand};
use flip::plan::{Format, Preset};
use outcome::{
    Outcome, canceled_outcome, convert, guarded, name, planned_label, restore, short_reason,
    target_label,
};
use rows::{Row, State, Undo, Work};
use std::{
    path::PathBuf,
    sync::{Arc, Mutex, mpsc},
};
use view::{Hit, UndoButton, View};
use windows::Win32::{
    Foundation::HWND,
    System::{
        Ole::OleInitialize,
        Threading::INFINITE,
        WinRT::{
            CreateDispatcherQueueController, DQTAT_COM_NONE, DQTYPE_THREAD_CURRENT,
            DispatcherQueueOptions,
        },
    },
    UI::{
        HiDpi::{DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext},
        WindowsAndMessaging::*,
    },
};

/// The working card's second line for "Remove location and camera info". "Remove audio" has none: its title says it.
const STRIP_LINE: &str = "Location and camera info";

// Glimpse app.rs uses a 16 ms frame while its card animates.
const FRAME_WAIT_MS: u32 = 16;

#[derive(Parser)]
struct Cli {
    #[arg(long, global = true, hide = true, default_value_t = 0)]
    owner: isize,
    #[command(subcommand)]
    action: Action,
}
#[derive(Subcommand)]
enum Action {
    Convert {
        #[arg(long)]
        to: String,
        #[arg(long)]
        smaller: bool,
        /// Remove location and camera info in place ("Remove location and camera info" in the menu).
        #[arg(long, conflicts_with = "smaller")]
        strip: bool,
        /// Save a copy without sound beside each video ("Remove audio" in the menu).
        #[arg(long, conflicts_with_all = ["smaller", "strip"])]
        no_audio: bool,
        #[arg(required = true, num_args = 1..)]
        files: Vec<PathBuf>,
    },
    Undo {
        #[arg(required = true, num_args = 1..)]
        files: Vec<PathBuf>,
    },
    /// The About card (the Start menu's "Flip" shortcut).
    About,
    /// Opens `settings.json`, writing the defaults first when it's absent (the Start menu's "Flip settings").
    Settings,
}

// Presentation is disposable; losing graphics must never end a worker transaction.
struct Presentation {
    card: Option<card::Card>,
    latest: String,
    busy: bool,
}
impl Presentation {
    fn new(owner: HWND) -> Self {
        let card = card::Card::new(owner, card::LIFETIME)
            .map_err(|e| app::log(&format!("Card: {e}")))
            .ok();
        Self {
            card,
            latest: String::new(),
            busy: true,
        }
    }
    fn update(&mut self, view: &View) {
        self.latest = format!("{}\n{}", view.title, view.line);
        self.busy = view.busy;
        if let Some(card) = &mut self.card
            && let Err(error) = card.update(view)
        {
            app::log(&format!("Card update: {error}"));
            self.card = None;
        }
    }
    /// Turns a click on the card's close chip into the body click, so one rule decides when a card may close.
    fn collect_chip_click(&self) {
        if self.card.as_ref().is_some_and(card::Card::take_chip_click) {
            app::push(app::Event::CardClick(Hit::Body));
        }
    }
    fn dismiss(&mut self) {
        if let Some(card) = &mut self.card {
            card.dismiss();
        }
    }
    /// The card's window, or none when the card couldn't be made.
    fn hwnd(&self) -> HWND {
        self.card.as_ref().map_or(HWND::default(), card::Card::hwnd)
    }
    /// How long the loop may sleep before the next tick, in milliseconds.
    fn wait_ms(&mut self) -> u32 {
        match self.card.as_mut().map(card::Card::idle_wait) {
            None => INFINITE,
            Some(card::Wait::Frame) => FRAME_WAIT_MS,
            Some(card::Wait::Until(left)) => u32::try_from(left.as_millis()).unwrap_or(INFINITE),
            Some(card::Wait::Message) => INFINITE,
        }
    }
    fn tick(&mut self) -> bool {
        if let Some(card) = &mut self.card {
            match card.tick() {
                Ok(alive) => return alive,
                Err(error) => {
                    app::log(&format!("Card frame: {error}"));
                    self.card = None;
                }
            }
        }
        if self.busy {
            return true;
        }
        // Work has completed. Only now may a fallback dialog block the UI thread.
        sill::message::show("Flip", &self.latest, sill::message::Icon::None);
        false
    }
}

/// The per-file fractions a running job has reported so far.
fn snapshot(fractions: &Mutex<Vec<f64>>) -> Vec<f64> {
    fractions
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone()
}

/// Starts restoring `targets` (row index and output path) on a worker thread, and shows "Restoring" at once.
fn start_restore(
    state: &mut State,
    targets: Vec<(usize, PathBuf)>,
    fractions: &Arc<Mutex<Vec<f64>>>,
    tx: &mpsc::Sender<Outcome>,
) {
    let (indexes, files): (Vec<_>, Vec<_>) = targets.into_iter().unzip();
    state.title = format!("Restoring {}", name(&files));
    state.line.clear();
    state.sticky = false;
    state.work = Work::Restoring(indexes);
    *fractions
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = vec![0.0; files.len()];
    let fractions = fractions.clone();
    let tx = tx.clone();
    let fallback_title = format!("Couldn't restore {}", name(&files));
    std::thread::spawn(move || {
        // A disconnected receiver no longer needs the completed restore outcome.
        let _ = tx.send(guarded(fallback_title, || restore(files, false, fractions)));
        app::wake();
    });
}

/// The preset the `--smaller`, `--strip`, and `--no-audio` flags ask for.
fn preset_for(smaller: bool, strip: bool, no_audio: bool) -> Preset {
    if strip {
        Preset::Strip
    } else if no_audio {
        Preset::Mute
    } else if smaller {
        Preset::Smaller
    } else {
        Preset::Normal
    }
}

fn run() -> anyhow::Result<()> {
    let cli = Cli::try_parse()?;
    unsafe {
        // The manifest may have set this already; Windows then rejects a second assignment.
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        OleInitialize(None)?;
    }
    let _queue = unsafe {
        CreateDispatcherQueueController(DispatcherQueueOptions {
            dwSize: size_of::<DispatcherQueueOptions>() as u32,
            threadType: DQTYPE_THREAD_CURRENT,
            apartmentType: DQTAT_COM_NONE,
        })?
    };
    app::register_ui_thread();
    // sill's own lines (its tooltips' late commits, the priority mode) go to Flip's log.
    sill::log::set_app_log(app::log);
    let (tx, rx) = mpsc::channel();
    let (files, conversion) = match cli.action {
        Action::Convert {
            to,
            smaller,
            strip,
            no_audio,
            files,
        } => (files, Some((to, preset_for(smaller, strip, no_audio)))),
        Action::Undo { files } => (files, None),
        Action::About => {
            about::run(HWND(cli.owner as *mut _));
            return Ok(());
        }
        Action::Settings => {
            settings::run();
            return Ok(());
        }
    };
    // "same" means each file's own format (Smaller); anything else names the target.
    let target = conversion.as_ref().map(|(to, _)| {
        if to == "same" {
            Ok(None)
        } else {
            to.parse::<Format>().map(Some)
        }
    });
    let planned = |file: &PathBuf| match &target {
        Some(Ok(to)) => planned_label(file, *to),
        _ => planned_label(file, None),
    };
    let mut state = State {
        title: match &conversion {
            Some((_, Preset::Strip)) => format!("Removing info from {}", name(&files)),
            Some((_, Preset::Mute)) => format!("Removing audio from {}", name(&files)),
            Some(_) => format!("Converting {}", name(&files)),
            None => format!("Restoring {}", name(&files)),
        },
        line: match &conversion {
            Some((_, Preset::Strip)) => STRIP_LINE.into(),
            Some((_, Preset::Mute)) => String::new(),
            Some((to, preset)) if to != "same" => format!(
                "To {}{}",
                to.to_uppercase(),
                if *preset == Preset::Smaller {
                    ", smaller"
                } else {
                    ""
                }
            ),
            _ => String::new(),
        },
        sticky: false,
        work: if conversion.is_some() {
            Work::Converting
        } else {
            Work::Restoring((0..files.len()).collect())
        },
        // A conversion card holds Undo's slot from its first frame; a restore card never offers Undo.
        offers_undo: conversion.is_some(),
        cancel: UndoButton::Cancel,
        rows: files
            .iter()
            .map(|file| Row {
                label: planned(file),
                detail: String::new(),
                undo: Undo::Never,
                sizes: None,
            })
            .collect(),
        batch: None,
        complete: false,
    };
    let fractions = Arc::new(Mutex::new(vec![0.0; files.len()]));

    // The card is built and drawn before the worker starts, so decoding can't delay its first paint, and
    // it shows "Converting N files" with an indeterminate bar from the start instead of after a delay.
    let mut presentation = Presentation::new(HWND(cli.owner as *mut _));
    let mut shown = state.view(&snapshot(&fractions));
    presentation.update(&shown);

    let source_label = Arc::new(Mutex::new(None::<String>));
    let cancellation = flip::batch::Cancellation::default();
    {
        let worker_label = source_label.clone();
        let worker_cancellation = cancellation.clone();
        let worker_fractions = fractions.clone();
        let worker_tx = tx.clone();
        let fallback_title = match &conversion {
            Some((_, Preset::Strip)) => format!("Couldn't remove info from {}", name(&files)),
            Some((_, Preset::Mute)) => format!("Couldn't remove audio from {}", name(&files)),
            Some(_) => format!("Couldn't convert {}", name(&files)),
            None => format!("Couldn't restore {}", name(&files)),
        };
        std::thread::spawn(move || {
            let result = guarded(fallback_title, || match (conversion, target) {
                (Some((_, preset)), Some(Ok(to))) => {
                    let label = target_label(&files, to);
                    *worker_label
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(match preset {
                        Preset::Strip => STRIP_LINE.to_owned(),
                        Preset::Mute => String::new(),
                        Preset::Smaller => format!("To {label}, smaller"),
                        _ => format!("To {label}"),
                    });
                    app::wake();
                    convert(
                        files,
                        to,
                        preset,
                        worker_fractions,
                        label,
                        worker_cancellation,
                    )
                }
                (Some(_), Some(Err(e))) => Outcome {
                    title: format!("Couldn't convert {}", name(&files)),
                    line: short_reason(&e).into(),
                    sticky: true,
                    converted: None,
                    rows: Vec::new(),
                    batch: None,
                },
                _ => restore(files, true, worker_fractions),
            });
            // A disconnected receiver means presentation has exited; the engine work is already finished.
            let _ = worker_tx.send(result);
            app::wake();
        });
    }

    loop {
        unsafe {
            let mut msg = MSG::default();
            while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                if msg.message == WM_QUIT && state.work == Work::Idle {
                    return Ok(());
                }
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
        if let Some(label) = source_label
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
            // Keep "Canceling" visible; a late source label must not replace it.
            && state.cancel != UndoButton::Canceling
        {
            state.line = label;
        }
        if let Ok(outcome) = rx.try_recv() {
            match state.work {
                // A Cancel click can be accepted after the worker constructed its result. Final
                // presentation honors that request even when every file had already crossed the
                // atomic commit boundary.
                Work::Converting if cancellation.is_canceled() => {
                    state.finish_conversion(canceled_outcome(outcome));
                }
                Work::Converting => state.finish_conversion(outcome),
                Work::Restoring(_) => state.finish_restore(outcome),
                Work::Idle => {}
            }
        }
        presentation.collect_chip_click();
        for event in app::take() {
            let idle = state.work == Work::Idle;
            match event {
                app::Event::CardClick(Hit::Cancel) => {
                    if state.work == Work::Converting && state.cancel == UndoButton::Cancel {
                        cancellation.cancel();
                        state.cancel = UndoButton::Canceling;
                        state.line = "Canceling".into();
                    }
                }
                app::Event::CardClick(Hit::Undo) if idle => {
                    let targets = state.restorable();
                    if !targets.is_empty() {
                        start_restore(&mut state, targets, &fractions, &tx);
                    }
                }
                app::Event::CardClick(Hit::Row(index)) if idle => {
                    if let Some(target) = state
                        .restorable()
                        .into_iter()
                        .find(|(row, _)| *row == index)
                    {
                        start_restore(&mut state, vec![target], &fractions, &tx);
                    }
                }
                app::Event::CardClick(Hit::Body) | app::Event::Dismiss if idle => {
                    presentation.dismiss();
                }
                _ => {}
            }
        }
        // Repaint only what changed, from the same state the buttons and rows read.
        let view = state.view(&snapshot(&fractions));
        if view != shown {
            presentation.update(&view);
            shown = view;
        }
        let running = state.work != Work::Idle;
        if !presentation.tick() && !running {
            break;
        }
        // Worker progress and completion post a message; only visible motion needs frame wakes.
        let wait = presentation.wait_ms();
        unsafe {
            let _ = MsgWaitForMultipleObjectsEx(None, wait, QS_ALLINPUT, MWMO_INPUTAVAILABLE);
        }
    }
    Ok(())
}
fn main() {
    if let Err(e) = run() {
        app::log(&format!("Startup: {e:#}"));
        app::error_box("Couldn't start Flip");
        std::process::exit(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unavailable_presentation_keeps_active_work_alive() {
        let mut presentation = Presentation {
            card: None,
            latest: String::new(),
            busy: true,
        };
        assert!(presentation.tick());
    }
}
