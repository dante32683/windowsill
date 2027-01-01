//! The popup's side of content search (`docs/design.md`, Content search; `docs/content-search-plan.md`): what the
//! box text asks for, the debounce, the helper process that reads the files (`helper.rs`, `src/grep_worker.rs`),
//! and the rows and status lines its messages become.
use super::*;
use scout::content::{self, ContentQuery, Refusal, message::Message};
use scout::index::Backend;
use scout::{Candidate, ContentLine};
use std::{ffi::OsString, sync::Mutex};

/// How long a content search waits after the last keystroke (plan, "Cancelling as the user types"): each search
/// costs a process and many file opens, so it waits for a pause in typing. Name search stays immediate.
pub(super) const DEBOUNCE: Duration = Duration::from_millis(150);

/// What the box text asks for.
#[derive(Debug, PartialEq)]
pub(super) enum Mode {
    /// No content marker: the ordinary name search.
    Name,
    /// A marker, but the backend is Everything, which can't page a file list.
    Off,
    /// A marker, with text the content search refuses (too short, or the `folder` type word).
    Refused(Refusal),
    Content(ContentQuery),
}

/// Reads the box text. `folder` is the folder chip (browsing, or the Explorer window Scout opened over), which
/// narrows the files like a path word (`content::parse_scoped`).
pub(super) fn mode(text: &str, folder: Option<&Path>, backend: Backend) -> Mode {
    let Some(parsed) = content::parse_scoped(text, folder, true) else {
        return Mode::Name;
    };
    if backend == Backend::Everything {
        return Mode::Off;
    }
    match parsed {
        Ok(query) => Mode::Content(query),
        Err(refusal) => Mode::Refused(refusal),
    }
}

/// What a change of the box text does to the content search.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Step {
    /// The search reads the same files for the same text (a trailing space, say): it carries on.
    Keep,
    /// Different files or text: kill the helper and wait out the debounce again.
    Restart,
    /// No content search any more (the marker went, or the text is refused): kill the helper.
    Stop,
}

pub(super) fn step(current: Option<&ContentQuery>, next: &Mode) -> Step {
    match next {
        Mode::Content(query) if current == Some(query) => Step::Keep,
        Mode::Content(_) => Step::Restart,
        Mode::Name | Mode::Off | Mode::Refused(_) => Step::Stop,
    }
}

/// What the reader thread passes to the popup.
#[derive(Debug)]
pub(super) enum Incoming {
    Message(Message),
    /// The helper's stdout ended: it exited or was killed.
    End,
}

/// Lines waiting for the popup, tagged with the run they belong to so a killed run's last lines are dropped.
#[derive(Default)]
struct Inbox {
    run: u64,
    lines: Vec<Incoming>,
}

/// The search the list belongs to.
struct Request {
    query: ContentQuery,
    /// The box text and folder chip, as the helper re-parses them.
    text: String,
    folder: Option<PathBuf>,
}

/// One content search at a time: waiting out the debounce, running in its helper, or finished.
#[derive(Default)]
pub(super) struct ContentSearch {
    request: Option<Request>,
    due: Option<Instant>,
    helper: Option<helper::Helper>,
    inbox: Arc<Mutex<Inbox>>,
    run: u64,
    started: Option<Instant>,
    /// The helper said how the search ended (or ended without saying).
    finished: bool,
    /// A hide stopped it before it finished; the next open reruns it if the search is kept.
    interrupted: bool,
    /// Whether the slow-search hint was shown before (`slow_hint`), read once.
    hint_shown: Option<bool>,
}

impl ContentSearch {
    /// The query the list belongs to, if the list is a content search's.
    pub(super) fn query(&self) -> Option<&ContentQuery> {
        self.request.as_ref().map(|request| &request.query)
    }

    /// Kills any helper and forgets the search; lines still on their way are dropped.
    pub(super) fn stop(&mut self) {
        self.request = None;
        self.due = None;
        self.helper = None;
        self.started = None;
        self.finished = false;
        self.interrupted = false;
        self.next_run();
    }

    /// Kills any helper and starts the debounce for `query` from `now`.
    fn schedule(
        &mut self,
        query: ContentQuery,
        text: String,
        folder: Option<PathBuf>,
        now: Instant,
    ) {
        self.stop();
        self.request = Some(Request {
            query,
            text,
            folder,
        });
        self.due = Some(now + DEBOUNCE);
    }

    /// Whether a search waits out its debounce (it hasn't started, so the rows shown aren't its own).
    pub(super) fn waiting(&self) -> bool {
        self.due.is_some()
    }

    /// How long until the debounced search should start: zero once it's due, None when nothing waits.
    pub(super) fn wait(&self, now: Instant) -> Option<Duration> {
        self.due.map(|due| due.saturating_duration_since(now))
    }

    /// The popup is hiding: a search that hasn't finished is killed, and marked to rerun if the search is kept.
    pub(super) fn hide(&mut self) {
        if self.request.is_some() && !self.finished {
            self.helper = None;
            self.due = None;
            self.interrupted = true;
            self.next_run();
        }
    }

    pub(super) fn interrupted(&self) -> bool {
        self.interrupted
    }

    fn next_run(&mut self) {
        self.run += 1;
        let mut inbox = self.inbox.lock().unwrap();
        inbox.run = self.run;
        inbox.lines.clear();
    }

    /// Starts the helper for the waiting search. Its lines go to the inbox, and each wakes the popup.
    fn start(&mut self, wake: host::UiWake) -> Result<()> {
        self.due = None;
        self.next_run();
        let request = self.request.as_ref().context("no content search waits")?;
        let mut arguments = vec![
            OsString::from("grep-worker"),
            "--query".into(),
            request.text.clone().into(),
        ];
        if let Some(folder) = &request.folder {
            arguments.extend(["--folder".into(), folder.as_os_str().to_owned()]);
        }
        let run = self.run;
        let post = move |inbox: &Mutex<Inbox>, wake: &host::UiWake, incoming: Incoming| {
            let mut inbox = inbox.lock().unwrap();
            if inbox.run == run {
                inbox.lines.push(incoming);
                drop(inbox);
                wake.post();
            }
        };
        let (lines, ends) = (self.inbox.clone(), self.inbox.clone());
        let end_wake = wake.clone();
        self.helper = Some(helper::start(
            &sill::uiaccess::front_exe()?,
            &arguments,
            move |line| match Message::decode(&line) {
                Some(message) => post(&lines, &wake, Incoming::Message(message)),
                None => log(&format!("content search: unreadable helper line: {line}")),
            },
            move || post(&ends, &end_wake, Incoming::End),
        )?);
        self.started = Some(Instant::now());
        self.finished = false;
        Ok(())
    }

    fn take_lines(&mut self) -> Vec<Incoming> {
        std::mem::take(&mut self.inbox.lock().unwrap().lines)
    }

    /// The helper is done with this search; its process has exited or soon will.
    fn finish(&mut self) {
        self.finished = true;
        self.helper = None;
    }
}

impl Popup {
    /// `submit` for a box text with the content marker. Name replies still in flight are invalidated, so they
    /// can't paint over the content rows.
    pub(super) fn submit_content(&mut self, mode: Mode) {
        self.generation = self.worker.invalidate();
        self.pending = None;
        self.search_phase = results::SearchPhase::Quiet;
        self.result_paint = None;
        self.pressed = None;
        self.more_pressed = false;
        self.hover = None;
        self.dirty = true;
        unsafe {
            // The one-shot timer may already have fired, or never been set.
            let _ = KillTimer(Some(self.hwnd), SEARCHING_TIMER);
        }
        match step(self.content.query(), &mode) {
            // The search carries on. Once it has started, the rows are its own and act; while it still waits out
            // the debounce, they are the last search's and stay inert.
            Step::Keep => {
                self.painted_generation = if self.content.waiting() {
                    0
                } else {
                    self.generation
                };
            }
            Step::Restart => {
                let Mode::Content(query) = mode else {
                    unreachable!("step restarts only for a content query")
                };
                self.content.schedule(
                    query,
                    self.field.query(),
                    self.browse.path.clone(),
                    Instant::now(),
                );
                sill::latency::expect_later(timed::CONTENT);
                // The old rows stay until the new search starts, with their actions off.
                self.painted_generation = 0;
                self.notice.clear();
                self.error = false;
                self.arm_content_timer(DEBOUNCE);
            }
            Step::Stop => {
                sill::latency::cancel(timed::CONTENT);
                self.content.stop();
                self.rows.clear();
                self.painted_generation = self.generation;
                self.error = false;
                self.notice = match mode {
                    Mode::Off => content_text::NEEDS_NATIVE_INDEX.into(),
                    Mode::Refused(refusal) => refusal.to_string(),
                    Mode::Name | Mode::Content(_) => String::new(),
                };
            }
        }
    }

    fn arm_content_timer(&self, delay: Duration) {
        unsafe {
            SetTimer(
                Some(self.hwnd),
                CONTENT_TIMER,
                delay.as_millis().max(1) as u32,
                None,
            );
        }
    }

    /// Starts the debounced search once it's due (timers can fire a little early, so the rest is rearmed).
    pub(super) fn start_due_content(&mut self) {
        match self.content.wait(Instant::now()) {
            None => return,
            Some(rest) if !rest.is_zero() => {
                self.arm_content_timer(rest);
                return;
            }
            Some(_) => {}
        }
        sill::latency::mark(timed::CONTENT, "debounce");
        self.rows.clear();
        self.selected = 0;
        self.selection = Spring::new(spring::SNAP_Y, 0.0);
        self.reset_scroll();
        self.painted_generation = self.generation;
        self.notice.clear();
        self.error = false;
        self.dirty = true;
        if let Err(error) = self.content.start(self.wake_endpoint.clone()) {
            log(&format!("content search: {error:#}"));
            self.content.finish();
            self.notice = content_text::COULDNT_SEARCH.into();
            self.error = true;
        }
    }

    /// Turns the helper's lines into rows and status lines.
    pub(super) fn drain_content(&mut self) {
        let lines = self.content.take_lines();
        if lines.is_empty() {
            return;
        }
        let started = self.content.started.unwrap_or_else(Instant::now);
        let mut added = false;
        for incoming in lines {
            match incoming {
                Incoming::Message(Message::Hit {
                    path,
                    modified,
                    line_number,
                    line,
                    found,
                }) => {
                    // The helper stops at 100 files; this keeps the bound if it ever doesn't.
                    if self.rows.len() < RESULTS {
                        let line = ContentLine {
                            number: line_number,
                            text: line,
                            found,
                        };
                        self.rows.push(content_row(path, modified, line));
                        added = true;
                    }
                }
                Incoming::Message(Message::Progress { handled, total }) => {
                    // Cohesion rule 1: no progress line for a search that ends before the indicator delay.
                    if !self.content.finished && started.elapsed() >= results::SEARCH_NOTICE_DELAY {
                        self.notice = content_text::progress(handled, total);
                        self.error = false;
                    }
                }
                Incoming::Message(Message::Done {
                    matched,
                    listed,
                    unreadable,
                    stopped,
                }) => {
                    let elapsed = started.elapsed();
                    log(&format!(
                        "content search: {matched} matched, {listed} listed, {unreadable} unreadable, {} ms",
                        elapsed.as_millis()
                    ));
                    self.notice = content_text::outcome(matched, listed, unreadable, stopped);
                    self.error = false;
                    if self.slow_hint_due(elapsed) {
                        self.notice = format!("{} · {}", self.notice, slow_hint::TEXT);
                    }
                    self.content.finish();
                }
                Incoming::Message(Message::Failed { problem, detail }) => {
                    log(&format!("content search: {detail}"));
                    self.notice = content_text::failure(problem).into();
                    self.error = true;
                    self.content.finish();
                }
                Incoming::End if !self.content.finished => {
                    log("content search: the helper ended without a result");
                    self.notice = content_text::COULDNT_SEARCH.into();
                    self.error = true;
                    self.content.finish();
                }
                Incoming::End => {}
            }
        }
        if added {
            self.request_icons();
        }
        // The first rows (or the outcome of a search that found none) are the answer the keystroke waited for.
        if added || self.content.finished {
            sill::latency::ready(timed::CONTENT);
        }
        self.dirty = true;
    }

    /// Whether a search that took `elapsed` gets the one-time slow-search hint; if so, it is remembered as shown.
    fn slow_hint_due(&mut self, elapsed: Duration) -> bool {
        let Some(path) = slow_hint::state_path() else {
            return false;
        };
        let shown = *self
            .content
            .hint_shown
            .get_or_insert_with(|| slow_hint::shown_before(&path));
        if !slow_hint::shows(elapsed, self.defender_exclusion, shown) {
            return false;
        }
        self.content.hint_shown = Some(true);
        if let Err(error) = slow_hint::remember(&path) {
            log(&format!(
                "slow-search hint: couldn't save that it was shown: {error}"
            ));
        }
        true
    }

    /// The offer a name search with no results makes ("Search inside files for …"), when taking it would run a
    /// content search: the native index answers and the text is long enough and allowed after the marker.
    pub(super) fn content_offer(&self) -> Option<String> {
        if self.devices.active {
            return None;
        }
        let text = self.field.text.trim();
        let answered = self.painted_generation == self.generation && self.pending.is_none();
        if !answered || !self.rows.is_empty() || self.error || self.content.query().is_some() {
            return None;
        }
        if text.is_empty() || content::split_at_marker(text).is_some() {
            return None;
        }
        let mut offered = self.field.clone();
        offered.text = format!("{} {text}", content::CONTENT_MARKER);
        let query = offered.query();
        matches!(
            mode(&query, self.browse.path.as_deref(), self.index.backend()),
            Mode::Content(_)
        )
        .then(|| content_text::offer(text))
    }

    /// Takes the offer: the box text becomes `> text`, keeping any chip. The caller submits.
    pub(super) fn accept_content_offer(&mut self) {
        let text = self.field.text.trim().to_owned();
        self.field.text.clear();
        self.field.caret = 0;
        self.field.all = false;
        self.field
            .insert(&format!("{} {text}", content::CONTENT_MARKER));
    }

    /// The phrase to fill the card's find box with, when the selected row is a content search's.
    pub(super) fn content_phrase(&self) -> Option<String> {
        let selected = self.rows.get(self.selected)?;
        selected.line.as_ref()?;
        self.content.query().map(|query| query.pattern.clone())
    }
}

/// A row for a file the helper found.
fn content_row(path: String, modified: Option<i64>, line: ContentLine) -> Ranked {
    let name = path.rsplit('\\').next().unwrap_or(&path).to_owned();
    Ranked {
        file: Candidate {
            name,
            path,
            modified: modified.and_then(|seconds| u64::try_from(seconds).ok()),
            attributes: 0,
            run_count: 0,
        },
        score: Default::default(),
        line: Some(line),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn query(text: &str) -> ContentQuery {
        match mode(text, None, Backend::Native) {
            Mode::Content(query) => query,
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn the_box_text_picks_name_search_content_search_or_a_refusal() {
        assert_eq!(mode("baja torque", None, Backend::Native), Mode::Name);
        assert_eq!(mode("> torque", None, Backend::Everything), Mode::Off);
        assert_eq!(
            mode("> to", None, Backend::Trial),
            Mode::Refused(Refusal::TooShort)
        );
        assert_eq!(
            mode("folder > torque", None, Backend::Native),
            Mode::Refused(Refusal::FoldersChip)
        );
        assert!(matches!(
            mode("baja > torque", None, Backend::Trial),
            Mode::Content(_)
        ));
        let scoped = mode("> torque", Some(Path::new(r"D:\Baja")), Backend::Native);
        let Mode::Content(scoped) = scoped else {
            panic!("{scoped:?}")
        };
        assert_eq!(scoped.files.terms[0].text, r"D:\Baja\");
    }

    #[test]
    fn a_keystroke_keeps_restarts_or_stops_the_search() {
        let running = query("baja > torque");
        assert_eq!(
            step(Some(&running), &Mode::Content(query("baja > torque  "))),
            Step::Keep
        );
        assert_eq!(
            step(Some(&running), &Mode::Content(query("baja > torques"))),
            Step::Restart
        );
        assert_eq!(
            step(Some(&running), &Mode::Content(query("bajas > torque"))),
            Step::Restart
        );
        assert_eq!(step(None, &Mode::Content(running.clone())), Step::Restart);
        assert_eq!(step(Some(&running), &Mode::Name), Step::Stop);
        assert_eq!(
            step(Some(&running), &Mode::Refused(Refusal::TooShort)),
            Step::Stop
        );
        assert_eq!(step(None, &Mode::Off), Step::Stop);
    }

    #[test]
    fn the_debounce_waits_from_the_last_keystroke_and_a_stop_cancels_it() {
        let mut search = ContentSearch::default();
        let t0 = Instant::now();
        assert_eq!(search.wait(t0), None);
        search.schedule(query("> torque"), "> torque".into(), None, t0);
        assert_eq!(search.wait(t0), Some(DEBOUNCE));
        assert!(search.waiting());
        let later = t0 + Duration::from_millis(100);
        search.schedule(query("> torques"), "> torques".into(), None, later);
        assert_eq!(search.wait(t0 + DEBOUNCE), Some(Duration::from_millis(100)));
        assert_eq!(search.wait(later + DEBOUNCE), Some(Duration::ZERO));
        assert_eq!(search.wait(later + DEBOUNCE * 2), Some(Duration::ZERO));
        search.stop();
        assert_eq!(search.wait(later + DEBOUNCE), None);
        assert!(search.query().is_none());
    }

    #[test]
    fn hiding_stops_an_unfinished_search_and_marks_it_to_rerun() {
        let mut search = ContentSearch::default();
        search.schedule(query("> torque"), "> torque".into(), None, Instant::now());
        let run = search.run;
        search.hide();
        assert!(search.interrupted());
        assert_eq!(search.wait(Instant::now()), None);
        assert!(search.run > run, "lines from the killed run are dropped");
        // A finished search has nothing to rerun.
        let mut done = ContentSearch::default();
        done.schedule(query("> torque"), "> torque".into(), None, Instant::now());
        done.finish();
        done.hide();
        assert!(!done.interrupted());
        assert!(done.query().is_some());
    }

    #[test]
    fn a_content_row_has_the_files_name_and_its_line() {
        let line = ContentLine {
            number: 12,
            text: "the line".into(),
            found: Some((4, 8)),
        };
        let row = content_row(r"C:\dev\notes.md".into(), Some(1_700_000_000), line.clone());
        assert_eq!(row.file.name, "notes.md");
        assert_eq!(row.file.modified, Some(1_700_000_000));
        assert_eq!(row.line, Some(line));
    }
}
