//! Startup registration belongs to setup. Windows Settings controls whether it runs at sign-in.

use std::path::Path;

pub fn settings_page() -> &'static Path {
    // https://learn.microsoft.com/windows/apps/develop/launch/launch-settings-app#apps
    Path::new("ms-settings:startupapps")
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
