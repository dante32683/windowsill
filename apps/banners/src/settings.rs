use crate::{
    placement::{PlacementOptions, ShowOn},
    rules::{AppMode, AppRule},
};
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, fs, path::Path};
pub const POWERSHELL_AUMID: &str =
    r"{1AC14E77-02E7-4E5D-B744-2EB1AE5198B7}\WindowsPowerShell\v1.0\powershell.exe";
pub use crate::notices::{EDGE_AUMID, EDGE_PACKAGE};
pub fn edge_site(start_url: &str) -> String {
    format!("{EDGE_PACKAGE}!{start_url}")
}
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct AppSettings {
    pub theme: String,
    pub paused: bool,
    pub all_apps: bool,
    pub start_at_sign_in: bool,
    /// `"checkForUpdates"`: the suite's daily update check (`sill::update`), on by default.
    pub check_for_updates: bool,
    pub max_cards: usize,
    pub burst_seconds: f64,
    pub resume_delay_seconds: f64,
    pub stale_minutes: f64,
    pub placement: PlacementOptions,
    pub apps: BTreeMap<String, AppRule>,
}
impl Default for AppSettings {
    /// A fresh install takes over no app's banners until the user adds one (chosen 2026-11-21): Banners rewrites
    /// Windows' notification settings for every app on its list, so a built-in list would change them on any PC.
    fn default() -> Self {
        Self {
            theme: "smoke".into(),
            paused: false,
            all_apps: false,
            start_at_sign_in: true,
            check_for_updates: true,
            max_cards: 3,
            burst_seconds: 8.,
            resume_delay_seconds: 3.,
            stale_minutes: 10.,
            placement: PlacementOptions::default(),
            apps: BTreeMap::new(),
        }
    }
}
impl AppSettings {
    /// Whether any app's banners are Banners' to show.
    pub fn handles_an_app(&self) -> bool {
        self.all_apps || self.apps.values().any(|r| r.mode == AppMode::Handled)
    }
    pub fn app(&self, key: &str) -> Option<&AppRule> {
        self.apps
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(key))
            .map(|(_, v)| v)
    }
    /// Moves each Edge rule keyed by something other than its site's name (`notices::site_name`) to that name:
    /// before 2026-11-23 an Edge toast was keyed by its first text line, which for chat and mail sites is the
    /// sender, so a rule set on "Cole, Jane" belongs to mail.zoho.com. A rule whose site already has one is dropped.
    /// Returns a log line for each rule moved or dropped.
    pub fn rekey_edge_sites(&mut self) -> Vec<String> {
        let stale: Vec<(String, String)> = self
            .apps
            .iter()
            .filter_map(|(key, rule)| {
                let group = crate::notices::GroupKey::parse(key);
                let first_line = group.sub_app?;
                let site = crate::notices::site_name(rule.notifier.as_deref()?)?;
                (group.app_id.eq_ignore_ascii_case(EDGE_AUMID)
                    && !first_line.eq_ignore_ascii_case(&site))
                .then(|| (key.clone(), format!("{EDGE_AUMID}|{site}")))
            })
            .collect();
        let mut notes = vec![];
        for (old, new) in stale {
            let Some(rule) = self.apps.remove(&old) else {
                continue;
            };
            if self.app(&new).is_some() {
                notes.push(format!(
                    "rule {old:?} dropped: its site's rule {new:?} wins"
                ));
            } else {
                notes.push(format!("rule {old:?} moved to its site, {new:?}"));
                self.apps.insert(new, rule);
            }
        }
        notes
    }
    pub fn set_app(&mut self, key: String, rule: AppRule) {
        if let Some(old) = self
            .apps
            .keys()
            .find(|k| k.eq_ignore_ascii_case(&key))
            .cloned()
        {
            self.apps.insert(old, rule);
        } else {
            self.apps.insert(key, rule);
        }
    }
}
/// JSON comments and trailing commas are accepted at file boundaries, as in System.Text.Json.
pub fn json_value(content: &str) -> Result<serde_json::Value, String> {
    let bytes = content.as_bytes();
    let mut clean = bytes.to_vec();
    let (mut i, mut string, mut escaped) = (0, false, false);
    while i < bytes.len() {
        let b = bytes[i];
        if string {
            if escaped {
                escaped = false
            } else if b == b'\\' {
                escaped = true
            } else if b == b'"' {
                string = false
            }
            i += 1;
            continue;
        }
        if b == b'"' {
            string = true;
            i += 1;
            continue;
        }
        if b == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'/' {
            clean[i] = b' ';
            clean[i + 1] = b' ';
            i += 2;
            while i < bytes.len() && bytes[i] != b'\n' {
                clean[i] = b' ';
                i += 1;
            }
            continue;
        }
        if b == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'*' {
            clean[i] = b' ';
            clean[i + 1] = b' ';
            i += 2;
            let mut closed = false;
            while i + 1 < bytes.len() {
                if bytes[i] == b'*' && bytes[i + 1] == b'/' {
                    clean[i] = b' ';
                    clean[i + 1] = b' ';
                    i += 2;
                    closed = true;
                    break;
                }
                if bytes[i] != b'\n' && bytes[i] != b'\r' {
                    clean[i] = b' ';
                }
                i += 1;
            }
            if !closed {
                return Err("Unterminated JSON comment".into());
            }
            continue;
        }
        i += 1;
    }
    let (mut i, mut string, mut escaped) = (0, false, false);
    while i < clean.len() {
        let b = clean[i];
        if string {
            if escaped {
                escaped = false
            } else if b == b'\\' {
                escaped = true
            } else if b == b'"' {
                string = false
            }
        } else if b == b'"' {
            string = true
        } else if b == b',' {
            let mut j = i + 1;
            while j < clean.len() && clean[j].is_ascii_whitespace() {
                j += 1
            }
            if j < clean.len() && (clean[j] == b'}' || clean[j] == b']') {
                let previous = clean[..i].iter().rev().find(|b| !b.is_ascii_whitespace());
                if previous.is_some_and(|b| !matches!(*b, b'{' | b'[' | b',' | b':')) {
                    clean[i] = b' ';
                }
            }
        }
        i += 1;
    }
    serde_json::from_slice(&clean).map_err(|e| e.to_string())
}
pub(crate) fn canonical_keys(value: &mut serde_json::Value) {
    if let Some(object) = value.as_object_mut() {
        let old = std::mem::take(object);
        for (k, mut v) in old {
            if k.eq_ignore_ascii_case("apps") {
                if let Some(apps) = v.as_object_mut() {
                    for rule in apps.values_mut() {
                        canonical_keys(rule);
                    }
                }
            } else {
                canonical_keys(&mut v);
            }
            let canonical = match k.to_ascii_lowercase().as_str() {
                "allapps" => "allApps",
                "startatsignin" => "startAtSignIn",
                "checkforupdates" => "checkForUpdates",
                "maxcards" => "maxCards",
                "burstseconds" => "burstSeconds",
                "resumedelayseconds" => "resumeDelaySeconds",
                "staleminutes" => "staleMinutes",
                "dockbottompx" => "dockBottomPx",
                "edgegappx" => "edgeGapPx",
                "stackgappx" => "stackGapPx",
                "showon" => "showOn",
                "groupbysender" => "groupBySender",
                "autopause" => "autoPause",
                // Not a field anymore; kept so a stale theme key fails as `cornerRadius: unknown field`.
                "cornerradius" => "cornerRadius",
                _ => "",
            };
            object.insert(
                if canonical.is_empty() {
                    k.to_ascii_lowercase()
                } else {
                    canonical.into()
                },
                v,
            );
        }
    }
}
pub fn parse(content: &str) -> Result<AppSettings, String> {
    let mut value = json_value(content)?;
    canonical_keys(&mut value);
    if let Some(apps) = value.get_mut("apps").and_then(|v| v.as_object_mut()) {
        for rule in apps.values_mut() {
            if let Some(mode) = rule.get_mut("mode")
                && let Some(s) = mode.as_str()
            {
                *mode = serde_json::Value::String(s.to_ascii_lowercase());
            }
        }
    }
    // Hand-edited values may use any case ("ActiveWindow"), as the keys may.
    if let Some(show_on) = value.pointer_mut("/placement/showOn")
        && let Some(s) = show_on.as_str()
    {
        let canonical = ShowOn::ALL
            .into_iter()
            .flat_map(serde_json::to_value)
            .find(|v| v.as_str().is_some_and(|v| v.eq_ignore_ascii_case(s)));
        if let Some(value) = canonical {
            *show_on = value;
        }
    }
    let mut s: AppSettings = serde_json::from_value(value).map_err(|e| e.to_string())?;
    let mut app_keys = std::collections::BTreeSet::new();
    if s.apps.keys().any(|k| !app_keys.insert(k.to_lowercase())) {
        return Err("Duplicate app identity.".into());
    }
    // Accepted ranges match the C# SettingsStore.cs:36-39 validation: 1-20 cards, at most
    // a day for the burst and resume delays, and at most a year for staleness.
    const MAX_CARDS_LIMIT: usize = 20;
    const DAY_SECONDS: f64 = 86_400.;
    const YEAR_MINUTES: f64 = 525_600.;
    if s.theme.trim().is_empty()
        || s.max_cards < 1
        || s.max_cards > MAX_CARDS_LIMIT
        || s.placement.dock_bottom_px < 0
        || s.placement.edge_gap_px < 0
        || s.placement.stack_gap_px < 0
        || !s.burst_seconds.is_finite()
        || !(0. ..=DAY_SECONDS).contains(&s.burst_seconds)
        || !s.resume_delay_seconds.is_finite()
        || !(0. ..=DAY_SECONDS).contains(&s.resume_delay_seconds)
        || !s.stale_minutes.is_finite()
        || s.stale_minutes <= 0.
        || s.stale_minutes > YEAR_MINUTES
        || s.apps
            .values()
            .any(|a| !matches!(a.mode, AppMode::Handled | AppMode::Native))
    {
        return Err("Invalid settings values.".into());
    }
    s.theme = crate::themes::canonicalize(&s.theme);
    Ok(s)
}
pub fn save(path: &Path, settings: &AppSettings) -> Result<String, String> {
    // Every writer uses this boundary, including tray actions after a failed reload.
    // Leave an unreadable or invalid original intact until the user corrects it.
    match fs::read_to_string(path) {
        Ok(content) => {
            parse(&content)
                .map_err(|e| format!("Existing settings must be corrected first: {e}"))?;
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e.to_string()),
    }
    if let Some(p) = path.parent() {
        fs::create_dir_all(p).map_err(|e| e.to_string())?
    }
    let content = serde_json::to_string_pretty(settings).map_err(|e| e.to_string())?;
    let temp = path.with_extension("json.tmp");
    fs::write(&temp, &content).map_err(|e| e.to_string())?;
    fs::rename(temp, path).map_err(|e| e.to_string())?;
    Ok(content)
}
pub fn load(path: &Path) -> Result<AppSettings, String> {
    match fs::read_to_string(path) {
        Ok(c) => parse(&c),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            let s = AppSettings::default();
            save(path, &s)?;
            Ok(s)
        }
        Err(e) => Err(e.to_string()),
    }
}
