//! The rest clock for a window that holds several tooltip targets and runs its own frames (Glimpse's and Flip's
//! cards): which target the pointer rests on, since when, whether its tooltip is up, and which target a press spent.
//! `Hover` fits one control per window and waits for `WM_MOUSEHOVER`; these cards instead ask on every frame, and
//! this is the one copy of that logic.
//!
//! A press spends the tooltip of the target it landed on: the tooltip goes and stays away until the pointer leaves
//! that target, as `Hover::press` and the preview card do (`docs/design.md`, Shared plumbing; Microsoft's
//! "Tooltips and infotips": a tooltip goes when its control is clicked).

use std::time::{Duration, Instant};

/// What the owner does with its tooltip after `Rest::update`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Change<T> {
    /// Nothing changes.
    Keep,
    /// Hide the tooltip that is up.
    Hide,
    /// The pointer has rested on this target for the hover time: show its tooltip.
    Show(T),
}

/// The rest clock (module doc). `T` names a target, such as a card's hit-test result.
#[derive(Clone, Copy, Debug)]
pub struct Rest<T> {
    /// The target the pointer rests on, and since when.
    on: Option<(T, Instant)>,
    /// Its tooltip is up.
    shown: bool,
    /// The target a press landed on, whose tooltip stays away until the pointer leaves it.
    spent: Option<T>,
}

impl<T> Default for Rest<T> {
    fn default() -> Self {
        Rest {
            on: None,
            shown: false,
            spent: None,
        }
    }
}

impl<T: Copy + PartialEq> Rest<T> {
    /// A frame at `now`: the pointer is over `under` (a target with a tooltip; None off every one, or while the
    /// window moves), and a press is held on `pressed` (None with no press, or one on something without a
    /// tooltip). The tooltip shows once the pointer has rested on one target for `delay`.
    pub fn update(
        &mut self,
        under: Option<T>,
        pressed: Option<T>,
        now: Instant,
        delay: Duration,
    ) -> Change<T> {
        if pressed.is_some() && pressed == under {
            self.spent = pressed;
        }
        if self.spent.is_some() && self.spent != under {
            self.spent = None;
        }
        let under = under.filter(|target| self.spent != Some(*target));
        let mut change = Change::Keep;
        if under != self.on.map(|(target, _)| target) {
            self.on = under.map(|target| (target, now));
            if std::mem::take(&mut self.shown) {
                change = Change::Hide;
            }
        }
        match self.on {
            Some((target, since))
                if !self.shown && now.saturating_duration_since(since) >= delay =>
            {
                self.shown = true;
                Change::Show(target)
            }
            _ => change,
        }
    }

    /// How long until a tooltip is due at `now`, while the pointer rests on a target whose tooltip isn't up: the
    /// owner's loop sleeps no longer than this.
    pub fn wait(&self, now: Instant, delay: Duration) -> Option<Duration> {
        let (_, since) = self.on.filter(|_| !self.shown)?;
        Some(delay.saturating_sub(now.saturating_duration_since(since)))
    }

    /// The targets went away (the window laid itself out again): forgets the target and any press. True when a
    /// tooltip was up, which the owner hides.
    pub fn reset(&mut self) -> bool {
        self.on = None;
        self.spent = None;
        std::mem::take(&mut self.shown)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const DELAY: Duration = Duration::from_millis(400);

    fn after(start: Instant, ms: u64) -> Instant {
        start + Duration::from_millis(ms)
    }

    #[test]
    fn a_rest_shows_after_the_delay_and_a_move_off_hides() {
        let (mut rest, start) = (Rest::default(), Instant::now());
        assert_eq!(rest.update(Some(1), None, start, DELAY), Change::Keep);
        assert_eq!(
            rest.wait(after(start, 100), DELAY),
            Some(Duration::from_millis(300))
        );
        assert_eq!(
            rest.update(Some(1), None, after(start, 400), DELAY),
            Change::Show(1)
        );
        assert_eq!(
            rest.update(Some(1), None, after(start, 900), DELAY),
            Change::Keep
        );
        assert_eq!(rest.wait(after(start, 900), DELAY), None);
        assert_eq!(
            rest.update(None, None, after(start, 950), DELAY),
            Change::Hide
        );
    }

    #[test]
    fn a_press_spends_the_tip_until_the_pointer_leaves_that_target() {
        let (mut rest, start) = (Rest::default(), Instant::now());
        rest.update(Some(1), None, start, DELAY);
        assert_eq!(
            rest.update(Some(1), None, after(start, 400), DELAY),
            Change::Show(1)
        );
        assert_eq!(
            rest.update(Some(1), Some(1), after(start, 500), DELAY),
            Change::Hide
        );
        // Released and resting on the same target: still no tooltip, however long.
        assert_eq!(
            rest.update(Some(1), None, after(start, 600), DELAY),
            Change::Keep
        );
        assert_eq!(
            rest.update(Some(1), None, after(start, 5000), DELAY),
            Change::Keep
        );
        assert_eq!(rest.wait(after(start, 5000), DELAY), None);
        // Off it and back: the next rest shows it again.
        rest.update(None, None, after(start, 5100), DELAY);
        rest.update(Some(1), None, after(start, 5200), DELAY);
        assert_eq!(
            rest.update(Some(1), None, after(start, 5600), DELAY),
            Change::Show(1)
        );
    }

    #[test]
    fn a_press_held_onto_another_target_spends_nothing_there() {
        let (mut rest, start) = (Rest::default(), Instant::now());
        rest.update(Some(2), Some(1), start, DELAY);
        assert_eq!(
            rest.update(Some(2), Some(1), after(start, 400), DELAY),
            Change::Show(2)
        );
    }

    #[test]
    fn reset_forgets_the_target_and_the_press() {
        let (mut rest, start) = (Rest::default(), Instant::now());
        rest.update(Some(1), None, start, DELAY);
        rest.update(Some(1), None, after(start, 400), DELAY);
        assert!(rest.reset());
        assert!(!rest.reset());
        rest.update(Some(1), Some(1), after(start, 500), DELAY);
        rest.reset();
        rest.update(Some(1), None, after(start, 600), DELAY);
        assert_eq!(
            rest.update(Some(1), None, after(start, 1000), DELAY),
            Change::Show(1)
        );
    }
}
