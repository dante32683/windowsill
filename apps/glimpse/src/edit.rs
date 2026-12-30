//! `glimpse edit <saved> [--from <private copy>] [--unsaved] [--demo]`: the corner card's click opens the screenshot
//! in the suite's preview card with edit mode on (`crates/preview-card/docs/canvas.md`, section 5), in a one-shot
//! process started from the front copy (`main::start_edit`), so the resident never builds a card, a device, or an
//! editor.
//! The card is the editor: it is kept on top, takes the keyboard, has no taskbar button, and its strip offers Rotate,
//! Convert, Copy text, File info, and Open once the edit ends. Save goes over the file through Flip's journal (Undo
//! takes it back) and also copies, as Glimpse's Save always has. The process ends when the card has closed and no
//! save is still writing. Leaving edit mode closes the card (`Card::set_close_after_edit`): Close and Esc at once when
//! nothing is undelivered (a Copy or Save delivers the marks until they change again, `Layer::unsaved`), else after the
//! discard question, and a Save that lands closes it too; a failed Save keeps the editor open with its reason.
//!
//! `--from` names Glimpse's private PNG copy of the shot. When `<saved>` isn't there to edit (`--unsaved`: Glimpse's
//! save is still writing it, or failed; or the file was moved or deleted before the click), the card edits the
//! private copy, and each Save goes to `<saved>`'s name instead (`stand_in.rs`).
//!
//! `--standby <ready>` starts the editor ahead of the click: it loads and warms up, then waits for the resident to
//! hand it the arguments above on stdin, and exits if none come; it sets the `<ready>` event once its card shows
//! (`standby.rs`). The resident starts every editor this way. When the save was still writing, the resident says
//! where it landed on the same pipe, before or after the click, and the card takes the file over from the private
//! copy (`Host::take_over`).
//!
//! `--demo` drives every tool through the card (`markup::demo`, `Card::demo_step`), one step per `DEMO_STEP_GAP`,
//! ends with Save, and exits 0 once the save landed, or 1 on a failed check or after `DEMO_TIMEOUT`.

mod stand_in;
pub(crate) mod standby;

use crate::app::log;
use preview_card::{
    Action, ActionSet, Card, CardInput, Config, Deck, DeckHost, Edits, Look, Opened, Pick, Slot, Subject, place, sizes::CardSizes,
};
use stand_in::StandIn;
use std::{
    cell::RefCell,
    collections::VecDeque,
    path::{Path, PathBuf},
    sync::atomic::{AtomicU32, Ordering},
    time::{Duration, Instant},
};
use windows::{
    Win32::{
        Foundation::{E_FAIL, LPARAM, POINT, WPARAM},
        System::{
            Ole::{OleInitialize, OleUninitialize},
            Threading::GetCurrentThreadId,
            WinRT::{CreateDispatcherQueueController, DQTAT_COM_NONE, DQTYPE_THREAD_CURRENT, DispatcherQueueOptions},
        },
        UI::{
            HiDpi::{DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext},
            Input::KeyboardAndMouse::SetFocus,
            WindowsAndMessaging::{
                DispatchMessageW, GetCursorPos, MSG, MsgWaitForMultipleObjects, PM_REMOVE, PeekMessageW, PostThreadMessageW,
                QS_ALLINPUT, SetForegroundWindow, TranslateMessage, WM_NULL, WM_QUIT,
            },
        },
    },
    core::{Error, Result},
};

/// What the card offers once the edit ends (`canvas.md`, section 5): Rotate (chosen 2026-11-14: "i want this in
/// glimpse i think no matter what"), Markup to edit again, Convert and Copy text in the "⋯" menu, File info, and
/// Open. Keep on top is there because the card is kept from the start: its slot shows the lit pin and Fold, as on
/// every kept card in Peep, Scout, and Stash (`docs/actions.md`, Keep on top), and Close takes the far-right corner.
const ACTIONS: ActionSet = ActionSet::of(&[
    Action::KeepOnTop,
    Action::Rotate,
    Action::Markup,
    Action::Convert,
    Action::CopyText,
    Action::Info,
    Action::Open,
]);
/// What the card offers while it edits the private copy in the saved file's place (`stand_in.rs`): nothing that
/// would act on the temporary file as if it were the screenshot (Rotate, Convert, Open).
const STAND_IN_ACTIONS: ActionSet = ActionSet::of(&[Action::KeepOnTop, Action::Markup, Action::CopyText, Action::Info]);
/// The input window's title is "<name> - Glimpse", which scripts find the card by.
const APP_NAME: &str = "Glimpse";
/// The demo feeds one step per this long, so each one draws a frame as real input would (the old editor's timer).
const DEMO_STEP_GAP: Duration = Duration::from_millis(30);
/// A demo that hasn't saved by then has hung: about 130 steps at `DEMO_STEP_GAP` and a save take under 5 s.
const DEMO_TIMEOUT: Duration = Duration::from_secs(15);
/// The kept card's input id is never 0 (`Deck`), so input from the card's first sink, before it is kept, is ignored.
const BEFORE_KEPT: u64 = 0;
/// How often the card is looked at while it waits for its first complete frame, before the loop's first message wait.
const HELD_POLL: Duration = Duration::from_millis(2);
/// The longest the loop holds off its first message wait for that frame; the picture itself gives up after 2 s
/// (`peep_viewer`'s `HOLD_AT_MOST`), so this only bounds a card that never reveals.
const HELD_AT_MOST: Duration = Duration::from_secs(3);
/// What the demo's process exits with when a check failed or it timed out.
const DEMO_FAILED: i32 = 1;
/// `<saved>` is only the name Glimpse's save is going to, or would have had (`main::edit_arguments`): a file there
/// may be an older shot's, so the card edits the private copy in its place.
pub(crate) const UNSAVED: &str = "--unsaved";

thread_local! {
    static INPUT: RefCell<VecDeque<(u64, CardInput)>> = const { RefCell::new(VecDeque::new()) };
}

/// This thread's id, for `wake`: a save still writing after the card closed ends on a worker thread.
static UI_THREAD: AtomicU32 = AtomicU32::new(0);

/// A job's worker ended (`preview_card::on_work_done`): the loop looks again whether it can exit.
fn wake() {
    // SAFETY: posts an empty message to this process's UI thread; failing means it has already gone.
    unsafe {
        let _ = PostThreadMessageW(UI_THREAD.load(Ordering::Relaxed), WM_NULL, WPARAM(0), LPARAM(0));
    }
}

struct Host {
    deck: Deck<()>,
    /// Set when the card edits the private copy in the saved file's place.
    stand_in: Option<StandIn>,
    /// Where the shot's save landed while the card stood in for it, until the card is free to take it over.
    landed: Option<PathBuf>,
}

impl Host {
    /// The shot's save landed (`landed`) while the card edits the private copy in its place: the card takes the
    /// saved file over (`Card::take_over`), so Save goes over it through Flip's journal and the strip offers every
    /// action. A Save that already went to a file of its own, or is being written, keeps the stand-in, and later
    /// Saves go to that file. A card job still running on the private copy puts it off to a later turn.
    fn take_over(&mut self, id: u64) -> Result<()> {
        let Some(saved) = self.landed.take() else { return Ok(()) };
        let Some(stand_in) = self.stand_in.as_ref() else { return Ok(()) };
        if !stand_in.untouched() {
            log(&format!("edit: {} landed after a Save of the edit; Saves keep going to that file", saved.display()));
            return Ok(());
        }
        let Some(card) = self.deck.card_mut(id) else { return Ok(()) };
        if card.take_over(&saved, ACTIONS)? {
            log(&format!("edit: {} landed; the card edits it in the private copy's place", saved.display()));
            self.stand_in = None;
        } else {
            self.landed = Some(saved);
        }
        Ok(())
    }
}

impl DeckHost<()> for Host {
    fn deck(&mut self) -> &mut Deck<()> {
        &mut self.deck
    }

    /// Through Explorer, so the app doesn't inherit this process's token (`sill::launch`).
    fn open(&mut self, slot: Slot) -> Opened {
        let Slot::Kept(id) = slot else { return Opened::NoFile };
        let Some(path) = self.deck.file(id) else { return Opened::NoFile };
        let shown = path.clone();
        sill::launch::open(&path, move |error| log(&format!("edit: couldn't open {}: {error}", shown.display())));
        Opened::Yes
    }

    /// A late Open with failure reaches only the log, which the card writes: this one-shot process has no tray
    /// icon, and it ends once the card has closed (a known gap).
    fn context_menu(&mut self, slot: Slot, (x, y): (i32, i32)) -> Result<bool> {
        let Slot::Kept(id) = slot else { return Ok(false) };
        self.deck.card_mut(id).map_or(Ok(false), |card| card.show_menu(x, y, |_| {}))
    }

    fn more_menu(&mut self, slot: Slot) -> Result<Option<Pick>> {
        let Slot::Kept(id) = slot else { return Ok(None) };
        self.deck.card_mut(id).map_or(Ok(None), Card::more_menu)
    }

    // The loop looks at the deck after every input; nothing to arm.
    fn changed(&mut self) {}

    /// Ctrl+C once the edit has ended copies the shot as an image, as every Glimpse copy does (`Card::copy_picture`).
    fn copy(&mut self, slot: Slot) -> Result<()> {
        let Slot::Kept(id) = slot else { return Ok(()) };
        if let Some(card) = self.deck.card_mut(id) {
            card.copy_picture()?;
        }
        Ok(())
    }
}

/// The command line: the saved file (or the save's target), the private copy, `--unsaved`, and `--demo`.
struct Args {
    saved: PathBuf,
    from: Option<PathBuf>,
    unsaved: bool,
    demo: bool,
}

fn parse(args: impl Iterator<Item = std::ffi::OsString>) -> Option<Args> {
    let (mut saved, mut from, mut unsaved, mut demo) = (None, None, false, false);
    let mut args = args;
    while let Some(arg) = args.next() {
        if arg == "--demo" {
            demo = true;
        } else if arg == UNSAVED {
            unsaved = true;
        } else if arg == "--from" {
            from = Some(PathBuf::from(args.next()?));
        } else if saved.is_none() {
            saved = Some(PathBuf::from(arg));
        } else {
            return None;
        }
    }
    Some(Args { saved: saved?, from, unsaved, demo })
}

pub fn run() -> Result<()> {
    // The corner card's click started this process, or handed a standby its arguments: the card's first frame ends a
    // measure from then (`preview_card::timed::OPEN`), and its line's `qpc` lets the perf runner time it from the
    // click it sent.
    sill::latency::init(log);
    let given: Vec<std::ffi::OsString> = std::env::args_os().skip(2).collect();
    let args = match given.as_slice() {
        [flag, ready] if flag == standby::FLAG => {
            if !standby::keep_ready(ready) {
                return Err(usage());
            }
            None
        }
        _ => {
            sill::latency::begin_at(preview_card::timed::OPEN, sill::latency::Start::now());
            Some(parse(given.into_iter()).ok_or_else(usage)?)
        }
    };
    // SAFETY: process and thread setup before any window exists; the controller lives for the whole run.
    let _queue = unsafe {
        // Fails only if awareness was already set (the manifest or an earlier call); either way it's set.
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        // The card's shell icons and file drags need OLE on this thread, as in every card host.
        OleInitialize(None)?;
        UI_THREAD.store(GetCurrentThreadId(), Ordering::Relaxed);
        CreateDispatcherQueueController(DispatcherQueueOptions {
            dwSize: size_of::<DispatcherQueueOptions>() as u32,
            threadType: DQTYPE_THREAD_CURRENT,
            apartmentType: DQTAT_COM_NONE,
        })?
    };
    preview_card::on_work_done(wake);
    let code = match args {
        Some(args) => edit(&args),
        None => stand_by(),
    };
    preview_card::shutdown();
    // SAFETY: pairs the OleInitialize above, after every card is gone.
    unsafe { OleUninitialize() };
    match code {
        Ok(0) => Ok(()),
        Ok(code) => std::process::exit(code),
        Err(error) => Err(error),
    }
}

/// This process's memory for the standby's log line, so its cost shows in `glimpse.log`.
fn memory_label() -> String {
    sill::memory::usage().map_or_else(|| "memory unknown".to_owned(), |usage| usage.label())
}

fn usage() -> Error {
    Error::new(E_FAIL, "Usage: glimpse edit <saved.webp|png> [--from <private copy>] [--unsaved] [--demo]")
}

/// A standby's life (`standby.rs`): warm up, wait for the shot's arguments and open its card unshown, then show it
/// on the click. The exit code; 0 when the card went without a click.
fn stand_by() -> Result<i32> {
    let started = Instant::now();
    // Reading starts before the warm-up, so the resident's hand-over never waits on this process.
    let mut handover = standby::Handover::listen(wake)?;
    standby::warm_up();
    let warmed = started.elapsed();
    let warm_memory = memory_label();
    let Some(given) = handover.arguments() else { return Ok(0) };
    let mut args = parse(given.into_iter()).ok_or_else(usage)?;
    let monitor = pointer_monitor();
    let mut prepared = prepare(&args, monitor)?;
    let given_at = started.elapsed();
    // Until the click, the unshown card's picture finishes decoding on a worker; the loop pumps messages meanwhile, as
    // a window's thread must.
    loop {
        match handover.poll() {
            standby::Next::Wait => {
                if !pump() {
                    return Ok(0);
                }
                prepared.host.deck.tick();
                handover.wait();
            }
            // The save landed before the click: the card takes it over unshown, so it shows the file from its first
            // frame, and a card prepared again below opens the file itself.
            standby::Next::Landed(saved) => {
                (args.saved, args.unsaved) = (saved.clone(), false);
                prepared.host.landed = Some(saved);
                prepared.host.take_over(prepared.id)?;
                if prepared.host.stand_in.is_none() {
                    prepared.file = args.saved.clone();
                }
            }
            standby::Next::Cancel => return Ok(0),
            standby::Next::Show => break,
        }
    }
    sill::latency::begin_at(preview_card::timed::OPEN, sill::latency::Start::now());
    log(&format!(
        "edit: standby warmed in {:.0} ms ({warm_memory}), had its shot {:.0} ms and the click {:.0} ms after it started \
         ({} with its card prepared)",
        warmed.as_secs_f64() * 1000.0,
        given_at.as_secs_f64() * 1000.0,
        started.elapsed().as_secs_f64() * 1000.0,
        memory_label()
    ));
    // The pointer moved to another monitor since (the corner card is on the pointer's monitor at the shot, so this
    // is rare): the editor opens where the click was, as one started on the click does.
    let now = pointer_monitor();
    if now != prepared.monitor {
        drop(prepared);
        prepared = prepare(&args, now)?;
    }
    show(prepared, &args, Some(handover))
}

/// Opens the card on the shot with edit mode on and runs it to its end. The exit code (the demo's result).
fn edit(args: &Args) -> Result<i32> {
    let prepared = prepare(args, pointer_monitor())?;
    show(prepared, args, None)
}

/// The monitor under the pointer, where the editor's card opens; the primary monitor's side if Windows can't say.
fn pointer_monitor() -> place::Monitor {
    let mut pointer = POINT::default();
    // SAFETY: a plain read of the pointer's position; on failure the card opens on the primary monitor's side.
    let _ = unsafe { GetCursorPos(&mut pointer) };
    place::Monitor::at(pointer)
}

/// The editor's card, open with edit mode on but not shown yet: `edit` shows it at once; a standby shows it on the
/// click (`stand_by`), so the click finds its picture already decoded.
struct Prepared {
    host: Host,
    id: u64,
    file: PathBuf,
    monitor: place::Monitor,
    /// How long `Card::open` took.
    built: Duration,
}

fn prepare(args: &Args, monitor: place::Monitor) -> Result<Prepared> {
    let stand_in = args.from.as_ref().filter(|_| args.unsaved || !has_picture(&args.saved));
    let file = stand_in.unwrap_or(&args.saved).clone();
    let mut subject = Subject::file(&file);
    if stand_in.is_some() {
        let why = if args.unsaved { "isn't saved yet" } else { "isn't there" };
        log(&format!("edit: {} {why}; editing the private copy {}", args.saved.display(), file.display()));
        // Named for the screenshot it stands in for; Save hands the edit to `StandIn`, never over the private copy.
        subject.name = args.saved.file_name().unwrap_or_default().to_string_lossy().into_owned();
        subject.edits = Edits::Handoff;
    }
    let layout = place::free(monitor);
    let config = Config {
        reveal: None,
        look: Look::solid(),
        activates: true,
        full_screen: true,
        app_name: Some(APP_NAME),
        // The old editor remembered no size either; a resize lasts for this card.
        sizes: CardSizes::default(),
        sized: Box::new(|_, _| {}),
        around_drag: Box::new(|_| {}),
        keep_device: None,
        input: Box::new(|input| INPUT.with_borrow_mut(|queue| queue.push_back((BEFORE_KEPT, input)))),
        actions: if stand_in.is_some() { STAND_IN_ACTIONS } else { ACTIONS },
        log,
    };
    let opened = Instant::now();
    let mut card = Card::open(config, layout, subject, (), |gfx| peep_viewer::open(gfx, &file))?;
    let built = opened.elapsed();
    card.set_copy_on_save(true);
    // The card is the editor: leaving edit mode closes it rather than showing a plain preview.
    card.set_close_after_edit(true);
    let mut host = Host { deck: Deck::new(log), stand_in: stand_in.map(|_| StandIn::new(args.saved.clone())), landed: None };
    let id = host.deck.keep(card, |id| Box::new(move |input| INPUT.with_borrow_mut(|queue| queue.push_back((id, input)))))?;
    preview_card::deck::edit(&mut host, id)?;
    Ok(Prepared { host, id, file, monitor, built })
}

/// Shows a prepared card, takes the foreground, tells the resident once it is drawn, and runs the card to its end.
/// A standby's `handover` may still say where the shot's save landed (`Host::take_over`).
fn show(prepared: Prepared, args: &Args, mut handover: Option<standby::Handover>) -> Result<i32> {
    let Prepared { mut host, id, file, built, .. } = prepared;
    let opened = Instant::now();
    if let Some(card) = host.deck.card_mut(id) {
        card.show()?;
        // The card takes the keyboard (the Text tool, Ctrl+Z). The resident allowed this process the foreground
        // (`AllowSetForegroundWindow`); if Windows refuses anyway, the card opens behind and its first click brings
        // it forward. The demo leaves the foreground alone, as the old editor's did.
        if !args.demo {
            // SAFETY: plain foreground and focus requests for the card's own window.
            unsafe {
                let _ = SetForegroundWindow(card.hwnd());
                let _ = SetFocus(Some(card.hwnd()));
            }
        }
    }
    // The resident's corner card goes once this card shows its first complete frame (`standby::shown`, cohesion
    // rule 4), so the loop ticks the card until then before it takes any message.
    while host.deck.card(id).is_some_and(Card::is_held) && opened.elapsed() < HELD_AT_MOST {
        host.deck.tick();
        std::thread::sleep(HELD_POLL);
    }
    standby::shown();
    let ms = |d: Duration| d.as_secs_f64() * 1000.0;
    log(&format!(
        "edit: {} shown in {:.0} ms (its card built in {:.0} ms before)",
        file.display(),
        ms(opened.elapsed()),
        ms(built)
    ));
    let mut demo = args.demo.then(|| Demo::start(&mut host, id)).flatten();
    if args.demo && demo.is_none() {
        log("edit --demo: the card isn't editing");
        return Ok(DEMO_FAILED);
    }
    loop {
        if !pump() {
            break;
        }
        while let Some((from, input)) = INPUT.with_borrow_mut(VecDeque::pop_front) {
            if from != BEFORE_KEPT {
                preview_card::deck::input(&mut host, preview_card::Slot::Kept(from), input);
            }
        }
        let mut due = host.deck.tick().next;
        if let Some(stand_in) = host.stand_in.as_mut() {
            for png in host.deck.take_edited() {
                stand_in.start(png, host.deck.card_mut(id), wake);
            }
            stand_in.land(host.deck.card_mut(id))?;
            if let Some(saved) = handover.as_mut().and_then(standby::Handover::landed) {
                host.landed = Some(saved);
            }
            host.take_over(id)?;
        }
        if let Some(run) = demo.as_mut() {
            match run.turn(&mut host, id)? {
                DemoTurn::Next(at) => due = [due, Some(at)].into_iter().flatten().min(),
                DemoTurn::Ended(code) => {
                    host.deck.close(id);
                    demo = None;
                    if code != 0 {
                        wait_for_saves();
                        return Ok(code);
                    }
                }
            }
        }
        if host.deck.card(id).is_some_and(Card::close_requested) {
            host.deck.close(id);
        }
        let writing = host.stand_in.as_ref().is_some_and(StandIn::busy);
        if host.deck.is_empty() && !preview_card::work_running() && !writing {
            break;
        }
        wait(due);
    }
    Ok(0)
}

/// Whether `path` is a file with something in it: an empty one is a save reservation that never got its picture.
fn has_picture(path: &Path) -> bool {
    std::fs::metadata(path).is_ok_and(|meta| meta.is_file() && meta.len() > 0)
}

/// Dispatches every waiting message; false once the thread was told to quit.
fn pump() -> bool {
    let mut msg = MSG::default();
    // SAFETY: a plain message pump on this thread.
    unsafe {
        while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
            if msg.message == WM_QUIT {
                return false;
            }
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
    true
}

/// Waits for the next frame when one is due now, else for input or the deadline (no deadline: input only).
fn wait(due: Option<Instant>) {
    if preview_card::frame_due(due) {
        sill::motion::wait_for_refresh();
        return;
    }
    let timeout =
        due.map_or(u32::MAX, |at| at.saturating_duration_since(Instant::now()).as_millis().min(u128::from(u32::MAX - 1)) as u32);
    // SAFETY: a plain wait on this thread for input or the next deadline.
    unsafe {
        MsgWaitForMultipleObjects(None, false, timeout, QS_ALLINPUT);
    }
}

/// A failed demo still lets a save under way finish before the process ends (`preview_card::wait_for_work`).
fn wait_for_saves() {
    const SAVE_WAIT: Duration = Duration::from_secs(20);
    preview_card::wait_for_work(SAVE_WAIT);
}

/// The `--demo` run under way.
struct Demo {
    steps: VecDeque<::markup::demo::Step>,
    next_at: Instant,
    until: Instant,
}

enum DemoTurn {
    /// Call again by then.
    Next(Instant),
    /// The run is over, with this exit code.
    Ended(i32),
}

impl Demo {
    fn start(host: &mut Host, id: u64) -> Option<Demo> {
        let steps = host.deck.card_mut(id)?.demo_steps()?;
        let now = Instant::now();
        Some(Demo { steps, next_at: now + DEMO_STEP_GAP, until: now + DEMO_TIMEOUT })
    }

    fn turn(&mut self, host: &mut Host, id: u64) -> Result<DemoTurn> {
        let now = Instant::now();
        if now >= self.until {
            log("edit --demo: timed out");
            return Ok(DemoTurn::Ended(DEMO_FAILED));
        }
        let Some(card) = host.deck.card_mut(id) else {
            // The last step was Save, and a Save that lands closes the card.
            if self.steps.is_empty() && !preview_card::work_running() {
                log("edit --demo: every check passed and the edit saved");
                return Ok(DemoTurn::Ended(0));
            }
            log("edit --demo: the card closed");
            return Ok(DemoTurn::Ended(DEMO_FAILED));
        };
        if self.steps.is_empty() {
            // The last step was Save: the run passes once it landed and ended the edit.
            if !card.is_editing() && !preview_card::work_running() {
                log("edit --demo: every check passed and the edit saved");
                return Ok(DemoTurn::Ended(0));
            }
            return Ok(DemoTurn::Next(now + DEMO_STEP_GAP));
        }
        if now < self.next_at {
            return Ok(DemoTurn::Next(self.next_at));
        }
        if let Some(step) = self.steps.pop_front()
            && let Some(label) = card.demo_step(step)?
        {
            log(&format!("edit --demo: check failed: {label}"));
            return Ok(DemoTurn::Ended(DEMO_FAILED));
        }
        self.next_at = now + DEMO_STEP_GAP;
        Ok(DemoTurn::Next(self.next_at))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(list: &[&str]) -> Option<Args> {
        parse(list.iter().map(std::ffi::OsString::from))
    }

    #[test]
    fn the_command_line_takes_the_saved_file_the_private_copy_and_the_flags_in_any_order() {
        let plain = args(&["shot.webp"]).unwrap();
        assert_eq!((plain.saved, plain.from, plain.demo), (PathBuf::from("shot.webp"), None, false));
        assert!(!plain.unsaved);
        let all = args(&["--demo", "shot.webp", UNSAVED, "--from", "copy.png"]).unwrap();
        assert_eq!((all.saved, all.from, all.demo), (PathBuf::from("shot.webp"), Some(PathBuf::from("copy.png")), true));
        assert!(all.unsaved);
        assert!(args(&[]).is_none(), "the saved file is needed");
        assert!(args(&["shot.webp", "--from"]).is_none(), "--from needs its path");
        assert!(args(&["a.webp", "b.webp"]).is_none(), "one saved file");
    }
}
