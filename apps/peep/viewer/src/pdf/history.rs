//! Where the view was before each jump, for Backspace (back) and Shift+Backspace (forward), as Sioyek's
//! `prev_state` and `next_state` do. One history belongs to one open document: the card makes a new `Pdf` for
//! every file, so showing another file starts it empty.

/// How many views each direction remembers; the oldest is forgotten first.
pub(super) const HISTORY_CAP: usize = 20;

/// A place in the document: the scroll and zoom that show it, the sideways pan included.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct View {
    pub scroll: f32,
    pub hscroll: f32,
    /// The zoom the scroll was measured at (relative to fit width).
    pub zoom: f32,
}

#[derive(Default)]
pub(super) struct History {
    back: Vec<View>,
    forward: Vec<View>,
}

impl History {
    /// A jump is about to leave `from`: Backspace will return to it, and what was ahead is gone, as in a browser.
    pub fn record(&mut self, from: View) {
        self.forward.clear();
        push_capped(&mut self.back, from);
    }

    /// Backspace from `now`: the last place left, if any; `now` becomes what Shift+Backspace returns to.
    pub fn back(&mut self, now: View) -> Option<View> {
        let to = self.back.pop()?;
        push_capped(&mut self.forward, now);
        Some(to)
    }

    /// Shift+Backspace from `now`: the place Backspace came from, if any.
    pub fn forward(&mut self, now: View) -> Option<View> {
        let to = self.forward.pop()?;
        push_capped(&mut self.back, now);
        Some(to)
    }
}

fn push_capped(stack: &mut Vec<View>, view: View) {
    if stack.len() == HISTORY_CAP {
        stack.remove(0);
    }
    stack.push(view);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(scroll: f32) -> View {
        View { scroll, hscroll: 0.0, zoom: 1.0 }
    }

    #[test]
    fn back_and_forward_walk_the_jumps_and_return_to_where_they_began() {
        let mut h = History::default();
        h.record(at(0.0));
        h.record(at(100.0));
        // Now at 500: back goes to 100, then 0, then there is nothing earlier.
        assert_eq!(h.back(at(500.0)), Some(at(100.0)));
        assert_eq!(h.back(at(100.0)), Some(at(0.0)));
        assert_eq!(h.back(at(0.0)), None);
        // Forward retraces: 0 -> 100 -> 500.
        assert_eq!(h.forward(at(0.0)), Some(at(100.0)));
        assert_eq!(h.forward(at(100.0)), Some(at(500.0)));
        assert_eq!(h.forward(at(500.0)), None);
    }

    #[test]
    fn a_new_jump_drops_the_forward_history() {
        let mut h = History::default();
        h.record(at(0.0));
        assert_eq!(h.back(at(300.0)), Some(at(0.0)));
        h.record(at(0.0));
        assert_eq!(h.forward(at(900.0)), None);
        assert_eq!(h.back(at(900.0)), Some(at(0.0)));
    }

    #[test]
    fn each_direction_keeps_only_the_newest_cap_entries() {
        let mut h = History::default();
        for i in 0..HISTORY_CAP + 5 {
            h.record(at(i as f32));
        }
        let mut now = at(1000.0);
        let mut seen = Vec::new();
        while let Some(to) = h.back(now) {
            seen.push(to.scroll);
            now = to;
        }
        assert_eq!(seen.len(), HISTORY_CAP);
        assert_eq!(seen[0], (HISTORY_CAP + 4) as f32, "newest first");
        assert_eq!(*seen.last().unwrap(), 5.0, "the oldest five were forgotten");
        // The forward side is capped the same way.
        let mut forward = 0;
        while h.forward(now).is_some() {
            forward += 1;
        }
        assert_eq!(forward, HISTORY_CAP);
    }

    #[test]
    fn a_new_document_starts_with_no_history() {
        let mut h = History::default();
        assert_eq!(h.back(at(10.0)), None);
        assert_eq!(h.forward(at(10.0)), None);
    }
}
