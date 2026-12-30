use banners::{
    notices::{GroupKey, Notice},
    rules::*,
    settings::*,
};
use std::collections::BTreeMap;
fn n(id: u32, app: &str) -> Notice {
    Notice::new(id, app, app, "message", "", 0, GroupKey::new(app, None))
}
fn empty() -> AppSettings {
    AppSettings {
        apps: BTreeMap::new(),
        ..Default::default()
    }
}
#[test]
fn settings_reload_preserves_a_runtime_mute() {
    let settings = AppSettings {
        apps: BTreeMap::from([("app".into(), AppRule::default())]),
        ..Default::default()
    };
    let mut r = RuleBook::new(settings.clone());
    r.mute(GroupKey::new("app", None), 3600000, 0);
    r.update_settings(AppSettings {
        theme: "smoke".into(),
        ..settings
    });
    assert!(!r.decide(&n(1, "app"), 60000).show);
    assert!(r.decide(&n(2, "app"), 3600000).show);
}
#[test]
fn expired_discovery_releases_its_auto_handled_notifier() {
    let mut r = RuleBook::new(AppSettings {
        all_apps: true,
        ..empty()
    });
    r.seen.observe(&n(1, "app"), 0, true, None);
    assert!(r.handled_notifiers().contains(&"app".into()));
    r.seen.observe(&n(2, "other"), 8 * 86400000, false, None);
    assert!(!r.handled_notifiers().contains(&"app".into()));
}
#[test]
fn all_apps_defaults_off_and_first_toast_stays_native_before_enrollment() {
    let settings = empty();
    let mut r = RuleBook::new(settings.clone());
    r.seen.observe(&n(1, "app"), 0, false, None);
    assert!(!r.decide(&n(1, "app"), 0).show);
    r.update_settings(AppSettings {
        all_apps: true,
        ..settings
    });
    assert!(!r.decide(&n(2, "app"), 0).show);
    r.seen.observe(&n(2, "app"), 0, true, None);
    assert!(r.decide(&n(3, "app"), 0).show);
    assert!(r.handled_notifiers().contains(&"app".into()));
    let restarted = RuleBook::with_seen(
        r.settings.clone(),
        SeenApps::new(r.seen.entries.into_values()),
    );
    assert!(restarted.decide(&n(4, "app"), 0).show);
}
#[test]
fn explicit_native_rule_wins_over_all_apps_and_handback_survives_a_new_rulebook() {
    let mut r = RuleBook::new(AppSettings {
        all_apps: true,
        ..empty()
    });
    r.seen.observe(&n(1, "app"), 0, true, None);
    r.hand_back(&GroupKey::new("app", None));
    assert!(
        !RuleBook::with_seen(r.settings.clone(), r.seen.clone())
            .decide(&n(2, "app"), 0)
            .show
    );
    assert!(!r.handled_notifiers().contains(&"app".into()));
}
#[test]
fn unknown_pwa_requires_a_site_notifier_and_never_silences_all_edge() {
    let mut notice = n(1, "app");
    notice.app_id = EDGE_AUMID.into();
    notice.group_key = GroupKey::new(EDGE_AUMID, Some("New PWA".into()));
    let mut r = RuleBook::new(AppSettings {
        all_apps: true,
        ..empty()
    });
    r.seen.observe(&notice, 0, true, None);
    assert!(!r.decide(&notice, 0).show);
    assert!(r.handled_notifiers().is_empty());
    r.seen
        .observe(&notice, 0, true, Some("edge!https://site/".into()));
    assert!(r.decide(&notice, 0).show);
    assert_eq!(vec!["edge!https://site/"], r.handled_notifiers());
}
#[test]
fn seen_apps_keep_latest_name_and_expire_after_seven_days() {
    let mut s = SeenApps::default();
    s.observe(&n(1, "app"), 0, true, None);
    let mut renamed = n(2, "app");
    renamed.app_name = "Renamed".into();
    s.observe(&renamed, 86400000, false, None);
    let recent = s.recent(8 * 86400000);
    assert_eq!(1, recent.len());
    assert_eq!("Renamed", recent[0].name);
    assert!(s.is_enrolled(&GroupKey::new("app", None)));
    s.prune(8 * 86400000 + 1);
    assert!(s.entries.is_empty());
}
#[test]
fn disabling_all_apps_can_reset_discovery_without_losing_the_app_list() {
    let mut s = SeenApps::default();
    s.observe(&n(1, "app"), 0, true, None);
    s.reset_enrollment();
    assert_eq!(1, s.recent(0).len());
    assert!(!s.is_enrolled(&GroupKey::new("app", None)));
}
#[test]
fn screen_share_reason_respects_pause_and_focus_priority() {
    assert_eq!(
        Some("screen sharing"),
        quiet_reason(false, Some(0), Some(5), true)
    );
    assert_eq!(Some("paused"), quiet_reason(true, Some(0), Some(5), true));
    assert_eq!(
        Some("do not disturb"),
        quiet_reason(false, Some(1), Some(5), true)
    );
    assert_eq!(None, quiet_reason(false, Some(0), Some(5), false));
}
#[test]
fn settings_reject_bad_reload_and_handback_round_trips() {
    let p = std::env::temp_dir()
        .join(format!("banners-refinement-{}", std::process::id()))
        .join("settings.json");
    let mut r = RuleBook::new(AppSettings::default());
    r.hand_back(&GroupKey::new(POWERSHELL_AUMID, None));
    save(&p, &r.settings).unwrap();
    assert_eq!(
        AppMode::Native,
        load(&p).unwrap().app(POWERSHELL_AUMID).unwrap().mode
    );
    for content in [r#"{"maxCards":0}"#, r#"{"apps":null}"#] {
        std::fs::write(&p, content).unwrap();
        assert!(load(&p).is_err());
    }
    std::fs::remove_dir_all(p.parent().unwrap()).unwrap();
}

#[test]
fn discovery_only_requests_immediate_save_for_metadata_changes() {
    let mut seen = SeenApps::default();
    let mut notice = n(1, "app");
    assert!(seen.observe(&notice, 0, false, None));
    assert!(!seen.observe(&notice, 60_000, false, None));
    notice.app_name = "Renamed app".into();
    assert!(seen.observe(&notice, 60_001, false, None));
    assert!(seen.observe(&notice, 60_002, true, None));
    assert!(!seen.observe(&notice, 60_003, true, None));
}
