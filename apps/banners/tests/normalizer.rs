use banners::{
    notices::*,
    rules::{AppMode, AppRule, SeenApp, SeenApps},
    settings::{AppSettings, edge_site},
};
use std::collections::BTreeMap;
#[test]
fn group_key_parsing_splits_only_the_first_delimiter() {
    for (value, app_id, sub_app) in [
        ("app!Id", "app!Id", None),
        ("app!Id|Google Messages", "app!Id", Some("Google Messages")),
        ("app!Id|Google|Messages", "app!Id", Some("Google|Messages")),
    ] {
        let key = GroupKey::parse(value);
        assert_eq!(GroupKey::new(app_id, sub_app.map(Into::into)), key);
        assert_eq!(value, key.to_string());
    }
}
#[test]
fn plain_app_uses_display_name_and_first_line_as_title() {
    let n = normalize(
        1,
        "app!Id",
        Some("Mail"),
        &["Subject", "Line 1", " ", "Line 2"],
        0,
    );
    assert_eq!(
        ("Mail", "Subject", "Line 1\nLine 2"),
        (n.app_name.as_str(), n.title.as_str(), n.body.as_str())
    );
    assert_eq!(GroupKey::new("app!Id", None), n.group_key);
}
// Edge toasts as the listener reads them (wpndatabase.db payloads and banners.log, 2026-11-23): Edge's AUMID with
// the page's own text, and the site's notifier from the toast store.
fn edge(texts: &[&str], site_url: &str) -> Notice {
    with_site(
        normalize(7, EDGE_AUMID, Some("Microsoft Edge"), texts, 0),
        &edge_site(site_url),
    )
}
const MESSAGES_URL: &str = "https://messages.google.com/web/?pwa=1";
const INSTAGRAM_URL: &str = "https://www.instagram.com/?utm_source=pwa_homescreen&__pwa=1";
const ZOHO_URL: &str = "https://mail.zoho.com/";
fn text(n: &Notice) -> (&str, &str, &str) {
    (n.app_name.as_str(), n.title.as_str(), n.body.as_str())
}
#[test]
fn edge_toast_takes_its_site_from_the_notifier_not_the_first_line() {
    // Ported from Edge_pwa_takes_its_name_from_the_first_line_and_groups_separately, whose premise (the first line
    // names the web app) was the bug: for chat and mail sites the first line is the sender.
    let n = edge(&["Instagram", "Sent a reel"], INSTAGRAM_URL);
    assert_eq!(("Instagram", "Sent a reel", ""), text(&n));
    assert_eq!(
        GroupKey::new(EDGE_AUMID, Some("Instagram".into())),
        n.group_key
    );
    let mail = edge(&["Cole, Jane", "Re: lab report", "mail.zoho.com"], ZOHO_URL);
    assert_eq!(
        ("mail.zoho.com", "Cole, Jane", "Re: lab report"),
        text(&mail)
    );
    assert_eq!(Some("mail.zoho.com"), mail.group_key.sub_app.as_deref());
}
#[test]
fn sender_first_line_is_rekeyed_under_the_site_pwa_and_kept_as_title() {
    let n = edge(&["Mom", "Call me when you land"], MESSAGES_URL);
    assert_eq!(("Messages", "Mom", "Call me when you land"), text(&n));
    assert_eq!(
        GroupKey::new(EDGE_AUMID, Some("Messages".into())),
        n.group_key
    );
    assert_eq!(7, n.id);
}
#[test]
fn every_sender_on_one_site_shares_its_group_and_still_names_the_sender() {
    let jodi = with_sender(edge(&["Jodi • 3 new", "on my way"], MESSAGES_URL));
    let number = with_sender(edge(&["(415) 555-0100", "hi"], MESSAGES_URL));
    assert_eq!(jodi.group_key, number.group_key);
    assert_eq!(Some("Jodi"), jodi.sender.as_deref());
    assert_eq!(Some("(415) 555-0100"), number.sender.as_deref());
}
#[test]
fn longer_toast_keeps_every_line_in_order() {
    let n = edge(&["Celia", "line one", "line two"], MESSAGES_URL);
    assert_eq!(
        ("Celia", "line one\nline two"),
        (n.title.as_str(), n.body.as_str())
    );
}
#[test]
fn a_first_line_that_only_names_the_site_is_dropped() {
    // Ported from Toast_already_named_for_its_pwa_is_unchanged: the card text is the same as before, now reached
    // from the notifier.
    let n = edge(&["instagram", "Isn't it gonna rain?"], INSTAGRAM_URL);
    assert_eq!(("Instagram", "Isn't it gonna rain?", ""), text(&n));
}
#[test]
fn edge_toasts_without_a_site_keep_edge() {
    let own = with_site(
        normalize(
            7,
            EDGE_AUMID,
            Some("Microsoft Edge"),
            &["Download", "a.zip"],
            0,
        ),
        EDGE_AUMID,
    );
    assert_eq!(("Microsoft Edge", "Download", "a.zip"), text(&own));
    assert_eq!(GroupKey::new(EDGE_AUMID, None), own.group_key);
    let plain = with_site(
        normalize(7, "app!Id", Some("Mail"), &["Subject"], 0),
        "app!Id",
    );
    assert_eq!(GroupKey::new("app!Id", None), plain.group_key);
}
#[test]
fn site_names_come_from_the_notifier() {
    // Replaces Site_map_has_only_pwa_rules_with_a_notifier: a site's name no longer comes from a rule's key, which
    // let a rule set on a sender name the whole site.
    for (url, name) in [
        (MESSAGES_URL, Some("Messages")),
        (INSTAGRAM_URL, Some("Instagram")),
        ("https://www.Instagram.com/", Some("Instagram")),
        (ZOHO_URL, Some("mail.zoho.com")),
        ("https://www.example.org:8443/app", Some("example.org")),
        ("App", None),
    ] {
        assert_eq!(name.map(String::from), site_name(&edge_site(url)), "{url}");
    }
    assert_eq!(None, site_name("dev.vencord.vesktop"));
    assert_eq!(None, site_name(EDGE_AUMID));
}
fn seen(key: &str, name: &str, last_seen: i64, auto: bool, notifier: Option<&str>) -> SeenApp {
    SeenApp {
        key: key.into(),
        name: name.into(),
        last_seen,
        auto_handled: auto,
        notifier: notifier.map(Into::into),
    }
}
#[test]
fn saved_edge_senders_fold_into_their_site_and_others_are_kept() {
    // Ported from Senders_on_a_configured_pwa_site_are_forgotten_and_others_kept, widened to every site: the
    // kinds of entries a real seen-apps.json held on 2026-11-23, with made-up names.
    let messages = edge_site(MESSAGES_URL);
    let zoho = edge_site(ZOHO_URL);
    let mut apps = SeenApps::new([
        seen(&format!("{EDGE_AUMID}|Dad"), "Dad", 1, false, None),
        seen(
            &format!("{EDGE_AUMID}|Jodi • 3 new"),
            "Jodi • 3 new",
            2,
            false,
            None,
        ),
        seen(
            &format!("{EDGE_AUMID}|Messages"),
            "Messages",
            3,
            false,
            Some(messages.as_str()),
        ),
        seen(
            &format!("{EDGE_AUMID}|Cole, Jane"),
            "Cole, Jane",
            4,
            true,
            Some(zoho.as_str()),
        ),
        seen(
            &format!("{EDGE_AUMID}|noreply-dmarc-support@example.com"),
            "noreply-dmarc-support@example.com",
            5,
            true,
            Some(zoho.as_str()),
        ),
        seen(
            "Windows.SystemToast.BackgroundAccess",
            "Power & Battery",
            6,
            true,
            None,
        ),
    ]);
    // Dad and Jodi had no site notifier and go; Cole, Jane and the noreply address fold into mail.zoho.com.
    assert_eq!(4, apps.fold_edge_senders().len());
    let mut names: Vec<_> = apps
        .entries
        .values()
        .map(|e| (e.name.as_str(), e.last_seen, e.auto_handled))
        .collect();
    names.sort();
    assert_eq!(
        vec![
            ("Messages", 3, false),
            ("Power & Battery", 6, true),
            ("mail.zoho.com", 5, true)
        ],
        names
    );
    let site = &apps.entries[&format!("{EDGE_AUMID}|mail.zoho.com").to_lowercase()];
    assert_eq!(Some(zoho.as_str()), site.notifier.as_deref());
    assert!(apps.fold_edge_senders().is_empty());
}
#[test]
fn edge_rules_on_a_sender_move_to_their_site_unless_it_has_one() {
    let rule = |notifier: &str, mode| AppRule {
        mode,
        notifier: Some(edge_site(notifier)),
        ..Default::default()
    };
    let mut settings = AppSettings {
        apps: BTreeMap::from([
            (
                format!("{EDGE_AUMID}|Cole, Jane"),
                rule(ZOHO_URL, AppMode::Native),
            ),
            (
                format!("{EDGE_AUMID}|Messages"),
                rule(MESSAGES_URL, AppMode::Handled),
            ),
            (
                format!("{EDGE_AUMID}|Mom"),
                rule(MESSAGES_URL, AppMode::Native),
            ),
            (format!("{EDGE_AUMID}|Unplaced"), AppRule::default()),
        ]),
        ..Default::default()
    };
    assert_eq!(2, settings.rekey_edge_sites().len());
    let keys: Vec<_> = settings.apps.keys().map(String::as_str).collect();
    let expected = [
        format!("{EDGE_AUMID}|Messages"),
        format!("{EDGE_AUMID}|Unplaced"),
        format!("{EDGE_AUMID}|mail.zoho.com"),
    ];
    assert_eq!(
        expected.iter().map(String::as_str).collect::<Vec<_>>(),
        keys
    );
    assert_eq!(
        AppMode::Native,
        settings.apps[&format!("{EDGE_AUMID}|mail.zoho.com")].mode
    );
    assert_eq!(
        AppMode::Handled,
        settings.apps[&format!("{EDGE_AUMID}|Messages")].mode
    );
    assert!(settings.rekey_edge_sites().is_empty());
}
