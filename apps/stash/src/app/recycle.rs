//! The quiet restart after hardware GPU use (`sill::recycle`): Stash's idle test, and the timer that wakes the loop
//! to ask again. The restart first waits for ten seconds without keyboard or mouse input, so the only copy its gap
//! (about Stash's start time) can miss is one a program writes on its own in that moment.
use super::*;

impl App {
    /// Asks whether to restart now. When due, it asks the supervisor for the restart and queues the quit (`lib.rs`
    /// then exits with `RECYCLE_EXIT_CODE`); when it can happen later, `RECYCLE_TIMER` wakes the loop then.
    pub(super) fn recycle_turn(&mut self) {
        match self.recycle.poll(Instant::now(), self.idle_for_recycle()) {
            sill::recycle::Poll::Never => {}
            sill::recycle::Poll::At(at) => {
                let wait = at.saturating_duration_since(Instant::now()).as_millis().clamp(1, u128::from(u32::MAX - 1));
                unsafe {
                    SetTimer(Some(self.host), RECYCLE_TIMER, wait as u32, None);
                }
            }
            sill::recycle::Poll::Due => {
                sill::recycle::start(log);
                push(Event::Quit);
            }
        }
    }

    /// The panel is closed with its graphics released, and no card, clipboard read, image, paste, conversion, or card
    /// job is under way, no notice is up, and the hook holds no key: a quiet restart loses nothing.
    fn idle_for_recycle(&self) -> bool {
        !self.panel.is_visible()
            && self.panel.idle_due().is_none()
            && self.deck.is_empty()
            && self.measuring.is_none()
            && !self.settle.is_armed()
            && self.retry.is_none()
            && !self.reader.waiting()
            && self.pending_images == 0
            && self.history_pastes.idle()
            && self.paste_as.is_none()
            && !self.notification.is_up()
            && !preview_card::work_running()
            && !hook::key_claimed()
    }
}
