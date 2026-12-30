//! Pure notification routing. All times and durations are supplied in milliseconds.
use crate::notices::{GroupKey, Notice};
use std::collections::{HashMap, HashSet};

// C# Core/Engine/BannerEngine.cs:53-63: collapse, replacement grace, and auto-hold policy.
pub const COLLAPSE_AFTER_LEAVE: i64 = 400;
pub const WITHDRAW_GRACE: i64 = 500;
pub const HOLD_DISMISSALS: usize = 3;
pub const HOLD_WINDOW: i64 = 5_000;
pub const HOLD_DURATION: i64 = 60_000;
pub const HOLD_NOTICE_LIFETIME: i64 = 3_000;
// C# Core/Engine/EngineOptions.cs, EngineOptions.Default (all durations are milliseconds).
const DEFAULT_BURST_WINDOW_MS: i64 = 8_000;
const DEFAULT_MAX_CARDS: usize = 3;
const DEFAULT_RESUME_DELAY_MS: i64 = 3_000;
const DEFAULT_STALE_AFTER_MS: i64 = 600_000;
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EngineOptions {
    pub burst_window: i64,
    pub max_cards: usize,
    pub resume_delay: i64,
    pub stale_after: i64,
}
impl Default for EngineOptions {
    fn default() -> Self {
        Self {
            burst_window: DEFAULT_BURST_WINDOW_MS,
            max_cards: DEFAULT_MAX_CARDS,
            resume_delay: DEFAULT_RESUME_DELAY_MS,
            stale_after: DEFAULT_STALE_AFTER_MS,
        }
    }
}
/// A card of Banners' own, about an app rather than from it. It never joins a group, and swiping it away doesn't
/// count toward a hold.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Own {
    /// This app's notifications are held; a click releases them.
    Pause(GroupKey),
    /// A click on a notification couldn't open its app; a click opens Notification Center, which still has it.
    NotOpened,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Card {
    pub id: i64,
    pub key: GroupKey,
    pub items: Vec<Notice>,
    pub last_arrival: i64,
    pub expires_at: Option<i64>,
    pub lifetime: i64,
    pub is_expanded: bool,
    pub sender: Option<String>,
    pub own: Option<Own>,
    /// Relative-time sample for released holds and away summaries only. Frozen on hover.
    pub time_sample: Option<i64>,
}
impl Card {
    pub fn new(
        id: i64,
        key: GroupKey,
        items: Vec<Notice>,
        last_arrival: i64,
        expires_at: Option<i64>,
        lifetime: i64,
    ) -> Self {
        Self {
            id,
            key,
            items,
            last_arrival,
            expires_at,
            lifetime,
            is_expanded: false,
            sender: None,
            own: None,
            time_sample: None,
        }
    }
    pub fn accepts(&self, n: &Notice) -> bool {
        self.own.is_none()
            && self.key == n.group_key
            && (n.is_filler() || Self::senders_match(self.sender.as_deref(), n.sender.as_deref()))
    }
    pub fn senders_match(a: Option<&str>, b: Option<&str>) -> bool {
        match (a, b) {
            (Some(a), Some(b)) => a.eq_ignore_ascii_case(b),
            _ => true,
        }
    }
    pub fn common_sender(items: &[Notice]) -> Option<String> {
        let first = items.first()?.sender.as_ref()?;
        if items.iter().all(|n| {
            n.sender
                .as_ref()
                .is_some_and(|s| s.eq_ignore_ascii_case(first))
        }) {
            Some(first.clone())
        } else {
            None
        }
    }
    pub fn latest(&self) -> &Notice {
        self.items.last().expect("card contains a notice")
    }
    pub fn featured(&self) -> &Notice {
        self.items
            .iter()
            .rev()
            .find(|n| !n.is_filler())
            .unwrap_or_else(|| self.latest())
    }
    pub fn fan_items(&self) -> Vec<&Notice> {
        let featured = self.featured();
        std::iter::once(featured)
            .chain(self.items.iter().rev().filter(|n| n.id != featured.id))
            .collect()
    }
    pub fn count(&self) -> usize {
        self.items.len()
    }
    pub fn app_id(&self) -> &str {
        &self.key.app_id
    }
    pub fn app_name(&self) -> &str {
        &self.latest().app_name
    }
}
#[derive(Clone, Debug)]
struct Pending {
    notice: Notice,
    lifetime: i64,
    own: Option<Own>,
}
#[derive(Clone, Debug)]
struct Waiting {
    card: Card,
    lifetime: i64,
    keep_until_return: bool,
}
#[derive(Clone, Debug)]
struct Withdrawal {
    id: u32,
    key: GroupKey,
    sender: Option<String>,
    at: i64,
}
#[derive(Clone, Debug)]
struct AppHold {
    until: i64,
    app_name: String,
    items: Vec<Pending>,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HeldApp {
    pub key: GroupKey,
    pub app_name: String,
    pub until: i64,
    pub waiting: usize,
}
pub struct BannerEngine {
    pub options: EngineOptions,
    pub cards: Vec<Card>,
    pub is_away: bool,
    pub version: u64,
    hover_queue: Vec<Pending>,
    hover_removals: HashSet<u32>,
    held: Vec<Pending>,
    waiting: Vec<Waiting>,
    seen: HashMap<u32, i64>,
    withdrawn: Vec<Withdrawal>,
    gestures: HashMap<GroupKey, Vec<i64>>,
    app_holds: HashMap<GroupKey, AppHold>,
    hover_start: Option<i64>,
    unpresented: HashSet<i64>,
    hold_until: Option<i64>,
    collapse_at: Option<i64>,
    next_own_notice_id: u32,
    next_id: i64,
}
impl Default for BannerEngine {
    fn default() -> Self {
        Self::new(EngineOptions::default())
    }
}
impl BannerEngine {
    pub fn new(options: EngineOptions) -> Self {
        Self {
            options,
            cards: vec![],
            is_away: false,
            version: 0,
            hover_queue: vec![],
            hover_removals: HashSet::new(),
            held: vec![],
            waiting: vec![],
            seen: HashMap::new(),
            withdrawn: vec![],
            gestures: HashMap::new(),
            app_holds: HashMap::new(),
            hover_start: None,
            unpresented: HashSet::new(),
            hold_until: None,
            collapse_at: None,
            next_own_notice_id: u32::MAX,
            next_id: 1,
        }
    }
    pub fn update_options(&mut self, next: EngineOptions) {
        self.options = next;
    }
    pub fn is_hovering(&self) -> bool {
        self.hover_start.is_some()
    }
    /// Freeze groups with no placed surface. Restoring a group starts its full
    /// lifetime, so a small work area cannot make a notification expire unseen.
    pub fn set_presented_cards(&mut self, presented: &HashSet<i64>, now: i64) {
        for card in &mut self.cards {
            if presented.contains(&card.id)
                && self.unpresented.remove(&card.id)
                && !(card.is_expanded && self.hover_start.is_some())
            {
                card.expires_at = Some(now + card.lifetime);
            }
        }
        self.unpresented = self
            .cards
            .iter()
            .filter(|c| !presented.contains(&c.id))
            .map(|c| c.id)
            .collect();
    }
    pub fn unpresented_count(&self) -> usize {
        self.cards
            .iter()
            .filter(|c| self.unpresented.contains(&c.id))
            .count()
    }
    pub fn waiting_count(&self) -> usize {
        self.waiting.len()
    }
    pub fn seen_count(&self) -> usize {
        self.seen.len()
    }
    /// Notifications still owned by the engine, excluding deduplication tombstones.
    pub fn retained_notice_ids(&self) -> HashSet<u32> {
        self.cards
            .iter()
            .chain(self.waiting.iter().map(|w| &w.card))
            .flat_map(|c| c.items.iter().map(|n| n.id))
            .chain(
                self.hover_queue
                    .iter()
                    .chain(&self.held)
                    .map(|p| p.notice.id),
            )
            .chain(
                self.app_holds
                    .values()
                    .flat_map(|h| h.items.iter().map(|p| p.notice.id)),
            )
            .collect()
    }
    /// Next useful engine wake. Tombstones alone do not keep an idle process awake.
    pub fn next_deadline(&self, now: i64) -> Option<i64> {
        if self.is_away {
            return None;
        }
        let mut deadlines: Vec<i64> = self
            .withdrawn
            .iter()
            .map(|w| w.at + WITHDRAW_GRACE + 1)
            .collect();
        deadlines.extend(self.app_holds.values().map(|h| h.until));
        deadlines.extend(self.hold_until);
        if !self.is_hovering() {
            deadlines.extend(self.collapse_at);
            deadlines.extend(
                self.cards
                    .iter()
                    .filter(|c| !self.unpresented.contains(&c.id))
                    .filter_map(|c| c.expires_at),
            );
            if self.cards.len() > self.options.max_cards
                || (!self.waiting.is_empty() && self.cards.len() < self.options.max_cards)
            {
                deadlines.push(now);
            }
        }
        deadlines.into_iter().min().map(|time| time.max(now))
    }
    pub fn holds(&self) -> Vec<HeldApp> {
        let mut holds: Vec<_> = self
            .app_holds
            .iter()
            .map(|(key, h)| HeldApp {
                key: key.clone(),
                app_name: h.app_name.clone(),
                until: h.until,
                waiting: h.items.len(),
            })
            .collect();
        holds.sort_by_key(|h| h.until);
        holds
    }
    pub fn arrive(&mut self, notice: Notice, lifetime: i64, now: i64) -> bool {
        if self.is_stale(&notice, now) || self.seen.contains_key(&notice.id) {
            return false;
        }
        self.seen.insert(notice.id, notice.created);
        self.expire_holds(now);
        self.withdrawn.retain(|w| {
            !(w.key == notice.group_key
                && Card::senders_match(w.sender.as_deref(), notice.sender.as_deref())
                && now - w.at <= WITHDRAW_GRACE)
        });
        let item = Pending {
            notice,
            lifetime,
            own: None,
        };
        if let Some(hold) = self.app_holds.get_mut(&item.notice.group_key) {
            hold.items.push(item);
        } else if self.is_away || self.hold_until.is_some() {
            self.held.push(item);
        } else if self.is_hovering() {
            self.hover_queue.push(item);
        } else {
            self.place(item, now);
        }
        true
    }
    pub fn ignore(&mut self, notice: &Notice) {
        self.seen.entry(notice.id).or_insert(notice.created);
    }
    pub fn dismiss(&mut self, card_id: i64) -> bool {
        let before = self.cards.len();
        self.cards.retain(|c| c.id != card_id);
        if before == self.cards.len() {
            false
        } else {
            self.version += 1;
            true
        }
    }
    pub fn dismiss_notice(&mut self, card_id: i64, notification_id: u32) -> bool {
        let Some(i) = self.cards.iter().position(|c| c.id == card_id) else {
            return false;
        };
        let before = self.cards[i].items.len();
        self.cards[i].items.retain(|n| n.id != notification_id);
        if before == self.cards[i].items.len() {
            return false;
        }
        if self.cards[i].items.is_empty() {
            self.cards.remove(i);
        }
        self.version += 1;
        true
    }
    pub fn dismiss_by_gesture(
        &mut self,
        card_id: i64,
        notification_id: Option<u32>,
        now: i64,
        auto_hold: bool,
    ) -> bool {
        let Some(card) = self.cards.iter().find(|c| c.id == card_id).cloned() else {
            return false;
        };
        self.expire_holds(now);
        let removed = if let Some(id) = notification_id {
            self.dismiss_notice(card_id, id)
        } else {
            self.dismiss(card_id)
        };
        if !removed || !auto_hold || card.own.is_some() || self.app_holds.contains_key(&card.key) {
            return false;
        }
        let recent = self.gestures.entry(card.key.clone()).or_default();
        recent.retain(|t| now - t <= HOLD_WINDOW);
        recent.push(now);
        if recent.len() < HOLD_DISMISSALS {
            return false;
        }
        self.gestures.remove(&card.key);
        self.start_hold(card, now);
        true
    }
    fn start_hold(&mut self, card: Card, now: i64) {
        self.app_holds.insert(
            card.key.clone(),
            AppHold {
                until: now + HOLD_DURATION,
                app_name: card.app_name().into(),
                items: vec![],
            },
        );
        if self.is_away {
            return;
        }
        self.show_own(
            &card,
            Own::Pause(card.key.clone()),
            (&hold_card(card.app_name(), HOLD_DURATION), ""),
            HOLD_NOTICE_LIFETIME,
            now,
        );
    }
    /// Says on a card that a click on `card` couldn't open its app, for as long as that app's cards stay. The card
    /// itself left at the click (design rule 6), so without this the notification would just be gone.
    pub fn not_opened(&mut self, card: &Card, now: i64) {
        // Back while away would mean a summary of an old click; the tray still has the line.
        if self.is_away {
            return;
        }
        let same =
            |own: &Option<Own>, key: &GroupKey| *own == Some(Own::NotOpened) && *key == card.key;
        self.cards.retain(|c| !same(&c.own, &c.key));
        self.hover_queue
            .retain(|p| !same(&p.own, &p.notice.group_key));
        let text = (&*open_failed(card.app_name()), "See Notification Center");
        self.show_own(card, Own::NotOpened, text, card.lifetime, now);
    }
    /// Shows a card of Banners' own about `card`'s app, or queues it until the pointer leaves the cards.
    fn show_own(
        &mut self,
        card: &Card,
        own: Own,
        (title, body): (&str, &str),
        lifetime: i64,
        now: i64,
    ) {
        let notice = Notice::new(
            self.next_own_notice_id,
            card.app_id(),
            card.app_name(),
            title,
            body,
            now,
            card.key.clone(),
        );
        self.next_own_notice_id -= 1;
        let item = Pending {
            notice,
            lifetime,
            own: Some(own),
        };
        if self.is_hovering() {
            self.hover_queue.push(item);
        } else {
            self.place(item, now);
        }
    }
    pub fn resume(&mut self, key: &GroupKey, now: i64) -> bool {
        if !self.app_holds.contains_key(key) {
            return false;
        }
        let pause = Some(Own::Pause(key.clone()));
        self.hover_queue.retain(|p| p.own != pause);
        let before = self.cards.len();
        self.cards.retain(|c| c.own != pause);
        if before != self.cards.len() {
            self.version += 1;
        }
        self.release(key, now);
        true
    }
    fn expire_holds(&mut self, now: i64) {
        let keys: Vec<_> = self
            .app_holds
            .iter()
            .filter(|(_, h)| now >= h.until)
            .map(|(key, _)| key.clone())
            .collect();
        for key in keys {
            self.release(&key, now);
        }
    }
    fn release(&mut self, key: &GroupKey, now: i64) {
        let Some(hold) = self.app_holds.remove(key) else {
            return;
        };
        if hold.items.is_empty() {
            return;
        }
        let lifetime = hold.items.last().expect("checked non-empty above").lifetime;
        let mut items: Vec<_> = hold.items.into_iter().map(|p| p.notice).collect();
        items.sort_by_key(|n| n.created);
        let mut card = Card::new(self.next_id, key.clone(), items, now, None, lifetime);
        card.time_sample = Some(now);
        self.next_id += 1;
        card.sender = Card::common_sender(&card.items);
        self.waiting.push(Waiting {
            card,
            lifetime,
            keep_until_return: false,
        });
        self.promote(now);
    }
    pub fn dismiss_all(&mut self) {
        self.hover_queue.clear();
        self.hover_removals.clear();
        self.held.clear();
        self.waiting.clear();
        self.cards.clear();
        self.withdrawn.clear();
        self.gestures.clear();
        self.app_holds.clear();
        self.version += 1;
    }
    pub fn filter(&mut self, keep: impl Fn(&Notice) -> bool) {
        let removed: HashSet<_> = self
            .all_notices()
            .into_iter()
            .filter(|n| !keep(n))
            .map(|n| n.id)
            .collect();
        for id in removed {
            self.remove_now(id);
        }
    }
    fn all_notices(&self) -> Vec<&Notice> {
        self.cards
            .iter()
            .flat_map(|c| &c.items)
            .chain(self.waiting.iter().flat_map(|w| &w.card.items))
            .chain(
                self.held
                    .iter()
                    .chain(self.hover_queue.iter())
                    .map(|p| &p.notice),
            )
            .chain(
                self.app_holds
                    .values()
                    .flat_map(|h| h.items.iter().map(|p| &p.notice)),
            )
            .collect()
    }
    pub fn withdraw(&mut self, notification_id: u32, now: i64) {
        self.seen.entry(notification_id).or_insert(now);
        if self.withdrawn.iter().any(|w| w.id == notification_id) {
            return;
        }
        let Some(notice) = self
            .all_notices()
            .into_iter()
            .find(|n| n.id == notification_id)
            .cloned()
        else {
            return;
        };
        self.withdrawn.push(Withdrawal {
            id: notification_id,
            key: notice.group_key,
            sender: notice.sender,
            at: now,
        });
    }
    fn flush_withdrawals(&mut self, now: i64) {
        let ids: Vec<_> = self
            .withdrawn
            .iter()
            .filter(|w| now - w.at > WITHDRAW_GRACE)
            .map(|w| w.id)
            .collect();
        self.withdrawn.retain(|w| now - w.at <= WITHDRAW_GRACE);
        for id in ids {
            self.remove(id, None);
        }
    }
    pub fn remove(&mut self, notification_id: u32, removed_at: Option<i64>) {
        if let Some(at) = removed_at {
            self.seen.entry(notification_id).or_insert(at);
        }
        if self.is_hovering()
            && self
                .cards
                .iter()
                .any(|c| c.items.iter().any(|n| n.id == notification_id))
        {
            self.hover_removals.insert(notification_id);
            self.remove_unseen(notification_id);
            return;
        }
        self.remove_now(notification_id);
    }
    fn remove_now(&mut self, id: u32) {
        self.remove_unseen(id);
        for i in (0..self.cards.len()).rev() {
            let card = &mut self.cards[i];
            let before = card.items.len();
            card.items.retain(|n| n.id != id);
            if before == card.items.len() {
                continue;
            }
            if card.items.is_empty() {
                self.cards.remove(i);
            }
            self.version += 1;
        }
    }
    fn remove_unseen(&mut self, id: u32) {
        self.hover_queue.retain(|p| p.notice.id != id);
        self.held.retain(|p| p.notice.id != id);
        for hold in self.app_holds.values_mut() {
            hold.items.retain(|p| p.notice.id != id);
        }
        for wait in &mut self.waiting {
            wait.card.items.retain(|n| n.id != id);
        }
        self.waiting.retain(|w| !w.card.items.is_empty());
    }
    fn apply_hover_removals(&mut self) {
        let ids = std::mem::take(&mut self.hover_removals);
        for id in ids {
            self.remove_now(id);
        }
    }
    pub fn set_expanded(&mut self, card_id: i64, _now: i64) {
        let Some(card) = self.cards.iter_mut().find(|c| c.id == card_id) else {
            return;
        };
        if card.is_expanded {
            return;
        }
        card.is_expanded = true;
        card.expires_at = None;
        self.collapse_at = None;
        self.version += 1;
    }
    pub fn set_hover(&mut self, hovering: bool, now: i64) {
        if hovering == self.is_hovering() {
            return;
        }
        if hovering {
            self.hover_start = Some(now);
            self.collapse_at = None;
            return;
        }
        let paused = now
            - self
                .hover_start
                .take()
                .expect("is_hovering() was true, so hover_start is set");
        self.apply_hover_removals();
        for card in &mut self.cards {
            if card.is_expanded {
                card.expires_at = Some(now + card.lifetime);
            } else if let Some(at) = card.expires_at {
                card.expires_at = Some(at + paused);
            }
        }
        if self.cards.iter().any(|c| c.is_expanded) {
            self.collapse_at = Some(now + COLLAPSE_AFTER_LEAVE);
        }
        self.version += 1;
        let queued = std::mem::take(&mut self.hover_queue);
        for item in queued {
            if !self.is_stale(&item.notice, now)
                && match &item.own {
                    // The hold may have ended while the pointer stayed.
                    Some(Own::Pause(key)) => self.app_holds.contains_key(key),
                    Some(Own::NotOpened) | None => true,
                }
            {
                self.place(item, now);
            }
        }
        self.promote(now);
    }
    pub fn set_away(&mut self, away: bool, now: i64) {
        if away == self.is_away {
            return;
        }
        self.is_away = away;
        if away {
            self.apply_hover_removals();
            for card in &self.cards {
                if card.own.is_none() {
                    self.held
                        .extend(card.items.iter().cloned().map(|notice| Pending {
                            notice,
                            lifetime: card.lifetime,
                            own: None,
                        }));
                }
            }
            for wait in &self.waiting {
                self.held
                    .extend(wait.card.items.iter().cloned().map(|notice| Pending {
                        notice,
                        lifetime: wait.lifetime,
                        own: None,
                    }));
            }
            self.held
                .extend(self.hover_queue.drain(..).filter(|p| p.own.is_none()));
            self.cards.clear();
            self.waiting.clear();
            self.hover_start = None;
            self.version += 1;
        } else {
            self.hold_until = None;
            self.flush_withdrawals(now);
            for item in &self.held {
                self.seen.insert(item.notice.id, now);
            }
            self.summarize(now, true);
            self.promote(now);
            // Away ticks are rare, so ids seen during a long absence are pruned here too.
            self.prune(now);
        }
    }
    pub fn resumed(&mut self, now: i64) {
        self.hold_until = Some(now + self.options.resume_delay);
    }
    pub fn tick(&mut self, now: i64) {
        if self.is_away {
            // Away only retains toasts. Pruning here keeps ids that arrive during a long absence
            // bounded by the stale window; held toasts stay "active" and keep their ids.
            self.prune(now);
            return;
        }
        self.flush_withdrawals(now);
        self.expire_holds(now);
        if self.hold_until.is_some_and(|until| now >= until) {
            self.hold_until = None;
            self.summarize(now, false);
        }
        if self.is_hovering() {
            self.prune(now);
            return;
        }
        if self.collapse_at.is_some_and(|collapse| now >= collapse) {
            self.collapse_at = None;
            for card in &mut self.cards {
                if card.is_expanded {
                    card.is_expanded = false;
                    self.version += 1;
                }
            }
        }
        if self.cards.len() > self.options.max_cards {
            self.cards.truncate(self.options.max_cards);
            self.version += 1;
        }
        let before = self.cards.len();
        self.cards.retain(|c| {
            self.unpresented.contains(&c.id) || !c.expires_at.is_some_and(|at| at <= now)
        });
        if self.cards.len() != before {
            self.version += 1;
        }
        self.promote(now);
        // Use the existing visible-card privacy ticks; timestamps need no wake timer.
        for card in &mut self.cards {
            if !self.unpresented.contains(&card.id)
                && let Some(sample) = &mut card.time_sample
                && now.saturating_sub(*sample) >= crate::relative_time::MINUTE_MS
            {
                *sample = now;
                self.version += 1;
            }
        }
        self.prune(now);
    }
    fn is_stale(&self, n: &Notice, now: i64) -> bool {
        now - n.created > self.options.stale_after
    }
    fn prune(&mut self, now: i64) {
        self.unpresented
            .retain(|id| self.cards.iter().any(|c| c.id == *id));
        let active: HashSet<_> = self.all_notices().into_iter().map(|n| n.id).collect();
        self.seen.retain(|id, created| {
            now - *created <= self.options.stale_after || active.contains(id)
        });
    }
    fn summarize(&mut self, now: i64, include_stale: bool) {
        let held = std::mem::take(&mut self.held);
        let mut groups: Vec<Vec<Pending>> = vec![];
        for item in held {
            if !include_stale && self.is_stale(&item.notice, now) {
                continue;
            }
            if let Some(group) = groups
                .iter_mut()
                .find(|g| g[0].notice.group_key == item.notice.group_key)
            {
                group.push(item);
            } else {
                groups.push(vec![item]);
            }
        }
        for group in &mut groups {
            group.sort_by_key(|p| p.notice.created);
        }
        groups.sort_by_key(|g| g[0].notice.created);
        for group in groups {
            let lifetime = group.last().expect("groups start with one item").lifetime;
            let items: Vec<_> = group.into_iter().map(|p| p.notice).collect();
            let mut card = Card::new(
                self.next_id,
                items[0].group_key.clone(),
                items,
                now,
                None,
                lifetime,
            );
            self.next_id += 1;
            card.sender = Card::common_sender(&card.items);
            card.time_sample = Some(now);
            self.waiting.push(Waiting {
                card,
                lifetime,
                keep_until_return: include_stale,
            });
        }
    }
    fn place(&mut self, item: Pending, now: i64) {
        let Pending {
            notice,
            lifetime,
            own,
        } = item;
        if own.is_some() {
            let mut card = Card::new(
                self.next_id,
                notice.group_key.clone(),
                vec![notice],
                now,
                Some(now + lifetime),
                lifetime,
            );
            self.next_id += 1;
            card.own = own;
            self.insert_top(card);
            return;
        }
        if let Some(card) = self.cards.iter_mut().find(|c| {
            c.accepts(&notice)
                && (c.is_expanded || now - c.last_arrival <= self.options.burst_window)
        }) {
            card.items.push(notice);
            card.items.sort_by_key(|n| n.created);
            card.last_arrival = now;
            card.lifetime = lifetime;
            if !(card.is_expanded && card.expires_at.is_none()) {
                card.expires_at = Some(now + lifetime);
            }
            self.version += 1;
            return;
        }
        if !self.waiting.is_empty() {
            if let Some(wait) = self.waiting.iter_mut().find(|w| w.card.accepts(&notice)) {
                wait.card.items.push(notice);
                wait.card.items.sort_by_key(|n| n.created);
                wait.lifetime = lifetime;
            } else {
                let sender = notice.sender.clone();
                let mut card = Card::new(
                    self.next_id,
                    notice.group_key.clone(),
                    vec![notice],
                    now,
                    None,
                    lifetime,
                );
                self.next_id += 1;
                card.sender = sender;
                self.waiting.push(Waiting {
                    card,
                    lifetime,
                    keep_until_return: false,
                });
            }
            self.promote(now);
            return;
        }
        let sender = notice.sender.clone();
        let mut card = Card::new(
            self.next_id,
            notice.group_key.clone(),
            vec![notice],
            now,
            Some(now + lifetime),
            lifetime,
        );
        self.next_id += 1;
        card.sender = sender;
        self.insert_top(card);
    }
    fn insert_top(&mut self, card: Card) {
        self.cards.insert(0, card);
        self.cards.truncate(self.options.max_cards);
        self.version += 1;
    }
    fn promote(&mut self, now: i64) {
        if self.is_hovering() || self.is_away {
            return;
        }
        while self.cards.len() < self.options.max_cards && !self.waiting.is_empty() {
            let mut wait = self.waiting.remove(0);
            if !wait.keep_until_return {
                wait.card.items.retain(|n| !self.is_stale(n, now));
            }
            if wait.card.items.is_empty() {
                continue;
            }
            wait.card.last_arrival = now;
            if wait.card.time_sample.is_some() {
                wait.card.time_sample = Some(now);
            }
            wait.card.expires_at = Some(now + wait.lifetime);
            wait.card.lifetime = wait.lifetime;
            self.cards.insert(0, wait.card);
            self.version += 1;
        }
    }
}
pub fn hold_card(app: &str, duration: i64) -> String {
    format!("{app} paused for {}", seconds(duration as f64 / 1000.0))
}
pub fn open_failed(app: &str) -> String {
    format!("Couldn't open {app}")
}
pub fn hold_tray(app: &str, remaining: i64, waiting: usize) -> String {
    format!(
        "{app} paused, {}, {waiting} waiting",
        seconds((remaining as f64 / 1000.0).ceil().max(1.0))
    )
}
pub fn hold_resume(app: &str) -> String {
    format!("Resume {app}")
}
fn seconds(value: f64) -> String {
    if value == 1.0 {
        "1 second".into()
    } else {
        format!("{value:.0} seconds")
    }
}
