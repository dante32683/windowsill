//! "Start with Windows": the `Peep` value under the current user's Run key (`sill::startup`), naming the front
//! copy, which hands off to the uiAccess resident (`sill::uiaccess`).

use sill::startup;

const NAME: &str = "Peep";

pub fn enabled() -> bool {
    startup::enabled(NAME)
}

/// Logs why the change failed and returns the one error the tray and command line show.
fn failed(error: impl std::fmt::Display) -> windows::core::Error {
    crate::app::log(&format!("startup: {error}"));
    windows::core::Error::new(windows::Win32::Foundation::E_FAIL, sill::startup::CHANGE_FAILED)
}

pub fn set(on: bool) -> windows::core::Result<()> {
    if on { startup::enable_front(NAME, &[]).map_err(failed) } else { startup::remove(NAME).map_err(failed) }
}

#[cfg(test)]
mod tests {
    /// The install script patches exactly this text in the resident copy (`scripts/uiaccess-install.psm1`).
    #[test]
    fn manifest_has_the_ui_access_marker_once() {
        let manifest = include_str!("../assets/app.manifest");
        assert_eq!(manifest.matches(r#"uiAccess="false""#).count(), 1);
    }

    /// `sill::about::confirm`'s task dialog exists only in Common Controls 6; without it the exe fails to start.
    #[test]
    fn manifest_asks_for_common_controls_6() {
        assert!(include_str!("../assets/app.manifest").contains(sill::about::COMMON_CONTROLS_6));
    }
}
