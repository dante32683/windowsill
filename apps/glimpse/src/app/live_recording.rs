//! The recording in progress, where code without the `App` can reach it: the host window's sleep and shutdown
//! messages, which must finish the file before returning, and the tray, which must not bring the first-use card
//! into a recording.

use super::log;
use crate::record;
use std::{
    sync::{Arc, Mutex, PoisonError},
    time::Duration,
};

/// How long Windows' sleep and shutdown messages wait for a recording's file to be finished. Windows ends a process
/// about 5 s after it answers `WM_ENDSESSION` (the default `HungAppTimeout`, 5000 ms); this stays under that. A
/// finish takes a few hundred milliseconds on a normal clip.
const FINALIZE_WAIT: Duration = Duration::from_secs(4);

static LIVE_RECORDING: Mutex<Option<Arc<record::Control>>> = Mutex::new(None);

pub(super) fn set_live_recording(control: Option<Arc<record::Control>>) {
    *LIVE_RECORDING.lock().unwrap_or_else(PoisonError::into_inner) = control;
}

/// Whether a recording is under way.
pub(crate) fn is_recording() -> bool {
    LIVE_RECORDING.lock().unwrap_or_else(PoisonError::into_inner).is_some()
}

/// Stops the recording in progress for `reason` and waits (up to `FINALIZE_WAIT`) for its file to be finished, so
/// sleep or a shutdown never cuts an MP4 before its index is written. Does nothing when nothing is recording.
pub(super) fn finalize_live_recording(reason: &'static str) {
    let live = LIVE_RECORDING.lock().unwrap_or_else(PoisonError::into_inner).clone();
    let Some(control) = live else { return };
    log(&format!("recording ended early: {reason}"));
    control.stop_because(reason);
    if !control.wait_finished(FINALIZE_WAIT) {
        log("the recording was not finished in time");
    }
}
