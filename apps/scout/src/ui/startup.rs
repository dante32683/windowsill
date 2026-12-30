//! "Start with Windows": the `Scout` value under the current user's Run key (`sill::startup`). It names the front
//! copy with `daemon`, which keeps the already-built search window ready without opening it; the front copy hands
//! off to the uiAccess resident (`sill::uiaccess`).
use anyhow::{Result, anyhow};
use sill::startup;

// The value's name; keep it fixed so an upgrade edits the same entry.
const STARTUP_NAME: &str = "Scout";
/// The command line the value passes, which starts Scout without opening its window.
const DAEMON_ARGUMENT: &str = "daemon";

pub fn enabled() -> bool {
    startup::enabled(STARTUP_NAME)
}

pub fn set(on: bool) -> Result<()> {
    if on {
        startup::enable_front(STARTUP_NAME, &[DAEMON_ARGUMENT])
            .map_err(|error| anyhow!("Could not turn on Start with Windows: {error}"))
    } else {
        startup::remove(STARTUP_NAME)
            .map_err(|error| anyhow!("Could not remove Scout's Run value: {}", error.message()))
    }
}

#[cfg(test)]
mod tests {
    /// The install script patches exactly this text in the resident copy (`scripts/uiaccess-install.psm1`).
    #[test]
    fn manifest_has_the_ui_access_marker_once() {
        let manifest = include_str!("../../assets/app.manifest");
        assert_eq!(manifest.matches(r#"uiAccess="false""#).count(), 1);
    }

    /// `sill::about::confirm`'s task dialog exists only in Common Controls 6; without it the exe fails to start.
    #[test]
    fn manifest_asks_for_common_controls_6() {
        assert!(include_str!("../../assets/app.manifest").contains(sill::about::COMMON_CONTROLS_6));
    }
}
