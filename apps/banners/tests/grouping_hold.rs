use banners::{
    engine::*,
    notices::*,
    rules::{AppRule, RuleBook, quiet_describe},
    settings::{self, AppSettings},
};
use std::{
    collections::BTreeMap,
    sync::atomic::{AtomicU32, Ordering},
};
const FIVE: i64 = 5000;
const LONG_LIFE: i64 = 1_200_000;
static IDS: AtomicU32 = AtomicU32::new(5000);
fn n(app: &str, sender: Option<&str>, at: i64) -> Notice {
    np(app, sender, at, None, "", "text")
}
fn np(
    app: &str,
    sender: Option<&str>,
    at: i64,
    pwa: Option<&str>,
    title: &str,
    body: &str,
) -> Notice {
    let mut notice = Notice::new(
        IDS.fetch_add(1, Ordering::Relaxed),
        app,
        pwa.unwrap_or(app),
        if title.is_empty() {
            sender.unwrap_or("title")
        } else {
            title
        },
        body,
        at,
        GroupKey::new(app, pwa.map(Into::into)),
    );
    notice.sender = sender.map(Into::into);
    notice
}
fn gesture(e: &mut BannerEngine, app: &str, at: i64, pwa: Option<&str>, auto_hold: bool) -> bool {
    let key = GroupKey::new(app, pwa.map(Into::into));
    let id = e.cards.iter().find(|c| c.key == key).unwrap().id;
    e.dismiss_by_gesture(id, None, at, auto_hold)
}
fn show(e: &mut BannerEngine, app: &str, at: i64, pwa: Option<&str>) {
    e.arrive(np(app, None, at, pwa, "", "text"), FIVE, at);
}
fn hold(e: &mut BannerEngine, app: &str, start: i64, pwa: Option<&str>) -> bool {
    show(e, app, start, pwa);
    gesture(e, app, start + 100, pwa, true);
    show(e, app, start + 200, pwa);
    gesture(e, app, start + 300, pwa, true);
    show(e, app, start + 400, pwa);
    gesture(e, app, start + 500, pwa, true)
}
fn single(e: &BannerEngine) -> &Card {
    assert_eq!(1, e.cards.len());
    &e.cards[0]
}
fn single_matching(e: &BannerEngine, predicate: impl Fn(&Card) -> bool) -> &Card {
    let mut matches = e.cards.iter().filter(|c| predicate(c));
    let card = matches.next().expect("one matching card");
    assert!(matches.next().is_none(), "more than one matching card");
    card
}
fn app_card<'a>(e: &'a BannerEngine, app: &str) -> &'a Card {
    let cards: Vec<_> = e.cards.iter().filter(|c| c.app_id() == app).collect();
    assert_eq!(1, cards.len());
    cards[0]
}
fn app_ids(e: &BannerEngine) -> Vec<&str> {
    e.cards.iter().map(Card::app_id).collect()
}
fn alternate_hold(e: &mut BannerEngine, app: &str) {
    for i in 0..3 {
        e.arrive(n(app, None, i * 200), FIVE, i * 200);
        let id = e.cards.iter().find(|c| c.app_id() == app).unwrap().id;
        e.dismiss_by_gesture(id, None, i * 200 + 100, true);
    }
}
#[test]
fn two_senders_in_one_app_get_two_cards_and_one_sender_keeps_one() {
    let mut e = BannerEngine::default();
    e.arrive(n("vesktop", Some("Ana"), 0), FIVE, 0);
    e.arrive(n("vesktop", Some("Ben"), 1000), FIVE, 1000);
    e.arrive(n("vesktop", Some("ana"), 2000), FIVE, 2000);
    assert_eq!(
        vec![Some("Ben"), Some("Ana")],
        e.cards
            .iter()
            .map(|c| c.sender.as_deref())
            .collect::<Vec<_>>()
    );
    assert_eq!(
        vec![1, 2],
        e.cards.iter().map(Card::count).collect::<Vec<_>>()
    );
}
#[test]
fn an_app_that_names_no_sender_still_groups_as_one() {
    let mut e = BannerEngine::default();
    e.arrive(n("mail", None, 0), FIVE, 0);
    e.arrive(
        np("mail", None, 1000, None, "A different subject", "text"),
        FIVE,
        1000,
    );
    assert_eq!(2, single(&e).count());
}
#[test]
fn edge_pwas_stay_separate_and_each_groups_by_its_senders() {
    let mut e = BannerEngine::default();
    e.arrive(
        np("edge", Some("Mom"), 0, Some("Messages"), "", "text"),
        FIVE,
        0,
    );
    e.arrive(
        np("edge", Some("Mom"), 1000, Some("Instagram"), "", "text"),
        FIVE,
        1000,
    );
    e.arrive(
        np("edge", Some("Mom"), 2000, Some("Messages"), "", "text"),
        FIVE,
        2000,
    );
    assert_eq!(2, e.cards.len());
    assert_eq!(
        2,
        single_matching(&e, |c| c.key.sub_app.as_deref() == Some("Messages")).count()
    );
}
#[test]
fn generic_filler_follows_the_apps_newest_card_whatever_the_sender() {
    let mut e = BannerEngine::default();
    e.arrive(n("vesktop", Some("Ana"), 0), FIVE, 0);
    e.arrive(n("vesktop", Some("Ben"), 1000), FIVE, 1000);
    e.arrive(
        np(
            "vesktop",
            None,
            2000,
            None,
            "You have unseen notifications.",
            "",
        ),
        FIVE,
        2000,
    );
    assert_eq!(2, e.cards.len());
    assert_eq!(2, e.cards[0].count());
    assert_eq!(Some("Ben"), e.cards[0].featured().sender.as_deref());
}
#[test]
fn a_resume_summary_is_one_card_per_app_and_names_a_sender_only_when_all_share_it() {
    let mut e = BannerEngine::default();
    e.resumed(0);
    e.arrive(n("vesktop", Some("Ana"), 100), FIVE, 200);
    e.arrive(n("vesktop", Some("Ben"), 200), FIVE, 300);
    e.arrive(n("claude", Some("Zed"), 300), FIVE, 400);
    e.arrive(n("claude", Some("Zed"), 400), FIVE, 500);
    e.tick(3000);
    let c = app_card(&e, "vesktop");
    assert_eq!(2, c.count());
    assert!(c.sender.is_none());
    assert_eq!(Some("Zed"), app_card(&e, "claude").sender.as_deref());
}
#[test]
fn the_sender_is_the_title_when_the_toast_also_has_a_message() {
    let chat = with_sender(np("v", None, 0, None, " Ana ", "hi"));
    assert_eq!(Some("Ana"), chat.sender.as_deref());
    assert!(
        with_sender(np("v", None, 0, None, "just one line", ""))
            .sender
            .is_none()
    );
    assert!(
        with_sender(np(
            "v",
            None,
            0,
            None,
            "Vesktop",
            "You have unseen notifications."
        ))
        .sender
        .is_none()
    );
}
#[test]
fn chat_apps_group_by_sender_by_default_and_a_rule_can_say_otherwise() {
    assert!(RuleBook::known_chat_app(&GroupKey::new(
        "dev.vencord.vesktop",
        None
    )));
    assert!(RuleBook::known_chat_app(&GroupKey::new(
        EDGE_AUMID,
        Some("Instagram".into())
    )));
    assert!(RuleBook::known_chat_app(&GroupKey::new(
        EDGE_AUMID,
        Some("Messages".into())
    )));
    assert!(!RuleBook::known_chat_app(&GroupKey::new(
        EDGE_AUMID,
        Some("Outlook".into())
    )));
    assert!(!RuleBook::known_chat_app(&GroupKey::new(
        "Claude_pzs8sxrjxfjjc!Claude",
        None
    )));
    let rules = RuleBook::new(AppSettings {
        apps: BTreeMap::from([
            ("dev.vencord.vesktop".into(), AppRule::default()),
            (
                "mail".into(),
                AppRule {
                    group_by_sender: Some(true),
                    ..Default::default()
                },
            ),
            (
                "Claude_pzs8sxrjxfjjc!Claude".into(),
                AppRule {
                    group_by_sender: Some(false),
                    ..Default::default()
                },
            ),
        ]),
        ..Default::default()
    });
    assert!(
        rules
            .decide(&n("dev.vencord.vesktop", None, 0), 0)
            .by_sender
    );
    assert!(rules.decide(&n("mail", None, 0), 0).by_sender);
    assert!(
        !rules
            .decide(&n("Claude_pzs8sxrjxfjjc!Claude", None, 0), 0)
            .by_sender
    );
}
#[test]
fn the_new_rule_fields_round_trip_in_settings_and_stay_out_of_the_file_when_unset() {
    let parsed =
        settings::parse(r#"{"apps":{"a":{"groupBySender":true,"autoPause":false},"b":{}}}"#)
            .unwrap();
    assert_eq!(Some(true), parsed.apps["a"].group_by_sender);
    assert_eq!(Some(false), parsed.apps["a"].auto_pause);
    assert_eq!(None, parsed.apps["b"].auto_pause);
    let path =
        std::env::temp_dir().join(format!("banners-rule-fields-{}.json", std::process::id()));
    let written = settings::save(
        &path,
        &AppSettings {
            apps: BTreeMap::from([("b".into(), AppRule::default())]),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(written, std::fs::read_to_string(&path).unwrap());
    assert!(!written.contains("autoPause"));
    assert!(!written.contains("groupBySender"));
    std::fs::remove_file(path).unwrap();
}
#[test]
fn a_replacement_within_the_grace_keeps_the_old_message_and_the_card_never_closes() {
    let mut e = BannerEngine::default();
    let old = n("vesktop", Some("Ana"), 0);
    e.arrive(old.clone(), FIVE, 0);
    let id = e.cards[0].id;
    e.withdraw(old.id, 1000);
    e.tick(1100);
    single(&e);
    let v = e.version;
    e.arrive(n("vesktop", Some("Ana"), 1160), FIVE, 1160);
    e.tick(3000);
    let c = single(&e);
    assert_eq!(id, c.id);
    assert_eq!(2, c.count());
    assert!(c.items.iter().any(|n| n.id == old.id));
    assert!(e.version > v);
}
#[test]
fn four_messages_in_a_second_with_a_withdraw_before_each_stack_into_one_card() {
    let mut e = BannerEngine::default();
    let mut previous: Option<Notice> = None;
    for i in 0..4 {
        let at = i * 250;
        if let Some(previous) = previous.as_ref() {
            e.withdraw(previous.id, at - 160);
        }
        previous = Some(n("vesktop", Some("Ana"), at));
        e.arrive(previous.clone().unwrap(), FIVE, at);
        e.tick(at + 50);
    }
    assert_eq!(4, single(&e).count());
    e.tick(1600);
    e.withdraw(previous.unwrap().id, 1600);
    e.tick(2200);
    assert_eq!(3, single(&e).count());
}
#[test]
fn a_withdrawal_with_nothing_following_removes_the_message_once_the_grace_ends() {
    let mut e = BannerEngine::default();
    let only = n("vesktop", Some("Ana"), 0);
    e.arrive(only.clone(), FIVE, 0);
    e.withdraw(only.id, 1000);
    e.tick(1000 + WITHDRAW_GRACE);
    single(&e);
    e.tick(1000 + WITHDRAW_GRACE + 1);
    assert!(e.cards.is_empty());
}
#[test]
fn a_replacement_arriving_exactly_at_the_grace_still_counts_and_a_later_one_does_not() {
    let mut e = BannerEngine::default();
    let a = n("vesktop", Some("Ana"), 0);
    e.arrive(a.clone(), FIVE, 0);
    e.withdraw(a.id, 1000);
    e.arrive(n("vesktop", Some("Ana"), 1500), FIVE, 1000 + WITHDRAW_GRACE);
    e.tick(1600);
    assert_eq!(2, single(&e).count());
    let b = n("vesktop", Some("Ben"), 2000);
    e.arrive(b.clone(), FIVE, 2000);
    e.withdraw(b.id, 2100);
    e.arrive(n("vesktop", Some("Ben"), 2610), FIVE, 2610);
    e.tick(2620);
    assert!(!e.cards.iter().flat_map(|c| &c.items).any(|n| n.id == b.id));
}
#[test]
fn another_sender_or_another_app_is_not_a_replacement() {
    let mut e = BannerEngine::default();
    let ana = n("vesktop", Some("Ana"), 0);
    let other = n("claude", Some("Zed"), 0);
    e.arrive(ana.clone(), FIVE, 0);
    e.arrive(other.clone(), FIVE, 0);
    e.withdraw(ana.id, 1000);
    e.withdraw(other.id, 1000);
    e.arrive(n("vesktop", Some("Ben"), 1100), FIVE, 1100);
    e.arrive(n("mail", None, 1100), FIVE, 1100);
    e.tick(2000);
    let mut apps = app_ids(&e);
    apps.sort();
    assert_eq!(vec!["mail", "vesktop"], apps);
    assert!(
        !e.cards
            .iter()
            .flat_map(|c| &c.items)
            .any(|n| n.id == ana.id || n.id == other.id)
    );
}
#[test]
fn a_repeat_delivery_does_not_cancel_a_withdrawal() {
    let mut e = BannerEngine::default();
    let a = n("vesktop", Some("Ana"), 0);
    e.arrive(a.clone(), FIVE, 0);
    e.withdraw(a.id, 1000);
    assert!(!e.arrive(a, FIVE, 1100));
    e.tick(2000);
    assert!(e.cards.is_empty());
}
#[test]
fn a_withdrawal_while_hovering_still_waits_for_the_pointer_after_the_grace() {
    let mut e = BannerEngine::default();
    let a = n("vesktop", Some("Ana"), 0);
    e.arrive(a.clone(), FIVE, 0);
    e.set_hover(true, 500);
    e.withdraw(a.id, 1000);
    e.tick(5000);
    single(&e);
    e.set_hover(false, 6000);
    assert!(e.cards.is_empty());
}
#[test]
fn a_withdrawn_toast_never_comes_back_from_a_late_delivery_of_the_same_id() {
    let mut e = BannerEngine::default();
    let a = n("vesktop", Some("Ana"), 0);
    e.arrive(a.clone(), FIVE, 0);
    e.withdraw(a.id, 1000);
    e.tick(2000);
    assert!(!e.arrive(a, FIVE, 2400));
    assert!(e.cards.is_empty());
    let never = n("vesktop", Some("Ben"), 0);
    e.withdraw(never.id, 3000);
    assert!(!e.arrive(never, FIVE, 3200));
}
#[test]
fn a_withdrawal_that_ends_while_away_is_applied_before_the_return_summary() {
    let mut e = BannerEngine::default();
    let a = n("vesktop", Some("Ana"), 0);
    e.set_away(true, 0);
    e.arrive(a.clone(), FIVE, 1000);
    e.withdraw(a.id, 2000);
    e.set_away(false, 60000);
    assert!(e.cards.is_empty());
}
#[test]
fn three_gestures_inside_five_seconds_start_a_sixty_second_hold_at_the_third() {
    let mut e = BannerEngine::default();
    assert!(hold(&mut e, "vesktop", 10000, None));
    assert_eq!(1, e.holds().len());
    let held = &e.holds()[0];
    assert_eq!(10500 + HOLD_DURATION, held.until);
    assert_eq!("vesktop", held.app_name);
}
#[test]
fn the_five_second_window_includes_its_boundary_and_excludes_just_past_it() {
    for (third, expect_hold) in [(5000, true), (5001, false)] {
        let mut e = BannerEngine::default();
        for at in [0, 2500, third] {
            e.arrive(n("vesktop", None, at), FIVE, at);
            e.dismiss_by_gesture(e.cards[0].id, None, at, true);
        }
        assert_eq!(expect_hold, e.holds().len() == 1);
    }
}
#[test]
fn the_window_rolls_so_slow_dismissals_never_add_up_but_a_fast_run_after_them_does() {
    let mut e = BannerEngine::default();
    for at in [0, 6000, 12000, 18000] {
        e.arrive(n("vesktop", None, at), FIVE, at);
        e.dismiss_by_gesture(e.cards[0].id, None, at, true);
    }
    assert!(e.holds().is_empty());
    for at in [20000, 22000] {
        e.arrive(n("vesktop", None, at), FIVE, at);
        e.dismiss_by_gesture(e.cards[0].id, None, at, true);
    }
    assert_eq!(1, e.holds().len());
}
#[test]
fn apps_and_edge_pwas_count_separately() {
    let mut e = BannerEngine::default();
    for (app, pwa) in [
        ("vesktop", None),
        ("claude", None),
        (EDGE_AUMID, Some("Instagram")),
        (EDGE_AUMID, Some("Messages")),
    ] {
        show(&mut e, app, 0, pwa);
        gesture(&mut e, app, 100, pwa, true);
        show(&mut e, app, 200, pwa);
        gesture(&mut e, app, 300, pwa, true);
    }
    assert!(e.holds().is_empty());
    show(&mut e, "vesktop", 1000, None);
    assert!(gesture(&mut e, "vesktop", 1100, None, true));
    assert_eq!(
        vec!["vesktop"],
        e.holds()
            .iter()
            .map(|h| h.key.app_id.as_str())
            .collect::<Vec<_>>()
    );
    show(&mut e, EDGE_AUMID, 1200, Some("Instagram"));
    assert!(gesture(&mut e, EDGE_AUMID, 1300, Some("Instagram"), true));
    assert_eq!(2, e.holds().len());
    assert!(
        !e.holds()
            .iter()
            .any(|h| h.key.sub_app.as_deref() == Some("Messages"))
    );
}
#[test]
fn a_collapsed_group_counts_once_and_each_fanned_out_card_counts_once() {
    let mut e = BannerEngine::default();
    for i in 0..4 {
        e.arrive(n("vesktop", Some("Ana"), i * 100), FIVE, i * 100);
    }
    let group = e.cards[0].clone();
    assert_eq!(4, group.count());
    assert!(!e.dismiss_by_gesture(group.id, None, 1000, true));
    assert!(e.holds().is_empty());
    for i in 0..3 {
        e.arrive(
            n("vesktop", Some("Ben"), 2000 + i * 100),
            FIVE,
            2000 + i * 100,
        );
    }
    let fanned = e.cards[0].clone();
    e.set_hover(true, 2500);
    e.set_expanded(fanned.id, 2500);
    let notices: Vec<_> = fanned.items.iter().map(|n| n.id).collect();
    assert!(!e.dismiss_by_gesture(fanned.id, Some(notices[0]), 3000, true));
    assert!(e.dismiss_by_gesture(fanned.id, Some(notices[1]), 3200, true));
    assert_eq!(1, e.holds().len());
}
#[test]
fn opening_expiry_withdrawal_menu_commands_and_clearing_do_not_count() {
    let mut e = BannerEngine::default();
    for i in 0..5 {
        let a = n("vesktop", None, i * 1000);
        e.arrive(a.clone(), FIVE, i * 1000);
        match i {
            0 => {
                e.dismiss(e.cards[0].id);
            }
            1 => {
                e.dismiss_notice(e.cards[0].id, a.id);
            }
            2 => e.remove(a.id, None),
            3 => e.filter(|n| n.id != a.id),
            4 => e.tick((i + 6) * 1000),
            _ => unreachable!(),
        }
    }
    e.arrive(n("vesktop", None, 6000), FIVE, 6000);
    e.dismiss_all();
    assert!(e.holds().is_empty());
    show(&mut e, "vesktop", 7000, None);
    gesture(&mut e, "vesktop", 7100, None, true);
    show(&mut e, "vesktop", 7200, None);
    assert!(!gesture(&mut e, "vesktop", 7300, None, true));
    assert!(e.holds().is_empty());
}
#[test]
fn an_app_the_user_excluded_never_pauses_and_the_paused_card_itself_does_not_count() {
    let mut e = BannerEngine::default();
    for i in 0..4 {
        show(&mut e, "vesktop", i * 100, None);
        assert!(!gesture(&mut e, "vesktop", i * 100 + 50, None, false));
    }
    assert!(e.holds().is_empty());
    assert!(hold(&mut e, "claude", 10000, None));
    let pause = single_matching(&e, |c| c.own.is_some()).id;
    assert!(!e.dismiss_by_gesture(pause, None, 11000, true));
    assert_eq!(1, e.holds().len());
}
#[test]
fn a_hold_shows_one_small_paused_card_and_holds_new_notices_without_touching_other_cards() {
    let mut e = BannerEngine::default();
    e.arrive(n("vesktop", Some("Ana"), 0), FIVE, 0);
    e.arrive(n("claude", None, 0), FIVE, 0);
    hold(&mut e, "vesktop", 20000, None);
    let bystander = single_matching(&e, |c| c.app_id() == "claude" && c.own.is_none()).id;
    let pause = single_matching(&e, |c| c.own.is_some());
    assert_eq!("vesktop paused for 60 seconds", pause.latest().title);
    assert_eq!(Some(20500 + HOLD_NOTICE_LIFETIME), pause.expires_at);
    assert_eq!(Some(Own::Pause(GroupKey::new("vesktop", None))), pause.own);
    let shown = e.cards.len();
    assert!(e.arrive(n("vesktop", Some("Ana"), 21000), FIVE, 21000));
    assert!(e.arrive(n("claude", None, 21000), FIVE, 21000));
    assert_eq!(1, e.holds()[0].waiting);
    assert!(
        !e.cards
            .iter()
            .filter(|c| c.own.is_none())
            .flat_map(|c| &c.items)
            .any(|n| n.app_id == "vesktop" && n.created == 21000)
    );
    assert!(e.cards.iter().any(|c| c.id == bystander));
    assert!(e.cards.len() >= shown);
    assert!(
        e.cards
            .iter()
            .any(|c| c.app_id() == "claude" && c.items.iter().any(|n| n.created == 21000))
    );
    e.tick(24000);
    assert!(!e.cards.iter().any(|c| c.own.is_some()));
}
/// Clicks the one card of `app`, as `activate_card` does, and reports that its app couldn't be opened.
fn fail_to_open(e: &mut BannerEngine, app: &str, at: i64) {
    let card = single_matching(e, |c| c.app_id() == app && c.own.is_none()).clone();
    e.dismiss(card.id);
    e.not_opened(&card, at);
}
#[test]
fn a_click_that_could_not_open_the_app_leaves_a_card_saying_so() {
    let mut e = BannerEngine::default();
    show(&mut e, "vesktop", 0, None);
    fail_to_open(&mut e, "vesktop", 1000);
    let card = single(&e).clone();
    assert_eq!(Some(Own::NotOpened), card.own);
    assert_eq!("Couldn't open vesktop", card.latest().title);
    assert_eq!("See Notification Center", card.latest().body);
    assert_eq!(Some(1000 + FIVE), card.expires_at);
    // The app's next notification gets a card of its own, and swiping this one away never counts toward a hold.
    show(&mut e, "vesktop", 2000, None);
    assert_eq!(2, e.cards.len());
    for _ in 0..4 {
        assert!(!e.dismiss_by_gesture(card.id, None, 2100, true));
    }
    assert!(e.holds().is_empty());
}
#[test]
fn a_second_failed_click_replaces_the_first_ones_card() {
    let mut e = BannerEngine::default();
    for at in [0, 1000] {
        show(&mut e, "vesktop", at, None);
        fail_to_open(&mut e, "vesktop", at + 500);
    }
    assert_eq!(Some(1500 + FIVE), single(&e).expires_at);
}
#[test]
fn a_failed_open_waits_for_the_pointer_and_is_not_kept_while_away() {
    let mut e = BannerEngine::default();
    show(&mut e, "vesktop", 0, None);
    e.set_hover(true, 100);
    fail_to_open(&mut e, "vesktop", 200);
    assert!(e.cards.is_empty());
    e.set_hover(false, 300);
    assert_eq!(Some(Own::NotOpened), single(&e).own);
    e.set_away(true, 400);
    e.set_away(false, 500);
    assert!(e.cards.is_empty());
}
#[test]
fn the_hold_is_fixed_arrivals_do_not_extend_it_and_it_ends_exactly_on_time() {
    let mut e = BannerEngine::default();
    hold(&mut e, "vesktop", 0, None);
    let until = e.holds()[0].until;
    for s in (5..59).step_by(6) {
        e.arrive(n("vesktop", Some("Ana"), s * 1000), FIVE, s * 1000);
    }
    assert_eq!(until, e.holds()[0].until);
    e.tick(until - 1);
    assert_eq!(1, e.holds().len());
    assert!(
        !e.cards
            .iter()
            .any(|c| c.own.is_none() && c.app_id() == "vesktop" && c.count() > 1)
    );
    e.tick(until);
    assert!(e.holds().is_empty());
    assert!(
        e.cards
            .iter()
            .any(|c| c.app_id() == "vesktop" && c.count() == 9)
    );
}
#[test]
fn releasing_gives_one_normal_summary_with_every_held_notice_and_the_normal_lifetime() {
    let mut e = BannerEngine::default();
    hold(&mut e, "vesktop", 0, None);
    e.tick(4000);
    for i in 0..6 {
        e.arrive(
            n(
                "vesktop",
                Some(if i % 2 == 0 { "Ana" } else { "Ben" }),
                10000 + i * 1000,
            ),
            FIVE,
            10000 + i * 1000,
        );
    }
    assert_eq!(6, e.holds()[0].waiting);
    let before = e.cards.len();
    e.tick(e.holds()[0].until);
    let summary = app_card(&e, "vesktop");
    assert_eq!(before + 1, e.cards.len());
    assert_eq!(6, summary.count());
    assert!(summary.sender.is_none());
    let mut sorted = summary.items.clone();
    sorted.sort_by_key(|n| n.created);
    assert_eq!(sorted, summary.items);
    assert_eq!(FIVE, summary.lifetime);
    assert_eq!(Some(summary.last_arrival + FIVE), summary.expires_at);
}
#[test]
fn resuming_early_releases_at_once_takes_down_the_paused_card_and_works_only_once() {
    let mut e = BannerEngine::default();
    hold(&mut e, "vesktop", 0, None);
    e.arrive(n("vesktop", Some("Ana"), 5000), FIVE, 5000);
    e.arrive(n("vesktop", Some("Ana"), 6000), FIVE, 6000);
    let key = GroupKey::new("vesktop", None);
    assert!(e.resume(&key, 7000));
    assert!(e.holds().is_empty());
    assert!(!e.cards.iter().any(|c| c.own.is_some()));
    let summary = app_card(&e, "vesktop");
    assert_eq!(2, summary.count());
    assert_eq!(Some(7000 + FIVE), summary.expires_at);
    assert!(!e.resume(&key, 8000));
    assert!(e.arrive(n("vesktop", Some("Ana"), 9000), FIVE, 9000));
    assert!(e.holds().is_empty());
}
#[test]
fn a_release_during_hover_waits_for_the_pointer_and_a_full_stack_waits_for_a_free_slot() {
    let mut e = BannerEngine::default();
    hold(&mut e, "vesktop", 0, None);
    e.tick(4000);
    e.arrive(n("vesktop", Some("Ana"), 10000), FIVE, 10000);
    e.set_hover(true, 60000);
    let v = e.version;
    e.tick(e.holds()[0].until);
    assert!(e.holds().is_empty());
    assert_eq!(1, e.waiting_count());
    assert_eq!(v, e.version);
    e.set_hover(false, 61000);
    assert!(e.cards.iter().any(|c| c.app_id() == "vesktop"));
    let mut full = BannerEngine::default();
    alternate_hold(&mut full, "vesktop");
    full.tick(4000);
    full.arrive(n("vesktop", Some("Ana"), 10000), FIVE, 10000);
    for app in ["a", "b", "c"] {
        full.arrive(n(app, None, 59000), LONG_LIFE, 59000);
    }
    full.tick(full.holds()[0].until);
    assert_eq!(3, full.cards.len());
    assert!(!full.cards.iter().any(|c| c.app_id() == "vesktop"));
    assert_eq!(1, full.waiting_count());
    full.dismiss(full.cards[0].id);
    full.tick(62000);
    assert!(full.cards.iter().any(|c| c.app_id() == "vesktop"));
}
#[test]
fn starting_a_hold_under_the_pointer_queues_the_paused_card_until_it_leaves() {
    let mut e = BannerEngine::new(EngineOptions {
        max_cards: 6,
        ..Default::default()
    });
    for who in ["a", "b", "c"] {
        e.arrive(n("vesktop", Some(who), 0), FIVE, 0);
    }
    e.arrive(n("claude", None, 500), LONG_LIFE, 500);
    let ids: Vec<_> = e
        .cards
        .iter()
        .filter(|c| c.app_id() == "vesktop")
        .map(|c| c.id)
        .collect();
    e.set_hover(true, 1000);
    e.dismiss_by_gesture(ids[0], None, 1100, true);
    e.dismiss_by_gesture(ids[1], None, 1200, true);
    assert!(e.dismiss_by_gesture(ids[2], None, 1300, true));
    assert_eq!(1, e.holds().len());
    assert!(!e.cards.iter().any(|c| c.own.is_some()));
    e.set_hover(false, 2000);
    let pauses: Vec<_> = e.cards.iter().filter(|c| c.own.is_some()).collect();
    assert_eq!(1, pauses.len());
    assert_eq!(
        hold_card(pauses[0].app_name(), HOLD_DURATION),
        pauses[0].latest().title
    );
}
#[test]
fn quiet_clears_every_hold_and_count_and_replays_nothing() {
    let mut e = BannerEngine::default();
    hold(&mut e, "vesktop", 0, None);
    e.arrive(n("vesktop", Some("Ana"), 5000), FIVE, 5000);
    e.dismiss_all();
    assert!(e.holds().is_empty());
    e.tick(70000);
    assert!(e.cards.is_empty());
    assert!(!e.resume(&GroupKey::new("vesktop", None), 71000));
}
#[test]
fn away_keeps_the_hold_drops_the_paused_card_and_releases_once_after_the_return() {
    let mut e = BannerEngine::default();
    hold(&mut e, "vesktop", 0, None);
    e.set_away(true, 2000);
    assert!(!e.cards.iter().any(|c| c.own.is_some()));
    e.arrive(n("vesktop", Some("Ana"), 10000), FIVE, 10000);
    e.arrive(n("claude", None, 10000), FIVE, 10000);
    assert_eq!(1, e.holds()[0].waiting);
    e.tick(100000);
    assert!(e.cards.is_empty());
    e.set_away(false, 120000);
    assert_eq!(vec!["claude"], app_ids(&e));
    e.tick(120200);
    assert_eq!(vec!["vesktop", "claude"], app_ids(&e));
    assert!(e.holds().is_empty());
}
#[test]
fn a_withdrawal_during_a_hold_removes_a_held_notice_unless_it_is_replaced() {
    let mut e = BannerEngine::default();
    hold(&mut e, "vesktop", 0, None);
    let a = n("vesktop", Some("Ana"), 10000);
    let b = n("vesktop", Some("Ana"), 11000);
    e.arrive(a.clone(), FIVE, 10000);
    e.arrive(b.clone(), FIVE, 11000);
    e.withdraw(a.id, 12000);
    e.arrive(n("vesktop", Some("Ana"), 12200), FIVE, 12200);
    e.withdraw(b.id, 20000);
    e.tick(21000);
    assert_eq!(2, e.holds()[0].waiting);
    e.tick(e.holds()[0].until);
    let summary = app_card(&e, "vesktop");
    assert!(summary.items.iter().any(|n| n.id == a.id));
    assert!(!summary.items.iter().any(|n| n.id == b.id));
}
#[test]
fn held_notices_dedupe_and_stale_ones_are_dropped_at_release() {
    let mut e = BannerEngine::new(EngineOptions {
        stale_after: 30000,
        ..Default::default()
    });
    alternate_hold(&mut e, "vesktop");
    let early = n("vesktop", Some("Ana"), 5000);
    let late = n("vesktop", Some("Ana"), 50000);
    assert!(e.arrive(early.clone(), FIVE, 5000));
    assert!(!e.arrive(early, FIVE, 6000));
    assert!(e.arrive(late.clone(), FIVE, 50000));
    assert_eq!(2, e.holds()[0].waiting);
    e.tick(e.holds()[0].until);
    assert_eq!(
        vec![late.id],
        app_card(&e, "vesktop")
            .items
            .iter()
            .map(|n| n.id)
            .collect::<Vec<_>>()
    );
    let mut all_stale = BannerEngine::new(EngineOptions {
        stale_after: 30000,
        ..Default::default()
    });
    alternate_hold(&mut all_stale, "vesktop");
    all_stale.arrive(n("vesktop", Some("Ana"), 5000), FIVE, 5000);
    all_stale.tick(all_stale.holds()[0].until);
    assert!(!all_stale.cards.iter().any(|c| c.app_id() == "vesktop"));
}
#[test]
fn a_hold_is_separate_from_the_resume_hold_and_from_other_apps() {
    let mut e = BannerEngine::default();
    hold(&mut e, "vesktop", 0, None);
    e.resumed(20000);
    e.arrive(n("claude", None, 20500), FIVE, 20500);
    e.arrive(n("vesktop", Some("Ana"), 20600), FIVE, 20600);
    e.tick(23200);
    assert!(e.cards.iter().any(|c| c.app_id() == "claude"));
    assert!(!e.cards.iter().any(|c| c.app_id() == "vesktop"));
    assert_eq!(1, e.holds()[0].waiting);
    e.tick(e.holds()[0].until);
    assert!(e.holds().is_empty());
    assert!(e.cards.iter().any(|c| c.app_id() == "vesktop"));
}
#[test]
fn handing_an_app_back_or_muting_it_drops_what_it_held() {
    let mut e = BannerEngine::default();
    hold(&mut e, "vesktop", 0, None);
    e.arrive(n("vesktop", Some("Ana"), 5000), FIVE, 5000);
    e.filter(|n| n.app_id != "vesktop");
    assert_eq!(0, e.holds()[0].waiting);
    e.tick(e.holds()[0].until);
    assert!(!e.cards.iter().any(|c| c.app_id() == "vesktop"));
}
#[test]
fn a_third_gesture_during_a_hold_neither_restarts_nor_extends_it_and_counting_starts_over_after() {
    let mut e = BannerEngine::new(EngineOptions {
        max_cards: 6,
        ..Default::default()
    });
    for (i, person) in ["a", "b", "c", "d", "e", "f"].iter().enumerate() {
        e.arrive(
            n("vesktop", Some(person), i as i64 * 100),
            FIVE,
            i as i64 * 100,
        );
    }
    let ids: Vec<_> = e
        .cards
        .iter()
        .filter(|c| c.own.is_none())
        .map(|c| c.id)
        .collect();
    assert!(!e.dismiss_by_gesture(ids[0], None, 1000, true));
    assert!(!e.dismiss_by_gesture(ids[1], None, 1100, true));
    assert!(e.dismiss_by_gesture(ids[2], None, 1200, true));
    let until = e.holds()[0].until;
    assert!(!e.dismiss_by_gesture(ids[3], None, 1300, true));
    assert!(!e.dismiss_by_gesture(ids[4], None, 1400, true));
    assert!(!e.dismiss_by_gesture(ids[5], None, 1500, true));
    assert_eq!(until, e.holds()[0].until);
    e.tick(until);
    for i in 0..3 {
        e.arrive(
            n("vesktop", Some(&format!("x{i}")), 70000 + i * 200),
            FIVE,
            70000 + i * 200,
        );
    }
    let fresh: Vec<_> = e
        .cards
        .iter()
        .filter(|c| c.app_id() == "vesktop" && c.own.is_none())
        .map(|c| c.id)
        .collect();
    assert!(!e.dismiss_by_gesture(fresh[0], None, 71000, true));
    assert!(!e.dismiss_by_gesture(fresh[1], None, 71100, true));
    assert!(e.dismiss_by_gesture(fresh[2], None, 71200, true));
}
#[test]
fn hold_wording_is_shared_by_the_card_and_the_tray() {
    assert_eq!(
        "Vesktop paused for 60 seconds",
        hold_card("Vesktop", HOLD_DURATION)
    );
    assert_eq!(
        "Vesktop paused, 42 seconds, 6 waiting",
        hold_tray("Vesktop", 41200, 6)
    );
    assert_eq!(
        "Vesktop paused, 1 second, 0 waiting",
        hold_tray("Vesktop", 100, 0)
    );
    assert_eq!("Resume Vesktop", hold_resume("Vesktop"));
}
#[test]
fn muted_apps_can_be_listed_and_unmuted_and_expired_mutes_disappear() {
    let mut rules = RuleBook::new(AppSettings {
        apps: BTreeMap::from([
            ("a".into(), AppRule::default()),
            ("b".into(), AppRule::default()),
        ]),
        ..Default::default()
    });
    rules.mute(GroupKey::new("a", None), 3_600_000, 0);
    rules.mute(GroupKey::new("b", None), 600_000, 0);
    assert_eq!(
        vec!["b", "a"],
        rules
            .muted(0)
            .iter()
            .map(|m| m.0.app_id.as_str())
            .collect::<Vec<_>>()
    );
    assert!(!rules.decide(&n("b", None, 0), 0).show);
    rules.unmute(&GroupKey::new("b", None));
    assert!(rules.decide(&n("b", None, 0), 0).show);
    assert!(rules.muted(7_200_000).is_empty());
}
#[test]
fn auto_pause_is_on_unless_the_rule_turns_it_off() {
    let rules = RuleBook::new(AppSettings {
        apps: BTreeMap::from([
            ("a".into(), AppRule::default()),
            (
                "b".into(),
                AppRule {
                    auto_pause: Some(false),
                    ..Default::default()
                },
            ),
        ]),
        ..Default::default()
    });
    assert!(rules.auto_pause_allowed(&GroupKey::new("a", None)));
    assert!(!rules.auto_pause_allowed(&GroupKey::new("b", None)));
    assert!(rules.auto_pause_allowed(&GroupKey::new("unlisted", None)));
}
#[test]
fn google_messages_counts_stay_with_the_same_person() {
    for (title, sender) in [
        ("Tristen", "Tristen"),
        ("Tristen • 2 new", "Tristen"),
        ("Tristen • 12 new", "Tristen"),
        ("Ana • Ben", "Ana • Ben"),
    ] {
        let notice = Notice::new(
            1,
            "edge",
            "Messages",
            title,
            "With a works cited",
            0,
            GroupKey::new("edge", Some("Messages".into())),
        );
        assert_eq!(Some(sender), with_sender(notice).sender.as_deref());
    }
}
#[test]
fn edge_site_matches_only_when_it_alone_is_close_to_the_toast() {
    // FILETIME test deltas converted to opaque milliseconds without losing precision.
    let created = 13_438_776_262_431;
    assert_eq!(
        Some("messages".into()),
        site_at(
            [("messages", created + 798), ("meet", created - 7_862_699)],
            created
        )
    );
    assert_eq!(Some("exact".into()), site_at([("exact", created)], created));
    assert_eq!(None, site_at([("far", created + 2000)], created));
    assert_eq!(
        None,
        site_at([("a", created + 100), ("b", created + 300)], created)
    );
    assert_eq!(None, site_at([], created));
}
#[test]
fn the_tray_words_for_quiet_read_as_sentences() {
    assert_eq!("Quiet: screen sharing", quiet_describe("screen sharing"));
    assert_eq!("Paused", quiet_describe("paused"));
}
