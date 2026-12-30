//! Tray status, menu data, and commands.
use super::*;

impl App {
    pub(super) fn status(&self, now: i64) -> Vec<String> {
        let mut lines = vec![];
        lines.extend(self.settings_problem.clone());
        lines.extend(self.settings_save_problem.clone());
        lines.extend(self.startup_problem.clone());
        lines.extend(self.theme_problem.clone());
        lines.extend(self.source_problem.clone());
        lines.extend(self.action_problem.clone());
        lines.extend(self.presentation_problem.clone());
        let waiting = self.engine.unpresented_count();
        if waiting > 0 && !self.cards_held() && !self.engine.is_away {
            let groups = if waiting == 1 { "group" } else { "groups" };
            lines.push(format!(
                "{waiting} notification {groups} waiting for space. See Notification Center"
            ));
        }
        lines.extend(self.native_lease_problem.clone());
        if let Some(reason) = &self.quiet_reason {
            lines.push(banners::rules::quiet_describe(reason));
            if self.quiet_lets_important {
                lines.push("Apps allowed important notifications still show".into());
            }
        }
        if self.engine.is_away {
            lines.push("Away: banners wait until you return".into());
        }
        lines.extend(
            self.engine
                .holds()
                .iter()
                .map(|h| hold_tray(&h.app_name, h.until - now, h.waiting)),
        );
        lines
    }
    pub(super) fn update_status(&mut self, now: i64) {
        let lines = self.status(now);
        self.tray.set_status(&lines);
    }
    pub(super) fn name_of(&mut self, key: &GroupKey, now: i64) -> String {
        self.rules
            .seen
            .recent(now)
            .iter()
            .find(|a| a.key.eq_ignore_ascii_case(&key.to_string()))
            .map(|a| a.name.clone())
            .or_else(|| key.sub_app.clone())
            .or_else(|| self.catalog.find_name(&key.app_id))
            .unwrap_or_else(|| key.app_id.clone())
    }
    pub(super) fn open_tray(&mut self, _wparam: WPARAM, lparam: LPARAM) -> Result<()> {
        // Legacy NOTIFYICONDATA callbacks carry the event in LPARAM.
        if !is_tray_open_event(lparam) {
            return Ok(());
        }
        let now = paths::now();
        let menu = self.tray_menu(now);
        let status = self.status(now);
        MENU_OPEN.with(|open| open.set(true));
        let action = self.tray.show_menu(menu, &status);
        MENU_OPEN.with(|open| open.set(false));
        if let Some(action) = action? {
            // What a tray command changes on screen (Pause closing cards, Resume bringing them back) is the user's
            // doing, so it moves in the user tier.
            self.host.user_input();
            let result = self.tray_action(action, now);
            self.host.end_user_input();
            result?;
        }
        Ok(())
    }
    pub(super) fn tray_menu(&mut self, now: i64) -> tray::Menu {
        let keys: BTreeMap<String, String> = self
            .settings
            .apps
            .keys()
            .chain(self.rules.seen.entries.values().map(|a| &a.key))
            .map(|k| (k.to_lowercase(), k.clone()))
            .collect();
        let mut apps = vec![];
        for key in keys.into_values() {
            let group = GroupKey::parse(&key);
            let rule = self.rules.rule_for(&group);
            let handled = rule.is_some_and(|r| r.mode == AppMode::Handled)
                || (rule.is_none()
                    && self.settings.all_apps
                    && self.rules.seen.is_enrolled(&group));
            let can_handle = group.sub_app.is_none()
                || rule.and_then(|r| r.notifier.as_ref()).is_some()
                || self.rules.seen.notifier_for(&group).is_some();
            let auto_pause = self.rules.auto_pause_allowed(&group);
            let name = self.name_of(&group, now);
            apps.push(tray::AppItem {
                key,
                name,
                handled,
                can_toggle: can_handle,
                auto_pause,
            });
        }
        // Alphabetical as a person reads it: "lathe.exe" sorts among the L's, not after every capitalized name.
        apps.sort_by_cached_key(|app| app.name.to_lowercase());
        let held = self
            .engine
            .holds()
            .iter()
            .map(|h| (h.key.to_string(), h.app_name.clone()))
            .collect();
        let muted = self
            .rules
            .muted(now)
            .into_iter()
            .map(|(key, _)| {
                let name = self.name_of(&key, now);
                (key.to_string(), name)
            })
            .collect();
        tray::Menu {
            apps,
            all_apps: self.settings.all_apps,
            held,
            muted,
            about: paths::about().label(),
            show_on: self.settings.placement.show_on,
            check_for_updates: self.settings.check_for_updates,
        }
    }
    pub(super) fn tray_action(&mut self, action: tray::Action, now: i64) -> Result<()> {
        match action {
            tray::Action::Pause => {
                self.settings.paused = !self.settings.paused;
                // save_settings logs a failure and shows it in the tray itself.
                let _ = self.save_settings();
                self.tray.set_paused(self.settings.paused);
                self.refresh_privacy(now, false);
            }
            tray::Action::Settings => {
                let path = paths::data().join("settings.json");
                let opened = (|| -> std::result::Result<bool, String> {
                    if !path.exists() {
                        settings::save(&path, &self.settings)?;
                    }
                    Ok(activate::shell(&path.to_string_lossy()))
                })();
                self.action_problem = match opened {
                    Ok(true) => None,
                    Ok(false) => Some(sill::about::OPEN_SETTINGS_FAILED.into()),
                    Err(error) => {
                        log(&format!("create settings for editing: {error}"));
                        Some(sill::about::OPEN_SETTINGS_FAILED.into())
                    }
                };
            }
            tray::Action::OpenLog => {
                let failed = |error: &dyn std::fmt::Display| {
                    log(&format!("{}: {error}", sill::about::OPEN_LOG_FAILED));
                };
                let opened = paths::about().open_log(move |error| failed(&error));
                self.action_problem = match opened {
                    Ok(()) => None,
                    Err(error) => {
                        log(&format!("{}: {error}", sill::about::OPEN_LOG_FAILED));
                        Some(sill::about::OPEN_LOG_FAILED.into())
                    }
                };
            }
            tray::Action::Updates => {
                self.settings.check_for_updates = !self.settings.check_for_updates;
                // save_settings logs a failure and shows it in the tray itself.
                let _ = self.save_settings();
            }
            tray::Action::CopyDiagnostics => {
                let copied = sill::about::copy_text(self.hwnd, &paths::about().diagnostics());
                self.action_problem = match copied {
                    Ok(()) => None,
                    Err(error) => {
                        log(&format!(
                            "{}: {error}",
                            sill::about::COPY_DIAGNOSTICS_FAILED
                        ));
                        Some(sill::about::COPY_DIAGNOSTICS_FAILED.into())
                    }
                };
            }
            tray::Action::All => {
                self.settings.all_apps = !self.settings.all_apps;
                if !self.settings.all_apps {
                    self.rules.seen.reset_enrollment();
                }
                save_seen(&self.rules.seen, now);
                // save_settings logs a failure and shows it in the tray itself.
                let _ = self.save_settings();
                self.reconcile_rules(now);
            }
            tray::Action::Start => {
                let previous_setting = self.settings.start_at_sign_in;
                let result = (|| -> std::result::Result<(), String> {
                    let previous_command =
                        registry::startup_command().map_err(|e| e.to_string())?;
                    let enabled = !registry::startup_enabled();
                    registry::set_startup(enabled).map_err(|e| e.to_string())?;
                    self.settings.start_at_sign_in = enabled;
                    if let Err(error) = self.save_settings() {
                        self.settings.start_at_sign_in = previous_setting;
                        if let Err(rollback) =
                            registry::set_startup_command(previous_command.as_deref())
                        {
                            return Err(format!("{error}; restoring startup: {rollback}"));
                        }
                        return Err(error);
                    }
                    // Settings > Apps > Startup may hold the entry off. Only this click overrides it: `set_startup`
                    // also runs at every start of Banners, which must leave that choice alone.
                    if enabled {
                        sill::startup::switch_on("Banners").map_err(|e| e.to_string())?;
                    }
                    Ok(())
                })();
                self.startup_problem = match result {
                    Ok(()) => None,
                    Err(error) => {
                        log(&format!("start with Windows: {error}"));
                        Some(sill::startup::CHANGE_FAILED.into())
                    }
                };
            }
            tray::Action::App(key) => {
                let group = GroupKey::parse(&key);
                let existing = self.rules.rule_for(&group).cloned();
                if group.sub_app.is_some()
                    && existing
                        .as_ref()
                        .and_then(|r| r.notifier.as_ref())
                        .is_none()
                    && self.rules.seen.notifier_for(&group).is_none()
                {
                    return Ok(());
                }
                let handled = existing
                    .as_ref()
                    .is_some_and(|r| r.mode == AppMode::Handled)
                    || (existing.is_none()
                        && self.settings.all_apps
                        && self.rules.seen.is_enrolled(&group));
                let mut rule = existing.unwrap_or_else(|| AppRule {
                    notifier: self.rules.seen.notifier_for(&group),
                    ..Default::default()
                });
                rule.mode = if handled {
                    AppMode::Native
                } else {
                    AppMode::Handled
                };
                self.settings.set_app(key, rule);
                // save_settings logs a failure and shows it in the tray itself.
                let _ = self.save_settings();
                self.reconcile_rules(now);
            }
            tray::Action::AutoPause(key) => {
                let group = GroupKey::parse(&key);
                let mut rule = self
                    .rules
                    .rule_for(&group)
                    .cloned()
                    .unwrap_or_else(|| AppRule {
                        notifier: self.rules.seen.notifier_for(&group),
                        ..Default::default()
                    });
                rule.auto_pause = if rule.auto_pause == Some(false) {
                    None
                } else {
                    Some(false)
                };
                self.settings.set_app(key, rule);
                // save_settings logs a failure and shows it in the tray itself.
                let _ = self.save_settings();
            }
            tray::Action::ShowOn(show_on) => {
                // Cards on screen stay put; the next stack goes to the new choice (`monitor::choose`).
                self.settings.placement.show_on = show_on;
                // save_settings logs a failure and shows it in the tray itself.
                let _ = self.save_settings();
                self.refresh_privacy(now, false);
            }
            tray::Action::Resume(key) => {
                self.engine.resume(&GroupKey::parse(&key), now);
            }
            tray::Action::Unmute(key) => self.rules.unmute(&GroupKey::parse(&key)),
            tray::Action::Quit => {
                self.quit();
                return Ok(());
            }
        }
        self.sync(true, false)?;
        self.update_status(now);
        Ok(())
    }
}
