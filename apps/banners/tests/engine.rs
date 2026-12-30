use banners::{engine::*, notices::*, settings::AppSettings};
use std::collections::HashSet;
use std::sync::atomic::{AtomicU32, Ordering};
const FIVE: i64 = 5000;
const LONG_LIFE: i64 = 1_200_000;
static IDS: AtomicU32 = AtomicU32::new(1);
fn n(app: &str, title: &str, created: i64) -> Notice {
    np(app, title, created, None)
}
fn np(app: &str, title: &str, created: i64, pwa: Option<&str>) -> Notice {
    Notice::new(
        IDS.fetch_add(1, Ordering::Relaxed),
        app,
        pwa.unwrap_or(app),
        title,
        "",
        created,
        GroupKey::new(app, pwa.map(Into::into)),
    )
}
fn names(e: &BannerEngine) -> Vec<&str> {
    e.cards.iter().map(Card::app_name).collect()
}
fn titles(e: &BannerEngine) -> Vec<&str> {
    e.cards.iter().map(|c| c.latest().title.as_str()).collect()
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
fn resume_batch(e: &mut BannerEngine, apps: &[&str]) {
    e.resumed(0);
    for app in apps {
        e.arrive(n(app, "x", 0), FIVE, 1000);
    }
    e.tick(3000);
}
#[test]
fn expanding_stops_the_timer_and_pointer_leave_collapses_after_a_short_delay() {
    let mut e = BannerEngine::default();
    e.arrive(n("insta", "one", 0), FIVE, 0);
    e.arrive(n("insta", "two", 1000), FIVE, 1000);
    let id = e.cards[0].id;
    e.set_hover(true, 2000);
    e.set_expanded(id, 2000);
    assert!(e.cards[0].is_expanded);
    assert_eq!(None, e.cards[0].expires_at);
    e.tick(60000);
    single(&e);
    e.set_hover(false, 60000);
    let collapse = 60000 + COLLAPSE_AFTER_LEAVE;
    e.tick(collapse - 1);
    assert!(e.cards[0].is_expanded);
    e.tick(collapse);
    assert!(!e.cards[0].is_expanded);
    assert_eq!(Some(65000), e.cards[0].expires_at);
    e.tick(65000);
    assert!(e.cards.is_empty());
}
#[test]
fn leaving_an_expanded_card_restarts_its_full_timer_and_it_stays_expanded() {
    let mut e = BannerEngine::default();
    e.arrive(n("insta", "one", 0), FIVE, 0);
    e.arrive(n("other", "x", 0), FIVE, 0);
    let id = single_matching(&e, |c| c.app_id() == "insta").id;
    e.set_hover(true, 1000);
    e.set_expanded(id, 1000);
    e.set_hover(false, 30000);
    let c = single_matching(&e, |c| c.id == id);
    assert!(c.is_expanded);
    assert_eq!(Some(35000), c.expires_at);
    assert_eq!(Some(34000), single_matching(&e, |c| c.id != id).expires_at);
    e.tick(35000);
    assert!(e.cards.is_empty());
}
#[test]
fn an_expanded_card_collapses_shortly_after_the_pointer_leaves_unless_it_returns() {
    let mut e = BannerEngine::default();
    e.arrive(n("insta", "one", 0), FIVE, 0);
    e.arrive(n("insta", "two", 0), FIVE, 0);
    let id = e.cards[0].id;
    e.set_hover(true, 1000);
    e.set_expanded(id, 1000);
    e.set_hover(false, 2000);
    e.set_hover(true, 2200);
    e.tick(3000);
    assert!(e.cards[0].is_expanded);
    e.set_hover(false, 4000);
    e.tick(4200);
    assert!(e.cards[0].is_expanded);
    e.tick(4400);
    assert!(!e.cards[0].is_expanded);
    assert_eq!(Some(9000), e.cards[0].expires_at);
}
#[test]
fn dismissing_one_notice_of_a_group_keeps_the_rest_and_the_last_takes_the_card() {
    let mut e = BannerEngine::default();
    let one = n("insta", "one", 0);
    let two = n("insta", "two", 0);
    e.arrive(one.clone(), FIVE, 0);
    e.arrive(two.clone(), FIVE, 0);
    let id = e.cards[0].id;
    e.dismiss_notice(id, one.id);
    assert_eq!(
        vec![two.id],
        e.cards[0].items.iter().map(|n| n.id).collect::<Vec<_>>()
    );
    e.dismiss_notice(id, 9999);
    single(&e);
    e.dismiss_notice(id, two.id);
    assert!(e.cards.is_empty());
}
#[test]
fn arrivals_for_an_expanded_group_wait_for_the_pointer_then_join_it() {
    let mut e = BannerEngine::default();
    e.arrive(n("insta", "one", 0), FIVE, 0);
    let id = e.cards[0].id;
    e.set_hover(true, 1000);
    e.set_expanded(id, 1000);
    let version = e.version;
    e.arrive(n("insta", "two", 10000), FIVE, 10000);
    assert_eq!(version, e.version);
    assert_eq!(1, e.cards[0].items.len());
    e.set_hover(false, 12000);
    let c = single(&e);
    assert_eq!(
        vec!["one", "two"],
        c.items.iter().map(|n| n.title.as_str()).collect::<Vec<_>>()
    );
    assert!(c.is_expanded);
    assert_eq!(Some(17000), c.expires_at);
}
#[test]
fn expanding_an_unknown_card_or_repeating_the_state_changes_nothing() {
    let mut e = BannerEngine::default();
    e.arrive(n("a", "x", 0), FIVE, 0);
    let v = e.version;
    e.set_expanded(999, 1000);
    assert_eq!(v, e.version);
    e.set_hover(true, 1000);
    e.set_expanded(e.cards[0].id, 1000);
    let v = e.version;
    e.set_expanded(e.cards[0].id, 2000);
    assert_eq!(v, e.version);
    assert!(e.cards[0].is_expanded);
    assert_eq!(None, e.cards[0].expires_at);
}
#[test]
fn single_notice_shows_one_card_that_expires() {
    let mut e = BannerEngine::default();
    e.arrive(n("a", "hi", 0), FIVE, 0);
    assert_eq!("a", single(&e).app_name());
    e.tick(4900);
    single(&e);
    e.tick(5000);
    assert!(e.cards.is_empty());
}
#[test]
fn burst_from_one_app_collapses_into_one_group_card_showing_the_newest_line() {
    let mut e = BannerEngine::default();
    e.arrive(n("insta", "one", 0), FIVE, 0);
    e.arrive(n("insta", "two", 1000), FIVE, 1000);
    e.arrive(n("insta", "three", 2500), FIVE, 2500);
    let c = single(&e);
    assert_eq!(3, c.count());
    assert_eq!("three", c.latest().title);
    assert_eq!("three", c.featured().title);
    assert_eq!(Some(7500), c.expires_at);
}
#[test]
fn same_app_after_the_burst_window_gets_a_new_card_on_top() {
    let mut e = BannerEngine::default();
    e.arrive(n("a", "first", 0), FIVE, 0);
    e.arrive(n("a", "second", 8500), FIVE, 8500);
    assert_eq!(vec!["second", "first"], titles(&e));
}
#[test]
fn the_default_burst_window_is_eight_seconds_and_inclusive() {
    let mut e = BannerEngine::default();
    assert_eq!(8000, EngineOptions::default().burst_window);
    assert_eq!(8., AppSettings::default().burst_seconds);
    e.arrive(n("a", "first", 0), LONG_LIFE, 0);
    e.arrive(n("a", "second", 8000), LONG_LIFE, 8000);
    e.arrive(n("a", "third", 16001), LONG_LIFE, 16001);
    assert_eq!(
        vec![2, 1],
        e.cards.iter().rev().map(Card::count).collect::<Vec<_>>()
    );
}
#[test]
fn different_apps_and_different_edge_pwas_do_not_collapse() {
    let mut e = BannerEngine::default();
    e.arrive(n("a", "x", 0), FIVE, 0);
    e.arrive(n("b", "y", 0), FIVE, 100);
    e.arrive(np("edge", "dm", 0, Some("Instagram")), FIVE, 200);
    e.arrive(np("edge", "sms", 0, Some("Messages")), FIVE, 300);
    assert_eq!(3, e.cards.len());
    assert_eq!(vec!["Messages", "Instagram", "b"], names(&e));
}
#[test]
fn dismiss_removes_the_card_at_once() {
    let mut e = BannerEngine::default();
    e.arrive(n("a", "x", 0), FIVE, 0);
    e.arrive(n("b", "y", 0), FIVE, 0);
    let v = e.version;
    e.dismiss(e.cards[0].id);
    assert_eq!("a", single(&e).app_name());
    assert!(e.version > v);
}
#[test]
fn hover_pauses_timers_and_queues_arrivals_until_the_pointer_leaves() {
    let mut e = BannerEngine::default();
    e.arrive(n("a", "x", 0), FIVE, 0);
    e.set_hover(true, 1000);
    e.arrive(n("b", "queued", 2000), FIVE, 2000);
    e.tick(10000);
    assert_eq!("a", single(&e).app_name());
    e.set_hover(false, 11000);
    assert_eq!(vec!["b", "a"], names(&e));
    assert_eq!(Some(15000), e.cards[1].expires_at);
    assert_eq!(Some(16000), e.cards[0].expires_at);
}
#[test]
fn removed_toast_leaves_its_group_and_an_empty_card_goes_away() {
    let mut e = BannerEngine::default();
    let one = n("a", "one", 0);
    let two = n("a", "two", 0);
    e.arrive(one.clone(), FIVE, 0);
    e.arrive(two.clone(), FIVE, 500);
    e.remove(two.id, None);
    assert_eq!("one", single(&e).latest().title);
    e.remove(one.id, None);
    assert!(e.cards.is_empty());
}
#[test]
fn resume_holds_arrivals_then_shows_one_summary_per_app() {
    let mut e = BannerEngine::default();
    e.resumed(100000);
    e.arrive(n("insta", "1", 95000), FIVE, 100200);
    e.arrive(n("mail", "m", 96000), FIVE, 100500);
    e.arrive(n("insta", "2", 97000), FIVE, 101000);
    e.arrive(n("insta", "3", 98000), FIVE, 102900);
    e.tick(102900);
    assert!(e.cards.is_empty());
    e.tick(103000);
    assert_eq!(2, e.cards.len());
    let c = single_matching(&e, |c| c.app_name() == "insta");
    assert_eq!(3, c.count());
    assert_eq!("3", c.featured().title);
    assert_eq!("3", c.latest().title);
}
#[test]
fn resume_summary_skips_notices_older_than_the_stale_limit() {
    let mut e = BannerEngine::default();
    let resume = 3_600_000;
    e.resumed(resume);
    e.arrive(n("old", "before sleep", resume - 660000), FIVE, resume);
    e.arrive(n("mixed", "stale", resume - 599400), FIVE, resume);
    e.arrive(n("mixed", "fresh", 3590000), FIVE, resume);
    e.tick(resume + 3000);
    let c = single(&e);
    assert_eq!("mixed", c.app_name());
    assert_eq!(1, c.count());
    assert_eq!("fresh", c.latest().title);
}
#[test]
fn stale_notice_gets_no_card_outside_resume_too() {
    let mut e = BannerEngine::default();
    e.arrive(n("a", "late", 0), FIVE, 601000);
    assert!(e.cards.is_empty());
}
#[test]
fn resume_summary_waits_for_the_pointer_to_leave() {
    let mut e = BannerEngine::default();
    e.resumed(0);
    e.arrive(n("a", "x", 0), FIVE, 1000);
    e.set_hover(true, 2000);
    e.tick(3000);
    assert!(e.cards.is_empty());
    e.set_hover(false, 4000);
    single(&e);
}
#[test]
fn resume_groups_the_whole_batch_before_the_cap_so_no_app_or_count_is_lost() {
    let mut e = BannerEngine::default();
    e.resumed(0);
    for (app, created) in [("A", 100), ("B", 200), ("C", 300), ("D", 400), ("A", 500)] {
        e.arrive(n(app, &format!("{app}{created}"), created), FIVE, 1000);
    }
    e.tick(3000);
    assert_eq!(3, e.cards.len());
    assert_eq!(1, e.waiting_count());
    assert_eq!(vec!["C", "B", "A"], names(&e));
    assert_eq!(2, e.cards[2].count());
    e.dismiss(e.cards[0].id);
    e.tick(3200);
    assert_eq!(vec!["D", "B", "A"], names(&e));
    assert_eq!(1, e.cards[0].count());
    assert_eq!(0, e.waiting_count());
}
#[test]
fn waiting_summaries_show_as_cards_expire_and_get_their_full_lifetime() {
    let mut e = BannerEngine::default();
    resume_batch(&mut e, &["A", "B", "C", "D", "E"]);
    assert_eq!(2, e.waiting_count());
    e.tick(8000);
    assert_eq!(vec!["E", "D"], names(&e));
    assert!(e.cards.iter().all(|c| c.expires_at == Some(13000)));
}
#[test]
fn while_cards_wait_an_arrival_still_merges_into_its_visible_burst() {
    let mut e = BannerEngine::default();
    resume_batch(&mut e, &["A", "B", "C", "D"]);
    let app = e.cards[0].app_name().to_string();
    e.arrive(n(&app, "live", 4000), FIVE, 4000);
    assert_eq!(2, e.cards[0].count());
    assert_eq!("live", e.cards[0].latest().title);
    assert_eq!(1, e.waiting_count());
}
#[test]
fn while_cards_wait_an_arrival_joins_its_waiting_group_or_waits_behind() {
    let mut e = BannerEngine::default();
    resume_batch(&mut e, &["A", "B", "C", "D"]);
    e.arrive(n("D", "more", 6000), FIVE, 6000);
    e.arrive(n("E", "new", 6100), FIVE, 6100);
    assert_eq!(3, e.cards.len());
    assert_eq!(2, e.waiting_count());
    e.tick(8000);
    assert_eq!(vec!["E", "D"], names(&e));
    assert_eq!(2, e.cards[1].count());
    assert_eq!("new", e.cards[0].latest().title);
}
#[test]
fn a_waiting_card_that_went_stale_is_skipped() {
    let mut e = BannerEngine::default();
    e.resumed(0);
    e.arrive(n("old", "x", -590000), LONG_LIFE, 1000);
    for app in ["A", "B", "C"] {
        e.arrive(n(app, "x", 0), LONG_LIFE, 1000);
    }
    e.tick(3000);
    assert_eq!(1, e.waiting_count());
    e.arrive(n("late", "x", 3000), LONG_LIFE, 3000);
    e.tick(700000);
    e.dismiss(e.cards[0].id);
    e.dismiss(e.cards[0].id);
    e.tick(700000);
    assert_eq!(0, e.waiting_count());
    assert!(!e.cards.iter().any(|c| matches!(c.app_name(), "C" | "late")));
}
#[test]
fn live_overflow_drops_the_oldest_and_never_replays_it() {
    let mut e = BannerEngine::default();
    for app in ["a", "b", "c", "d", "e"] {
        e.arrive(n(app, "x", 0), FIVE, 0);
    }
    assert_eq!(vec!["e", "d", "c"], names(&e));
    assert_eq!(0, e.waiting_count());
    e.dismiss(e.cards[0].id);
    e.tick(1000);
    assert_eq!(vec!["d", "c"], names(&e));
}
#[test]
fn hover_release_rechecks_staleness() {
    let mut e = BannerEngine::default();
    e.set_hover(true, 1000);
    e.arrive(n("a", "queued", 0), FIVE, 2000);
    e.set_hover(false, 601000);
    assert!(e.cards.is_empty());
}
#[test]
fn hover_release_collapses_a_queued_burst_into_one_card() {
    let mut e = BannerEngine::default();
    e.arrive(n("a", "x", 0), FIVE, 0);
    e.set_hover(true, 1000);
    for i in 0..4 {
        e.arrive(
            n("b", &format!("m{i}"), 2000 + i * 3000),
            FIVE,
            2000 + i * 3000,
        );
    }
    e.set_hover(false, 20000);
    assert_eq!(vec!["b", "a"], names(&e));
    assert_eq!(4, e.cards[0].count());
}
#[test]
fn nothing_on_screen_changes_while_hovering_except_dismissals() {
    let mut e = BannerEngine::default();
    for app in ["a", "b"] {
        e.arrive(n(app, "x", 0), FIVE, 0);
    }
    e.set_hover(true, 1000);
    let before = e.cards.clone();
    e.arrive(n("a", "burst", 1500), FIVE, 1500);
    e.tick(30000);
    assert_eq!(before, e.cards);
    e.dismiss(before[0].id);
    assert_eq!(vec![before[1].clone()], e.cards);
}
#[test]
fn dismiss_all_also_clears_hover_queued_arrivals() {
    let mut e = BannerEngine::default();
    e.arrive(n("a", "x", 0), FIVE, 0);
    e.set_hover(true, 1000);
    e.arrive(n("b", "queued", 2000), FIVE, 2000);
    e.dismiss_all();
    e.set_hover(false, 3000);
    assert!(e.cards.is_empty());
}
#[test]
fn dismiss_all_with_no_cards_still_clears_held_and_waiting() {
    let mut e = BannerEngine::default();
    e.resumed(0);
    e.arrive(n("a", "held", 0), FIVE, 1000);
    e.dismiss_all();
    e.tick(3000);
    assert!(e.cards.is_empty());
    e.resumed(10000);
    for app in ["A", "B", "C", "D"] {
        e.arrive(n(app, "x", 10000), FIVE, 11000);
    }
    e.tick(13000);
    assert_eq!(1, e.waiting_count());
    e.dismiss_all();
    e.tick(14000);
    assert!(e.cards.is_empty());
    assert_eq!(0, e.waiting_count());
}
#[test]
fn same_notification_id_delivered_twice_counts_once() {
    let mut e = BannerEngine::default();
    let notice = n("a", "x", 0);
    e.arrive(notice.clone(), FIVE, 0);
    e.arrive(notice, FIVE, 300);
    assert_eq!(1, single(&e).count());
}
#[test]
fn duplicate_is_dropped_even_while_queued_or_held() {
    let mut e = BannerEngine::default();
    let notice = n("a", "x", 0);
    e.set_hover(true, 0);
    e.arrive(notice.clone(), FIVE, 100);
    e.arrive(notice, FIVE, 200);
    e.set_hover(false, 1000);
    assert_eq!(1, single(&e).count());
}
#[test]
fn seen_ids_survive_removal_until_the_stale_limit() {
    let mut e = BannerEngine::default();
    let mut removed = n("a", "x", 0);
    e.arrive(removed.clone(), FIVE, 0);
    e.arrive(n("b", "y", 0), FIVE, 0);
    assert_eq!(2, e.seen_count());
    e.remove(removed.id, None);
    assert_eq!(2, e.seen_count());
    removed.created = 1000;
    e.arrive(removed.clone(), FIVE, 1000);
    assert!(!e.cards.iter().any(|c| c.latest().id == removed.id));
    e.tick(601500);
    assert_eq!(0, e.seen_count());
}
#[test]
fn summaries_released_during_hover_wait_for_the_pointer_then_merge_with_queued_arrivals() {
    let mut e = BannerEngine::default();
    e.resumed(0);
    for app in ["A", "B", "C", "D"] {
        e.arrive(n(app, "held", 500), FIVE, 1000);
    }
    e.set_hover(true, 2000);
    e.tick(3000);
    assert!(e.cards.is_empty());
    assert_eq!(4, e.waiting_count());
    e.arrive(n("D", "during hover", 4000), FIVE, 4000);
    e.arrive(n("E", "during hover", 4000), FIVE, 4000);
    e.set_hover(false, 5000);
    assert_eq!(vec!["C", "B", "A"], names(&e));
    assert_eq!(2, e.waiting_count());
    e.tick(10000);
    assert_eq!(vec!["E", "D"], names(&e));
    assert_eq!(2, e.cards[1].count());
}
#[test]
fn hover_freezes_promotion_even_when_slots_free_up() {
    let mut e = BannerEngine::default();
    resume_batch(&mut e, &["A", "B", "C", "D"]);
    e.set_hover(true, 3500);
    e.dismiss(e.cards[0].id);
    e.tick(4000);
    assert_eq!(2, e.cards.len());
    e.set_hover(false, 6000);
    assert_eq!(3, e.cards.len());
    assert_eq!("D", e.cards[0].app_name());
}
#[test]
fn removal_reaches_held_waiting_and_queued_notices() {
    let mut e = BannerEngine::default();
    let held = n("A", "held", 0);
    e.resumed(0);
    e.arrive(held.clone(), FIVE, 500);
    for app in ["B", "C", "D"] {
        e.arrive(n(app, "x", 0), FIVE, 500);
    }
    e.remove(held.id, None);
    e.tick(3000);
    assert!(!e.cards.iter().any(|c| c.app_name() == "A"));
    assert_eq!(0, e.waiting_count());
}
#[test]
fn removal_while_hovering_keeps_the_card_until_the_pointer_leaves() {
    let mut e = BannerEngine::default();
    let gone = n("A", "withdrawn", 0);
    e.arrive(gone.clone(), FIVE, 0);
    e.arrive(n("B", "stays", 0), FIVE, 0);
    e.set_hover(true, 1000);
    let v = e.version;
    e.remove(gone.id, Some(1500));
    assert_eq!(2, e.cards.len());
    assert_eq!(v, e.version);
    e.tick(30000);
    assert_eq!(2, e.cards.len());
    e.set_hover(false, 30000);
    assert_eq!(vec!["B"], names(&e));
    assert!(e.version > v);
}
#[test]
fn removal_while_hovering_takes_one_notice_off_a_group_when_the_pointer_leaves() {
    let mut e = BannerEngine::default();
    let first = n("A", "one", 0);
    e.arrive(first.clone(), FIVE, 0);
    e.arrive(n("A", "two", 500), FIVE, 500);
    e.set_hover(true, 1000);
    e.remove(first.id, None);
    assert_eq!(2, e.cards[0].count());
    e.set_hover(false, 2000);
    assert_eq!(
        vec!["two"],
        e.cards[0]
            .items
            .iter()
            .map(|n| n.title.as_str())
            .collect::<Vec<_>>()
    );
}
#[test]
fn removal_of_a_notice_dismissed_meanwhile_is_harmless() {
    let mut e = BannerEngine::default();
    let mut gone = n("A", "dismissed then withdrawn", 0);
    e.arrive(gone.clone(), FIVE, 0);
    e.arrive(n("B", "stays", 0), FIVE, 0);
    e.set_hover(true, 1000);
    e.remove(gone.id, Some(1200));
    e.dismiss(single_matching(&e, |c| c.app_name() == "A").id);
    assert_eq!(vec!["B"], names(&e));
    e.set_hover(false, 2000);
    assert_eq!(vec!["B"], names(&e));
    gone.created = 2000;
    e.arrive(gone, FIVE, 2000);
    assert_eq!(vec!["B"], names(&e));
}
#[test]
fn removal_of_a_queued_arrival_while_hovering_drops_it() {
    let mut e = BannerEngine::default();
    e.arrive(n("A", "shown", 0), FIVE, 0);
    e.set_hover(true, 1000);
    let queued = n("B", "queued", 1000);
    e.arrive(queued.clone(), FIVE, 1000);
    e.remove(queued.id, Some(1500));
    e.set_hover(false, 2000);
    assert_eq!(vec!["A"], names(&e));
}
#[test]
fn a_policy_change_still_removes_cards_under_the_pointer() {
    let mut e = BannerEngine::default();
    e.arrive(n("A", "muted", 0), FIVE, 0);
    e.arrive(n("B", "stays", 0), FIVE, 0);
    e.set_hover(true, 1000);
    e.filter(|n| n.group_key.app_id != "A");
    assert_eq!(vec!["B"], names(&e));
}
// Engine-focused cases from RefinementTests.cs.
fn refinement_n(id: u32, app: &str, created: i64) -> Notice {
    Notice::new(
        id,
        app,
        app,
        "message",
        "",
        created,
        GroupKey::new(app, None),
    )
}
#[test]
fn away_hides_visible_and_hover_queued_cards_then_summarizes_every_app() {
    let mut e = BannerEngine::default();
    e.arrive(refinement_n(1, "app", 0), FIVE, 0);
    e.set_hover(true, 0);
    e.arrive(refinement_n(2, "app", 0), FIVE, 0);
    e.set_away(true, 60000);
    assert!(e.cards.is_empty());
    assert!(!e.is_hovering());
    e.arrive(refinement_n(3, "other", 61000), FIVE, 61000);
    e.tick(3_600_000);
    assert!(e.cards.is_empty());
    e.set_away(false, 3_600_000);
    assert_eq!(2, e.cards.len());
    assert_eq!(2, single_matching(&e, |c| c.app_id() == "app").count());
    assert_eq!(1, single_matching(&e, |c| c.app_id() == "other").count());
    assert!(
        e.cards
            .iter()
            .all(|c| c.expires_at == Some(3_600_000 + FIVE))
    );
}
#[test]
fn away_removals_are_not_replayed_and_overflow_waits_even_after_long_absence() {
    let mut e = BannerEngine::default();
    e.set_away(true, 0);
    for i in 1..=5 {
        e.arrive(refinement_n(i, &format!("app{i}"), 0), FIVE, 0);
    }
    e.remove(5, None);
    e.set_away(false, 7_200_000);
    assert_eq!(3, e.cards.len());
    assert_eq!(1, e.waiting_count());
    e.tick(7_200_000 + FIVE);
    assert_eq!("app4", single(&e).app_id());
}
#[test]
fn waiting_away_summary_keeps_old_messages_when_a_fresh_arrival_merges() {
    let mut e = BannerEngine::default();
    e.set_away(true, 0);
    for i in 1..=4 {
        e.arrive(refinement_n(i, &format!("app{i}"), 0), FIVE, 0);
    }
    let returned = 7_200_000;
    e.set_away(false, returned);
    e.tick(returned);
    e.arrive(refinement_n(4, "app4", returned), FIVE, returned);
    e.arrive(refinement_n(5, "app4", returned), FIVE, returned);
    e.tick(returned + FIVE);
    assert_eq!(2, single(&e).count());
}
#[test]
fn policy_change_removes_private_notices_before_returning() {
    let mut e = BannerEngine::default();
    e.set_away(true, 0);
    e.arrive(refinement_n(1, "app", 0), FIVE, 0);
    e.arrive(refinement_n(2, "keep", 0), FIVE, 0);
    e.filter(|n| n.app_id == "keep");
    e.set_away(false, 120000);
    assert_eq!("keep", single(&e).app_id());
}
#[test]
fn muting_filters_visible_waiting_hover_queued_and_resume_held_notices() {
    use banners::rules::{AppRule, RuleBook};
    use std::collections::BTreeMap;
    let mut rules = RuleBook::new(AppSettings {
        apps: ["A", "B", "C", "D", "E", "F"]
            .into_iter()
            .map(|app| (app.into(), AppRule::default()))
            .collect::<BTreeMap<_, _>>(),
        ..Default::default()
    });
    let mut e = BannerEngine::default();
    e.resumed(0);
    for app in ["A", "B", "C", "D"] {
        e.arrive(
            refinement_n(u32::from(app.as_bytes()[0] - b'A' + 1), app, 1000),
            FIVE,
            1000,
        );
    }
    e.tick(3000);
    e.set_hover(true, 3100);
    e.arrive(refinement_n(5, "E", 3100), FIVE, 3100);
    e.resumed(3200);
    e.arrive(refinement_n(6, "F", 3200), FIVE, 3200);
    for app in ["B", "D", "E", "F"] {
        rules.mute(GroupKey::new(app, None), 3_600_000, 0);
    }
    e.filter(|n| rules.decide(n, 4000).show);
    assert_eq!(vec!["C", "A"], names(&e));
    assert_eq!(0, e.waiting_count());
    e.set_hover(false, 4000);
    e.tick(6200);
    assert_eq!(vec!["C", "A"], names(&e));
}
#[test]
fn reloading_card_limit_defers_changes_until_the_pointer_leaves() {
    let mut e = BannerEngine::default();
    for i in 1..=3 {
        e.arrive(refinement_n(i, &format!("app{i}"), 0), FIVE, 0);
    }
    e.set_hover(true, 0);
    e.update_options(EngineOptions {
        max_cards: 1,
        ..e.options.clone()
    });
    e.tick(0);
    assert_eq!(3, e.cards.len());
    e.set_hover(false, 0);
    e.tick(0);
    single(&e);
}
#[test]
fn away_dismiss_all_clears_the_private_batch() {
    let mut e = BannerEngine::default();
    e.set_away(true, 0);
    e.arrive(refinement_n(1, "app", 0), FIVE, 0);
    e.dismiss_all();
    e.set_away(false, 120000);
    assert!(e.cards.is_empty());
}
#[test]
fn same_id_replacement_after_removal_or_dismissal_does_not_get_another_card() {
    let mut e = BannerEngine::default();
    e.arrive(refinement_n(1, "app", 0), FIVE, 0);
    e.remove(1, None);
    let mut replacement = refinement_n(1, "app", 1000);
    replacement.title = "replacement".into();
    e.arrive(replacement, FIVE, 1000);
    assert!(e.cards.is_empty());
    e.arrive(refinement_n(2, "app", 0), FIVE, 0);
    e.dismiss(e.cards[0].id);
    let mut replacement = refinement_n(2, "app", 0);
    replacement.title = "replacement".into();
    e.arrive(replacement, FIVE, 0);
    assert!(e.cards.is_empty());
}
#[test]
fn removal_before_async_arrival_also_leaves_a_replacement_tombstone() {
    let mut e = BannerEngine::default();
    e.remove(1, Some(0));
    e.arrive(refinement_n(1, "app", 0), FIVE, 0);
    assert!(e.cards.is_empty());
}
#[test]
fn ignored_native_first_toast_cannot_replay_after_all_apps_enrolls_it() {
    let mut e = BannerEngine::default();
    e.ignore(&refinement_n(1, "app", 0));
    e.arrive(refinement_n(1, "app", 0), FIVE, 0);
    assert!(e.cards.is_empty());
    e.arrive(refinement_n(2, "app", 0), FIVE, 0);
    single(&e);
}

#[test]
fn next_deadline_sleeps_when_idle_and_respects_hover_and_withdrawal_boundaries() {
    let mut engine = BannerEngine::default();
    assert_eq!(None, engine.next_deadline(0));
    let notice = n("a", "message", 0);
    engine.arrive(notice.clone(), FIVE, 0);
    assert_eq!(Some(5000), engine.next_deadline(0));
    engine.set_hover(true, 1000);
    assert_eq!(None, engine.next_deadline(1000));
    engine.withdraw(notice.id, 1000);
    assert_eq!(Some(1501), engine.next_deadline(1000));
    engine.tick(1501);
    assert_eq!(None, engine.next_deadline(1501));
    engine.set_hover(false, 2000);
    assert!(engine.cards.is_empty());
    assert_eq!(None, engine.next_deadline(2000));
}

#[test]
fn next_deadline_tracks_collapse_resume_and_away_without_polling() {
    let mut engine = BannerEngine::default();
    engine.arrive(n("a", "message", 0), FIVE, 0);
    engine.set_hover(true, 1000);
    engine.set_expanded(engine.cards[0].id, 1000);
    engine.set_hover(false, 2000);
    assert_eq!(Some(2400), engine.next_deadline(2000));
    engine.tick(2400);
    assert_eq!(Some(7000), engine.next_deadline(2400));
    engine.resumed(3000);
    assert_eq!(Some(6000), engine.next_deadline(3000));
    engine.set_away(true, 4000);
    assert_eq!(None, engine.next_deadline(4000));
}

#[test]
fn picture_ownership_survives_hover_away_and_resume_queues() {
    let mut e = BannerEngine::default();
    e.set_hover(true, 0);
    let notice = n("app", "picture", 0);
    let id = notice.id;
    e.arrive(notice, FIVE, 0);
    assert!(e.retained_notice_ids().contains(&id));
    e.set_hover(false, 1);
    assert!(e.retained_notice_ids().contains(&id));
    e.set_away(true, 2);
    let away = n("other", "away picture", 3);
    let away_id = away.id;
    e.arrive(away, FIVE, 3);
    assert!(e.retained_notice_ids().contains(&away_id));
    e.set_away(false, 4);
    assert!(e.retained_notice_ids().contains(&away_id));
    e.dismiss_all();
    assert!(e.retained_notice_ids().is_empty());
    assert!(e.seen_count() > 0);
}

#[test]
fn picture_ownership_includes_automatic_holds() {
    let mut e = BannerEngine::default();
    for time in [0, 10, 20] {
        e.arrive(n("app", "dismiss", time), FIVE, time);
        e.dismiss_by_gesture(e.cards[0].id, None, time, true);
    }
    let notice = n("app", "held picture", 30);
    let id = notice.id;
    e.arrive(notice, FIVE, 30);
    assert!(e.retained_notice_ids().contains(&id));
    e.dismiss_all();
    assert!(!e.retained_notice_ids().contains(&id));
}

#[test]
fn ignored_ids_accumulate_during_quiet_but_are_pruned_by_away_ticks() {
    const STALE_AFTER_MS: i64 = 10;
    const EVENT_GAP_MS: i64 = 100;
    const EVENTS_PER_PERIOD: u32 = 5_000;

    let mut engine = BannerEngine::new(EngineOptions {
        stale_after: STALE_AFTER_MS,
        ..EngineOptions::default()
    });

    // Quiet is controlled outside the engine, so model it by withholding ticks.
    // Seen-only IDs accumulate until the normal engine tick resumes.
    for offset in 0..EVENTS_PER_PERIOD {
        let created = i64::from(offset) * EVENT_GAP_MS;
        engine.ignore(&refinement_n(offset + 1, "ignored-quiet", created));
    }
    assert_eq!(EVENTS_PER_PERIOD as usize, engine.seen_count());

    let quiet_end = i64::from(EVENTS_PER_PERIOD - 1) * EVENT_GAP_MS + STALE_AFTER_MS + 1;
    engine.tick(quiet_end);
    assert_eq!(0, engine.seen_count());

    engine.set_away(true, quiet_end);
    let away_ids_start = EVENTS_PER_PERIOD + 1;
    let mut last_away_event = quiet_end;
    for offset in 0..EVENTS_PER_PERIOD {
        last_away_event = quiet_end + (i64::from(offset) + 1) * EVENT_GAP_MS;
        engine.ignore(&refinement_n(
            away_ids_start + offset,
            "ignored-away",
            last_away_event,
        ));
        engine.tick(last_away_event);
    }

    // These events span many stale windows; away ticks prune the ids that are neither fresh
    // nor held, so the set never held more than the ones inside one stale window.
    assert_eq!(1, engine.seen_count());
    let away_now = last_away_event + STALE_AFTER_MS + 1;
    engine.tick(away_now);
    assert_eq!(0, engine.seen_count());
    assert!(engine.cards.is_empty());

    let held = refinement_n(away_ids_start + EVENTS_PER_PERIOD, "held-away", away_now);
    let held_id = held.id;
    assert!(engine.arrive(held, FIVE, away_now));
    assert!(engine.cards.is_empty());

    // The duplicate itself is fresh, while the original held ID has crossed a stale window.
    let duplicate_now = away_now + STALE_AFTER_MS + 1;
    assert!(!engine.arrive(
        refinement_n(held_id, "held-away", duplicate_now),
        FIVE,
        duplicate_now,
    ));
    engine.tick(duplicate_now);
    assert!(engine.cards.is_empty());
    assert_eq!(1, engine.seen_count());
    assert_eq!(HashSet::from([held_id]), engine.retained_notice_ids());
}

#[test]
fn returning_from_away_prunes_ids_seen_without_any_tick() {
    const STALE_AFTER_MS: i64 = 10;
    const EVENT_GAP_MS: i64 = 100;
    const EVENTS: u32 = 1_000;

    let mut engine = BannerEngine::new(EngineOptions {
        stale_after: STALE_AFTER_MS,
        ..EngineOptions::default()
    });
    engine.set_away(true, 0);
    for offset in 0..EVENTS {
        engine.ignore(&refinement_n(
            offset + 1,
            "ignored-away",
            i64::from(offset) * EVENT_GAP_MS,
        ));
    }
    assert_eq!(EVENTS as usize, engine.seen_count());
    engine.set_away(false, i64::from(EVENTS) * EVENT_GAP_MS);
    assert_eq!(0, engine.seen_count());
}

#[test]
fn resume_held_id_stays_deduplicated_after_it_becomes_stale() {
    const STALE_AFTER_MS: i64 = 10;
    const RESUME_AT_MS: i64 = 3_000;

    let mut engine = BannerEngine::new(EngineOptions {
        stale_after: STALE_AFTER_MS,
        ..EngineOptions::default()
    });
    engine.resumed(0);

    let notice = refinement_n(20_000, "resume-held", 0);
    let id = notice.id;
    assert!(engine.arrive(notice, FIVE, 0));
    engine.tick(STALE_AFTER_MS + 1);

    // Unlike away ticks, this active tick prunes stale-only IDs while preserving owned notices.
    assert_eq!(1, engine.seen_count());
    assert_eq!(HashSet::from([id]), engine.retained_notice_ids());
    assert!(!engine.arrive(
        refinement_n(id, "resume-held", STALE_AFTER_MS + 1),
        FIVE,
        STALE_AFTER_MS + 1,
    ));
    assert!(engine.cards.is_empty());

    engine.tick(RESUME_AT_MS);
    assert!(engine.cards.is_empty());
    assert!(engine.retained_notice_ids().is_empty());
    assert_eq!(0, engine.seen_count());
}

#[test]
fn hover_queued_id_stays_deduplicated_after_it_becomes_stale() {
    const STALE_AFTER_MS: i64 = 10;

    let mut engine = BannerEngine::new(EngineOptions {
        stale_after: STALE_AFTER_MS,
        ..EngineOptions::default()
    });
    engine.set_hover(true, 0);

    let notice = refinement_n(20_001, "hovered", 0);
    let id = notice.id;
    assert!(engine.arrive(notice, FIVE, 0));
    engine.tick(STALE_AFTER_MS + 1);

    assert_eq!(1, engine.seen_count());
    assert_eq!(HashSet::from([id]), engine.retained_notice_ids());
    assert!(!engine.arrive(
        refinement_n(id, "hovered", STALE_AFTER_MS + 1),
        FIVE,
        STALE_AFTER_MS + 1,
    ));
    assert!(engine.cards.is_empty());

    // A stale queued notice is dropped when the pointer leaves; it never surfaces later.
    engine.set_hover(false, STALE_AFTER_MS + 2);
    assert!(engine.cards.is_empty());
    assert!(engine.retained_notice_ids().is_empty());
    engine.tick(STALE_AFTER_MS + 2);
    assert_eq!(0, engine.seen_count());
}

#[test]
fn pending_withdrawal_stays_deduplicated_and_does_not_surface_after_a_stale_away_period() {
    const STALE_AFTER_MS: i64 = 10;
    const AWAY_NOW: i64 = 10_000;

    let mut engine = BannerEngine::new(EngineOptions {
        stale_after: STALE_AFTER_MS,
        ..EngineOptions::default()
    });
    let notice = refinement_n(20_002, "withdrawn", 0);
    let id = notice.id;
    assert!(engine.arrive(notice, FIVE, 0));
    engine.withdraw(id, 0);

    engine.set_away(true, 1);
    engine.tick(AWAY_NOW);
    assert!(engine.cards.is_empty());
    assert_eq!(HashSet::from([id]), engine.retained_notice_ids());
    assert!(!engine.arrive(refinement_n(id, "withdrawn", AWAY_NOW), FIVE, AWAY_NOW,));

    // Returning flushes the old withdrawal before the away summary is promoted.
    engine.set_away(false, AWAY_NOW);
    assert!(engine.cards.is_empty());
    assert!(engine.retained_notice_ids().is_empty());
    // Returning prunes the stale id; a re-arrival is still rejected as stale.
    assert_eq!(0, engine.seen_count());
    assert!(!engine.arrive(refinement_n(id, "withdrawn", 0), FIVE, AWAY_NOW));
}

#[test]
fn groups_outside_the_work_area_keep_their_lifetime_until_presented() {
    let mut engine = BannerEngine::default();
    engine.arrive(n("first", "First", 0), FIVE, 0);
    engine.arrive(n("second", "Second", 0), FIVE, 0);
    let first = engine.cards[0].id;
    let second = engine.cards[1].id;
    engine.set_presented_cards(&[first].into_iter().collect(), 0);
    engine.tick(FIVE);
    assert_eq!(engine.cards.len(), 1);
    assert_eq!(engine.cards[0].id, second);
    assert_eq!(engine.next_deadline(FIVE), None);
    engine.set_presented_cards(&[second].into_iter().collect(), FIVE * 2);
    assert_eq!(engine.cards[0].expires_at, Some(FIVE * 3));
    engine.tick(FIVE * 3 - 1);
    assert_eq!(engine.cards.len(), 1);
    engine.tick(FIVE * 3);
    assert!(engine.cards.is_empty());
}

#[test]
fn restoring_an_expanded_hovered_group_keeps_it_sticky() {
    let mut engine = BannerEngine::default();
    engine.arrive(n("first", "First", 0), FIVE, 0);
    let id = engine.cards[0].id;
    engine.set_hover(true, 1);
    engine.set_expanded(id, 1);
    engine.set_presented_cards(&Default::default(), 2);
    engine.set_presented_cards(&[id].into_iter().collect(), 100);
    assert_eq!(engine.cards[0].expires_at, None);
    engine.set_hover(false, 101);
    assert_eq!(engine.cards[0].expires_at, Some(101 + FIVE));
}
