//! Engine snapshots, card actions, and deferred activation.
use super::*;

// C# App activation fallback: let the first exit frame render, or wait 50 ms.
const ACTIVATION_FALLBACK_MS: i64 = 50;
// The card menu promises "Mute 1 hour".
const MUTE_HOUR_MS: i64 = 60 * 60 * 1000;

impl App {
    pub(super) fn sync(&mut self, force: bool, user_action: bool) -> Result<()> {
        self.host.retain_pictures(self.engine.retained_notice_ids());
        let cards = if self.cards_held() || self.engine.is_away {
            &[][..]
        } else {
            self.engine.cards.as_slice()
        };
        present_if_changed(&mut self.shown_version, self.engine.version, force, || {
            self.host
                .show(cards, &self.theme, &self.settings.placement, user_action)
        })?;
        if !self.cards_held() && !self.engine.is_away {
            self.engine
                .set_presented_cards(&self.host.presented_card_ids(), paths::now());
        }
        Ok(())
    }
    /// Quiet that hides every card. Quiet that lets important apps through still ticks and
    /// shows their cards; arrival (`source.rs`) keeps the other apps out.
    pub(super) fn cards_held(&self) -> bool {
        self.quiet && !self.quiet_lets_important
    }
    pub(super) fn card_action(&mut self, action: cards::Action, now: i64) -> Result<()> {
        match action {
            cards::Action::Dismiss(id, notice) => {
                if !self.engine.cards.iter().any(|c| {
                    c.id == id && notice.is_none_or(|n| c.items.iter().any(|item| item.id == n))
                }) {
                    log(&format!(
                        "dismiss ignored: card {id}, notice {notice:?} no longer in engine"
                    ));
                    return Ok(());
                }
                let key = self
                    .engine
                    .cards
                    .iter()
                    .find(|c| c.id == id)
                    .map(|c| c.key.clone());
                let auto_hold = key
                    .as_ref()
                    .is_none_or(|k| self.rules.auto_pause_allowed(k));
                let held = self.engine.dismiss_by_gesture(id, notice, now, auto_hold);
                self.sync(false, false)?;
                if held {
                    self.update_status(now);
                }
            }
            cards::Action::Expand(id) => {
                self.engine.set_expanded(id, now);
                self.sync(true, true)?;
            }
            cards::Action::Activate(id, notice) => self.activate_card(id, notice, now)?,
            cards::Action::Command(id, command) => self.card_command(id, command, now)?,
        }
        Ok(())
    }
    pub(super) fn activate_card(
        &mut self,
        id: i64,
        notice_id: Option<u32>,
        now: i64,
    ) -> Result<()> {
        let Some(mut card) = self.engine.cards.iter().find(|c| c.id == id).cloned() else {
            return Ok(());
        };
        match &card.own {
            Some(Own::Pause(key)) => {
                self.engine.resume(key, now);
                self.sync(false, false)?;
                self.update_status(now);
                return Ok(());
            }
            Some(Own::NotOpened) => {
                self.engine.dismiss(id);
                self.sync(false, false)?;
                self.open_notification_center(now);
                return Ok(());
            }
            None => {}
        }
        let rule = self.rules.rule_for(&card.key).cloned();
        if let Some(notice) =
            notice_id.and_then(|id| card.items.iter().find(|n| n.id == id).cloned())
        {
            self.engine.dismiss_notice(id, notice.id);
            card.items = vec![notice];
        } else {
            self.engine.dismiss(id);
        }
        self.sync(false, false)?;
        self.pending_activation.push(PendingActivation {
            card,
            rule,
            at: now + ACTIVATION_FALLBACK_MS,
        });
        Ok(())
    }
    /// Opens the apps of clicked cards once their exit has begun. One that can't be opened gets a card saying so,
    /// and the tray keeps the line until the next action.
    pub(super) fn activate_pending(&mut self, now: i64, rendered: bool) -> Result<()> {
        let mut rest = vec![];
        for pending in std::mem::take(&mut self.pending_activation) {
            if rendered || now >= pending.at {
                let opened =
                    activate::activate(&pending.card, pending.rule.as_ref(), &mut self.catalog);
                self.action_problem = (!opened).then(|| open_failed(pending.card.app_name()));
                if !opened {
                    self.engine.not_opened(&pending.card, now);
                }
                self.update_status(now);
            } else {
                rest.push(pending);
            }
        }
        self.pending_activation = rest;
        // Draws the card of an open that failed; otherwise nothing has changed and this does nothing.
        self.sync(false, false)
    }
    fn open_notification_center(&mut self, now: i64) {
        self.action_problem = (!activate::shell("ms-actioncenter:"))
            .then(|| "Couldn't open Notification Center".into());
        self.update_status(now);
    }
    pub(super) fn card_command(
        &mut self,
        id: i64,
        command: cards::Command,
        now: i64,
    ) -> Result<()> {
        if matches!(command, cards::Command::Center) {
            self.open_notification_center(now);
            return Ok(());
        }
        let Some(key) = self
            .engine
            .cards
            .iter()
            .find(|c| c.id == id)
            .map(|c| c.key.clone())
        else {
            return Ok(());
        };
        match command {
            cards::Command::Mute => {
                self.rules.mute(key, now + MUTE_HOUR_MS, now);
                self.filter_policy(now);
            }
            cards::Command::Native => {
                self.rules.hand_back(&key);
                self.settings = self.rules.settings.clone();
                // save_settings logs a failure and shows it in the tray itself.
                let _ = self.save_settings();
                self.reconcile_rules(now);
            }
            cards::Command::Center => {}
        }
        self.engine.dismiss(id);
        self.sync(false, false)
    }
}

pub(super) fn present_if_changed(
    shown: &mut Option<u64>,
    version: u64,
    force: bool,
    show: impl FnOnce() -> Result<()>,
) -> Result<()> {
    if !force && *shown == Some(version) {
        return Ok(());
    }
    show()?;
    *shown = Some(version);
    Ok(())
}
