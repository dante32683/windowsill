//! Process-wide admission, with full pages ahead of thumbnails. Tickets count queued full pages too;
//! waiting happens only on render workers, which can keep choosing a newer full-page request.
use std::sync::Mutex;

#[derive(Default)]
struct State {
    active: usize,
    full_waiting: usize,
}

impl State {
    fn start(&mut self, thumbnail: bool, cap: usize) -> bool {
        if self.active >= cap || thumbnail && self.full_waiting > 0 {
            return false;
        }
        self.active += 1;
        true
    }
}

static STATE: Mutex<State> = Mutex::new(State { active: 0, full_waiting: 0 });

pub(super) struct Ticket {
    thumbnail: bool,
    waiting: bool,
}

impl Ticket {
    pub fn new(thumbnail: bool) -> Self {
        if !thumbnail && let Ok(mut state) = STATE.lock() {
            state.full_waiting += 1;
        }
        Self { thumbnail, waiting: true }
    }

    pub fn try_start(&mut self) -> Option<Permit> {
        let mut state = STATE.lock().ok()?;
        if !state.start(self.thumbnail, crate::style::PDF_PROCESS_RENDERS) {
            return None;
        }
        if !self.thumbnail {
            state.full_waiting -= 1;
        }
        self.waiting = false;
        Some(Permit)
    }
}

impl Drop for Ticket {
    fn drop(&mut self) {
        if self.waiting
            && !self.thumbnail
            && let Ok(mut state) = STATE.lock()
        {
            state.full_waiting -= 1;
        }
    }
}

pub(super) struct Permit;
impl Drop for Permit {
    fn drop(&mut self) {
        if let Ok(mut state) = STATE.lock() {
            state.active -= 1;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn caps_all_renders_and_reserves_free_slots_for_full_pages() {
        let mut state = State::default();
        let cap = crate::style::PDF_PROCESS_RENDERS;
        for _ in 0..cap {
            assert!(state.start(true, cap));
        }
        assert!(!state.start(false, cap));
        state.active -= 1;
        state.full_waiting = 1;
        assert!(!state.start(true, cap));
        assert!(state.start(false, cap));
        state.active -= 1;
        state.full_waiting = 0;
        assert!(state.start(true, cap));
    }

    #[test]
    fn cancelling_a_ticket_and_releasing_a_permit_restore_admission() {
        let ticket = Ticket::new(false);
        assert!(STATE.lock().unwrap().full_waiting > 0);
        drop(ticket);
        let mut thumbnail = Ticket::new(true);
        let permit = thumbnail.try_start().unwrap();
        assert_eq!(STATE.lock().unwrap().active, 1);
        drop(permit);
        assert_eq!(STATE.lock().unwrap().active, 0);
    }
}
