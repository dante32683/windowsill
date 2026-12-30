use banners::{engine::*, notices::*};
fn n(id: u32, text: &str) -> Notice {
    Notice::new(
        id,
        "Edge!App",
        "Instagram",
        text,
        "",
        0,
        GroupKey::new("Edge!App", Some("Instagram".into())),
    )
}
fn c(items: Vec<Notice>) -> Card {
    Card::new(
        1,
        GroupKey::new("Edge!App", Some("Instagram".into())),
        items,
        0,
        None,
        5000,
    )
}
#[test]
fn featured_skips_trailing_filler() {
    let card = c(vec![
        n(1, "parinazsot sent a reel"),
        n(2, "You have unseen notifications."),
    ]);
    assert_eq!("parinazsot sent a reel", card.featured().title);
}
#[test]
fn featured_falls_back_to_newest_when_all_filler() {
    let card = c(vec![
        n(1, "You have unseen notifications."),
        n(2, "You have unseen notifications"),
    ]);
    assert_eq!(2, card.featured().id);
    assert_eq!(
        vec![2, 1],
        card.fan_items().iter().map(|n| n.id).collect::<Vec<_>>()
    );
}
#[test]
fn fan_order_starts_with_the_featured_notice_then_the_rest_newest_first() {
    let card = c(vec![
        n(1, "older useful message"),
        n(2, "You have unseen notifications."),
        n(3, "newest useful message"),
    ]);
    assert_eq!(3, card.featured().id);
    assert_eq!(
        vec![3, 2, 1],
        card.fan_items().iter().map(|n| n.id).collect::<Vec<_>>()
    );
    assert!(card.items[1].is_filler());
}
#[test]
fn late_arriving_old_notice_does_not_become_the_featured_notice() {
    let mut engine = BannerEngine::default();
    let mut recent = n(10, "newer message");
    recent.created = 2000;
    let mut delayed = n(11, "older message");
    delayed.created = 1000;
    engine.arrive(recent, 5000, 2000);
    engine.arrive(delayed, 5000, 3000);
    assert_eq!(1, engine.cards.len());
    let card = &engine.cards[0];
    assert_eq!(
        vec![11, 10],
        card.items.iter().map(|n| n.id).collect::<Vec<_>>()
    );
    assert_eq!(10, card.featured().id);
}
