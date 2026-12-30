use banners::{
    lease::*,
    notices::{GroupKey, Notice},
    rules::*,
    settings,
    themes::*,
};
use std::fs;
struct Store {
    value: NativeState,
    writes: usize,
}
impl Default for Store {
    fn default() -> Self {
        Self {
            value: NativeState {
                show_banner: Some(1),
                sound_file: Some("custom.wav".into()),
            },
            writes: 0,
        }
    }
}
impl NativeSettingsStore for Store {
    fn read(&mut self, _: &str) -> Result<NativeState, String> {
        Ok(self.value.clone())
    }
    fn write(&mut self, _: &str, v: &NativeState) -> Result<(), String> {
        self.value = v.clone();
        self.writes += 1;
        Ok(())
    }
}
#[derive(Default)]
struct Journal {
    fail: bool,
    saved: Leases,
}
impl LeaseJournal for Journal {
    fn load(&mut self) -> Result<Leases, String> {
        Ok(self.saved.clone())
    }
    fn save(&mut self, l: &Leases) -> Result<(), String> {
        if self.fail {
            return Err("Disk unavailable".into());
        }
        self.saved = l.clone();
        Ok(())
    }
}
#[test]
fn failed_acquisition_cannot_bypass_journaling_on_retry() {
    let mut s = Store::default();
    let original = s.value.clone();
    let mut j = Journal {
        fail: true,
        ..Default::default()
    };
    let mut l = BannerLease::load(&mut j).unwrap();
    assert!(l.handle("app", &mut s, &mut j).is_err());
    assert!(l.handle("app", &mut s, &mut j).is_err());
    assert!(l.leases.is_empty());
    assert_eq!(0, s.writes);
    j.fail = false;
    l.handle("app", &mut s, &mut j).unwrap();
    assert_eq!(original, j.saved["app"]);
    BannerLease::load(&mut j)
        .unwrap()
        .release_all(&mut s, &mut j)
        .unwrap();
    assert_eq!(original, s.value);
}
#[test]
fn failed_release_save_retains_recovery_information_for_retry() {
    let mut s = Store::default();
    let original = s.value.clone();
    let mut j = Journal::default();
    let mut l = BannerLease::load(&mut j).unwrap();
    l.handle("app", &mut s, &mut j).unwrap();
    j.fail = true;
    assert!(l.release("app", &mut s, &mut j).is_err());
    assert_eq!(original, l.leases["app"]);
    assert_eq!(original, s.value);
    j.fail = false;
    l.release_all(&mut s, &mut j).unwrap();
    assert!(l.leases.is_empty());
    assert!(j.saved.is_empty());
}
#[test]
fn a_setting_the_user_changes_while_banners_holds_it_is_what_comes_back() {
    let mut s = Store {
        value: NativeState {
            show_banner: Some(0),
            sound_file: Some("own.wav".into()),
        },
        ..Default::default()
    };
    let mut j = Journal::default();
    let mut l = BannerLease::load(&mut j).unwrap();
    l.handle("app", &mut s, &mut j).unwrap();
    // The user turns banners on in Settings; the sound still reads as Banners left it.
    s.value.show_banner = Some(1);
    let wanted = NativeState {
        show_banner: Some(1),
        sound_file: Some("own.wav".into()),
    };
    // Silencing again keeps the choice for later.
    l.handle("app", &mut s, &mut j).unwrap();
    assert_eq!(s.value, NativeState::quiet());
    assert_eq!(j.saved["app"], wanted);
    l.release("app", &mut s, &mut j).unwrap();
    assert_eq!(s.value, wanted);
    // And a change right before Banners lets go stays.
    l.handle("app", &mut s, &mut j).unwrap();
    s.value.sound_file = None;
    l.release("app", &mut s, &mut j).unwrap();
    assert_eq!(s.value.show_banner, Some(1));
    assert_eq!(s.value.sound_file, None);
}
#[test]
fn the_journal_alone_restores_every_app_after_the_running_copy_is_gone() {
    let mut s = Store::default();
    let original = s.value.clone();
    let mut j = Journal::default();
    BannerLease::load(&mut j)
        .unwrap()
        .handle("app", &mut s, &mut j)
        .unwrap();
    assert_eq!(NativeState::quiet(), s.value);
    BannerLease::restore(&mut s, &mut j).unwrap();
    assert_eq!(original, s.value);
    assert!(j.saved.is_empty());
    // Again with nothing left to restore: no write.
    let writes = s.writes;
    BannerLease::restore(&mut s, &mut j).unwrap();
    assert_eq!(writes, s.writes);
}
#[test]
fn banners_handles_an_app_only_once_one_is_chosen() {
    let mut settings = settings::AppSettings::default();
    assert!(!settings.handles_an_app());
    let native = AppRule {
        mode: AppMode::Native,
        ..Default::default()
    };
    settings.set_app("a".into(), native);
    assert!(!settings.handles_an_app());
    let handled = AppRule {
        mode: AppMode::Handled,
        ..Default::default()
    };
    settings.set_app("a".into(), handled);
    assert!(settings.handles_an_app());
    settings.apps.clear();
    settings.all_apps = true;
    assert!(settings.handles_an_app());
}
#[test]
fn unreadable_journal_blocks_acquisition_and_preserves_file() {
    let dir = std::env::temp_dir().join(format!("banners-recovery-{}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    let path = dir.join("leases.json");
    for content in ["{", "null", r#"{"app":null}"#] {
        fs::write(&path, content).unwrap();
        let s = Store::default();
        assert!(BannerLease::load(&mut JsonLeaseJournal::new(&path)).is_err());
        assert_eq!(content, fs::read_to_string(&path).unwrap());
        assert_eq!(0, s.writes);
    }
    fs::remove_dir_all(dir).unwrap();
}
#[test]
fn unrepresentable_timing_is_rejected_before_configuration_changes() {
    for key in ["burstSeconds", "resumeDelaySeconds", "staleMinutes"] {
        assert!(settings::parse(&format!(r#"{{"{key}":1e300}}"#)).is_err());
    }
}
#[test]
fn legacy_lifetime_fields_are_ignored_instead_of_rejecting_settings() {
    let s =
        settings::parse(r#"{"defaultSeconds":0,"apps":{"app":{"seconds":-1,"persistent":true}}}"#)
            .unwrap();
    assert_eq!(
        5000,
        RuleBook::new(s)
            .decide(
                &Notice::new(1, "app", "App", "Title", "", 0, GroupKey::new("app", None)),
                0
            )
            .lifetime
    );
}
#[test]
fn theme_inheritance_merges_mixed_case_objects_and_fields() {
    let dir = std::env::temp_dir().join(format!("banners-mixed-case-{}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    fs::write(
        dir.join("parent.json"),
        r#"{"fonts":{"title":{"size":19,"weight":700}}}"#,
    )
    .unwrap();
    fs::write(
        dir.join("child.json"),
        r#"{"EXTENDS":"parent","Fonts":{"Title":{"SIZE":21}}}"#,
    )
    .unwrap();
    let t = ThemeStore::new(vec![dir.clone()]).load("child").unwrap();
    assert_eq!(21., t.fonts.title.size);
    assert_eq!(700, t.fonts.title.weight);
    fs::remove_dir_all(dir).unwrap();
}
#[test]
fn theme_radius_follows_corner_style_for_rim_and_clip() {
    for (corner, radius) in [
        (CornerStyle::Round, 8.),
        (CornerStyle::Small, 4.),
        (CornerStyle::Square, 0.),
    ] {
        let spec = ThemeSpec {
            corner,
            ..Default::default()
        };
        let t = resolve("t", &spec, &AccentPalette::default()).unwrap();
        assert_eq!(radius, t.corner_radius);
        assert_eq!(t.corner_radius, t.rim.unwrap().radius);
    }
}
#[test]
fn existing_seen_app_timestamp_and_dictionary_identity_survive_migration() {
    let original = r#"[{"Key":"APP|Messages","Name":"Messages","LastSeen":"2026-11-10T23:01:02.1234567-08:00","AutoHandled":true,"Notifier":"Edge!https://Site/"}]"#;
    let a: Vec<SeenApp> = serde_json::from_str(original).unwrap();
    let round: Vec<SeenApp> = serde_json::from_str(&serde_json::to_string(&a).unwrap()).unwrap();
    assert_eq!(a, round);
    assert_eq!(1794380462123, a[0].last_seen);
    let s = settings::parse(r#"{"Apps":{"APP|Messages":{"MODE":"HANDLED"}}}"#).unwrap();
    assert_eq!(Some(&AppRule::default()), s.apps.get("APP|Messages"));
    let mut seen = SeenApps::new(a);
    assert!(seen.fold_edge_senders().is_empty());
}

#[test]
fn failed_baseline_read_never_journals_or_suppresses() {
    struct UnreadableStore;
    impl NativeSettingsStore for UnreadableStore {
        fn read(&mut self, _: &str) -> Result<NativeState, String> {
            Err("Access denied or invalid registry value".into())
        }
        fn write(&mut self, _: &str, _: &NativeState) -> Result<(), String> {
            panic!("a failed baseline read must never write native settings");
        }
    }
    let mut journal = Journal::default();
    let mut lease = BannerLease::load(&mut journal).unwrap();
    assert!(
        lease
            .handle("app", &mut UnreadableStore, &mut journal)
            .is_err()
    );
    assert!(lease.leases.is_empty());
    assert!(journal.saved.is_empty());
}

#[test]
fn release_all_restores_later_notifiers_and_retains_only_failed_leases() {
    struct RestoreStore {
        values: Leases,
        attempted: Vec<String>,
    }
    impl NativeSettingsStore for RestoreStore {
        fn read(&mut self, n: &str) -> Result<NativeState, String> {
            Ok(self.values[n].clone())
        }
        fn write(&mut self, n: &str, state: &NativeState) -> Result<(), String> {
            self.attempted.push(n.into());
            if n == "b" {
                return Err("Access denied".into());
            }
            self.values.insert(n.into(), state.clone());
            Ok(())
        }
    }
    let originals = Leases::from([
        ("a".into(), NativeState::absent()),
        (
            "b".into(),
            NativeState {
                show_banner: Some(1),
                sound_file: Some("b.wav".into()),
            },
        ),
        (
            "c".into(),
            NativeState {
                show_banner: Some(1),
                sound_file: Some("c.wav".into()),
            },
        ),
    ]);
    let mut journal = Journal {
        saved: originals.clone(),
        ..Default::default()
    };
    let mut lease = BannerLease::load(&mut journal).unwrap();
    let mut store = RestoreStore {
        values: originals
            .keys()
            .map(|k| (k.clone(), NativeState::quiet()))
            .collect(),
        attempted: vec![],
    };
    let error = lease.release_all(&mut store, &mut journal).unwrap_err();
    assert!(error.contains("b: Access denied"));
    assert_eq!(store.attempted, ["a", "b", "c"]);
    assert_eq!(store.values["a"], originals["a"]);
    assert_eq!(store.values["b"], NativeState::quiet());
    assert_eq!(store.values["c"], originals["c"]);
    assert_eq!(
        lease.leases,
        Leases::from([("b".into(), originals["b"].clone())])
    );
    assert_eq!(journal.saved, lease.leases);
}

#[test]
fn reconcile_attempts_all_releases_and_acquisitions_after_errors() {
    struct PartialStore {
        attempted: Vec<String>,
    }
    impl NativeSettingsStore for PartialStore {
        fn read(&mut self, n: &str) -> Result<NativeState, String> {
            self.attempted.push(format!("read {n}"));
            if n == "new-bad" {
                Err("read denied".into())
            } else {
                Ok(NativeState::quiet())
            }
        }
        fn write(&mut self, n: &str, _: &NativeState) -> Result<(), String> {
            self.attempted.push(format!("write {n}"));
            if n == "old-bad" {
                Err("write denied".into())
            } else {
                Ok(())
            }
        }
    }
    let mut journal = Journal {
        saved: Leases::from([
            ("old-bad".into(), NativeState::absent()),
            ("old-good".into(), NativeState::absent()),
            ("kept".into(), NativeState::absent()),
        ]),
        ..Default::default()
    };
    let mut lease = BannerLease::load(&mut journal).unwrap();
    let mut store = PartialStore { attempted: vec![] };
    let error = lease
        .reconcile(
            &["kept".into(), "new-bad".into(), "new-good".into()],
            &mut store,
            &mut journal,
        )
        .unwrap_err();
    assert!(error.contains("old-bad: write denied"));
    assert!(error.contains("new-bad: read denied"));
    assert!(store.attempted.contains(&"write old-good".into()));
    assert!(store.attempted.contains(&"read new-good".into()));
    assert!(store.attempted.contains(&"read kept".into()));
    assert_eq!(lease.leases["kept"], NativeState::absent());
    assert_eq!(lease.leases["new-good"], NativeState::quiet());
    assert!(!lease.leases.contains_key("old-good"));
    assert!(!lease.leases.contains_key("new-bad"));
    assert_eq!(lease.leases, journal.saved);
}

#[test]
fn failed_settings_save_preserves_the_saved_configuration() {
    let dir = std::env::temp_dir().join(format!("banners-save-failure-{}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    let path = dir.join("settings.json");
    let original = settings::AppSettings::default();
    settings::save(&path, &original).unwrap();
    fs::create_dir(path.with_extension("json.tmp")).unwrap();
    let changed = settings::AppSettings {
        paused: true,
        ..original.clone()
    };
    assert!(settings::save(&path, &changed).is_err());
    assert_eq!(settings::load(&path).unwrap(), original);
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn seen_timestamps_reject_invalid_calendar_dates_and_separators() {
    for timestamp in [
        "2026-02-31T01:02:03Z",
        "2026-02-29T01:02:03Z",
        "1900-02-29T01:02:03Z",
        "2026-04-31T01:02:03Z",
        "2026/11/11T01:02:03Z",
        "2026-11-11 01:02:03Z",
        "2026-11-11T01-02:03Z",
        "2026-11-11T-1:02:03Z",
        "2026-11-11T01:02:03+01x00",
        "2026-11-11T01:02:03+-1:00",
        "2026-11-11T01:02:03+00:-1",
    ] {
        let json = format!(r#"{{"Key":"app","Name":"App","LastSeen":"{timestamp}"}}"#);
        assert!(
            serde_json::from_str::<SeenApp>(&json).is_err(),
            "{timestamp}"
        );
    }
    for timestamp in ["2024-02-29T01:02:03Z", "2000-02-29T01:02:03.1234567-08:00"] {
        let json = format!(r#"{{"Key":"app","Name":"App","LastSeen":"{timestamp}"}}"#);
        assert!(
            serde_json::from_str::<SeenApp>(&json).is_ok(),
            "{timestamp}"
        );
    }
}

#[test]
fn journal_replacement_preserves_stale_temps_and_cleans_failed_writes() {
    let dir = std::env::temp_dir().join(format!("banners-durable-journal-{}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    let path = dir.join("leases.json");
    let stale = path.with_extension("json.tmp");
    fs::write(&stale, "another writer").unwrap();
    let mut journal = JsonLeaseJournal::new(&path);
    let leases = Leases::from([("app".into(), NativeState::absent())]);
    journal.save(&leases).unwrap();
    assert_eq!(journal.load().unwrap(), leases);
    assert_eq!(fs::read_to_string(&stale).unwrap(), "another writer");
    journal.save(&Leases::new()).unwrap();
    assert!(journal.load().unwrap().is_empty());
    fs::remove_file(&path).unwrap();
    fs::create_dir(&path).unwrap();
    assert!(journal.save(&leases).is_err());
    assert!(path.is_dir());
    assert_eq!(fs::read_dir(&dir).unwrap().count(), 2);
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn invalid_settings_survive_every_save_until_corrected() {
    let dir = std::env::temp_dir().join(format!("banners-invalid-settings-{}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    let path = dir.join("settings.json");
    let settings = settings::AppSettings::default();
    for original in ["{", "null", r#"{"maxCards":0}"#] {
        fs::write(&path, original).unwrap();
        assert!(settings::load(&path).is_err());
        assert!(settings::save(&path, &settings).is_err());
        assert!(settings::save(&path, &settings).is_err());
        assert_eq!(fs::read_to_string(&path).unwrap(), original);
    }
    fs::write(&path, "{}").unwrap();
    settings::save(&path, &settings).unwrap();
    assert_eq!(settings::load(&path).unwrap(), settings);
    fs::remove_file(&path).unwrap();
    settings::save(&path, &settings).unwrap();
    assert_eq!(settings::load(&path).unwrap(), settings);
    fs::remove_dir_all(dir).unwrap();
}
