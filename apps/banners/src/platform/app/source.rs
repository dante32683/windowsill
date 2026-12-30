//! Ordered source events, routing policy, and native lease integration.
use super::*;

impl App {
    pub(super) fn source_event(&mut self, event: Event) -> Result<()> {
        match event {
            Event::Ready(ready) => {
                self.source_ready = ready;
                if ready {
                    self.source_problem = None;
                    self.reconcile_native();
                    self.offer_choice();
                } else {
                    self.release_native();
                    self.sync(false, false)?;
                }
            }
            Event::Problem(problem) => {
                log(&problem);
                self.source_problem = Some(problem);
            }
            Event::Removed(id) => {
                log(&format!("toast {id} left the notification center"));
                let now = paths::now();
                self.engine.set_hover(self.host.is_hovering(), now);
                self.engine.withdraw(id, now);
                self.sync(false, false)?;
            }
            Event::Arrived(notice, logo) => {
                self.arrived(*notice, logo)?;
            }
        }
        self.update_status(paths::now());
        Ok(())
    }
    /// Tells a new user, once, why nothing looks different yet: Banners starts with no apps
    /// (`AppSettings::default`).
    fn offer_choice(&mut self) {
        if self.settings.handles_an_app() {
            return;
        }
        match sill::shortcuts::claim_first_run(&paths::data().join("choose-apps-shown")) {
            Ok(true) => self.tray.notice(
                "Choose which apps Banners shows",
                "Windows still shows every banner itself. Right-click the Banners icon here and choose All apps, or \
                 pick apps under Apps shown by Banners.",
            ),
            Ok(false) => {}
            // Better never than at every start.
            Err(error) => log(&format!("choose-apps notice: {error}")),
        }
    }
    pub(super) fn arrived(&mut self, mut notice: Notice, logo: Option<Vec<u8>>) -> Result<()> {
        let now = paths::now();
        self.engine.set_hover(self.host.is_hovering(), now);
        self.refresh_privacy(now, true);
        let decision = self.rules.decide(&notice, now);
        let before = self.rules.handled_notifiers();
        let enroll = self.settings.all_apps && self.rules.rule_for(&notice.group_key).is_none();
        let changed = self
            .rules
            .seen
            .observe(&notice, now, enroll, notice.notifier.clone());
        if changed {
            // New apps, names, and native-lease enrollment must survive a crash immediately.
            save_seen(&self.rules.seen, now);
            self.seen_save_at = None;
        } else {
            self.seen_save_at.get_or_insert(now + SEEN_SAVE_DELAY_MS);
        }
        if self.source_ready && before != self.rules.handled_notifiers() {
            self.reconcile_native();
        }
        let can_show =
            crate::platform::native::can_replace(self.source_ready, notice.notifier.as_deref());
        let held = self.quiet
            && banners::rules::quiet_holds(
                self.quiet_reason.as_deref(),
                self.capture.sharing,
                self.quiet_lets_important
                    && notice
                        .notifier
                        .as_deref()
                        .is_some_and(crate::platform::native::allows_important),
            );
        if !decision.show || !can_show || (!self.engine.is_away && held) {
            self.engine.ignore(&notice);
            let why = if decision.show && !can_show {
                "notification source or notifier identity unavailable".to_string()
            } else if decision.show {
                // Which quiet reason held it ("full screen", "do not disturb", ...).
                format!("quiet ({})", self.quiet_reason.as_deref().unwrap_or("?"))
            } else {
                "not handled".to_string()
            };
            log(&format!(
                "toast {} from {}: {why}",
                notice.id, notice.group_key
            ));
            return self.sync(false, false);
        }
        self.host.cache_logo(&notice, logo);
        notice.group_by_sender = decision.by_sender;
        if decision.by_sender {
            notice = notices::with_sender(notice);
        }
        let id = notice.id;
        let key = notice.group_key.clone();
        let arrived = self.engine.arrive(notice, decision.lifetime, now);
        log(&format!(
            "toast {id} from {key}: {}",
            if !arrived {
                "seen before or stale, no card"
            } else if self.engine.holds().iter().any(|h| h.key == key) {
                "held"
            } else if self.engine.is_away {
                "queued while away"
            } else if self.engine.is_hovering() {
                "queued while hovered"
            } else {
                "card"
            }
        ));
        self.sync(false, false)
    }
    pub(super) fn filter_policy(&mut self, now: i64) {
        let rules = &self.rules;
        let ready = self.source_ready;
        self.engine.filter(|notice| {
            rules.decide(notice, now).show
                && crate::platform::native::can_replace(ready, notice.notifier.as_deref())
        });
    }
    pub(super) fn reconcile_native(&mut self) {
        // A step already under way when the session ended must not silence again what that restored.
        if SESSION_ENDED.with(Cell::get) {
            return;
        }
        if let Some(lease) = &mut self.lease {
            match lease.reconcile(
                &self.rules.handled_notifiers(),
                &mut self.native,
                &mut self.journal,
            ) {
                Ok(()) => {
                    self.native_lease_problem = None;
                    self.native_retry = None;
                }
                Err(e) => {
                    let retry =
                        banners::lease::Retry::after_failure(self.native_retry, paths::now());
                    log(&format!(
                        "reconcile native notifications: {e}; retrying in {} s",
                        retry.delay_ms / 1000
                    ));
                    self.native_retry = Some(retry);
                    self.native_lease_problem =
                        Some("Couldn't change Windows' notification settings".into());
                }
            }
        }
        self.filter_policy(paths::now());
    }
    /// Retries a failed reconcile or release once its wait is over. While the source isn't ready, Banners can't
    /// show cards, so the apps must have their own banners back.
    pub(super) fn retry_native(&mut self, now: i64) {
        if self.native_retry.is_none_or(|r| now < r.at) {
            return;
        }
        if self.source_ready {
            self.reconcile_native();
        } else {
            self.release_native();
        }
    }
    pub(super) fn release_native(&mut self) -> bool {
        let result = self
            .lease
            .as_mut()
            .map(|lease| lease.release_all(&mut self.native, &mut self.journal));
        self.filter_policy(paths::now());
        match result {
            Some(Err(e)) => {
                let retry = banners::lease::Retry::after_failure(self.native_retry, paths::now());
                log(&format!(
                    "restore native notifications: {e}; retrying in {} s",
                    retry.delay_ms / 1000
                ));
                self.native_retry = Some(retry);
                self.native_lease_problem =
                    Some("Couldn't turn Windows' own banners back on".into());
                false
            }
            Some(Ok(())) => {
                self.native_lease_problem = None;
                self.native_retry = None;
                true
            }
            None => true,
        }
    }
}
