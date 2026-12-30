//! What the loop does while no card is up: the idle release, then a quiet restart once Peep has used a hardware
//! device and stayed idle (`sill::recycle`).

use super::{App, Event, IDLE_RELEASE, log, push};
use std::time::Instant;

impl App {
    /// Runs this turn's idle work and returns when the loop should look again.
    pub(super) fn idle_turn(&mut self, now: Instant) -> Option<Instant> {
        if !self.deck.is_empty() {
            self.used_since_release = true;
            self.idle_release = None;
            self.recycle.poll(now, false);
            return None;
        }
        if self.used_since_release {
            let due = *self.idle_release.get_or_insert(now + IDLE_RELEASE);
            if now >= due {
                self.idle_release = None;
                self.used_since_release = false;
                log(&sill::memory::finish_idle_release());
            }
        }
        match self.recycle.poll(now, self.idle_for_recycle()) {
            sill::recycle::Poll::Never => self.idle_release,
            sill::recycle::Poll::At(at) => Some(self.idle_release.map_or(at, |release| release.min(at))),
            sill::recycle::Poll::Due => {
                sill::recycle::start(log);
                push(Event::Quit);
                None
            }
        }
    }

    /// No card, session, copy, or card job, the idle release has run, and the hook holds no key: a quiet restart
    /// loses nothing. Called only with no card and an empty deck (no kept or closing card).
    fn idle_for_recycle(&self) -> bool {
        self.session.is_none()
            && !self.links.showing()
            && !self.copy_pending
            && !self.used_since_release
            && !self.quit_after_close
            && !preview_card::work_running()
            && !crate::hook::key_claimed()
    }
}
