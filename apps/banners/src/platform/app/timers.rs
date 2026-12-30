//! Engine, privacy, away-input hooks, and memory wake scheduling.
use super::*;

// Match Peep's 20-second graphics grace. The isolated 2026-11-12 hardware D3D11
// experiment took 37–66 ms to create a device; brief notification gaps stay warm.
const IDLE_MEMORY_DELAY_MS: i64 = 20_000;
// Privacy (quiet, away, idle) check period while cards show: the C# app's 200 ms tick
// (App.cs:22). Capture probes throttle themselves to 2 s or 15 s (quiet.rs, Capture).
const PRIVACY_CHECK_VISIBLE_MS: i64 = 200;
// Privacy check period while away. The away hooks (`away_input.rs`) report most returns at once; this check is the
// backstop for the ones they can't see: an elevated window in front (Windows doesn't call a normal-rights
// process's low-level hook then), input on the lock screen, and input another hook swallowed. 5 s bounds those
// returns to about 5 s at 0.2 wakes a second; the 1 s input poll it replaced woke 1 to 4 times a second.
const PRIVACY_CHECK_AWAY_MS: i64 = 5_000;
// Longest wait between privacy checks while present; matched to the capture probe's empty period (quiet.rs).
const PRIVACY_CHECK_PRESENT_MAX_MS: i64 = 15_000;
// Hold countdowns in the tray status ("2 min left") refresh once a second.
const HOLD_STATUS_REFRESH_MS: i64 = 1_000;
const MS_PER_SECOND: f64 = 1000.;

/// When to check privacy next: often while cards show, slowly while away, and otherwise
/// right when the idle time would cross the away threshold (capped at `PRIVACY_CHECK_PRESENT_MAX_MS`).
fn next_privacy_check_ms(cards_visible: bool, away: bool, idle_seconds: f64, absent: bool) -> i64 {
    if cards_visible {
        return PRIVACY_CHECK_VISIBLE_MS;
    }
    if away {
        return PRIVACY_CHECK_AWAY_MS;
    }
    let threshold = if absent {
        banners::rules::AWAY_SENSOR_IDLE_SECONDS
    } else {
        banners::rules::AWAY_IDLE_SECONDS
    };
    let threshold_ms = (threshold * MS_PER_SECOND) as i64;
    let idle_ms = (idle_seconds * MS_PER_SECOND) as i64;
    (threshold_ms - idle_ms).clamp(1, PRIVACY_CHECK_PRESENT_MAX_MS)
}

/// Whether the away hooks go (back) on while away: none held, and no input for the away check period. After the hooks
/// report a key while Banners stays away (quiet keeps it away while paused, sharing, or in Focus), recent input
/// keeps them off, so each key doesn't put them back; the away check covers that gap.
fn away_hooks_due(held: bool, idle_seconds: f64) -> bool {
    !held && idle_seconds * MS_PER_SECOND >= PRIVACY_CHECK_AWAY_MS as f64
}

/// The inputs to the controller's single wake timer, as absolute milliseconds.
struct WakeInputs {
    now: i64,
    privacy_at: i64,
    idle_trim_at: Option<i64>,
    engine_at: Option<i64>,
    quiet: bool,
    /// The earliest file or settings deadline: a settings reload, the seen-apps save, or a native
    /// settings retry.
    reload_at: Option<i64>,
    activation_at: Option<i64>,
    /// When a copy button's result gives way to its label (`cards::Host::copy_result_ends`).
    copy_result_at: Option<i64>,
    holds_active: bool,
}

/// Milliseconds until the earliest wake, clamped to SetTimer's 1..=u32::MAX range.
/// Quiet suppresses engine deadlines, since nothing shows while quiet.
fn wake_delay_ms(inputs: &WakeInputs) -> u32 {
    let engine_at = inputs.engine_at.filter(|_| !inputs.quiet);
    let holds_at = inputs
        .holds_active
        .then_some(inputs.now + HOLD_STATUS_REFRESH_MS);
    let deadline = [
        inputs.idle_trim_at,
        engine_at,
        inputs.reload_at,
        inputs.activation_at,
        inputs.copy_result_at,
        holds_at,
    ]
    .into_iter()
    .flatten()
    .fold(inputs.privacy_at, i64::min);
    (deadline - inputs.now).clamp(1, u32::MAX as i64) as u32
}

impl App {
    pub(super) fn tick(&mut self, now: i64) -> Result<()> {
        self.host.prune_logos(now);
        self.rules.prune_mutes(now);
        if self.seen_save_at.is_some_and(|at| now >= at) {
            self.seen_save_at = None;
            save_seen(&self.rules.seen, now);
        }
        self.engine.set_hover(self.host.is_hovering(), now);
        if self.reload_at.is_some_and(|at| now >= at) {
            self.reload_at = None;
            self.reload_settings();
            self.reload_theme();
            self.sync(true, false)?;
        }
        self.retry_native(now);
        if now >= self.privacy_at {
            self.refresh_privacy(now, false);
        }
        if !self.cards_held() {
            self.engine.tick(now);
        }
        self.sync(false, false)?;
        self.activate_pending(now, false)?;
        self.host.end_copy_results(now);
        self.update_status(now);
        self.idle_memory(now, true);
        Ok(())
    }
    pub(super) fn refresh_privacy(&mut self, now: i64, arrival: bool) {
        self.capture
            .refresh(now, !self.engine.cards.is_empty(), arrival);
        let idle = quiet::InputSnapshot::take().idle_seconds(&mut self.away_input_tick);
        let away = banners::rules::is_away(idle, self.presence.detected(), self.engine.is_away);
        let target = self.host.target_monitor(self.settings.placement.show_on);
        let reason = quiet::reason(self.settings.paused, self.capture.sharing, target);
        let quiet = reason.is_some();
        let lets_important = banners::rules::quiet_lets_important(reason, self.capture.sharing);
        self.quiet_reason = reason.map(Into::into);
        let was_away = self.engine.is_away;
        self.engine
            .set_away(away || (self.engine.is_away && quiet), now);
        if was_away != self.engine.is_away {
            log(&format!(
                "away: {} (idle {idle:.1} s, presence {:?}, quiet {quiet})",
                self.engine.is_away,
                self.presence.detected()
            ));
        }
        if !was_away && self.engine.is_away {
            self.host.hide();
        }
        self.track_away_input(idle);
        if quiet != self.quiet || lets_important != self.quiet_lets_important {
            // Entering quiet, or moving to quiet that holds every app, clears what shows.
            let tightened = quiet && (!self.quiet || !lets_important);
            self.quiet = quiet;
            self.quiet_lets_important = lets_important;
            if tightened && !self.engine.is_away {
                self.engine.dismiss_all();
                if reason != Some("paused")
                    || quiet::reason(false, self.capture.sharing, target).is_some()
                {
                    self.host.hide();
                }
            }
            self.shown_version = None;
        }
        self.privacy_at = now
            + next_privacy_check_ms(
                !self.engine.cards.is_empty(),
                self.engine.is_away,
                idle,
                self.presence.detected() == Some(false),
            );
    }
    pub(super) fn schedule(&mut self, now: i64) {
        if self.quitting {
            return;
        }
        if !self.engine.cards.is_empty() {
            self.privacy_at = self.privacy_at.min(now + PRIVACY_CHECK_VISIBLE_MS);
        }
        self.idle_memory(now, false);
        let wake = WakeInputs {
            now,
            privacy_at: self.privacy_at,
            idle_trim_at: self
                .idle_since
                .filter(|_| !self.trimmed)
                .map(|idle| idle + IDLE_MEMORY_DELAY_MS),
            engine_at: self.engine.next_deadline(now),
            quiet: self.cards_held(),
            reload_at: self
                .reload_at
                .into_iter()
                .chain(self.seen_save_at)
                .chain(self.native_retry.map(|r| r.at))
                .min(),
            activation_at: self.pending_activation.iter().map(|a| a.at).min(),
            copy_result_at: self.host.copy_result_ends(),
            holds_active: !self.engine.holds().is_empty(),
        };
        self.set_wake_timer(wake_delay_ms(&wake));
    }
    /// The away hooks reported input at `tick` (`messages::controller::AWAY_INPUT`): check privacy now, which
    /// ends away unless quiet keeps it, and run the tick that shows the away summary.
    pub(super) fn away_input(&mut self, tick: u32, now: i64) -> Result<()> {
        self.away_input_tick = Some(tick);
        self.privacy_at = now;
        self.tick(now)
    }
    fn set_wake_timer(&mut self, delay: u32) {
        let timer = unsafe { SetTimer(Some(self.hwnd), TIMER, delay, None) };
        // SetTimer returns zero on failure, per its API contract.
        const SET_TIMER_FAILED: usize = 0;
        let failed = timer == SET_TIMER_FAILED;
        if failed && !self.timer_failed {
            log(&format!(
                "controller timer failed: {}",
                windows::core::Error::from_thread()
            ));
        }
        self.timer_failed = failed;
    }
    /// Holds the away hooks (`away_input.rs`) while the user is away, by `away_hooks_due`, and removes them once
    /// present. `idle` is this privacy check's idle time. The hook thread stays tracked until it has ended, and a
    /// new one never starts while one is tracked. A failed install is logged once per away period, and the away
    /// privacy check then notices the return.
    fn track_away_input(&mut self, idle: f64) {
        self.reap_away_input();
        if !self.engine.is_away {
            self.away_input_failed = false;
            self.stop_away_input();
            return;
        }
        let held = self.away_input.is_some() || self.away_input_failed;
        if !away_hooks_due(held, idle) {
            return;
        }
        match AwayInput::start(self.hwnd) {
            Ok(hooks) => self.away_input = Some(hooks),
            Err(error) => self.away_input_unavailable(&error),
        }
    }
    /// Reads the hook thread's install result and stops tracking it once it has ended.
    fn reap_away_input(&mut self) {
        let Some(hooks) = self.away_input.as_mut() else {
            return;
        };
        // Ended first, then the result: the thread sends its result before it ends, so once it has ended a failed
        // install is surely in the channel and gets logged, and `away_input_failed` stops a respawn this away period.
        let ended = hooks.ended();
        let error = hooks.install_error();
        if let Some(error) = error {
            self.away_input_unavailable(&error);
        }
        if ended {
            self.away_input = None;
        }
    }
    fn away_input_unavailable(&mut self, error: &str) {
        log(&format!(
            "away input hooks unavailable, so a return shows within {} s: {error}",
            PRIVACY_CHECK_AWAY_MS / 1000
        ));
        self.away_input_failed = true;
    }
    /// Asks the hook thread, if any, to remove its hooks, without waiting. It stays tracked until it has ended; a
    /// quit that couldn't be posted is retried at the next privacy check.
    pub(super) fn stop_away_input(&mut self) {
        if let Some(hooks) = self.away_input.as_mut()
            && !hooks.stop()
        {
            log(&format!(
                "away input thread's quit couldn't be posted, so its hooks stay on until a retry: {}",
                windows::core::Error::from_thread()
            ));
        }
    }
    pub(super) fn idle_memory(&mut self, now: i64, trim: bool) {
        if self.cards_held() || self.engine.is_away || self.engine.cards.is_empty() {
            let idle = self.idle_since.get_or_insert(now);
            if trim && !self.trimmed && now - *idle >= IDLE_MEMORY_DELAY_MS {
                match self.host.release_idle_graphics() {
                    Ok(true) => {
                        self.trimmed = true;
                        // The heaps give back what the device and surfaces freed (commit). No working-set trim:
                        // Banners holds the away hooks while away, and see `sill::memory::trim_working_set` for why
                        // hook-holding apps skip it.
                        log(&sill::memory::finish_idle_release());
                    }
                    Ok(false) => {
                        // A hidden exit or commit is still using the pool. Retry after
                        // another grace instead of racing it or polling a busy GPU.
                        *idle = now;
                    }
                    Err(error) => {
                        log(&format!("idle graphics release: {error}"));
                        *idle = now;
                    }
                }
            }
        } else {
            self.idle_since = None;
            self.trimmed = false;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn inputs(now: i64) -> WakeInputs {
        WakeInputs {
            now,
            privacy_at: now + PRIVACY_CHECK_AWAY_MS,
            idle_trim_at: None,
            engine_at: None,
            quiet: false,
            reload_at: None,
            activation_at: None,
            copy_result_at: None,
            holds_active: false,
        }
    }

    #[test]
    fn away_hooks_go_back_on_only_after_input_rests() {
        // Just went away: idle is past the 15 or 60 s threshold.
        assert!(away_hooks_due(false, 60.));
        // Already held, or a failed install this away period.
        assert!(!away_hooks_due(true, 60.));
        // Still away after a key (quiet): not while the user keeps typing, so each key doesn't restart them.
        assert!(!away_hooks_due(false, 0.5));
        assert!(away_hooks_due(
            false,
            PRIVACY_CHECK_AWAY_MS as f64 / MS_PER_SECOND
        ));
    }

    #[test]
    fn wake_picks_the_earliest_deadline() {
        let now = 1_000;
        let mut wake = inputs(now);
        assert_eq!(PRIVACY_CHECK_AWAY_MS as u32, wake_delay_ms(&wake));
        wake.idle_trim_at = Some(now + 4_000);
        wake.engine_at = Some(now + 3_000);
        wake.reload_at = Some(now + 3_500);
        assert_eq!(3_000, wake_delay_ms(&wake));
        wake.activation_at = Some(now + 50);
        assert_eq!(50, wake_delay_ms(&wake));
        wake.copy_result_at = Some(now + 20);
        assert_eq!(20, wake_delay_ms(&wake));
    }

    #[test]
    fn quiet_ignores_engine_deadlines_but_not_others() {
        let now = 0;
        let mut wake = inputs(now);
        wake.engine_at = Some(now + 100);
        wake.reload_at = Some(now + 2_000);
        wake.quiet = true;
        assert_eq!(2_000, wake_delay_ms(&wake));
    }

    #[test]
    fn holds_wake_every_second_for_the_tray_countdown() {
        let mut wake = inputs(0);
        wake.holds_active = true;
        assert_eq!(HOLD_STATUS_REFRESH_MS as u32, wake_delay_ms(&wake));
    }

    #[test]
    fn past_deadlines_clamp_to_one_millisecond() {
        let now = 10_000;
        let mut wake = inputs(now);
        wake.engine_at = Some(now - 500);
        assert_eq!(1, wake_delay_ms(&wake));
        wake.engine_at = None;
        wake.privacy_at = now;
        assert_eq!(1, wake_delay_ms(&wake));
    }

    #[test]
    fn far_deadlines_clamp_to_the_set_timer_range() {
        let mut wake = inputs(0);
        wake.privacy_at = i64::MAX;
        assert_eq!(u32::MAX, wake_delay_ms(&wake));
    }

    #[test]
    fn privacy_checks_follow_visibility_away_and_idle() {
        assert_eq!(
            PRIVACY_CHECK_VISIBLE_MS,
            next_privacy_check_ms(true, true, 0., true)
        );
        assert_eq!(
            PRIVACY_CHECK_AWAY_MS,
            next_privacy_check_ms(false, true, 0., false)
        );
        // Present and idle 50 s: the away threshold is 60 s, so check again in 10 s.
        assert_eq!(10_000, next_privacy_check_ms(false, false, 50., false));
        // The sensor says nobody is there: the 15 s threshold applies.
        assert_eq!(5_000, next_privacy_check_ms(false, false, 10., true));
        // Freshly active: capped at the present maximum, never longer.
        assert_eq!(
            PRIVACY_CHECK_PRESENT_MAX_MS,
            next_privacy_check_ms(false, false, 0., false)
        );
        // Already past the threshold: check right away.
        assert_eq!(1, next_privacy_check_ms(false, false, 90., false));
    }
}
