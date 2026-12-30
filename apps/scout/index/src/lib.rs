//! Scout's native file index, meant to replace Everything in stages (`docs/plan.md`). It reads one NTFS
//! volume's `$MFT` at start (elevated), keeps every name in a compact name-ordered store, runs Scout's query
//! slice with a parallel scan, follows the volume's change journal to keep the store live, and saves the store
//! so a restart loads it and catches up from the journal instead of reading `$MFT` again (`persist.rs`). The
//! service and the pipe are later stages.

/// Every positive wait in a test takes this bound: it exists only to end a hang, so it is long enough for a loaded
/// gate machine (`docs/testing.md`, intro). The same name and value as `peep_viewer::style::UNHURRIED`.
#[cfg(test)]
pub(crate) const UNHURRIED: std::time::Duration = std::time::Duration::from_secs(60);

pub mod apply;
pub mod arena;
pub mod base;
pub mod collate;
pub mod edit;
pub mod exclude;
pub mod fold;
#[cfg(windows)]
pub mod follow;
pub mod journal;
#[cfg(windows)]
pub mod mapped;
pub mod measure;
pub mod mft;
pub mod names;
#[cfg(windows)]
pub mod os;
pub mod persist;
pub mod query;
#[cfg(windows)]
pub mod reader;
#[cfg(windows)]
pub mod serve;
pub mod settings;
pub mod store;

pub use exclude::Excludes;
pub use query::{Hit, Kind, Order, Query, Results, SizeRange, Term};
pub use store::{BuildStats, Store};
