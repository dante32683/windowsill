//! Shared UI pieces for the windowsill apps.

/// Every positive wait in a test takes this bound: it exists only to end a hang, so it is long enough for a loaded
/// gate machine (`docs/testing.md`, intro). The same name and value as `peep_viewer::style::UNHURRIED`.
#[cfg(test)]
pub(crate) const UNHURRIED: std::time::Duration = std::time::Duration::from_secs(60);

pub mod about;
pub mod backdrop;
pub mod button;
pub mod chips;
pub mod clipboard;
pub mod close_chip;
pub mod commit;
pub mod dropdown;
pub mod event_loop;
pub mod file;
pub mod gfx;
pub mod glass;
pub mod hook;
pub mod hotkey;
pub mod job;
pub mod latency;
pub mod launch;
pub mod log;
pub mod low_rights;
pub mod memory;
pub mod menu;
pub mod message;
pub mod motion;
pub mod palette;
pub mod pointer;
pub mod prefetch;
pub mod priority;
pub mod recycle;
pub mod scroll;
pub mod shadow;
pub mod shape;
pub mod shortcuts;
pub mod single;
pub mod smoke;
pub mod startup;
pub mod supervise;
pub mod tip;
pub mod uiaccess;
pub mod update;
