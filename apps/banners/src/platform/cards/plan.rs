//! Pure projection and identity reuse for the fixed native-window pool.
use super::{Action, Command, Key};
use banners::{
    engine::Card,
    notices::{GroupKey, Notice},
};

/// The "+N more" row's card id. Engine card ids count up from 1 (engine.rs `next_id`).
pub(super) const OVERFLOW_CARD_ID: i64 = 0;

/// Retire explicit removals before the hover guard, without projecting or moving
/// surviving cards. A surviving fan notice can still need folding on pointer leave.
pub(super) fn removed_from_snapshot(key: Key, cards: &[Card]) -> bool {
    key.card != OVERFLOW_CARD_ID
        && !cards.iter().any(|card| {
            card.id == key.card
                && key
                    .notice
                    .is_none_or(|id| card.items.iter().any(|n| n.id == id))
        })
}
// The row's single notice. It is never looked up in the engine, and reconcile paints it
// without a picture, so a Windows toast id can't be confused with it.
const OVERFLOW_NOTICE_ID: u32 = 0;
// The row is Banners' own: its header names the app, and no notifier uses this app id,
// so no app logo is found and the tile shows Banners' initial.
const OVERFLOW_APP_ID: &str = "Banners";
const OVERFLOW_APP_NAME: &str = "Banners";

pub(super) fn overflow_text(hidden: usize) -> String {
    format!("+{hidden} more")
}

/// The row that stands in for notices the stack has no room for. It is styled like a
/// hold card: one notice whose title carries the message, with no body.
fn overflow_card(hidden: usize) -> Card {
    let key = GroupKey::new(OVERFLOW_APP_ID, None);
    let notice = Notice::new(
        OVERFLOW_NOTICE_ID,
        OVERFLOW_APP_ID,
        OVERFLOW_APP_NAME,
        overflow_text(hidden),
        "",
        0,
        key.clone(),
    );
    Card::new(OVERFLOW_CARD_ID, key, vec![notice], 0, None, 0)
}

/// What a gesture on the "+N more" row means: any open or expand shows the rest in
/// Notification Center, the same recovery surface a fan's tail opens. Dismissing,
/// muting, or handing back has no single app to act on, so those do nothing.
pub(super) fn overflow_action(action: Action) -> Option<Action> {
    let on_overflow = match &action {
        Action::Dismiss(id, _)
        | Action::Activate(id, _)
        | Action::Expand(id)
        | Action::Command(id, _) => *id == OVERFLOW_CARD_ID,
    };
    if !on_overflow {
        return Some(action);
    }
    match action {
        Action::Activate(..) | Action::Expand(_) | Action::Command(_, Command::Center) => {
            Some(Action::Command(OVERFLOW_CARD_ID, Command::Center))
        }
        Action::Dismiss(..) | Action::Command(..) => None,
    }
}

pub(super) struct SlotIdentity {
    pub key: Option<Key>,
    pub exiting: bool,
    pub visible_y: i32,
}

/// Reuse the collapsed group surface for its featured fan item, and the foremost
/// surviving fan surface on collapse. This runs only after the hover guard.
pub(super) fn plan_slots(cards: &[Card], slots: &[SlotIdentity]) -> Vec<Option<Key>> {
    let mut keys: Vec<_> = slots.iter().map(|s| s.key).collect();
    for card in cards {
        let group = Key {
            card: card.id,
            notice: None,
        };
        if card.is_expanded && card.count() > 1 {
            if let Some(index) = keys.iter().position(|k| *k == Some(group)) {
                keys[index] = Some(Key {
                    card: card.id,
                    notice: Some(card.featured().id),
                });
            }
        } else if !keys.contains(&Some(group))
            && let Some(index) = (0..slots.len())
                .filter(|i| keys[*i].is_some_and(|k| k.card == card.id) && !slots[*i].exiting)
                .min_by_key(|i| slots[*i].visible_y)
        {
            keys[index] = Some(group);
        }
    }
    keys
}

/// Keep one surface for every group before growing any fan. When the pool or work
/// area can't hold all expanded notices or groups, the last surfaces give way to a
/// "+N more" row whose N counts every notice left off the stack.
pub(super) fn project_cards<E>(
    cards: &[Card],
    capacity: usize,
    available_height: i32,
    scale: f64,
    gap: i32,
    mut measure: impl FnMut(&Card) -> Result<f64, E>,
) -> Result<Vec<(Key, Card)>, E> {
    let total: usize = cards.iter().map(Card::count).sum();
    let cards = &cards[..cards.len().min(capacity)];
    let mut height_px = |card: &Card| -> Result<i32, E> {
        let sheets = card.count().saturating_sub(1).min(2);
        let below = if sheets > 0 {
            banners::placement::stack_geometry::SHEET_BELOW[sheets - 1]
        } else {
            0.
        };
        Ok(((measure(card)? + below) * scale).ceil() as i32)
    };
    let mut limits = vec![1; cards.len()];
    let mut projected = project_limits(cards, &limits);
    // Reserve the row while growing a partial fan, so extra notices from an early
    // group cannot evict a later group's only surface merely to make room for it.
    // Its height doesn't depend on the digits; measure with the largest count.
    let row_height = height_px(&overflow_card(total))?;
    for (index, card) in cards.iter().enumerate() {
        if !card.is_expanded {
            continue;
        }
        while limits[index] < card.count() && projected.len() < capacity {
            limits[index] += 1;
            let candidate = project_limits(cards, &limits);
            let mut height = gap * candidate.len().saturating_sub(1) as i32;
            for (_, card) in &candidate {
                height += height_px(card)?;
            }
            let needs_row = candidate.iter().map(|(_, c)| c.count()).sum::<usize>() < total;
            let surfaces = candidate.len() + usize::from(needs_row);
            if needs_row {
                height += gap + row_height;
            }
            if surfaces > capacity || height > available_height {
                limits[index] -= 1;
                break;
            }
            projected = candidate;
        }
    }
    let mut heights = vec![];
    for (_, card) in &projected {
        heights.push(height_px(card)?);
    }
    let represented: usize = projected.iter().map(|(_, c)| c.count()).sum();
    if represented == total && stacked_height(&heights, gap) <= available_height {
        return Ok(projected);
    }
    // If the collapsed groups alone don't fit, replace their suffix with the row.
    let mut kept = projected.len().min(capacity.saturating_sub(1));
    while kept > 0 && stacked_height(&heights[..kept], gap) + gap + row_height > available_height {
        kept -= 1;
    }
    let hidden = total
        - projected[..kept]
            .iter()
            .map(|(_, c)| c.count())
            .sum::<usize>();
    projected.truncate(kept);
    projected.push((
        Key {
            card: OVERFLOW_CARD_ID,
            notice: None,
        },
        overflow_card(hidden),
    ));
    Ok(projected)
}

/// Pixel height of surfaces stacked with `gap` between them, as placement::stack lays them.
fn stacked_height(heights: &[i32], gap: i32) -> i32 {
    heights.iter().sum::<i32>() + gap * heights.len().saturating_sub(1) as i32
}

fn project_limits(cards: &[Card], limits: &[usize]) -> Vec<(Key, Card)> {
    let mut desired = vec![];
    for (card, &limit) in cards.iter().zip(limits) {
        if card.is_expanded && card.count() > 1 {
            let fan = card.fan_items();
            for notice in fan.iter().take(limit) {
                // A fan surface needs the group metadata and this one notice only.
                // Cloning the whole card first would copy every picture in the group.
                let single = Card {
                    id: card.id,
                    key: card.key.clone(),
                    items: vec![(*notice).clone()],
                    last_arrival: card.last_arrival,
                    expires_at: card.expires_at,
                    lifetime: card.lifetime,
                    is_expanded: false,
                    sender: card.sender.clone(),
                    own: card.own.clone(),
                    time_sample: card.time_sample,
                };
                desired.push((
                    Key {
                        card: card.id,
                        notice: Some(single.featured().id),
                    },
                    single,
                ));
            }
        } else {
            desired.push((
                Key {
                    card: card.id,
                    notice: None,
                },
                card.clone(),
            ));
        }
    }
    desired
}

#[cfg(test)]
mod tests {
    use super::*;
    use banners::{
        engine::Own,
        notices::{GroupKey, Notice},
    };
    fn card() -> Card {
        let key = GroupKey::new("app", None);
        Card::new(
            7,
            key.clone(),
            (1..=3)
                .map(|id| Notice::new(id, "app", "App", "Title", "Body", id as i64, key.clone()))
                .collect(),
            3,
            None,
            5000,
        )
    }
    #[test]
    fn hover_keeps_source_removals_but_retires_gesture_dismissals_immediately() {
        let mut engine = banners::engine::BannerEngine::default();
        let notice = card().items[0].clone();
        engine.arrive(notice.clone(), 5000, 3);
        let key = Key {
            card: engine.cards[0].id,
            notice: None,
        };
        engine.set_hover(true, 4);
        engine.remove(notice.id, Some(5));
        assert!(!removed_from_snapshot(key, &engine.cards));
        engine.dismiss_by_gesture(key.card, None, 6, false);
        assert!(engine.is_hovering());
        assert!(removed_from_snapshot(key, &engine.cards));
    }

    #[test]
    fn fan_dismissal_retires_only_the_removed_notice_and_preserves_collapse_candidates() {
        let mut card = card();
        card.items.retain(|n| n.id != 2);
        let keys = [None, Some(1), Some(2), Some(3)].map(|notice| Key {
            card: card.id,
            notice,
        });
        let cards = [card];
        assert_eq!(
            keys.map(|k| removed_from_snapshot(k, &cards)),
            [false, false, true, false]
        );
        assert!(keys.into_iter().all(|k| removed_from_snapshot(k, &[])));
        assert!(!removed_from_snapshot(
            Key {
                card: OVERFLOW_CARD_ID,
                notice: None
            },
            &[]
        ));
    }
    #[test]
    fn fan_projection_reuses_featured_group_and_respects_pool_capacity() {
        let mut card = card();
        card.is_expanded = true;
        let group = Key {
            card: card.id,
            notice: None,
        };
        let slots = [SlotIdentity {
            key: Some(group),
            exiting: false,
            visible_y: 0,
        }];
        let keys = plan_slots(std::slice::from_ref(&card), &slots);
        assert_eq!(
            keys,
            [Some(Key {
                card: card.id,
                notice: Some(3)
            })]
        );
        let projected = project_cards(&[card], 2, 1000, 1., 9, |_| Ok::<_, ()>(100.)).unwrap();
        assert_eq!(projected.len(), 2);
        assert_eq!(projected[0].0, keys[0].unwrap());
        assert_eq!(projected[0].1.items.len(), 1);
        assert_eq!(projected[1].0.card, OVERFLOW_CARD_ID);
        assert_eq!(projected[1].1.featured().title, "+2 more");
    }

    #[test]
    fn fan_projection_copies_only_each_notice_and_preserves_card_metadata() {
        let mut card = card();
        card.is_expanded = true;
        card.sender = Some("Ana".into());
        card.time_sample = Some(60_000);
        card.own = Some(Own::Pause(GroupKey::new("resume", None)));

        let projected = project_limits(&[card.clone()], &[3]);
        assert_eq!(projected.len(), 3);
        for (_, single) in &projected {
            assert_eq!(single.id, card.id);
            assert_eq!(single.key, card.key);
            assert_eq!(single.last_arrival, card.last_arrival);
            assert_eq!(single.expires_at, card.expires_at);
            assert_eq!(single.lifetime, card.lifetime);
            assert_eq!(single.sender, card.sender);
            assert_eq!(single.own, card.own);
            assert_eq!(single.time_sample, card.time_sample);
            assert!(!single.is_expanded);
            assert_eq!(single.items.len(), 1);
        }
        assert_eq!(
            projected
                .iter()
                .map(|(_, single)| single.featured().id)
                .collect::<Vec<_>>(),
            [3, 2, 1]
        );
    }
    #[test]
    fn collapse_chooses_foremost_non_exiting_surface_without_touching_other_groups() {
        let card = card();
        let fan = |id| Key {
            card: card.id,
            notice: Some(id),
        };
        let other = Key {
            card: 99,
            notice: None,
        };
        let slots = [
            SlotIdentity {
                key: Some(fan(1)),
                exiting: true,
                visible_y: 0,
            },
            SlotIdentity {
                key: Some(fan(2)),
                exiting: false,
                visible_y: 40,
            },
            SlotIdentity {
                key: Some(fan(3)),
                exiting: false,
                visible_y: 20,
            },
            SlotIdentity {
                key: Some(other),
                exiting: false,
                visible_y: 5,
            },
        ];
        assert_eq!(
            plan_slots(std::slice::from_ref(&card), &slots),
            [
                Some(fan(1)),
                Some(fan(2)),
                Some(Key {
                    card: card.id,
                    notice: None
                }),
                Some(other)
            ]
        );
        let group = project_cards(&[card], 4, 1000, 1., 9, |_| Ok::<_, ()>(100.)).unwrap();
        assert_eq!(group.len(), 1);
        assert_eq!(group[0].1.items.len(), 3);
    }
}

#[cfg(test)]
mod overflow_tests {
    use super::*;
    use banners::notices::{GroupKey, Notice};
    fn group(id: i64, count: u32) -> Card {
        let key = GroupKey::new(format!("app{id}"), None);
        let mut card = Card::new(
            id,
            key.clone(),
            (1..=count)
                .map(|n| Notice::new(n, "app", "App", "Title", "Body", n as i64, key.clone()))
                .collect(),
            0,
            None,
            5000,
        );
        card.is_expanded = true;
        card
    }
    #[test]
    fn a_full_pool_ends_with_an_honest_count_instead_of_a_folded_tail() {
        let cards = [group(1, 20), group(2, 2), group(3, 1)];
        let projected = project_cards(&cards, 5, 1000, 1., 9, |_| Ok::<_, ()>(100.)).unwrap();
        assert_eq!(projected.len(), 5);
        assert_eq!(projected[4].0.card, OVERFLOW_CARD_ID);
        assert_eq!(projected[4].1.featured().title, "+19 more");
        assert!(projected[..4].iter().all(|(_, c)| c.count() == 1));
        assert!(
            cards
                .iter()
                .all(|card| projected.iter().any(|(key, _)| key.card == card.id))
        );
    }
    #[test]
    fn overflow_row_does_not_borrow_a_filler_notice_identity() {
        let mut card = group(1, 4);
        card.items[3].body.clear();
        card.items[3].title.clear();
        let projected = project_cards(&[card], 2, 1000, 1., 9, |_| Ok::<_, ()>(100.)).unwrap();
        assert_eq!(projected[0].0.notice, Some(projected[0].1.featured().id));
        assert_eq!(projected[1].0.card, OVERFLOW_CARD_ID);
        assert_eq!(projected[1].1.featured().title, "+3 more");
    }
    #[test]
    fn vertical_budget_includes_sheets_and_physical_pixel_rounding() {
        let cards = [group(1, 10), group(2, 1)];
        let projected = project_cards(&cards, 8, 350, 1.25, 9, |_| Ok::<_, ()>(100.)).unwrap();
        // Three cards plus their gaps would exceed the work area at this DPI.
        assert_eq!(projected.len(), 2);
        assert_eq!(projected[0].1.count(), 1);
        assert_eq!(projected[1].0.card, OVERFLOW_CARD_ID);
        assert_eq!(projected[1].1.featured().title, "+10 more");
    }
}

#[cfg(test)]
mod more_row_tests {
    use super::*;

    fn group(id: i64, count: u32, expanded: bool) -> Card {
        let key = GroupKey::new(format!("app{id}"), None);
        let mut card = Card::new(
            id,
            key.clone(),
            (1..=count)
                .map(|n| Notice::new(n, "app", "App", "Title", "Body", n as i64, key.clone()))
                .collect(),
            0,
            None,
            5000,
        );
        card.is_expanded = expanded;
        card
    }
    // Real cards measure 100 DIP and the row 50, so sheets and the row's size both matter.
    fn measure(card: &Card) -> Result<f64, ()> {
        Ok(if card.id == OVERFLOW_CARD_ID {
            50.
        } else {
            100.
        })
    }
    fn more_row(projected: &[(Key, Card)]) -> Option<String> {
        let (key, card) = projected.last()?;
        (key.card == OVERFLOW_CARD_ID).then(|| card.featured().title.clone())
    }
    fn shown_notices(projected: &[(Key, Card)]) -> usize {
        projected
            .iter()
            .filter(|(key, _)| key.card != OVERFLOW_CARD_ID)
            .map(|(_, card)| card.count())
            .sum()
    }

    #[test]
    fn everything_fitting_adds_no_row() {
        let cards = [group(1, 1, false), group(2, 1, false)];
        let projected = project_cards(&cards, 5, 1000, 1., 9, measure).unwrap();
        assert_eq!(projected.len(), 2);
        assert_eq!(more_row(&projected), None);
    }

    #[test]
    fn groups_beyond_the_pool_are_counted_in_the_row() {
        let cards = [
            group(1, 1, false),
            group(2, 2, false),
            group(3, 1, false),
            group(4, 3, false),
            group(5, 1, false),
        ];
        let projected = project_cards(&cards, 3, 10_000, 1., 9, measure).unwrap();
        // Two groups and the row fill the three surfaces; groups 3-5 hold 5 notices.
        assert_eq!(projected.len(), 3);
        assert_eq!(projected[0].0.card, 1);
        assert_eq!(projected[1].0.card, 2);
        assert_eq!(more_row(&projected).as_deref(), Some("+5 more"));
    }

    #[test]
    fn groups_below_the_work_area_are_counted_in_the_row() {
        let cards = [
            group(1, 1, false),
            group(2, 1, false),
            group(3, 4, false),
            group(4, 1, false),
        ];
        // Card 3 carries two sheets (22 DIP). Three cards need 100+100+122+18 = 340 px,
        // so with the row (9 + 50) only two fit in 300 px.
        let projected = project_cards(&cards, 8, 300, 1., 9, measure).unwrap();
        assert_eq!(projected.len(), 3);
        assert_eq!(more_row(&projected).as_deref(), Some("+5 more"));
    }

    #[test]
    fn the_row_takes_the_last_surface_that_fits() {
        let cards = [group(1, 1, false), group(2, 1, false), group(3, 1, false)];
        // All three need 318 px; two plus the row need 268.
        let projected = project_cards(&cards, 8, 300, 1., 9, measure).unwrap();
        assert_eq!(projected.len(), 3);
        assert_eq!(more_row(&projected).as_deref(), Some("+1 more"));
    }

    #[test]
    fn the_count_always_matches_what_the_stack_leaves_off() {
        let cards = [
            group(1, 7, true),
            group(2, 2, false),
            group(3, 1, false),
            group(4, 5, true),
            group(5, 3, false),
        ];
        let total: usize = cards.iter().map(Card::count).sum();
        for capacity in 1..=10 {
            for available in [0, 60, 150, 250, 400, 700, 2000] {
                for scale in [1., 1.5, 2.] {
                    let projected =
                        project_cards(&cards, capacity, available, scale, 9, measure).unwrap();
                    assert!(projected.len() <= capacity.max(1));
                    let hidden = more_row(&projected).map_or(0, |title| {
                        title
                            .trim_start_matches('+')
                            .trim_end_matches(" more")
                            .parse::<usize>()
                            .unwrap()
                    });
                    assert_eq!(
                        total,
                        shown_notices(&projected) + hidden,
                        "capacity {capacity}, available {available}, scale {scale}"
                    );
                }
            }
        }
    }

    #[test]
    fn the_row_opens_notification_center_and_ignores_app_commands() {
        let center = |action| {
            matches!(
                overflow_action(action),
                Some(Action::Command(OVERFLOW_CARD_ID, Command::Center))
            )
        };
        assert!(center(Action::Activate(OVERFLOW_CARD_ID, None)));
        assert!(center(Action::Expand(OVERFLOW_CARD_ID)));
        assert!(center(Action::Command(OVERFLOW_CARD_ID, Command::Center)));
        assert!(overflow_action(Action::Dismiss(OVERFLOW_CARD_ID, None)).is_none());
        assert!(overflow_action(Action::Command(OVERFLOW_CARD_ID, Command::Mute)).is_none());
        assert!(overflow_action(Action::Command(OVERFLOW_CARD_ID, Command::Native)).is_none());
        // Real cards pass through untouched.
        assert!(matches!(
            overflow_action(Action::Dismiss(7, Some(3))),
            Some(Action::Dismiss(7, Some(3)))
        ));
    }
}
