//! Settings, theme reload, and persistence.
use super::*;
use banners::themes::ThemeError;

impl App {
    pub(super) fn reconcile_rules(&mut self, now: i64) {
        self.rules.update_settings(self.settings.clone());
        self.filter_policy(now);
        if self.source_ready {
            self.reconcile_native();
        }
        self.tray.set_paused(self.settings.paused);
        self.shown_version = None;
    }
    /// Saves settings, logging a failure and showing it in the tray status, so callers
    /// that need no rollback can ignore the result.
    pub(super) fn save_settings(&mut self) -> std::result::Result<(), String> {
        self.rules.update_settings(self.settings.clone());
        match settings::save(&paths::data().join("settings.json"), &self.settings) {
            Ok(content) => {
                self.settings_content = Some(content);
                self.settings_save_problem = None;
                Ok(())
            }
            Err(e) => {
                log(&format!("save settings: {e}"));
                self.settings_save_problem = Some(
                    "Couldn't save settings, so your changes last until Banners restarts".into(),
                );
                Err(e)
            }
        }
    }
    pub(super) fn reload_settings(&mut self) {
        let path = paths::data().join("settings.json");
        if !path.exists() {
            return;
        }
        let result = (|| -> std::result::Result<(), String> {
            let content = fs::read_to_string(path).map_err(|e| e.to_string())?;
            if self.settings_content.as_ref() == Some(&content) {
                self.settings_problem = None;
                return Ok(());
            }
            let mut next = settings::parse(&content)?;
            let moved = next.rekey_edge_sites();
            let now = paths::now();
            if self.settings.all_apps && !next.all_apps {
                self.rules.seen.reset_enrollment();
                save_seen(&self.rules.seen, now);
            }
            self.engine.update_options(engine_options(&next));
            self.settings = next;
            self.reconcile_rules(now);
            self.startup_problem = apply_startup(self.settings.start_at_sign_in);
            self.refresh_privacy(now, false);
            self.settings_content = Some(content);
            self.settings_problem = None;
            self.settings_save_problem = None;
            log("settings reloaded");
            if !moved.is_empty() {
                moved.iter().for_each(|note| log(note));
                // save_settings logs a failure and shows it in the tray itself.
                let _ = self.save_settings();
            }
            Ok(())
        })();
        if let Err(e) = result {
            log(&format!("settings (keeping the last good settings): {e}"));
            self.settings_problem =
                Some("Couldn't load settings, so the last ones that worked are in use".into());
        }
    }
    pub(super) fn reload_theme(&mut self) {
        let palette = surface::accents().unwrap_or_default();
        match self.themes.try_resolve(&self.settings.theme, &palette) {
            Ok(theme) => {
                self.theme_problem = None;
                if theme != self.theme {
                    self.theme = theme;
                    self.shown_version = None;
                    log("theme reloaded");
                }
            }
            Err(e) => {
                log(&format!("theme (keeping the last good theme): {e}"));
                self.theme_problem = Some(theme_failure(&e, false));
            }
        }
    }
}

pub(super) fn engine_options(settings: &AppSettings) -> EngineOptions {
    EngineOptions {
        burst_window: (settings.burst_seconds * 1000.).round() as i64,
        max_cards: settings.max_cards,
        resume_delay: (settings.resume_delay_seconds * 1000.).round() as i64,
        stale_after: (settings.stale_minutes * 60000.).round() as i64,
    }
}
pub(super) fn apply_startup(enabled: bool) -> Option<String> {
    if std::env::var_os("BANNERS_TEST_NO_STARTUP").is_none()
        && let Err(e) = registry::set_startup(enabled)
    {
        log(&format!("start with Windows: {e}"));
        return Some(sill::startup::CHANGE_FAILED.into());
    }
    None
}
pub(super) fn load_seen() -> SeenApps {
    match fs::read_to_string(paths::data().join("seen-apps.json")) {
        Ok(content) => match serde_json::from_str::<Vec<SeenApp>>(&content) {
            Ok(saved) => SeenApps::new(saved),
            Err(e) => {
                log(&format!("seen apps: {e}"));
                SeenApps::default()
            }
        },
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => SeenApps::default(),
        Err(e) => {
            log(&format!("seen apps: {e}"));
            SeenApps::default()
        }
    }
}
pub(super) fn save_seen(seen: &SeenApps, now: i64) {
    let path = paths::data().join("seen-apps.json");
    let temp = path.with_extension("json.tmp");
    let result = (|| -> std::result::Result<(), String> {
        let content = serde_json::to_string(&seen.recent(now)).map_err(|e| e.to_string())?;
        fs::write(&temp, content).map_err(|e| e.to_string())?;
        fs::rename(&temp, &path).map_err(|e| e.to_string())
    })();
    if let Err(e) = result {
        log(&format!("save seen apps: {e}"));
        // Best-effort tidy-up; the next save overwrites the same temp path anyway.
        let _ = fs::remove_file(temp);
    }
}

// ThemeStore identifies a missing selected or inherited theme explicitly. Do not
// describe a missing selection as a malformed file, or a startup default as history.
pub(super) fn theme_failure(error: &ThemeError, startup: bool) -> String {
    let reason = match error {
        ThemeError::Missing(_) => "Couldn't find the selected theme or its parent",
        ThemeError::Invalid(_) => "Couldn't load the theme file",
    };
    let fallback = if startup {
        "using the built-in theme"
    } else {
        "keeping the last good theme"
    };
    format!("{reason}; {fallback}")
}

#[cfg(test)]
mod tests {
    use super::theme_failure;
    use banners::themes::ThemeError;

    #[test]
    fn theme_status_distinguishes_missing_invalid_and_startup_fallback() {
        let missing = |name: &str| ThemeError::Missing(format!("Theme '{name}' not found."));
        assert_eq!(
            theme_failure(&missing("missing"), true),
            "Couldn't find the selected theme or its parent; using the built-in theme"
        );
        assert_eq!(
            theme_failure(
                &ThemeError::Invalid("theme.json: invalid color".into()),
                false
            ),
            "Couldn't load the theme file; keeping the last good theme"
        );
        assert_eq!(
            theme_failure(&missing("parent"), false),
            "Couldn't find the selected theme or its parent; keeping the last good theme"
        );
    }
}
