//! Work the card does to its file off the UI thread (`docs/actions.md`, Threading): Rotate, Convert, Markup, Copy
//! text, and Undo of what Flip's journal holds for the file. One job at a time per card; the strip dims while it
//! runs. The worker owns the path, sends progress and its result through a channel, and wakes the card's window
//! with `WM_NULL`, as the viewer's loaders do; `tick` takes what arrived, reloads the file, and says what happened
//! in the title row. A job that changes the file's name (Convert, and its Undo) is told to the host as `News`.
//!
//! Markup turns the card into the editor (`edit.rs`); its Save, Save as copy, and Copy are jobs that carry the marks
//! (`start_with`). A save publishes over the file through the journal (`markup_save.rs`), or hands a clip's edit to
//! the host (`Edits::Handoff`), and lands even if the card has closed meanwhile, since the user asked for it.

use crate::{
    Reaction,
    actions::Action,
    card::Card,
    title::name_of,
    turns,
    watch::{self, Watch},
};
use flip::{
    batch::Cancellation,
    plan::{Format, Preset},
    rotate::Turn,
};
use std::{
    path::{Path, PathBuf},
    sync::{
        Condvar, Mutex, OnceLock,
        atomic::{AtomicUsize, Ordering},
        mpsc::{self, Receiver, Sender},
    },
    time::{Duration, Instant},
};
use windows::{
    Win32::{
        Foundation::{HWND, LPARAM, WPARAM},
        UI::WindowsAndMessaging::{PostMessageW, WM_NULL},
    },
    core::Result,
};

/// What the row says when OCR found nothing to copy.
const NO_TEXT: &str = "No text found";
/// The tip (`flash`) after a save that landed in a file the card isn't showing, or that the card now shows in place
/// of the one it had: "Saved as photo (markup).png" (Markup's Save as copy, and Markup's Save kept beside a file
/// that changed while the editor was open).
const SAVED_AS: &str = "Saved as";
/// The tip (`flash`) after a Black out was saved over the file: Flip's undo store still holds what the bar covers
/// for a day (`flip::undo::REDACTION_RETENTION`; sooner if newer saves push it out past `flip::undo::MAX_RECORDS` or
/// the byte cap), so the redaction isn't final until the original is gone (chosen 2026-11-16).
const ORIGINAL_KEPT: &str = "Original kept a day for Undo";
/// The same for a PDF, whose blacked-out pages also lost their selectable text (`docs/canvas.md`, section 13.4).
const ORIGINAL_KEPT_PDF: &str = "Blacked-out pages saved as pictures · original kept a day for Undo";
/// How long a job runs before the row says so ("Trimming 42%"). A save whose result shows on the card says nothing
/// (chosen 2026-11-16: "the process is indicated instantly by the result"); only work still running after this long,
/// a Trim or a video's Convert, shows its word, so a fast save never flashes one (`docs/design.md`, cohesion 1 and 6).
pub(crate) const PROGRESS_DELAY: Duration = Duration::from_millis(500);
/// The done slot after a clip's edit went to the host as a new item (`Edits::Handoff`).
const HANDED_OFF: &str = "Saved as a new item";
/// The notice after Markup's save failed and its edit was kept beside the file.
const COPY_KEPT: &str = "Couldn't save · kept a copy";
/// As `COPY_KEPT`, when the host's copy on Save failed too: the clipboard still holds what it held before.
const COPY_KEPT_NOT_COPIED: &str = "Couldn't save or copy · kept a copy";
/// A job whose worker ended without a result (a panic), told like any failure.
const JOB_STOPPED: &str = "the job stopped unexpectedly";

/// Card jobs running in this process, counting ones whose card has closed (a Markup save, or a closed edit's copy).
static RUNNING: AtomicUsize = AtomicUsize::new(0);
/// The host's call for when the last running job ends (`on_work_done`).
static ON_WORK_DONE: OnceLock<fn()> = OnceLock::new();
/// Signaled each time a job ends, for a host quitting with work still running (`wait_for_work`).
static WORK_ENDED: (Mutex<()>, Condvar) = (Mutex::new(()), Condvar::new());
/// The log of the host whose card started the first job, for `wait_for_work`'s line when it gives up.
static WORK_LOG: OnceLock<fn(&str)> = OnceLock::new();

/// Whether a card job is still running in this process, perhaps for a card that has closed: a Markup save lands
/// after its card goes. A host that quits with its last card (`peep view`) waits for it.
pub fn work_running() -> bool {
    RUNNING.load(Ordering::SeqCst) > 0
}

/// Blocks until no card job is running, or `bound` has passed: a host quitting calls it after dropping its cards, so
/// a save under way, or the copy a card closed mid-edit keeps (`Card::rescue_edit`), lands before the process ends.
/// True when the work finished; otherwise the host's log says the rest ends with the process.
pub fn wait_for_work(bound: Duration) -> bool {
    let (lock, ended) = &WORK_ENDED;
    let guard = lock.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let (_guard, waited) =
        ended.wait_timeout_while(guard, bound, |_| work_running()).unwrap_or_else(std::sync::PoisonError::into_inner);
    if waited.timed_out()
        && let Some(log) = WORK_LOG.get()
    {
        log(&format!("card jobs still running after {} s at quit end with the process", bound.as_secs()));
    }
    !waited.timed_out()
}

/// Names the log `wait_for_work` writes to; the first card that starts a job sets it.
pub(crate) fn remember_log(log: fn(&str)) {
    let _ = WORK_LOG.set(log);
}

/// Writes a worker's line to the log `remember_log` named (a job's worker has no card to ask).
pub(crate) fn log_line(line: &str) {
    if let Some(log) = WORK_LOG.get() {
        log(line);
    }
}

/// Has `done` called, on the job's worker thread, each time the last running job ends, so a host waiting on
/// `work_running` can look again (it should only post itself a message). The first call wins.
pub fn on_work_done(done: fn()) {
    let _ = ON_WORK_DONE.set(done);
}

/// One running job in `RUNNING`, however its worker ends (a panic included).
pub(crate) struct Running;

impl Running {
    pub(crate) fn start() -> Self {
        RUNNING.fetch_add(1, Ordering::SeqCst);
        Running
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        let last = RUNNING.fetch_sub(1, Ordering::SeqCst) == 1;
        // Under the lock, so a waiter that just saw work running can't miss this.
        let (lock, ended) = &WORK_ENDED;
        drop(lock.lock().unwrap_or_else(std::sync::PoisonError::into_inner));
        ended.notify_all();
        if last && let Some(done) = ON_WORK_DONE.get() {
            done();
        }
    }
}

/// An item of the "⋯" menu: a title-row button that didn't fit the card's width (`StripLayout::overflow`), Undo of
/// the card's last save, a conversion to one of the file's targets, or Copy text.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Pick {
    Button(Action),
    Undo(Undoable),
    Convert(Format),
    CopyText,
}

impl Pick {
    /// The menu's label: "Undo Rotate", "Convert to WEBP" (the extension in capitals, as Flip's own menus write
    /// them), "Copy text".
    pub fn label(self) -> String {
        match self {
            Pick::Button(action) => action.label().to_owned(),
            Pick::Undo(save) => format!("Undo {}", save.name()),
            Pick::Convert(format) => format!("Convert to {}", format.extension().to_ascii_uppercase()),
            Pick::CopyText => "Copy text".to_owned(),
        }
    }

    /// The keys that do the same on a card that takes the keyboard, for the menu's right column
    /// (`sill::dropdown::Item::keys`), as Scout's and Stash's menus show theirs: Ctrl+Z for the Undo item (`strip_key`),
    /// and a moved button's own key (`Action::tooltip`'s). Empty for none.
    pub fn keys(self) -> &'static str {
        match self {
            Pick::Undo(_) => "Ctrl+Z",
            Pick::Button(Action::Rotate) => "Ctrl+R",
            Pick::Button(Action::Info) => "I",
            Pick::Button(Action::Index) => "G",
            Pick::Button(_) | Pick::Convert(_) | Pick::CopyText => "",
        }
    }

    /// The menu row's text: the label, and on a card that takes the keyboard (`keys`) a tab and its keys, which the
    /// menu shows dimmer at the right (`sill::dropdown::Row::item`).
    pub fn menu_text(self, keys: bool) -> String {
        match self.keys() {
            shortcut if keys && !shortcut.is_empty() => format!("{}\t{shortcut}", self.label()),
            _ => self.label(),
        }
    }
}

/// A save this card made to its file since it opened on it, which the card's Undo can take back (`Card::saves`).
/// The card's Undo reaches only these: Flip's journal keeps older steps (earlier cards, Flip's own conversions) for
/// Flip's own Undo, and walking into them from the card took back edits the user never made here.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Undoable {
    Rotate,
    Convert(Format),
    Markup,
    SaveAsCopy,
    Trim,
}

impl Undoable {
    /// The save `job` makes that Undo can take back, if it makes one.
    fn of(job: Job) -> Option<Undoable> {
        match job {
            Job::Rotate(_) => Some(Undoable::Rotate),
            Job::Convert(format) => Some(Undoable::Convert(format)),
            Job::MarkupSave => Some(Undoable::Markup),
            Job::MarkupCopy => Some(Undoable::SaveAsCopy),
            Job::Trim => Some(Undoable::Trim),
            Job::MarkupClipboard | Job::CopyText | Job::Undo => None,
        }
    }

    /// What the save is called after "Undo": "Rotate", "Convert to PNG", "Markup", "Save as copy", "Trim".
    pub fn name(self) -> String {
        match self {
            Undoable::Rotate => "Rotate".to_owned(),
            Undoable::Convert(format) => Pick::Convert(format).label(),
            Undoable::Markup => "Markup".to_owned(),
            Undoable::SaveAsCopy => "Save as copy".to_owned(),
            Undoable::Trim => "Trim".to_owned(),
        }
    }
}

/// The most saves a card remembers for its Undo; older ones fall off the front. Generous: Flip's journal itself keeps
/// at most `flip::undo::MAX_RECORDS` steps, and an Undo the journal no longer has says "Couldn't undo".
pub(crate) const MAX_SAVES: usize = 100;

/// Something the host keeps a record of that a job changed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum News {
    /// The file the card shows has a new path (Convert gave it a new extension, or Undo gave the old one back).
    Replaced { old: PathBuf, new: PathBuf },
    /// A new file now sits beside the one the card showed, which is untouched (Markup's Save as copy); the card
    /// shows the new one.
    Added { new: PathBuf },
    /// A clip's edit (`Edits::Handoff`) is saved in this new PNG, which the host takes as a new item and then
    /// removes; the clip itself is untouched.
    Edited(PathBuf),
}

/// What a worker does to the card's file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Job {
    Rotate(Turn),
    Convert(Format),
    /// The in-card editor's Save, Save as copy, and Copy, carrying the marks (`Card::start_with`).
    MarkupSave,
    MarkupCopy,
    MarkupClipboard,
    /// Trim mode's Save, carrying the kept range (`trim_mode.rs`).
    Trim,
    CopyText,
    Undo,
}

impl Job {
    /// Whether the job writes, renames, or replaces the card's file (everything but reading it).
    fn writes_file(self) -> bool {
        !matches!(self, Job::CopyText | Job::MarkupClipboard)
    }
    /// The notice while the job runs (after `PROGRESS_DELAY`), the tip after a job whose result the card can't show
    /// (Copy text's "Copied", `flash`; the log's word for the rest), and the notice when it fails.
    fn words(self) -> (&'static str, &'static str, &'static str) {
        match self {
            Job::Rotate(_) => ("Rotating", "Rotated", "Couldn't rotate"),
            Job::Convert(_) => ("Converting", "Converted", "Couldn't convert"),
            Job::MarkupSave => ("Saving", "Saved", "Couldn't save"),
            Job::MarkupCopy => ("Saving a copy", "Saved a copy", "Couldn't save a copy"),
            Job::MarkupClipboard => ("Copying", "Copied", "Couldn't copy"),
            Job::Trim => ("Trimming", "Trimmed", "Couldn't trim"),
            Job::CopyText => ("Reading text", "Copied", "Couldn't copy text"),
            Job::Undo => ("Undoing", "Undone", "Couldn't undo"),
        }
    }

    /// Rotate and Undo finish in a moment, and a Markup save is the user's own ask; a conversion and a trim can take
    /// a while, so Esc (or trim mode's Cancel) stops them.
    fn stoppable(self) -> bool {
        matches!(self, Job::Convert(_) | Job::Trim)
    }

    /// Only a conversion stops when its card goes. A trim's Save is the user's own ask, like Markup's, and lands
    /// even if Scout's or Stash's card hides meanwhile.
    fn stops_with_card(self) -> bool {
        matches!(self, Job::Convert(_))
    }

    /// Runs the job on `file`, on the worker: the path the file has afterwards (a conversion names it anew, its
    /// Undo names it back), and whether it can be undone further (the journal keeps every step back).
    fn run(
        self,
        file: &Path,
        progress: &Sender<Message>,
        window: isize,
        cancellation: &Cancellation,
    ) -> std::result::Result<Ending, String> {
        let engine = flip::Engine::default();
        let saved = match self {
            // These carry the marks or the range, so they start through `start_with` with their own work.
            Job::MarkupSave | Job::MarkupCopy | Job::MarkupClipboard => {
                return Err("a markup save started without its marks".to_owned());
            }
            Job::Trim => return Err("a trim started without its range".to_owned()),
            Job::CopyText => return copy_text(file, window),
            Job::Rotate(turn) => engine.rotate(file, turn).map(|result| result.output),
            Job::Convert(target) => {
                let report = |p: flip::media::Progress| {
                    if let Some(fraction) = p.fraction {
                        let _ = progress.send(Message::Progress(fraction));
                        wake(window);
                    }
                };
                engine
                    .convert_cancellable(file, target, Preset::Normal, &report, cancellation)
                    .map(|conversion| conversion.result.output)
            }
            // Undo carries the save it takes back, so it starts through `start_undo` (`own_saves::undo`).
            Job::Undo => return Err("an undo started without its save".to_owned()),
        };
        let saved = saved.map_err(|error| format!("{error:#}"))?;
        Ok(Ending::Changed(outcome_of(&engine, file, &saved)?))
    }
}

/// Whether a markup save ended with the marks written (over the file, or beside it because the file had changed) and
/// nothing failed: no failed save, and the host's copy on Save, if any, worked. Marks handed to the host aren't
/// written yet: the host closes the card once they are (`Card::handed_save_ended`).
fn saved_cleanly(result: &std::result::Result<Ending, String>) -> bool {
    match result {
        Ok(Ending::Changed(outcome)) => outcome.not_copied.is_none(),
        Ok(Ending::Kept { failure, not_copied, .. }) => failure.is_none() && not_copied.is_none(),
        _ => false,
    }
}

/// Where the journal left the file and whether it can be undone further (the journal keeps every step back). The
/// journal answers with the canonical (`\\?\`) path; the file stayed in its folder, so only its name can have
/// changed.
pub(crate) fn outcome_of(engine: &flip::Engine, file: &Path, saved: &Path) -> std::result::Result<Outcome, String> {
    let file = saved.file_name().map_or_else(|| file.to_path_buf(), |name| file.with_file_name(name));
    let undoable = engine.can_undo(&file).map_err(|error| format!("{error:#}"))?;
    let left = crate::own_saves::left_by(&file);
    Ok(Outcome { file, undoable, original_kept: false, left, not_copied: None })
}

/// Copy text, on the worker: Windows' OCR reads the image and its text goes on the clipboard, owned by the card's
/// window.
fn copy_text(file: &Path, window: isize) -> std::result::Result<Ending, String> {
    let text = markup::ocr::read_text(&file.to_string_lossy()).map_err(|error| error.to_string())?;
    if text.trim().is_empty() {
        return Ok(Ending::Said(NO_TEXT));
    }
    markup::output::copy_text(HWND(window as *mut _), &text).map_err(|error| error.to_string())?;
    Ok(Ending::Done)
}

/// How a job ended well.
pub(crate) struct Outcome {
    /// Where the file is now (a conversion's new name, or a Save as copy's new file).
    file: PathBuf,
    pub(crate) undoable: bool,
    /// A Black out went over the file and the original sits in the undo store (`ORIGINAL_KEPT`).
    pub(crate) original_kept: bool,
    /// The file as the save left it, which the card's Undo checks before taking the save back (`own_saves`).
    left: Option<crate::own_saves::Left>,
    /// A Markup save that also copies (`Card::set_copy_on_save`) landed but couldn't copy, and why.
    pub(crate) not_copied: Option<String>,
}

/// How a job ended.
pub(crate) enum Ending {
    /// The file changed: the card reloads it, says the done word, and offers Undo when the journal has a step back.
    Changed(Outcome),
    /// Nothing on disk changed; the done word passes as a tip ("Copied", `flash`).
    Done,
    /// A clip's edit (`Edits::Handoff`) is in its own new PNG, which the host adds as a new item and then removes.
    Handed(PathBuf),
    /// Markup's Save couldn't land in the file, so the edit was kept as `copy` beside it. With no `failure`, the
    /// file had changed, been replaced, or gone since the editor opened, and the done slot says "Saved as a copy";
    /// otherwise saving failed (`failure` says why, in the log) and the notice says so. `not_copied` is why a host's
    /// copy on Save (`Card::set_copy_on_save`) failed after the copy was kept, so the row says the clipboard still
    /// holds what it held before.
    Kept { copy: PathBuf, failure: Option<String>, not_copied: Option<String> },
    /// Nothing happened, and the row says why ("No text found").
    Said(&'static str),
    /// Undo found the file no longer as the card's save left it, and changed nothing (`own_saves::undo`): the row
    /// says "Couldn't undo" and why, and the card forgets its saves.
    Stale(&'static str),
}

pub(crate) enum Message {
    /// How far a conversion is, 0 to 1 (only media reports it).
    Progress(f64),
    Done(std::result::Result<Ending, String>),
}

/// A job under way: which, on what, where its messages arrive, and how to stop it.
pub(crate) struct Work {
    pub(crate) job: Job,
    file: PathBuf,
    rx: Receiver<Message>,
    cancellation: Cancellation,
    /// The percentage last reported, so the notice is redrawn only when it changes.
    percent: Option<u32>,
    /// When the row starts saying the job is running, if it still is (`PROGRESS_DELAY`); None once it says so.
    notice_at: Option<Instant>,
    pending: turns::Rotations,
    /// The media player let go of the file for this job, so a job that doesn't land opens it again.
    released: bool,
    /// The content already shows every turn of this Rotate and the ones pending (`Content::turn`), so a saved
    /// rotation needs no reload.
    turned: bool,
    /// The card's file watch, set aside while the job writes the file: a look between the save and its result
    /// would take the save for an outside change and reload the file. Put back when the job ends.
    watch: Option<Watch>,
}

impl Drop for Work {
    /// A card that goes away mid-conversion stops it (a finished job's cancel is nothing).
    fn drop(&mut self) {
        if self.job.stops_with_card() {
            self.cancellation.cancel();
        }
    }
}

impl Outcome {
    pub(crate) fn file(&self) -> &Path {
        &self.file
    }
}

impl Work {
    /// When the row starts saying the job runs, while it hasn't yet (`PROGRESS_DELAY`).
    pub(crate) fn notice_due(&self) -> Option<Instant> {
        self.notice_at
    }
}

impl<T> Card<T> {
    /// Rotate remains available during a rotation; other jobs still disable the strip.
    pub(crate) fn accepts_action(&self, action: Action) -> bool {
        !self.strip.busy
            || (action == Action::Rotate && self.work.as_ref().is_some_and(|work| matches!(work.job, Job::Rotate(_))))
    }

    /// Does `action`'s shared default on the card's file. Rotate turns it a quarter turn clockwise, or
    /// counterclockwise while Shift is held (`rotate_turn`), saved at once through Flip's undo journal; the done
    /// slot then offers Undo, which takes back either direction. Markup turns the card into the editor
    /// (`begin_edit`), whose Save goes through the journal the same way. Copy text puts what Windows' OCR reads on the
    /// clipboard. Convert's targets come through the "⋯" menu (`pick`). The window actions (Open, Keep on top, Close,
    /// the menu) are the host's.
    pub fn perform(&mut self, action: Action) -> Result<()> {
        match action {
            Action::Rotate => self.start(Job::Rotate(turns::rotate_turn(turns::shift_held()))),
            Action::Markup => self.begin_edit(),
            Action::Trim => self.begin_trim(),
            Action::CopyText => self.start(Job::CopyText),
            Action::Convert
            | Action::More
            | Action::KeepOnTop
            | Action::Kept
            | Action::Fold
            | Action::Unfold
            | Action::Index
            | Action::Close
            | Action::Open
            | Action::Info => Ok(()),
        }
    }

    /// Does what the "⋯" menu picked: Undo takes back the card's last save; a conversion runs through Flip's engine
    /// on a worker, and the card then shows the new file. A button moved into the menu asks what a press on it would:
    /// the host passes the reaction on as it does a button's.
    pub fn pick(&mut self, pick: Pick) -> Result<Reaction> {
        match pick {
            Pick::Button(action) => return self.react_in_card(action),
            Pick::Undo(_) => self.start_undo()?,
            Pick::Convert(target) => self.start(Job::Convert(target))?,
            Pick::CopyText => self.perform(Action::CopyText)?,
        }
        Ok(Reaction::None)
    }

    /// The items of the "⋯" menu, in order: the title-row buttons the card's width moved into it (WinUI's
    /// CommandBar lists its overflowed primary commands first), "Undo <what>" while the card has a save of its own
    /// to take back and no job runs, the file's conversions (Flip's targets the host can encode, the file's own
    /// format left out), then Copy text, those the subject has.
    pub fn more_items(&self) -> Vec<Pick> {
        let mut items: Vec<Pick> = self.strip_layout().overflow.into_iter().map(Pick::Button).collect();
        if self.work.is_none()
            && let Some(save) = self.saves.last()
        {
            items.push(Pick::Undo(save.what));
        }
        if self.strip.set.has(Action::Convert)
            && let Some(file) = self.subject.file.as_deref()
        {
            // What the strip was built with: no disk search on the UI thread (`encoders.rs`).
            let encoders = crate::encoders::known();
            let own = flip::plan::guess_detection(file).and_then(|d| d.source.parse::<Format>().ok());
            let available = flip::plan::guess(std::slice::from_ref(&file.to_path_buf()));
            items.extend(
                available
                    .targets
                    .into_iter()
                    .filter(|&target| Some(target) != own && encoders.can_encode(target))
                    .map(Pick::Convert),
            );
        }
        if self.strip.set.has(Action::CopyText) {
            items.push(Pick::CopyText);
        }
        items
    }

    /// Stops a running conversion (Esc's first meaning while one runs). True when there was one to stop; Rotate
    /// and Undo are too quick to stop and aren't.
    pub fn cancel_work(&mut self) -> bool {
        match self.work.as_ref() {
            Some(work) if work.job.stoppable() => {
                work.cancellation.cancel();
                true
            }
            _ => false,
        }
    }

    /// What jobs changed that the host keeps a record of, since the last call.
    pub fn take_news(&mut self) -> Vec<News> {
        std::mem::take(&mut self.news)
    }

    /// The file a job wrote since the last call, so a host that follows Explorer can select it again.
    pub fn take_written(&mut self) -> Option<std::path::PathBuf> {
        self.written.take()
    }

    /// Takes back the newest save this card made to its file (`saves`), through the journal, if it made one.
    pub(crate) fn start_undo(&mut self) -> Result<()> {
        let Some(save) = self.saves.last() else { return Ok(()) };
        let left = save.left.clone();
        self.start_with(Job::Undo, move |file, _, _, _| crate::own_saves::undo(&flip::Engine::default(), file, &left))
    }

    /// Whether the card's Undo has a save of its own to take back.
    pub(crate) fn can_undo(&self) -> bool {
        !self.saves.is_empty()
    }

    /// Someone else changed the card's file (`why`), so its saves are no longer the newest steps in the journal and
    /// its Undo has nothing left to take back. Logged when there were saves, so a journey can tell this apart from an
    /// Undo the worker refused (`Ending::Stale`): which one a person meets depends on whether the watch saw the change
    /// before the Undo.
    pub(crate) fn forget_saves(&mut self, why: &str) {
        if self.saves.is_empty() {
            return;
        }
        (self.log)(&format!("card {}: forgot its saves: {why}", self.title.name()));
        self.saves.clear();
    }

    /// The "⋯" button follows whether the card has an Undo to offer (it holds the menu's "Undo <what>" even on a file
    /// with nothing else in it).
    fn refresh_undo(&mut self) {
        let undo = self.can_undo();
        if self.strip.undo != undo {
            self.strip.undo = undo;
            self.refresh_strip_ends();
        }
    }

    /// Says the running job's word once it has run `PROGRESS_DELAY` (`tick`, which wakes for it through
    /// `Work::notice_due`).
    pub(crate) fn work_notice(&mut self, now: Instant) -> Result<()> {
        let Some(work) = self.work.as_mut() else { return Ok(()) };
        if work.notice_at.is_none_or(|at| now < at) {
            return Ok(());
        }
        work.notice_at = None;
        let notice = match work.percent {
            Some(percent) => format!("{} {percent}%", work.job.words().0),
            None => work.job.words().0.to_owned(),
        };
        self.set_notice(&notice)
    }

    fn start(&mut self, job: Job) -> Result<()> {
        if let Some(work) = self.work.as_mut() {
            if let (Job::Rotate(_), Job::Rotate(turn)) = (work.job, job) {
                work.pending.push(turn);
                let shown = self.show_turn(turn)?;
                if let Some(work) = self.work.as_mut() {
                    work.turned &= shown;
                }
            }
            return Ok(());
        }
        self.begin(job)?;
        if let Job::Rotate(turn) = job
            && self.work.as_ref().is_some_and(|work| work.job == job)
        {
            let shown = self.show_turn(turn)?;
            if let Some(work) = self.work.as_mut() {
                work.turned = shown;
            }
        }
        Ok(())
    }

    /// Starts `job` with its own `run` and nothing else.
    fn begin(&mut self, job: Job) -> Result<()> {
        self.start_with(job, move |file, progress, window, cancellation| job.run(file, progress, window, cancellation))
    }

    /// Turns the picture on screen at once for a Rotate press, before the file is saved (seen 2026-11-16: Rotate
    /// must feel instant). True when the content turned; otherwise the saved file is reloaded as before.
    fn show_turn(&mut self, turn: Turn) -> Result<bool> {
        if !self.content.turn(turns::quarters(turn)) {
            return Ok(false);
        }
        self.keep = Some(crate::frame::Keep::Size);
        self.relayout()?;
        Ok(true)
    }

    /// Starts `job`, whose worker does `run` on the card's file: a job can carry its own payload (the marks of an
    /// edit) without `Job::run` growing for it. Nothing starts while another job runs.
    pub(crate) fn start_with(
        &mut self,
        job: Job,
        run: impl FnOnce(&Path, &Sender<Message>, isize, &Cancellation) -> std::result::Result<Ending, String> + Send + 'static,
    ) -> Result<()> {
        // A job works on the file as it is now: a reload still waiting for its picture swaps in first.
        self.settle_reload()?;
        if self.work.is_some() {
            if let Some(editing) = self.editing.as_mut() {
                editing.layer.done();
            }
            return Ok(());
        }
        let Some(file) = self.subject.file.clone() else { return Ok(()) };
        // The markup crate's lines (the editor, OCR, the clipboard) go to the host's log; the first call wins.
        markup::set_log(self.log);
        remember_log(self.log);
        // Windows won't rename or replace a file the media engine holds open, and Undo, Convert, and Trim all do: the
        // player lets go first (it keeps its last frame), and the card opens the file again after.
        let released = job.writes_file() && self.content.transport().map(|transport| transport.release()).is_some();
        let (tx, rx) = mpsc::channel();
        let window = self.hwnd.0 as isize;
        let cancellation = Cancellation::default();
        let (worker_file, worker_cancellation) = (file.clone(), cancellation.clone());
        let running = Running::start();
        std::thread::spawn(move || {
            let result = run(&worker_file, &tx, window, &worker_cancellation);
            // The card may be gone by now; then the result has no reader and the wake reaches no one.
            let _ = tx.send(Message::Done(result));
            wake(window);
            drop(running);
        });
        let watch = self.watch.take();
        self.work = Some(Work {
            job,
            file,
            rx,
            cancellation,
            percent: None,
            notice_at: Some(Instant::now() + PROGRESS_DELAY),
            pending: turns::Rotations::default(),
            released,
            turned: false,
            watch,
        });
        self.strip.busy = true;
        // What the row said about the last job goes; this one says nothing unless it runs past `PROGRESS_DELAY`.
        self.title.notice.clear();
        self.redraw()
    }

    /// Takes what a job sent (`tick`): progress into the notice, and its result, after which the card reloads the
    /// file and says what happened, or that it failed. A result for a file the card has moved on from is dropped.
    pub(crate) fn finish_work(&mut self) -> Result<()> {
        loop {
            let Some(work) = self.work.as_mut() else { return Ok(()) };
            let message = match work.rx.try_recv() {
                Ok(message) => message,
                Err(mpsc::TryRecvError::Empty) => return Ok(()),
                // The worker ended without its result (it panicked): the job failed, and the card must not stay busy.
                Err(mpsc::TryRecvError::Disconnected) => Message::Done(Err(JOB_STOPPED.to_owned())),
            };
            match message {
                Message::Progress(fraction) => {
                    let percent = (fraction.clamp(0.0, 1.0) * 100.0).round() as u32;
                    if work.percent != Some(percent) {
                        work.percent = Some(percent);
                        if work.notice_at.is_none() {
                            let notice = format!("{} {percent}%", work.job.words().0);
                            self.set_notice(&notice)?;
                        }
                    }
                }
                Message::Done(result) => {
                    let Some(mut work) = self.work.take() else { return Ok(()) };
                    let next = if result.is_ok() && self.subject.file.as_deref() == Some(work.file.as_path()) {
                        work.pending.take()
                    } else {
                        None
                    };
                    self.strip.busy = false;
                    let turned = work.turned;
                    self.finish_job(work, result)?;
                    if let Some(turn) = next {
                        // The pending turns are already on screen: save them without turning the picture again.
                        self.begin(Job::Rotate(turn))?;
                        if let Some(work) = self.work.as_mut() {
                            work.turned = turned;
                        }
                    }
                    return self.copy_after_job();
                }
            }
        }
    }

    fn finish_job(&mut self, mut work: Work, result: std::result::Result<Ending, String>) -> Result<()> {
        let (_, done, failed) = work.job.words();
        if self.subject.file.as_deref() != Some(work.file.as_path()) {
            (self.log)(&format!("card: {} finished after the card moved on from {}", done.to_lowercase(), work.file.display()));
            return self.redraw();
        }
        if self.watch.is_none() {
            self.watch = work.watch.take();
        }
        // An Undo spends the save only once the journal took it back; one that failed left the journal as it was,
        // so the save stays offered under its own name. A file that is no longer what the card saved ends the list.
        if work.job == Job::Undo {
            crate::own_saves::settle(&mut self.saves, &result);
            self.refresh_undo();
        }
        if work.turned && result.is_err() {
            // The picture turned ahead of a save that failed: show the file as it is.
            self.reload()?;
        }
        // A save that landed ends edit mode before the card reloads and says how it went; a failure keeps the marks.
        let landed = matches!(result, Ok(Ending::Changed(_) | Ending::Kept { .. } | Ending::Handed(_)));
        let reload_still = self.edit_job_done(work.job, landed, &result);
        // A card that closes after its edit (`set_close_after_edit`) closes on a save that landed cleanly; one that
        // landed with something to say (a failed copy, the edit kept beside the file) stays to say it.
        if matches!(work.job, Job::MarkupSave | Job::MarkupCopy) && saved_cleanly(&result) {
            self.close_requested = self.close_after_edit;
        }
        self.trim_job_done(work.job, landed)?;
        if work.released && !landed && work.job != Job::Trim {
            self.reload()?;
        }
        if let (Job::MarkupSave | Job::MarkupCopy | Job::MarkupClipboard, Err(error)) = (work.job, &result) {
            (self.log)(&format!("card {}: {}: {error}", self.title.name(), failed.to_lowercase()));
            let verb = match work.job {
                Job::MarkupSave => "save",
                Job::MarkupCopy => "save a copy",
                _ => "copy",
            };
            return self.set_notice(&markup::outcome::failure(verb, error));
        }
        if reload_still && !matches!(result, Ok(Ending::Changed(_))) {
            // The edit was kept beside the file: the picture animates again, as it did before the edit.
            self.reload()?;
        }
        match result {
            Ok(Ending::Changed(outcome)) => {
                if outcome.file != work.file {
                    self.show_renamed(&outcome.file)?;
                    self.news.push(if work.job == Job::MarkupCopy {
                        News::Added { new: outcome.file.clone() }
                    } else {
                        News::Replaced { old: work.file.clone(), new: outcome.file.clone() }
                    });
                }
                self.written = Some(outcome.file.clone());
                if let Some(what) = Undoable::of(work.job)
                    && let Some(left) = outcome.left.clone()
                    && outcome.undoable
                {
                    if self.saves.len() == MAX_SAVES {
                        self.saves.remove(0);
                    }
                    self.saves.push(crate::own_saves::Save { what, left });
                }
                self.refresh_undo();
                if !work.turned {
                    self.reload()?;
                    // A save reopens the file as a fresh preview, which would autoplay a clip (with sound): it
                    // stays paused on its first frame instead.
                    if let Some(transport) = self.content.transport() {
                        transport.stay_paused();
                    }
                }
                // The watch would take the save for an outside change and reload once more.
                if self.watch.is_some() {
                    self.watch = Some(Watch::new(watch::stamp_of(&outcome.file), Instant::now()));
                }
                // A save says nothing: the picture, the trimmed clip, or the new name in the title shows it, and its
                // Undo waits first in the "⋯" menu (Ctrl+Z on a card that takes the keyboard). Only what the card can't
                // show passes as a tip under the name (`flash`): a Save as copy's new name, and a saved Black out's
                // original still sitting in the undo store (seen 2026-11-16).
                self.title.notice.clear();
                if let Some(why) = &outcome.not_copied {
                    (self.log)(&format!("card {}: saved, but couldn't copy: {why}", self.title.name()));
                    return self.set_notice(&markup::outcome::failure("copy", why));
                }
                if outcome.original_kept {
                    let pdf = outcome.file.extension().is_some_and(|e| e.eq_ignore_ascii_case("pdf"));
                    self.flash(if pdf { ORIGINAL_KEPT_PDF } else { ORIGINAL_KEPT });
                } else if work.job == Job::MarkupCopy {
                    self.flash(&format!("{SAVED_AS} {}", name_of(&outcome.file)));
                }
                self.redraw()
            }
            Ok(Ending::Done) => {
                self.title.notice.clear();
                self.flash(done);
                self.redraw()
            }
            Ok(Ending::Handed(edit)) => {
                (self.log)(&format!("card {}: the edit goes to the host as {}", self.title.name(), edit.display()));
                self.news.push(News::Edited(edit));
                self.title.notice.clear();
                self.flash(HANDED_OFF);
                self.redraw()
            }
            Ok(Ending::Said(why)) => self.set_notice(why),
            Ok(Ending::Stale(why)) => {
                (self.log)(&format!("card {}: undo refused: {why}", self.title.name()));
                self.set_notice(&format!("{failed}: {why}"))
            }
            Ok(Ending::Kept { copy, failure, not_copied }) => {
                let (name, kept) = (self.title.name(), copy.display());
                if let Some(why) = &not_copied {
                    (self.log)(&format!("card {name}: the edit is kept as {kept}, but couldn't copy: {why}"));
                }
                match failure {
                    None if not_copied.is_some() => {
                        self.set_notice(&markup::outcome::failure("copy", not_copied.as_deref().unwrap_or_default()))
                    }
                    None => {
                        (self.log)(&format!("card {name}: the file changed while it was marked up; the edit is kept as {kept}"));
                        self.title.notice.clear();
                        self.flash(&format!("{SAVED_AS} {}", name_of(&copy)));
                        self.redraw()
                    }
                    Some(why) => {
                        (self.log)(&format!("card {name}: couldn't save the markup: {why}; the edit is kept as {kept}"));
                        self.set_notice(if not_copied.is_some() { COPY_KEPT_NOT_COPIED } else { COPY_KEPT })
                    }
                }
            }
            Err(_) if work.cancellation.is_canceled() => {
                (self.log)(&format!("card {}: {} canceled", self.title.name(), done.to_lowercase()));
                self.title.notice.clear();
                self.redraw()
            }
            Err(error) => {
                (self.log)(&format!("card {}: {}: {error}", self.title.name(), failed.to_lowercase()));
                match markup::outcome::short_reason(&error) {
                    Some(reason) => self.set_notice(&format!("{failed}: {reason}")),
                    None => self.set_notice(failed),
                }
            }
        }
    }

    /// The card shows a stand-in for `file` (a private copy with the same picture, its Save handed to the host) and
    /// `file` is there now: the card shows and saves `file` itself (`Edits::InPlace`) and offers `actions`, keeping
    /// its picture and any marks under way. Glimpse's editor does this when the shot's save lands after the click
    /// (`apps/glimpse/src/edit/standby.rs`). False, with nothing changed, while a job runs on the stand-in, or when
    /// `file` can't be stamped for a save.
    pub fn take_over(&mut self, file: &Path, actions: crate::ActionSet) -> Result<bool> {
        if self.work.is_some() {
            return Ok(false);
        }
        // A save over `file` keeps the edit beside it if the file changes after this, as from the start of an edit.
        if let Some(editing) = self.editing.as_mut() {
            match flip::undo::stamp_path(file) {
                Ok(stamp) => editing.stamp = std::sync::Arc::new(stamp),
                Err(error) => {
                    (self.log)(&format!("card {}: can't take over {}: {error:#}", self.title.name(), file.display()));
                    return Ok(false);
                }
            }
        }
        self.subject.edits = crate::Edits::InPlace;
        self.actions = actions;
        // The watch looks at the new file from now on; the stand-in's stamp would read as a change.
        if self.watch.is_some() {
            self.watch = Some(Watch::new(watch::stamp_of(file), Instant::now()));
        }
        self.show_renamed(file)?;
        Ok(true)
    }

    /// The file the card shows has a new name: the subject, its title row, its drag-out, and its strip follow.
    fn show_renamed(&mut self, file: &Path) -> Result<()> {
        self.subject.name = name_of(file);
        self.subject.file = Some(file.to_path_buf());
        if let Some(crate::drag::DragOut::File(_)) = self.subject.drag {
            self.subject.drag = Some(crate::drag::DragOut::File(file.to_path_buf()));
        }
        let (name, counter, grip) = (self.subject.name.clone(), self.subject.counter.clone(), self.subject.drag.is_some());
        self.title.set(&self.gfx, &name, Some(file), &counter, grip);
        // Screen readers and scripts read the new name from the window too.
        self.name_window();
        self.refresh_actions();
        Ok(())
    }
}

/// Wakes the card's input window from a worker: a `WM_NULL` its loop treats as a turn.
pub(crate) fn wake(window: isize) {
    // SAFETY: no pointers cross threads. Even a reused or destroyed HWND receives only a harmless wake; the result
    // itself waits in the card's private channel.
    let _ = unsafe { PostMessageW(Some(HWND(window as *mut _)), WM_NULL, WPARAM(0), LPARAM(0)) };
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_more_menu_shows_a_shortcut_only_on_a_card_that_takes_the_keyboard() {
        assert_eq!(Pick::Undo(Undoable::Rotate).menu_text(true), "Undo Rotate\tCtrl+Z");
        assert_eq!(Pick::Button(Action::Rotate).menu_text(true), "Rotate\tCtrl+R");
        assert_eq!(Pick::Button(Action::Info).menu_text(true), "File info\tI");
        assert_eq!(Pick::Button(Action::Markup).menu_text(true), "Markup");
        assert_eq!(Pick::CopyText.menu_text(true), "Copy text");
        assert_eq!(Pick::Undo(Undoable::Rotate).menu_text(false), "Undo Rotate");
        assert_eq!(Pick::Button(Action::Index).menu_text(false), "Index sheet");
    }

    #[test]
    fn a_save_closes_a_card_only_when_it_landed_with_nothing_to_say() {
        let outcome = |not_copied: Option<&str>| Outcome {
            file: PathBuf::from("a.png"),
            undoable: true,
            original_kept: false,
            left: None,
            not_copied: not_copied.map(str::to_owned),
        };
        assert!(saved_cleanly(&Ok(Ending::Changed(outcome(None)))));
        assert!(!saved_cleanly(&Ok(Ending::Changed(outcome(Some("busy"))))), "the row says the copy failed");
        let kept = |failure: Option<&str>| {
            Ok(Ending::Kept { copy: PathBuf::from("a (markup).png"), failure: failure.map(str::to_owned), not_copied: None })
        };
        assert!(saved_cleanly(&kept(None)));
        assert!(!saved_cleanly(&kept(Some("disk full"))), "the save failed; the notice says so");
        assert!(!saved_cleanly(&Err("no".to_owned())));
        let handed = Ok(Ending::Handed("edit.png".into()));
        assert!(!saved_cleanly(&handed), "the host hasn't written it yet, and its save can still fail");
    }

    #[test]
    fn either_rotate_direction_reads_the_same_in_the_title_row() {
        assert_eq!(Job::Rotate(Turn::Clockwise).words(), Job::Rotate(Turn::CounterClockwise).words());
    }

    #[test]
    fn only_saves_count_for_the_cards_undo_and_each_has_a_name() {
        assert_eq!(Undoable::of(Job::Rotate(Turn::CounterClockwise)), Some(Undoable::Rotate));
        assert_eq!(Undoable::of(Job::MarkupSave), Some(Undoable::Markup));
        assert_eq!(Undoable::of(Job::Trim), Some(Undoable::Trim));
        for job in [Job::CopyText, Job::MarkupClipboard, Job::Undo] {
            assert_eq!(Undoable::of(job), None, "{job:?}");
        }
        assert_eq!(Undoable::Convert(Format::Png).name(), "Convert to PNG");
        assert_eq!(Undoable::SaveAsCopy.name(), "Save as copy");
    }

    static DONE_CALLS: AtomicUsize = AtomicUsize::new(0);

    fn count_done() {
        DONE_CALLS.fetch_add(1, Ordering::SeqCst);
    }

    #[test]
    fn work_runs_until_the_last_job_ends_and_only_that_end_tells_the_host() {
        on_work_done(count_done);
        assert!(!work_running());
        let (first, second) = (Running::start(), Running::start());
        assert!(work_running());
        drop(first);
        assert!(work_running());
        assert_eq!(DONE_CALLS.load(Ordering::SeqCst), 0);
        // A worker that panics still ends its job.
        let _ = std::thread::spawn(move || {
            let _second = second;
            panic!("a worker failed");
        })
        .join();
        assert!(!work_running());
        assert_eq!(DONE_CALLS.load(Ordering::SeqCst), 1);
    }
}
