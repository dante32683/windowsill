use banners::{
    engine::BannerEngine,
    notices::{GroupKey, Notice},
    relative_time::MINUTE_MS,
};
use std::collections::HashSet;

const LONG_LIFE: i64 = 10 * MINUTE_MS;

fn notice(id: u32, created: i64) -> Notice {
    Notice::new(
        id,
        "app",
        "App",
        "Title",
        "Body",
        created,
        GroupKey::new("app", None),
    )
}

#[test]
fn live_and_pause_control_cards_have_no_age_but_released_holds_do() {
    let mut e = BannerEngine::default();
    for id in 1..=3 {
        let now = i64::from(id) * 200;
        e.arrive(notice(id, now), LONG_LIFE, now);
        assert_eq!(e.cards[0].time_sample, None);
        e.dismiss_by_gesture(e.cards[0].id, None, now + 1, true);
    }
    assert!(e.cards[0].resumes.is_some());
    assert_eq!(e.cards[0].time_sample, None);
    e.arrive(notice(4, 1000), LONG_LIFE, 1000);
    e.resume(&GroupKey::new("app", None), 2000);
    let card = e.cards.iter().find(|c| c.resumes.is_none()).unwrap();
    assert_eq!(card.time_sample, Some(2000));
    assert_eq!(card.featured().created, 1000);
}

#[test]
fn away_age_refreshes_at_most_once_a_minute_and_freezes_under_hover() {
    let mut e = BannerEngine::default();
    e.set_away(true, 0);
    e.arrive(notice(1, 1), LONG_LIFE, 1);
    e.set_away(false, 1000);
    assert_eq!(e.cards[0].time_sample, Some(1000));
    assert_eq!(e.cards[0].featured().created, 1);
    let version = e.version;
    e.tick(1000 + MINUTE_MS - 1);
    assert_eq!(e.version, version);
    e.tick(1000 + MINUTE_MS);
    assert_eq!(e.cards[0].time_sample, Some(1000 + MINUTE_MS));
    e.set_hover(true, 1001 + MINUTE_MS);
    let version = e.version;
    e.tick(1000 + 3 * MINUTE_MS);
    assert_eq!(e.version, version);
    assert_eq!(e.cards[0].time_sample, Some(1000 + MINUTE_MS));
    // Expansion is allowed under hover, but must preserve the frozen time sample.
    e.set_expanded(e.cards[0].id, 1000 + 3 * MINUTE_MS);
    e.tick(1000 + 4 * MINUTE_MS);
    assert_eq!(e.cards[0].time_sample, Some(1000 + MINUTE_MS));
    e.set_hover(false, 1001 + 4 * MINUTE_MS);
    e.tick(1001 + 4 * MINUTE_MS);
    assert_eq!(e.cards[0].time_sample, Some(1001 + 4 * MINUTE_MS));
    let version = e.version;
    e.tick(1002 + 4 * MINUTE_MS);
    assert_eq!(e.version, version);
}

#[test]
fn hidden_cards_do_not_refresh_and_empty_engine_adds_no_deadline() {
    let mut e = BannerEngine::default();
    e.resumed(0);
    e.arrive(notice(1, 1), LONG_LIFE, 1);
    e.tick(3000);
    assert_eq!(e.cards[0].time_sample, Some(3000));
    e.set_presented_cards(&HashSet::new(), 3000);
    e.tick(3000 + MINUTE_MS);
    assert_eq!(e.cards[0].time_sample, Some(3000));
    e.dismiss_all();
    assert_eq!(e.next_deadline(3000 + MINUTE_MS), None);
}
