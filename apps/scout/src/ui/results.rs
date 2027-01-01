//! Search submission and asynchronous replies.
use super::*;

pub(super) const CHECKING_DRIVES: &str = "Searching removable drives";

impl Popup {
    pub(super) fn submit(&mut self) {
        self.restore_position = None;
        self.keep_path = None;
        if self.browse.path.is_some() && !self.field.has_context() {
            self.browse.remove(&mut self.field);
        }
        let text = self.field.query();
        if self.browse.path.is_none()
            && let Some(query) = crate::portable::query(&text)
        {
            return self.submit_devices(query);
        }
        self.leave_devices();
        match content::mode(&text, self.browse.path.as_deref(), self.index.backend()) {
            content::Mode::Name => self.content.stop(),
            other => return self.submit_content(other),
        }
        let empty = text.trim().is_empty();
        if self.removable.enabled && !empty {
            self.removable
                .start(self.wake_endpoint.clone(), self.browse.path.as_deref());
        }
        self.generation = self
            .worker
            .submit_scoped(text, RESULTS, self.browse.path.clone());
        self.icon_loader.replace([]);
        self.pending_icons.clear();
        if self.browse.path.is_none() && empty {
            self.rows.clear();
        }
        // A press belongs to the result object under it, so changing the query cancels it.
        self.pressed = None;
        self.more_pressed = false;
        self.painted_generation = 0;
        self.hover = None;
        self.notice.clear();
        self.error = false;
        self.pending = Some(Instant::now());
        self.search_phase = SearchPhase::Quiet;
        self.result_paint = None;
        self.dirty = true;
        unsafe {
            SetTimer(
                Some(self.hwnd),
                SEARCHING_TIMER,
                SEARCH_NOTICE_DELAY.as_millis() as u32,
                None,
            );
        }
    }
    /// Says what a file action is doing once it has run past the indicator delay (cohesion rule 1), and
    /// schedules the check for when it would.
    fn update_action_notice(&mut self) {
        let Some(flight) = self.action_worker.in_flight() else {
            return;
        };
        // A search in progress owns the status slot.
        if flight.label_shown || !self.visible || self.pending.is_some() {
            return;
        }
        let waited = flight.started.elapsed();
        if waited >= SEARCH_NOTICE_DELAY {
            self.notice = flight.action.pending_label().into();
            self.error = false;
            self.dirty = true;
            self.action_worker.mark_label_shown();
        } else {
            unsafe {
                SetTimer(
                    Some(self.hwnd),
                    ACTION_TIMER,
                    (SEARCH_NOTICE_DELAY - waited).as_millis().max(1) as u32,
                    None,
                );
            }
        }
    }
    pub(super) fn tick(&mut self) -> Result<()> {
        self.release_expired_graphics();
        let dt = self.clock.seconds();
        if self.devices.active && (self.visible || self.revealing) {
            self.drain_devices();
        }
        // Leave completed replies queued while hidden; retention can reopen an in-flight search.
        if (self.visible || self.revealing)
            && !self.devices.active
            && let Ok(reply) = self.worker.try_recv()
            && reply.generation == self.generation
        {
            let started = self.pending.take().unwrap_or_else(Instant::now);
            unsafe {
                // The one-shot timer may already have fired and been removed by WndProc.
                let _ = KillTimer(Some(self.hwnd), SEARCHING_TIMER);
            }
            // A pointer press refers to the old result object, even if the new
            // reply puts a different file at the same index before release.
            self.pressed = None;
            self.painted_generation = reply.generation;
            match reply.result {
                Ok(results) => {
                    self.rows = results.results;
                    for warning in &results.warnings {
                        log(warning);
                    }
                    self.log_index(results.index_note.as_ref().map(|n| n.log_line()));
                    self.notice = result_notice(
                        self.rows.is_empty() && !self.field.query().trim().is_empty(),
                        !results.warnings.is_empty(),
                        results.truncated,
                        results.index_note.as_ref(),
                    );
                    if self.removable.enabled && self.searching_names() {
                        if self.removable.incomplete() && results.index_note.is_none() {
                            self.notice = "Some removable drive results are missing".into();
                        } else if self.rows.is_empty()
                            && self.removable.scanning()
                            && self.notice == "No matches"
                        {
                            self.notice = CHECKING_DRIVES.into();
                        }
                    }
                    self.error = false;
                    if self.notice.is_empty()
                        && let Some(startup) = self.startup_notice.take()
                    {
                        self.notice = startup;
                        self.error = true;
                    }
                    self.selected = 0;
                    self.selection = Spring::new(spring::SNAP_Y, 0.0);
                    self.reset_scroll();
                    if let Some(position) = self.restore_position.take() {
                        self.select(position.selected);
                        self.scroll_to(position.scroll);
                        self.selection.value = self.selection.target;
                        self.selection.velocity = 0.0;
                        self.scroll.value = self.scroll.target;
                        self.scroll.velocity = 0.0;
                    }
                    if let Some(path) = self.keep_path.take()
                        && let Some(i) = self.rows.iter().position(|r| r.file.path == path)
                    {
                        self.select(i);
                    }
                    self.result_paint = Some((reply.generation, started));
                }
                Err(error) => {
                    let failure = error.downcast_ref::<IndexFailure>();
                    // A native search past its deadline keeps the last painted rows, whose actions work
                    // again now that this reply is the painted one (plan.md's failure table).
                    if !failure.is_some_and(|f| f.problem == Problem::TooSlow) {
                        self.rows.clear();
                    }
                    self.notice =
                        if self.browse.path.is_some() && self.field.query().trim().is_empty() {
                            "Couldn't read this folder".into()
                        } else {
                            search_notice(&error)
                        };
                    self.error = true;
                    self.result_paint = Some((reply.generation, started));
                    match failure {
                        // Logged when it changes, not per keystroke.
                        Some(f) => self.log_index(Some(format!("search: {f} ({})", f.detail))),
                        None => {
                            log(&format!("search: {error:#}"));
                            log(&self.notice);
                        }
                    }
                }
            }
            self.dirty = true;
            self.request_icons();
        }
        if self.visible || self.revealing {
            // Let an in-flight native result arrive before publishing the background walk.
            if self.removable.enabled && self.pending.is_none() {
                self.media_ready();
            }
            self.start_due_content();
            self.drain_content();
        }
        if let Some(reply) = self.action_worker.take() {
            self.finish_action(reply);
        }
        self.finish_exists_check();
        self.update_action_notice();
        let icons = self.icon_loader.take();
        if self.visible || self.revealing {
            for (path, pixels) in icons {
                self.pending_icons.insert(path, pixels);
                self.dirty = true;
            }
        }
        // Everything answers in milliseconds, but it can stall for minutes while
        // it absorbs a burst of file changes. Say so instead of "Searching" forever.
        if let Some(waited) = self.pending.map(|start| start.elapsed()) {
            let phase = SearchPhase::at(waited);
            if phase != self.search_phase {
                self.search_phase = phase;
                self.notice = phase.label().into();
                self.error = false;
                self.dirty = true;
                if phase == SearchPhase::Searching {
                    // Schedule the remaining time, including when the first tick arrived late.
                    let delay = phase
                        .next_delay(waited)
                        .expect("Searching has a waiting threshold");
                    unsafe {
                        SetTimer(
                            Some(self.hwnd),
                            SEARCHING_TIMER,
                            delay.as_millis().max(1) as u32,
                            None,
                        );
                    }
                }
            }
        }
        let mut moving = false;
        if self.visible {
            if let Some(ms) = self.exit.as_mut() {
                *ms += dt * 1000.0;
                let opacity = spring::exit_opacity(*ms);
                let done = spring::exit_done(*ms);
                self.graphics()?.root.SetOpacity(opacity as f32)?;
                if let Some(trace) = &mut self.exit_trace {
                    trace.tick(opacity < 1.0);
                }
                if done {
                    if let Some(trace) = self.exit_trace.take() {
                        log(&trace.line(""));
                    }
                    self.hide();
                } else {
                    moving = true;
                }
            } else {
                let slide_from = self.slide.value.round();
                let sliding = self.slide.step(dt);
                if sliding {
                    moving = true;
                }
                if let Some(trace) = &mut self.open_trace {
                    trace.tick(self.slide.value.round() != slide_from);
                }
                if !sliding && let Some(trace) = self.open_trace.take() {
                    log(&trace.line(&format!("cold={}", self.cold_open)));
                }
                // The popup makes room only once the new card is on screen, so the two start together: the card
                // stays hidden until its first frame commits (50 to 130 ms on a laptop), and a popup that left
                // at once had done most of its glide, in one long first step, before the card appeared (60 fps
                // recording, 2026-11-15). Ticking on while it waits lets the glide start on the reveal's frame.
                let card_waiting = self.deck.current().is_some_and(|card| !card.shown);
                let shift_from = self.shift.value.round();
                let shifting = !card_waiting && self.shift.step(dt);
                if card_waiting || shifting {
                    moving = true;
                }
                if let Some(trace) = &mut self.shift_trace {
                    trace.tick(self.shift.value.round() != shift_from);
                }
                if !card_waiting
                    && !shifting
                    && let Some(trace) = self.shift_trace.take()
                {
                    log(&trace.line(""));
                }
                self.size()?;
                if self.selection.step(dt) {
                    moving = true;
                    self.dirty = true;
                }
                if self.scroll.step(dt) {
                    moving = true;
                    self.dirty = true;
                }
                // Animate only the fade (and its final wipe frame); the hold before it waits on INDICATOR_TIMER.
                let now = Instant::now();
                if let Some(due) = self.indicator.due(now) {
                    if due <= now {
                        self.dirty = true;
                        moving = true;
                    } else if !moving {
                        // Timers can fire a little early; wait out the rest of the hold.
                        let rest = due.duration_since(now).as_millis() as u32 + 1;
                        unsafe {
                            SetTimer(Some(self.hwnd), INDICATOR_TIMER, rest, None);
                        }
                    }
                }
            }
        }
        if !moving {
            self.timer = false;
        }
        Ok(())
    }
}

// Cohesion rule 1 delays transient indicators; the existing three-second threshold
// distinguishes a busy Everything index from a normal query.
pub(super) const SEARCH_NOTICE_DELAY: Duration = Duration::from_millis(300);
const SEARCH_WAIT_DELAY: Duration = Duration::from_secs(3);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum SearchPhase {
    Quiet,
    Searching,
    Waiting,
}
impl SearchPhase {
    fn at(elapsed: Duration) -> Self {
        if elapsed >= SEARCH_WAIT_DELAY {
            Self::Waiting
        } else if elapsed >= SEARCH_NOTICE_DELAY {
            Self::Searching
        } else {
            Self::Quiet
        }
    }
    fn next_delay(self, elapsed: Duration) -> Option<Duration> {
        match self {
            Self::Quiet => Some(SEARCH_NOTICE_DELAY.saturating_sub(elapsed)),
            Self::Searching => Some(SEARCH_WAIT_DELAY.saturating_sub(elapsed)),
            Self::Waiting => None,
        }
    }
    fn label(self) -> &'static str {
        match self {
            Self::Quiet => "",
            Self::Searching => "Searching",
            Self::Waiting => "Waiting for Everything",
        }
    }
}

impl Popup {
    /// Log the index's caveat or failure when it changes (and once when it clears), so a fallback that lasts
    /// a whole session costs one line, and a pipe with the wrong owner is logged once as the security event
    /// it is.
    fn log_index(&mut self, line: Option<String>) {
        if line == self.index_logged {
            return;
        }
        match &line {
            Some(line) => log(&format!("index: {line}")),
            None => log("index: answering normally"),
        }
        self.index_logged = line;
    }
}

fn search_notice(error: &anyhow::Error) -> String {
    if let Some(failure) = error.downcast_ref::<IndexFailure>() {
        return failure.to_string();
    }
    error
        .downcast_ref::<scout::everything::SearchFailure>()
        .map(ToString::to_string)
        .unwrap_or_else(|| "Couldn't search files".into())
}

fn result_notice(
    empty: bool,
    history_warning: bool,
    truncated: bool,
    index_note: Option<&Note>,
) -> String {
    let mut parts = Vec::new();
    if empty {
        parts.push("No matches".to_owned());
    }
    if history_warning {
        parts.push("Couldn't load all recent choices".to_owned());
    }
    if truncated {
        parts.push("More matches may be available; narrow your search".to_owned());
    }
    if let Some(note) = index_note {
        parts.push(note.to_string());
    }
    parts.join(" · ")
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn pending_phase_uses_elapsed_time_instead_of_display_text() {
        for (ms, phase) in [
            (0, SearchPhase::Quiet),
            (299, SearchPhase::Quiet),
            (300, SearchPhase::Searching),
            (2999, SearchPhase::Searching),
            (3000, SearchPhase::Waiting),
            (6000, SearchPhase::Waiting),
        ] {
            assert_eq!(SearchPhase::at(Duration::from_millis(ms)), phase);
        }
    }
    #[test]
    fn progress_wakes_only_at_remaining_thresholds() {
        assert_eq!(
            SearchPhase::Quiet.next_delay(Duration::ZERO),
            Some(SEARCH_NOTICE_DELAY)
        );
        assert_eq!(
            SearchPhase::Searching.next_delay(SEARCH_NOTICE_DELAY),
            Some(Duration::from_millis(2700))
        );
        assert_eq!(
            SearchPhase::Searching.next_delay(Duration::from_millis(500)),
            Some(Duration::from_millis(2500))
        );
        assert_eq!(SearchPhase::Waiting.next_delay(SEARCH_WAIT_DELAY), None);
    }
    #[test]
    fn search_failures_keep_recovery_advice_without_sdk_details() {
        let error = anyhow::Error::new(scout::everything::SearchFailure::Unavailable)
            .context("SDK3 error 123");
        assert_eq!(
            search_notice(&error),
            "Couldn't connect to Everything. Check that it's running"
        );
        assert_eq!(
            search_notice(&anyhow::anyhow!("HRESULT 0x80004005")),
            "Couldn't search files"
        );
        let slow = anyhow::Error::new(IndexFailure {
            problem: Problem::TooSlow,
            detail: "index service didn't answer in time".into(),
        });
        assert_eq!(search_notice(&slow), "Search is taking too long");
    }
    #[test]
    fn empty_results_and_history_warning_both_remain_visible() {
        assert_eq!(
            result_notice(true, true, false, None),
            "No matches · Couldn't load all recent choices"
        );
        assert_eq!(result_notice(false, false, false, None), "");
        assert!(result_notice(false, true, true, None).contains("narrow your search"));
        let fallback = Note::UsingEverything(IndexFailure {
            problem: Problem::Unavailable,
            detail: "index service isn't running".into(),
        });
        assert_eq!(
            result_notice(true, false, false, Some(&fallback)),
            "No matches · Using Everything: index unavailable"
        );
        assert_eq!(
            result_notice(false, false, false, Some(&Note::Rebuilding)),
            "Index is rebuilding"
        );
    }
}
