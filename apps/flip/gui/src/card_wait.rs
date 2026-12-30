//! Deadline policy for a settled card. Worker updates and pointer input wake the GUI.
use std::time::Duration;

/// How the caller waits between frames, from `Card::idle_wait`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Wait {
    /// Animating, hovered, or still starting: one frame.
    Frame,
    /// Settled and counting down to its timeout: wake for a message, or when the countdown ends.
    Until(Duration),
    /// Settled and staying until dismissed: wake only for a message.
    Message,
}

/// A busy or hovered card has no dismissal deadline; tooltip delay is a single timed wake.
pub(super) fn rest_wait(
    busy: bool,
    over: bool,
    sticky: bool,
    remaining: Duration,
    tip: Option<Duration>,
) -> Wait {
    let dismissal = (!busy && !over && !sticky).then_some(remaining);
    match dismissal.into_iter().chain(tip).min() {
        Some(left) => Wait::Until(left.max(Duration::from_millis(1))),
        None => Wait::Message,
    }
}
