use banners::{
    lease::*,
    notices::{GroupKey, Notice},
    placement::*,
    rules::*,
    settings::*,
};
use std::{collections::BTreeMap, path::PathBuf};
fn key(app: &str, pwa: Option<&str>) -> GroupKey {
    GroupKey {
        app_id: app.into(),
        sub_app: pwa.map(str::to_owned),
    }
}
fn n(app: &str, pwa: Option<&str>) -> Notice {
    Notice::new(1, app, pwa.unwrap_or(app), "t", "", 0, key(app, pwa))
}
fn book() -> RuleBook {
    let mut apps = BTreeMap::new();
    for a in ["handled", "slow"] {
        apps.insert(a.into(), AppRule::default());
    }
    apps.insert(
        "native".into(),
        AppRule {
            mode: AppMode::Native,
            ..Default::default()
        },
    );
    apps.insert(
        format!("{EDGE_AUMID}|Instagram"),
        AppRule {
            launch: Some("https://www.instagram.com/".into()),
            notifier: Some(edge_site("https://www.instagram.com/")),
            ..Default::default()
        },
    );
    RuleBook::new(AppSettings {
        apps,
        ..Default::default()
    })
}
fn temp(name: &str) -> PathBuf {
    let p = std::env::temp_dir().join(format!("banners-{name}-{}", std::process::id()));
    std::fs::create_dir_all(&p).unwrap();
    p
}
#[test]
fn only_handled_apps_get_cards_with_a_uniform_five_second_lifetime() {
    let b = book();
    assert_eq!(
        BannerDecision {
            show: true,
            lifetime: 5000,
            by_sender: false
        },
        b.decide(&n("HANDLED", None), 0)
    );
    assert_eq!(5000, b.decide(&n("slow", None), 0).lifetime);
    assert!(!b.decide(&n("native", None), 0).show);
    assert!(!b.decide(&n("unlisted", None), 0).show);
}
#[test]
fn an_edge_pwa_is_handled_on_its_own_through_its_site_notifier() {
    let b = book();
    assert_eq!(
        5000,
        b.decide(&n(EDGE_AUMID, Some("Instagram")), 0).lifetime
    );
    assert_eq!(
        Some("https://www.instagram.com/"),
        b.rule_for(&key(EDGE_AUMID, Some("Instagram")))
            .unwrap()
            .launch
            .as_deref()
    );
    let mut actual = b.handled_notifiers();
    actual.sort();
    let mut expected = vec![
        "handled".into(),
        "slow".into(),
        edge_site("https://www.instagram.com/"),
    ];
    expected.sort();
    assert_eq!(expected, actual);
    assert!(!b.decide(&n(EDGE_AUMID, Some("Messages")), 0).show);
    assert!(b.rule_for(&key(EDGE_AUMID, Some("Messages"))).is_none());
}
#[test]
fn pwa_rule_falls_back_to_the_app_rule() {
    let b = RuleBook::new(AppSettings {
        apps: BTreeMap::from([(
            EDGE_AUMID.into(),
            AppRule {
                launch: Some("edge".into()),
                ..Default::default()
            },
        )]),
        ..Default::default()
    });
    assert_eq!(5000, b.decide(&n(EDGE_AUMID, Some("Messages")), 0).lifetime);
    assert_eq!(
        Some("edge"),
        b.rule_for(&key(EDGE_AUMID, Some("Messages")))
            .unwrap()
            .launch
            .as_deref()
    );
    assert_eq!(vec![EDGE_AUMID], b.handled_notifiers());
}
#[test]
fn mute_lasts_until_its_end_time() {
    let mut b = book();
    b.mute(key("handled", None), 3600000, 0);
    assert!(!b.decide(&n("handled", None), 59 * 60000).show);
    assert!(b.decide(&n("handled", None), 3600000).show);
}
#[test]
fn handing_back_a_pwa_stops_handling_its_site() {
    let mut b = book();
    for app in [
        (EDGE_AUMID, Some("Instagram")),
        (EDGE_AUMID, Some("Instagram")),
        ("slow", None),
        ("native", None),
    ] {
        b.hand_back(&key(app.0, app.1));
        assert!(!b.decide(&n(app.0, app.1), 0).show);
    }
    assert!(
        !b.handled_notifiers()
            .contains(&edge_site("https://www.instagram.com/"))
    );
}
#[test]
fn muting_one_edge_pwa_leaves_the_others() {
    let mut b = book();
    b.settings.set_app(
        format!("{EDGE_AUMID}|Messages"),
        AppRule {
            notifier: Some("m".into()),
            ..Default::default()
        },
    );
    b.mute(key(EDGE_AUMID, Some("Instagram")), 3600000, 0);
    assert!(!b.decide(&n(EDGE_AUMID, Some("Instagram")), 0).show);
    assert!(b.decide(&n(EDGE_AUMID, Some("Messages")), 0).show);
}
#[test]
fn quiet_reasons_in_priority_order() {
    for (p, f, s, e) in [
        (false, Some(0), Some(5), None),
        (false, None, None, None),
        (true, Some(1), Some(3), Some("paused")),
        (false, Some(1), Some(5), Some("do not disturb")),
        (false, Some(2), Some(5), Some("do not disturb")),
        (false, Some(0), Some(2), Some("full screen")),
        (false, Some(0), Some(3), Some("full screen")),
        (false, Some(0), Some(4), Some("presentation mode")),
    ] {
        assert_eq!(e, quiet_reason(p, f, s, false));
    }
}
#[test]
fn important_apps_pass_do_not_disturb_and_full_screen_but_not_pause_or_sharing() {
    for reason in ["do not disturb", "full screen", "presentation mode"] {
        assert!(!quiet_holds(Some(reason), false, true), "{reason}");
        assert!(quiet_holds(Some(reason), false, false), "{reason}");
    }
    assert!(quiet_holds(Some("paused"), false, true));
    assert!(quiet_holds(Some("screen sharing"), true, true));
    // Do Not Disturb outranks sharing as the shown reason, but sharing still holds everything.
    assert!(quiet_holds(Some("do not disturb"), true, true));
    assert!(!quiet_holds(None, false, false));
}
#[test]
fn settings_key_nests_aumid_backslashes() {
    assert_eq!(
        r"Software\Microsoft\Windows\CurrentVersion\Notifications\Settings\{1AC14E77-02E7-4E5D-B744-2EB1AE5198B7}\WindowsPowerShell\v1.0\powershell.exe",
        notification_settings_key(POWERSHELL_AUMID)
    );
}
#[test]
fn settings_round_trip_with_defaults() {
    let p = temp("settings-defaults").join("settings.json");
    let first = load(&p).unwrap();
    let again = load(&p).unwrap();
    assert_eq!(first.theme, again.theme);
    assert_eq!("smoke", again.theme);
    // A fresh install takes over no app's banners (chosen 2026-11-21).
    assert!(again.apps.is_empty());
    assert!(again.app(POWERSHELL_AUMID).is_none());
    std::fs::remove_dir_all(p.parent().unwrap()).unwrap();
}
#[test]
fn settings_map_retired_style_names_to_smoke() {
    let path = temp("retired-settings").join("settings.json");
    for s in ["sea-glass", "frost", "mid-glass", "mid", "dark"] {
        std::fs::write(&path, format!(r#"{{"theme":"{s}"}}"#)).unwrap();
        assert_eq!("smoke", load(&path).unwrap().theme);
    }
    std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
}
const MON: PixelRect = PixelRect::new(0, 0, 2560, 1600);
const WORK: PixelRect = PixelRect::new(0, 0, 2560, 1552);
#[test]
fn first_card_sits_9px_from_the_right_edge_and_9px_under_the_dock() {
    assert_eq!(
        Some(PixelRect::new(2560 - 9 - 540, 30 + 9, 540, 120)),
        stack(MON, WORK, 1.5, 360., &[80.], &PlacementOptions::default())[0]
    );
}
#[test]
fn cards_stack_downward_and_stop_before_the_taskbar() {
    let r = stack(
        MON,
        WORK,
        1.,
        360.,
        &[100., 1000., 500.],
        &PlacementOptions::default(),
    );
    assert_eq!(39, r[0].unwrap().y);
    assert_eq!(148, r[1].unwrap().y);
    assert_eq!(None, r[2]);
}
#[test]
fn edge_strip_fills_the_gap_to_the_screen_edge_at_card_height() {
    let c = stack(MON, WORK, 1.5, 360., &[80.], &PlacementOptions::default())[0].unwrap();
    assert_eq!(PixelRect::new(2551, c.y, 9, c.height), edge_strip(c, WORK));
}
#[test]
fn group_gap_spans_the_stack_gap_from_the_card_to_the_screen_edge_and_vanishes_while_cards_touch() {
    let r = stack(
        MON,
        WORK,
        1.,
        360.,
        &[100., 80.],
        &PlacementOptions::default(),
    );
    let (f, c) = (r[0].unwrap(), r[1].unwrap());
    assert_eq!(
        Some(PixelRect::new(c.x, f.bottom(), 2560 - c.x, 9)),
        group_gap(f, c, WORK)
    );
    assert_eq!(None, group_gap(f, PixelRect { y: f.bottom(), ..c }, WORK));
    assert_eq!(None, group_gap(f, PixelRect { y: f.y, ..c }, WORK));
}
#[derive(Default)]
struct Store {
    values: Leases,
    writes: usize,
}
impl NativeSettingsStore for Store {
    fn read(&mut self, n: &str) -> Result<NativeState, String> {
        Ok(self
            .values
            .get(n)
            .cloned()
            .unwrap_or_else(NativeState::absent))
    }
    fn write(&mut self, n: &str, s: &NativeState) -> Result<(), String> {
        self.writes += 1;
        self.values.insert(n.into(), s.clone());
        Ok(())
    }
}
#[derive(Default)]
struct Journal {
    saved: Leases,
    saves: usize,
}
impl LeaseJournal for Journal {
    fn load(&mut self) -> Result<Leases, String> {
        Ok(self.saved.clone())
    }
    fn save(&mut self, l: &Leases) -> Result<(), String> {
        self.saved = l.clone();
        self.saves += 1;
        Ok(())
    }
}
#[test]
fn release_restores_exactly_the_prior_values_or_their_absence() {
    let mut s = Store {
        values: BTreeMap::from([
            (
                "mail".into(),
                NativeState {
                    show_banner: Some(1),
                    sound_file: Some(r"C:\ding.wav".into()),
                },
            ),
            (
                "off".into(),
                NativeState {
                    show_banner: Some(0),
                    sound_file: None,
                },
            ),
        ]),
        ..Default::default()
    };
    let original = s.values.clone();
    let mut j = Journal::default();
    let mut l = BannerLease::load(&mut j).unwrap();
    for a in ["ps", "mail", "off"] {
        l.handle(a, &mut s, &mut j).unwrap();
        assert_eq!(NativeState::quiet(), s.read(a).unwrap());
    }
    l.release_all(&mut s, &mut j).unwrap();
    assert_eq!(NativeState::absent(), s.read("ps").unwrap());
    for (a, v) in original {
        assert_eq!(v, s.read(&a).unwrap());
    }
    assert!(l.leases.is_empty());
}
#[test]
fn handling_twice_keeps_the_first_prior_value() {
    let (mut s, mut j) = (Store::default(), Journal::default());
    let mut l = BannerLease::load(&mut j).unwrap();
    l.handle("ps", &mut s, &mut j).unwrap();
    l.handle("ps", &mut s, &mut j).unwrap();
    l.release("ps", &mut s, &mut j).unwrap();
    assert_eq!(NativeState::absent(), s.read("ps").unwrap());
}
#[test]
fn the_journal_is_written_before_the_quiet_values() {
    let (mut s, mut j) = (Store::default(), Journal::default());
    BannerLease::load(&mut j)
        .unwrap()
        .handle("ps", &mut s, &mut j)
        .unwrap();
    assert_eq!(NativeState::absent(), j.saved["ps"]);
    assert_eq!(1, j.saves);
}
#[test]
fn after_a_crash_the_journal_restores_the_original_not_our_quiet_values() {
    let (mut s, mut j) = (Store::default(), Journal::default());
    let prior = NativeState {
        show_banner: Some(1),
        sound_file: None,
    };
    s.values.insert("mail".into(), prior.clone());
    BannerLease::load(&mut j)
        .unwrap()
        .handle("mail", &mut s, &mut j)
        .unwrap();
    let mut next = BannerLease::load(&mut j).unwrap();
    next.reconcile(&["mail".into()], &mut s, &mut j).unwrap();
    next.release_all(&mut s, &mut j).unwrap();
    assert_eq!(prior, s.read("mail").unwrap());
    assert!(j.saved.is_empty());
}
#[test]
fn reconcile_releases_journaled_apps_that_are_no_longer_handled() {
    let (mut s, mut j) = (Store::default(), Journal::default());
    let prior = NativeState {
        show_banner: Some(1),
        sound_file: None,
    };
    s.values.insert("mail".into(), prior.clone());
    BannerLease::load(&mut j)
        .unwrap()
        .handle("mail", &mut s, &mut j)
        .unwrap();
    BannerLease::load(&mut j)
        .unwrap()
        .reconcile(&["ps".into()], &mut s, &mut j)
        .unwrap();
    assert_eq!(prior, s.read("mail").unwrap());
    assert_eq!(NativeState::quiet(), s.read("ps").unwrap());
    assert_eq!(vec!["ps"], j.saved.keys().collect::<Vec<_>>());
}
/// A store whose writes for one notifier are denied a set number of times, the way Windows
/// sometimes denies a settings key for a moment.
struct Denying {
    inner: Store,
    notifier: &'static str,
    denials: usize,
}
impl NativeSettingsStore for Denying {
    fn read(&mut self, n: &str) -> Result<NativeState, String> {
        self.inner.read(n)
    }
    fn write(&mut self, n: &str, s: &NativeState) -> Result<(), String> {
        if n == self.notifier && self.denials > 0 {
            self.denials -= 1;
            return Err("Access is denied. (0x80070005)".into());
        }
        self.inner.write(n, s)
    }
}
#[test]
fn a_denied_write_fails_the_reconcile_and_the_retry_silences_the_app() {
    let mut s = Denying {
        inner: Store::default(),
        notifier: "vesktop",
        denials: 1,
    };
    let mut j = Journal::default();
    let mut l = BannerLease::load(&mut j).unwrap();
    let handled = vec!["mail".to_string(), "vesktop".to_string()];
    let error = l.reconcile(&handled, &mut s, &mut j).unwrap_err();
    assert!(error.starts_with("vesktop:"), "{error}");
    assert_eq!(NativeState::quiet(), s.read("mail").unwrap());
    assert_ne!(NativeState::quiet(), s.read("vesktop").unwrap());
    l.reconcile(&handled, &mut s, &mut j).unwrap();
    for n in &handled {
        assert_eq!(NativeState::quiet(), s.read(n).unwrap(), "{n}");
    }
    l.release_all(&mut s, &mut j).unwrap();
    assert_eq!(NativeState::absent(), s.read("vesktop").unwrap());
}
#[test]
fn retries_wait_longer_after_each_failure_up_to_the_cap() {
    let first = Retry::after_failure(None, 1_000);
    assert_eq!(1_000 + RETRY_FIRST_MS, first.at);
    let second = Retry::after_failure(Some(first), 5_000);
    assert_eq!(5_000 + 2 * RETRY_FIRST_MS, second.at);
    let mut r = second;
    for _ in 0..20 {
        r = Retry::after_failure(Some(r), 0);
    }
    assert_eq!(RETRY_MAX_MS, r.delay_ms);
}
#[test]
fn releasing_an_app_never_handled_writes_nothing() {
    let (mut s, mut j) = (Store::default(), Journal::default());
    let prior = NativeState {
        show_banner: Some(0),
        sound_file: None,
    };
    s.values.insert("mail".into(), prior.clone());
    BannerLease::load(&mut j)
        .unwrap()
        .release("mail", &mut s, &mut j)
        .unwrap();
    assert_eq!(0, s.writes);
    assert_eq!(prior, s.read("mail").unwrap());
}
#[test]
fn the_idle_limit_applies_with_or_without_a_sensor() {
    assert!(!is_away(59., None, false));
    assert!(is_away(60., None, false));
    assert!(is_away(60., Some(true), false));
}
#[test]
fn an_empty_room_counts_only_after_a_short_idle() {
    assert!(!is_away(14., Some(false), false));
    assert!(is_away(15., Some(false), false));
    assert!(!is_away(30., Some(true), false));
}
#[test]
fn only_input_ends_away() {
    assert!(is_away(30., Some(true), true));
    assert!(!is_away(0., Some(true), true));
}

#[test]
fn animated_card_geometry_shares_visible_targets_and_client_uia_bounds() {
    let work = PixelRect::new(0, 0, 420, 800);
    let g = card_geometry(
        PixelRect::new(100, 200, 300, 100),
        80,
        Some(PixelRect::new(100, 180, 300, 40)),
        Some(PixelRect::new(100, 180, 300, 30)),
        work,
        1.,
        16.,
    );
    assert_eq!(
        g.clip,
        CardClip {
            width: 300,
            top: 20,
            height: 80,
            radius: 16
        }
    );
    assert_eq!(g.visible, Some(PixelRect::new(100, 220, 300, 60)));
    assert_eq!(g.expand_zone, Some(PixelRect::new(0, 68, 300, 12)));
    assert_eq!(g.strip, Some(PixelRect::new(400, 220, 20, 60)));
    assert_eq!(g.gap, Some(PixelRect::new(100, 210, 320, 10)));
    assert_eq!(g.chip, PixelRect::new(382, 194, 24, 24));
    let hidden = card_geometry(
        g.window,
        10,
        Some(PixelRect::new(100, 180, 300, 40)),
        None,
        work,
        1.,
        16.,
    );
    assert!(hidden.visible.is_none());
    assert!(hidden.expand_zone.is_none());
    assert!(hidden.strip.is_none());
    assert!(hidden.gap.is_none());
}

#[test]
fn scaled_expand_and_sheet_targets_match_their_visible_pixels() {
    for scale in [1., 1.25, 1.5, 2.] {
        let g = card_geometry(
            PixelRect::new(100, 200, 300, 100),
            80,
            None,
            None,
            PixelRect::new(0, 0, 420, 800),
            scale,
            16.,
        );
        let visible = g.visible.unwrap();
        let screen_zone = expand_zone(visible, scale);
        let client_zone = g.expand_zone.unwrap();
        assert_eq!(screen_zone.y, g.window.y + client_zone.y);
        assert_eq!(screen_zone.bottom(), visible.bottom());
        assert_eq!(screen_zone.height, client_zone.height);
        let sheet = sheet_geometry(PixelRect::new(100, 200, 300, 80), scale, 0, 0.).unwrap();
        assert_eq!(sheet.visible.y, visible.bottom());
        assert_eq!(sheet.visible.bottom(), sheet.window.bottom());
        assert_eq!(sheet.visible.x, sheet.window.x);
        assert_eq!(sheet.visible.width, sheet.window.width);
        assert!(sheet_geometry(visible, scale, 0, -100.).is_none());
    }
    let sheet = sheet_geometry(PixelRect::new(100, 200, 300, 80), 1., 0, 0.).unwrap();
    assert_eq!(sheet.window, PixelRect::new(112, 252, 276, 40));
    assert_eq!(sheet.visible, PixelRect::new(112, 280, 276, 12));
}
