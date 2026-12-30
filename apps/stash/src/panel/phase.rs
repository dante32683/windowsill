//! The panel's phases (revealing, shown, leaving, hidden) and the motion that runs between them, one frame per tick.
use super::*;

impl Panel {
    pub(super) fn reveal(&self) {
        let token = self.revealing.fetch_add(1, Ordering::Relaxed) + 1;
        let host = self.host.0 as isize;
        let post = move || unsafe {
            if let Err(error) = PostMessageW(Some(HWND(host as *mut _)), WM_REVEAL, WPARAM(token as usize), LPARAM(0)) {
                crate::app::log(&format!("Could not post the panel's committed frame: {error}"));
            }
        };
        // Bounded: a completion that never came left the panel invisible until the next Win+V closed it
        // (`sill::commit`).
        sill::commit::after(&self.graphics().compositor, move |commit| {
            if let Some(line) = commit.note("open") {
                crate::app::log(&line);
            }
            post();
        });
    }

    /// The compositor has the first frame: show it without activating (the target keeps focus; keys come from the
    /// hook). Returns false for a stale reveal, or when the panel had to take the keyboard and Windows refused.
    pub fn on_reveal(&mut self, token: u64) -> bool {
        if self.phase != Phase::Revealing || token != self.revealing.load(Ordering::Relaxed) {
            return false;
        }
        self.phase = Phase::Shown;
        // The start pose is what goes on screen now: the first tick moves on from it (`FrameClock::start_from_now`).
        self.clock.start_from_now();
        self.motion = self.animate.then(|| sill::latency::Motion::start("open", Instant::now()));
        sill::pointer::settle(); // appearing under a still pointer must not pick the row beneath it
        // ShowWindow returns the previous visibility state, not a success flag.
        let _ = unsafe { ShowWindow(self.hwnd, SW_SHOWNA) };
        // Without the keyboard hook (a failed install, or the key set to none) nothing feeds the panel keys, so it
        // takes focus as a window would. When Windows won't hand it over, don't show at all.
        if !crate::hook::keys_available() && !crate::paste::bring_forward(self.hwnd) {
            crate::app::log("open: Windows wouldn't give the panel the keyboard, so it closed");
            self.hide_now();
            return false;
        }
        sill::latency::finish(timed::OPEN);
        true
    }

    /// A failed preparation must retry the entire tree, even at the same monitor scale.
    pub fn discard_failed_graphics(&mut self) {
        self.hide_now();
        self.drop_graphics();
    }

    /// Hides at once at the end of a use (Esc, a click elsewhere, the fade's end), which can bring the first-use
    /// shortcut card (`sill::shortcuts::used`).
    fn hide_after_use(&mut self) {
        let was_up = self.phase != Phase::Hidden;
        self.hide_now();
        if was_up {
            sill::shortcuts::used();
        }
    }

    /// Hides at once, for a paste: the app underneath must get its focus back before the keys arrive. A paste says
    /// itself when the use ended, since a failed one reopens the panel with a notice the card must not cover.
    pub fn hide_now(&mut self) {
        // A fade that ran to its end logs its pacing; a motion cut short by the hide has no settle time to log.
        if let Some(motion) = self.motion.take()
            && matches!(self.phase, Phase::Leaving(ms) if ms >= spring::PANEL_EXIT_MS)
        {
            crate::app::log(&motion.line(""));
        }
        // A hotkey that closed the panel, an open cut short, or a key or hover in flight has no frame to time.
        sill::latency::cancel_all();
        sill::latency::flush();
        crate::hook::set_panel_keys(false);
        self.revealing.fetch_add(1, Ordering::Relaxed);
        self.phase = Phase::Hidden;
        self.hidden_at = Some(Instant::now());
        self.raised = None;
        self.hover = None;
        self.hover_more = false;
        self.more_tip.reset();
        self.pressed = None;
        self.exiting.clear();
        unsafe {
            // ShowWindow returns the previous visibility state, not a success flag.
            let _ = ShowWindow(self.hwnd, SW_HIDE);
        }
    }

    /// Fades out, for Esc or a click elsewhere.
    pub fn leave(&mut self) {
        // The fade is the compositor's opacity, not a drawn frame: the key that closed the panel has nothing to time.
        sill::latency::cancel_all();
        // The tooltip would outlast the fading panel it labels.
        self.more_tip.hide();
        if self.is_open() {
            // The fade-out is no longer the panel's turn to type: keys go back to the target at once.
            crate::hook::set_panel_keys(false);
        }
        match self.phase {
            Phase::Revealing => self.hide_after_use(),
            Phase::Shown if self.animate => {
                self.phase = Phase::Leaving(0.0);
                self.clock.rest();
                self.motion = Some(sill::latency::Motion::start("exit", Instant::now()));
            }
            Phase::Shown => self.hide_after_use(),
            _ => {}
        }
    }

    pub fn is_moving(&self) -> bool {
        matches!(self.phase, Phase::Leaving(_))
            || (self.phase == Phase::Shown
                && (!self.slide.is_settled()
                    || !self.shift.is_settled()
                    || !self.scroll.is_settled()
                    || !self.highlight.is_settled()
                    || self.rows_moving
                    || !self.exiting.is_empty()
                    || self.bar_fading()))
    }

    pub fn needs_draw(&self) -> bool {
        self.dirty
    }

    /// Advances motion one frame and redraws if anything changed.
    pub fn tick(&mut self, history: &History) -> Result<()> {
        let dt = self.clock.seconds();
        match self.phase {
            Phase::Leaving(ms) => {
                let ms = ms + dt.min(sill::motion::MAX_FRAME_SECONDS) * 1000.0;
                if let Some(motion) = self.motion.as_mut() {
                    motion.tick(true);
                }
                self.phase = Phase::Leaving(ms);
                if ms >= spring::PANEL_EXIT_MS {
                    self.hide_after_use();
                    return Ok(());
                }
                self.graphics().root.SetOpacity(spring::exit_opacity(ms) as f32)?;
                return Ok(());
            }
            Phase::Shown => {
                self.rows_moving = false;
                for row in &mut self.rows {
                    if !row.motion.is_settled() {
                        self.rows_moving |= row.motion.step(dt);
                        self.dirty = true;
                    }
                }
                if !self.exiting.is_empty() {
                    for row in &mut self.exiting {
                        row.elapsed_ms += dt.min(sill::motion::MAX_FRAME_SECONDS) * 1000.0;
                    }
                    self.exiting.retain(|row| row.elapsed_ms < spring::EXIT_FADE_MS);
                    self.dirty = true;
                }
                let moving = !self.slide.is_settled() || !self.shift.is_settled();
                if !self.slide.is_settled() {
                    self.slide.step(dt);
                }
                if !self.shift.is_settled() {
                    self.shift.step(dt);
                }
                if moving {
                    self.move_window()?;
                }
                if let Some(motion) = self.motion.as_mut() {
                    motion.tick(moving);
                    // Logged on the frame that settles it: no tick follows a settled panel until the next input.
                    if self.slide.is_settled() && self.shift.is_settled() {
                        crate::app::log(&motion.line(""));
                        self.motion = None;
                    }
                }
                if !self.scroll.is_settled() || !self.highlight.is_settled() {
                    self.scroll.step(dt);
                    self.highlight.step(dt);
                    self.dirty = true;
                }
                if self.bar_fading() {
                    self.dirty = true;
                }
            }
            _ => {}
        }
        if self.dirty && self.is_visible() {
            self.draw(history)?;
        }
        if !self.is_moving() {
            // The next motion starts from rest, so its first frame draws the start pose.
            self.clock.rest();
        }
        Ok(())
    }
}
