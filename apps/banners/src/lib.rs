//! Pure notification decisions. All time is supplied by the caller in milliseconds.
pub mod engine;
pub mod lease;
#[cfg(windows)]
#[path = "platform/lease_file.rs"]
mod lease_file;
pub mod motion;
pub mod notices;
pub mod passcode;
pub mod placement;
pub mod relative_time;
pub mod rules;
pub mod settings;
pub mod themes;
pub mod toast_payload;
