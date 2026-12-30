use crate::{
    notices::{GroupKey, Notice},
    settings::{AppSettings, EDGE_AUMID},
};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum AppMode {
    Native,
    #[default]
    Handled,
}
impl<'de> Deserialize<'de> for AppMode {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let v = serde_json::Value::deserialize(d)?;
        match v {
            serde_json::Value::String(s) if s.eq_ignore_ascii_case("native") => Ok(Self::Native),
            serde_json::Value::String(s) if s.eq_ignore_ascii_case("handled") => Ok(Self::Handled),
            serde_json::Value::Number(n) if n.as_i64() == Some(0) => Ok(Self::Native),
            serde_json::Value::Number(n) if n.as_i64() == Some(1) => Ok(Self::Handled),
            _ => Err(serde::de::Error::custom("Invalid app mode.")),
        }
    }
}
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct AppRule {
    pub mode: AppMode,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub launch: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub notifier: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub group_by_sender: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub auto_pause: Option<bool>,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BannerDecision {
    pub show: bool,
    pub lifetime: i64,
    pub by_sender: bool,
}
impl BannerDecision {
    pub const SKIP: Self = Self {
        show: false,
        lifetime: 0,
        by_sender: false,
    };
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct SeenApp {
    #[serde(alias = "key")]
    pub key: String,
    #[serde(alias = "name")]
    pub name: String,
    #[serde(alias = "last_seen", with = "seen_timestamp")]
    pub last_seen: i64,
    #[serde(default, alias = "auto_handled")]
    pub auto_handled: bool,
    #[serde(default, alias = "notifier")]
    pub notifier: Option<String>,
}
/// ISO 8601 timestamps for seen-apps.json. The day arithmetic is the public-domain
/// civil-from-days / days-from-civil algorithm (Howard Hinnant, "chrono-Compatible
/// Low-Level Date Algorithms"): 719468 days from 0000-03-01 to 1970-01-01, 146097 days
/// per 400-year era, 36524 per century, 1460 per four years, 153 days per five months
/// from March.
mod seen_timestamp {
    use serde::{Deserialize, Deserializer, Serializer};
    pub fn serialize<S: Serializer>(value: &i64, s: S) -> Result<S::Ok, S::Error> {
        let days = value.div_euclid(86400000);
        let rem = value.rem_euclid(86400000);
        let z = days + 719468;
        let era = if z >= 0 { z } else { z - 146096 } / 146097;
        let doe = z - era * 146097;
        let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
        let mut y = yoe + era * 400;
        let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
        let mp = (5 * doy + 2) / 153;
        let d = doy - (153 * mp + 2) / 5 + 1;
        let m = mp + if mp < 10 { 3 } else { -9 };
        y += i64::from(m <= 2);
        s.serialize_str(&format!(
            "{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}.{:03}+00:00",
            rem / 3600000,
            rem / 60000 % 60,
            rem / 1000 % 60,
            rem % 1000
        ))
    }
    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<i64, D::Error> {
        let v = serde_json::Value::deserialize(d)?;
        if let Some(n) = v.as_i64() {
            return Ok(n);
        }
        let text = v
            .as_str()
            .ok_or_else(|| serde::de::Error::custom("LastSeen must be a timestamp"))?;
        parse(text).ok_or_else(|| serde::de::Error::custom("Invalid LastSeen timestamp"))
    }
    fn parse(s: &str) -> Option<i64> {
        let num = |a, b| {
            let digits = s.get(a..b)?;
            if !digits.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            digits.parse::<i64>().ok()
        };
        let bytes = s.as_bytes();
        for (index, expected) in [(4, b'-'), (7, b'-'), (10, b'T'), (13, b':'), (16, b':')] {
            if bytes.get(index) != Some(&expected) {
                return None;
            }
        }
        let mut y = num(0, 4)?;
        let m = num(5, 7)?;
        let d = num(8, 10)?;
        let h = num(11, 13)?;
        let min = num(14, 16)?;
        let sec = num(17, 19)?;
        let leap = y % 4 == 0 && (y % 100 != 0 || y % 400 == 0);
        let month_days = match m {
            2 if leap => 29,
            2 => 28,
            4 | 6 | 9 | 11 => 30,
            1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
            _ => return None,
        };
        if !(1..=month_days).contains(&d) || h > 23 || min > 59 || sec > 59 {
            return None;
        }
        y -= i64::from(m <= 2);
        let era = if y >= 0 { y } else { y - 399 } / 400;
        let yoe = y - era * 400;
        let mp = m + if m > 2 { -3 } else { 9 };
        let doy = (153 * mp + 2) / 5 + d - 1;
        let days = era * 146097 + yoe * 365 + yoe / 4 - yoe / 100 + doy - 719468;
        let mut pos = 19;
        let mut ms = 0;
        if s.as_bytes().get(pos) == Some(&b'.') {
            pos += 1;
            let start = pos;
            while s.as_bytes().get(pos).is_some_and(u8::is_ascii_digit) {
                pos += 1
            }
            let frac = s.get(start..pos)?;
            if frac.is_empty() {
                return None;
            }
            ms = frac
                .chars()
                .take(3)
                .collect::<String>()
                .parse::<i64>()
                .ok()?;
            for _ in frac.len()..3 {
                ms *= 10;
            }
        }
        let zone = s.get(pos..)?;
        let offset = if zone == "Z" || zone == "z" {
            0
        } else {
            let sign = match zone.as_bytes().first()? {
                b'+' => 1,
                b'-' => -1,
                _ => return None,
            };
            if zone.len() != 6
                || zone.as_bytes()[3] != b':'
                || !zone.as_bytes()[1..3]
                    .iter()
                    .chain(&zone.as_bytes()[4..6])
                    .all(u8::is_ascii_digit)
            {
                return None;
            }
            let hours = zone.get(1..3)?.parse::<i64>().ok()?;
            let mins = zone.get(4..6)?.parse::<i64>().ok()?;
            if hours > 23 || mins > 59 {
                return None;
            }
            sign * (hours * 60 + mins) * 60000
        };
        Some(days * 86400000 + h * 3600000 + min * 60000 + sec * 1000 + ms - offset)
    }
}

#[derive(Clone, Debug, Default)]
pub struct SeenApps {
    pub entries: BTreeMap<String, SeenApp>,
}
impl SeenApps {
    pub const DISCOVERY_WINDOW: i64 = 7 * 24 * 60 * 60 * 1000;
    pub fn new(saved: impl IntoIterator<Item = SeenApp>) -> Self {
        Self {
            entries: saved
                .into_iter()
                .map(|s| (s.key.to_lowercase(), s))
                .collect(),
        }
    }
    pub fn recent(&self, now: i64) -> Vec<&SeenApp> {
        let mut a: Vec<_> = self
            .entries
            .values()
            .filter(|a| now - a.last_seen <= Self::DISCOVERY_WINDOW)
            .collect();
        a.sort_by(|a, b| a.name.cmp(&b.name));
        a
    }
    pub fn notifier_for(&self, key: &GroupKey) -> Option<String> {
        self.entries
            .get(&key.to_string().to_lowercase())
            .and_then(|a| a.notifier.clone())
    }
    pub fn is_enrolled(&self, key: &GroupKey) -> bool {
        self.entries
            .get(&key.to_string().to_lowercase())
            .is_some_and(|a| a.auto_handled)
    }
    /// Returns true when discovery metadata changes, excluding the routinely refreshed timestamp.
    pub fn observe(
        &mut self,
        n: &Notice,
        now: i64,
        enroll: bool,
        notifier: Option<String>,
    ) -> bool {
        let key = n.group_key.to_string();
        let prior = self.entries.get(&key.to_lowercase());
        // An Edge toast names its notifier itself (Edge's own, or a site's); one that couldn't stays without, so
        // handling it can't take Edge's own banners for a site's.
        let notifier = notifier
            .or_else(|| prior.and_then(|p| p.notifier.clone()))
            .or_else(|| {
                (n.group_key.sub_app.is_none() && !n.app_id.eq_ignore_ascii_case(EDGE_AUMID))
                    .then(|| n.app_id.clone())
            });
        let auto_handled = (enroll && notifier.is_some()) || self.is_enrolled(&n.group_key);
        let changed = prior.is_none_or(|p| {
            p.name != n.app_name || p.notifier != notifier || p.auto_handled != auto_handled
        });
        self.entries.insert(
            key.to_lowercase(),
            SeenApp {
                key,
                name: n.app_name.clone(),
                last_seen: now,
                auto_handled,
                notifier,
            },
        );
        self.prune(now);
        changed
    }
    pub fn reset_enrollment(&mut self) {
        for a in self.entries.values_mut() {
            a.auto_handled = false
        }
    }
    /// Folds Edge entries keyed by a toast's first line (before 2026-11-23, often the sender: "Dad", "Cole, Jane")
    /// into their site's entry (`notices::site_name` of the notifier), keeping the latest time and any enrollment.
    /// One without a site notifier can't be placed and is dropped; it was never toggleable. Returns a log line for
    /// each entry folded or dropped.
    pub fn fold_edge_senders(&mut self) -> Vec<String> {
        let stale: Vec<String> = self
            .entries
            .iter()
            .filter(|(_, a)| {
                let group = GroupKey::parse(&a.key);
                group.app_id.eq_ignore_ascii_case(EDGE_AUMID)
                    && group.sub_app.is_some_and(|first_line| {
                        a.notifier
                            .as_deref()
                            .and_then(crate::notices::site_name)
                            .is_none_or(|site| !site.eq_ignore_ascii_case(&first_line))
                    })
            })
            .map(|(lower, _)| lower.clone())
            .collect();
        let mut notes = vec![];
        for lower in stale {
            let Some(old) = self.entries.remove(&lower) else {
                continue;
            };
            let Some(site) = old.notifier.as_deref().and_then(crate::notices::site_name) else {
                notes.push(format!("seen app {:?} dropped: no site notifier", old.name));
                continue;
            };
            let key = format!("{EDGE_AUMID}|{site}");
            notes.push(format!("seen app {:?} folded into {site:?}", old.name));
            let entry = self
                .entries
                .entry(key.to_lowercase())
                .or_insert_with(|| SeenApp {
                    key,
                    name: site,
                    last_seen: old.last_seen,
                    auto_handled: false,
                    notifier: old.notifier.clone(),
                });
            entry.last_seen = entry.last_seen.max(old.last_seen);
            entry.auto_handled |= old.auto_handled;
        }
        notes
    }
    pub fn prune(&mut self, now: i64) {
        self.entries
            .retain(|_, a| now - a.last_seen <= Self::DISCOVERY_WINDOW);
    }
}
#[derive(Clone, Debug)]
pub struct RuleBook {
    pub settings: AppSettings,
    pub seen: SeenApps,
    muted_until: BTreeMap<String, (GroupKey, i64)>,
}
impl RuleBook {
    pub fn new(settings: AppSettings) -> Self {
        Self::with_seen(settings, SeenApps::default())
    }
    pub fn with_seen(settings: AppSettings, seen: SeenApps) -> Self {
        Self {
            settings,
            seen,
            muted_until: BTreeMap::new(),
        }
    }
    pub fn update_settings(&mut self, next: AppSettings) {
        self.settings = next;
    }
    pub fn rule_for(&self, key: &GroupKey) -> Option<&AppRule> {
        if key.sub_app.is_some()
            && let Some(r) = self.settings.app(&key.to_string())
        {
            return Some(r);
        }
        self.settings.app(&key.app_id)
    }
    pub fn handled_notifiers(&self) -> Vec<String> {
        let mut all = BTreeMap::new();
        for (k, r) in &self.settings.apps {
            if r.mode == AppMode::Handled {
                let n = r
                    .notifier
                    .clone()
                    .unwrap_or_else(|| GroupKey::parse(k).app_id);
                all.insert(n.to_lowercase(), n);
            }
        }
        if self.settings.all_apps {
            for a in self.seen.entries.values() {
                if a.auto_handled && self.rule_for(&GroupKey::parse(&a.key)).is_none() {
                    let n = a
                        .notifier
                        .clone()
                        .unwrap_or_else(|| GroupKey::parse(&a.key).app_id);
                    all.insert(n.to_lowercase(), n);
                }
            }
        }
        all.into_values().collect()
    }
    pub fn mute(&mut self, key: GroupKey, until: i64, now: i64) {
        self.prune_mutes(now);
        self.muted_until
            .insert(key.to_string().to_lowercase(), (key, until));
    }
    pub fn prune_mutes(&mut self, now: i64) {
        self.muted_until.retain(|_, (_, until)| *until > now);
    }
    pub fn muted(&mut self, now: i64) -> Vec<(GroupKey, i64)> {
        self.prune_mutes(now);
        let mut m: Vec<_> = self.muted_until.values().cloned().collect();
        m.sort_by_key(|(_, t)| *t);
        m
    }
    pub fn unmute(&mut self, key: &GroupKey) {
        self.muted_until.remove(&key.to_string().to_lowercase());
    }
    pub fn known_chat_app(key: &GroupKey) -> bool {
        key.app_id.eq_ignore_ascii_case("dev.vencord.vesktop")
            || (key.app_id.eq_ignore_ascii_case(EDGE_AUMID)
                && matches!(key.sub_app.as_deref(), Some("Instagram" | "Messages")))
    }
    pub fn groups_by_sender(&self, key: &GroupKey) -> bool {
        self.rule_for(key)
            .and_then(|r| r.group_by_sender)
            .unwrap_or_else(|| Self::known_chat_app(key))
    }
    pub fn auto_pause_allowed(&self, key: &GroupKey) -> bool {
        self.rule_for(key).and_then(|r| r.auto_pause) != Some(false)
    }
    pub fn hand_back(&mut self, key: &GroupKey) {
        let found = self.rule_for(key).cloned();
        if found.as_ref().is_some_and(|r| r.mode == AppMode::Native) {
            return;
        }
        let mut rule = found.unwrap_or_else(|| AppRule {
            notifier: self.seen.notifier_for(key),
            ..Default::default()
        });
        rule.mode = AppMode::Native;
        self.settings.set_app(key.to_string(), rule);
    }
    pub fn decide(&self, n: &Notice, now: i64) -> BannerDecision {
        let key = &n.group_key;
        if let Some(r) = self.rule_for(key) {
            if r.mode != AppMode::Handled {
                return BannerDecision::SKIP;
            }
        } else if !self.settings.all_apps || !self.seen.is_enrolled(key) {
            return BannerDecision::SKIP;
        }
        if self
            .muted_until
            .get(&key.to_string().to_lowercase())
            .is_some_and(|(_, until)| now < *until)
        {
            return BannerDecision::SKIP;
        }
        // Every app has the same five-second card lifetime (C# RuleBook.cs:83).
        const CARD_LIFETIME_MS: i64 = 5000;
        BannerDecision {
            show: true,
            lifetime: CARD_LIFETIME_MS,
            by_sender: self.groups_by_sender(key),
        }
    }
}
/// Idle input time after which the user counts as away (C# `Away.IdleLimitSeconds`).
pub const AWAY_IDLE_SECONDS: f64 = 60.;
/// The presence sensor alone never hides cards from someone who touched the PC this
/// recently (C# `Away.SensorIdleSeconds`).
pub const AWAY_SENSOR_IDLE_SECONDS: f64 = 15.;
pub fn is_away(idle_seconds: f64, person_detected: Option<bool>, was_away: bool) -> bool {
    idle_seconds >= AWAY_IDLE_SECONDS
        || (idle_seconds >= AWAY_SENSOR_IDLE_SECONDS
            && (person_detected == Some(false) || was_away))
}
/// `SHQueryUserNotificationState` values (shellapi.h `QUERY_USER_NOTIFICATION_STATE`) that hold cards:
/// QUNS_BUSY (a full screen app, or presentation settings), QUNS_RUNNING_D3D_FULL_SCREEN, and
/// QUNS_PRESENTATION_MODE.
const FULL_SCREEN_STATES: [i32; 3] = [2, 3, 4];
/// Windows reports full screen and presentation for the whole desktop, from the foreground window. When that
/// window fills a monitor other than the one the cards go to (`full_screen_elsewhere`), the state doesn't hold
/// them; a full screen state without such a window (presentation settings) still does.
pub fn state_for_card_monitor(state: Option<i32>, full_screen_elsewhere: bool) -> Option<i32> {
    if full_screen_elsewhere && state.is_some_and(|s| FULL_SCREEN_STATES.contains(&s)) {
        None
    } else {
        state
    }
}
pub fn quiet_reason(
    paused: bool,
    focus_profile: Option<i32>,
    state: Option<i32>,
    screen_sharing: bool,
) -> Option<&'static str> {
    if paused {
        Some("paused")
    } else if focus_profile.is_some_and(|f| f > 0) {
        Some("do not disturb")
    } else if screen_sharing {
        Some("screen sharing")
    } else if matches!(state, Some(2 | 3)) {
        Some("full screen")
    } else if state == Some(4) {
        Some("presentation mode")
    } else {
        None
    }
}
/// Do Not Disturb, full screen, and presentation mode still let through apps the user allowed
/// to show important notifications (the per-app Windows setting `AllowUrgentNotifications`).
/// Pause and screen sharing hold every card, even when Do Not Disturb outranks sharing as the
/// shown reason.
pub fn quiet_lets_important(reason: Option<&str>, screen_sharing: bool) -> bool {
    !screen_sharing
        && matches!(
            reason,
            Some("do not disturb" | "full screen" | "presentation mode")
        )
}
/// Whether quiet holds a new notification back. `important` is the sender's
/// "important notifications" setting, read only when it can matter.
pub fn quiet_holds(reason: Option<&str>, screen_sharing: bool, important: bool) -> bool {
    reason.is_some() && !(important && quiet_lets_important(reason, screen_sharing))
}
pub fn quiet_describe(reason: &str) -> String {
    match reason {
        "paused" => "Paused".into(),
        "do not disturb" => "Quiet: Do not disturb is on".into(),
        "screen sharing" => "Quiet: screen sharing".into(),
        "full screen" => "Quiet: a full screen app is open".into(),
        "presentation mode" => "Quiet: presentation mode".into(),
        _ => format!("Quiet: {reason}"),
    }
}
pub fn notification_settings_key(notifier: &str) -> String {
    format!(r"Software\Microsoft\Windows\CurrentVersion\Notifications\Settings\{notifier}")
}

#[cfg(test)]
mod mute_tests {
    use super::*;
    #[test]
    fn mutes_expire_on_maintenance_and_before_another_mute() {
        let mut rules = RuleBook::new(AppSettings::default());
        rules.mute(GroupKey::new("old", None), 100, 0);
        rules.prune_mutes(100);
        assert!(rules.muted_until.is_empty());
        rules.mute(GroupKey::new("old", None), 200, 100);
        rules.mute(GroupKey::new("new", None), 400, 200);
        assert_eq!(rules.muted_until.len(), 1);
        assert_eq!(rules.muted(200)[0].0, GroupKey::new("new", None));
    }
}

#[cfg(test)]
mod monitor_quiet_tests {
    use super::*;
    #[test]
    fn a_full_screen_app_on_another_monitor_doesnt_quiet_the_cards() {
        for state in [2, 3, 4] {
            assert_eq!(None, state_for_card_monitor(Some(state), true));
            assert_eq!(Some(state), state_for_card_monitor(Some(state), false));
        }
        assert_eq!(
            None,
            quiet_reason(false, Some(0), state_for_card_monitor(Some(2), true), false)
        );
        assert_eq!(
            Some("full screen"),
            quiet_reason(
                false,
                Some(0),
                state_for_card_monitor(Some(2), false),
                false
            )
        );
    }
    #[test]
    fn other_states_and_global_quiet_are_unchanged() {
        assert_eq!(Some(5), state_for_card_monitor(Some(5), true));
        assert_eq!(None, state_for_card_monitor(None, true));
        let state = state_for_card_monitor(Some(2), true);
        assert_eq!(Some("paused"), quiet_reason(true, Some(0), state, false));
        assert_eq!(
            Some("do not disturb"),
            quiet_reason(false, Some(1), state, false)
        );
        assert_eq!(
            Some("screen sharing"),
            quiet_reason(false, Some(0), state, true)
        );
    }
}
