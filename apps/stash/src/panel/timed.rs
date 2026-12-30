//! The interactions Stash times (`sill::latency`; `docs/performance.md`, Interaction latency).
use sill::latency::Kind;
/// The hotkey (Win+V) to the panel shown with its first frame.
pub(crate) const OPEN: Kind = Kind::open("stash.open");
/// A row or More press to the frame that shows it pressed.
pub(crate) const PRESS: Kind = Kind::press("stash.press");
/// A move onto another row to the frame that lights it.
pub(crate) const HOVER: Kind = Kind::hover("stash.hover");
/// A key (arrows, Enter, Esc) to its frame.
pub(crate) const KEY: Kind = Kind::press("stash.key");
/// A typed character to the frame that shows it in the search box.
pub(crate) const TYPE: Kind = Kind::rapid("stash.type");
