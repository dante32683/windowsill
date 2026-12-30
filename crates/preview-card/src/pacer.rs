//! When a host whose loop is driven by window messages (Scout, Stash) runs the deck's next turn.
use crate::FRAME_DUE;
use std::time::{Duration, Instant};
use windows::Win32::{Foundation::HWND, UI::WindowsAndMessaging::SetTimer};

/// Schedules the next deck turn for a host whose loop is driven by window messages (Scout, Stash), from what
/// `Deck::tick` returned. A turn due now is a frame of moving content (a wheel glide, a zoom, a video, an open or
/// close motion), which the host's loop draws once per display refresh (it waits with
/// `sill::motion::wait_for_refresh` and ticks again) instead of setting a timer: timer messages come on the system's
/// 15.6 ms clock, which beats against a 60 Hz screen and drops frames. A later turn sets the host's one-shot timer.
///
/// Peep and Glimpse's editor wait in their own loops, merging the deck's deadline with others, so they use
/// `frame_due` alone instead.
pub struct Pacer {
    window: HWND,
    timer: usize,
    frames: bool,
}

impl Pacer {
    /// `timer` is the host's own one-shot timer id on `window`; the host's window procedure kills it when it fires
    /// and runs the next turn.
    pub fn new(window: HWND, timer: usize) -> Pacer {
        Pacer { window, timer, frames: false }
    }

    /// Schedules the turn after `Deck::tick`'s `next`: per display refresh when a frame is due now (`frames` turns
    /// true), else the one-shot timer, else nothing. A pending timer stays armed when frames start: the stray turn it
    /// brings only runs one more tick. Arming again replaces a pending timer.
    pub fn arm(&mut self, next: Option<Instant>) {
        let pace = pace(next, Instant::now());
        self.frames = pace == Pace::Frames;
        if let Pace::Timer(millis) = pace {
            // SAFETY: SetTimer on the host's own window, from its UI thread; a failure leaves the turn to the next
            // message, as before.
            unsafe {
                SetTimer(Some(self.window), self.timer, millis, None);
            }
        }
    }

    /// Whether the host's loop runs a turn every display refresh (`sill::motion::wait_for_refresh`).
    pub fn frames(&self) -> bool {
        self.frames
    }
}

/// The shortest wait the one-shot timer is set for, so a deadline already due doesn't spin the host's loop.
const MIN_TICK: Duration = Duration::from_millis(8);

/// What the host does for the deck's next turn.
#[derive(Debug, PartialEq)]
enum Pace {
    /// Draw it on the next display refresh.
    Frames,
    /// Set the one-shot timer for this many milliseconds.
    Timer(u32),
    /// Nothing is due; the next turn comes from an event.
    Idle,
}

/// What to do for a turn due at `next`, seen at `now`: due within `FRAME_DUE` is a frame; a later one waits at least
/// `MIN_TICK`, so a deadline already due doesn't spin the loop.
fn pace(next: Option<Instant>, now: Instant) -> Pace {
    match next {
        None => Pace::Idle,
        Some(at) if at <= now + FRAME_DUE => Pace::Frames,
        Some(at) => Pace::Timer(at.saturating_duration_since(now).max(MIN_TICK).as_millis().max(1) as u32),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ahead(now: Instant, millis: u64) -> Option<Instant> {
        Some(now + Duration::from_millis(millis))
    }

    #[test]
    fn nothing_due_is_idle() {
        assert_eq!(pace(None, Instant::now()), Pace::Idle);
    }

    #[test]
    fn a_turn_due_now_is_a_frame() {
        // clock: a fixed instant to pace against, not a wait.
        let now = Instant::now() + Duration::from_secs(1);
        assert_eq!(pace(Some(now - Duration::from_millis(5)), now), Pace::Frames, "already past");
        assert_eq!(pace(Some(now), now), Pace::Frames, "due now");
        assert_eq!(pace(ahead(now, 1), now), Pace::Frames, "within FRAME_DUE");
        assert_eq!(pace(ahead(now, 2), now), Pace::Frames, "FRAME_DUE itself");
    }

    #[test]
    fn a_later_turn_sets_the_timer_for_at_least_min_tick() {
        let now = Instant::now();
        assert_eq!(pace(ahead(now, 3), now), Pace::Timer(8));
        assert_eq!(pace(ahead(now, 500), now), Pace::Timer(500));
        assert_eq!(pace(Some(now + Duration::from_micros(500_900)), now), Pace::Timer(500), "whole milliseconds");
    }
}
