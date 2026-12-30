//! "Start with Windows": the `Glimpse` value under the current user's Run key (`sill::startup`), naming the front
//! copy, which hands off to the uiAccess resident (`sill::uiaccess`).

use sill::startup;

const NAME: &str = "Glimpse";

pub fn enabled() -> bool {
    startup::enabled(NAME)
}

pub fn set(on: bool) -> std::result::Result<(), String> {
    if on {
        startup::enable_front(NAME, &[]).map_err(|e| format!("Couldn't turn on Start with Windows: {e}"))
    } else {
        startup::remove(NAME).map_err(|e| format!("Couldn't remove the Run value: {}", e.message()))
    }
}

#[cfg(test)]
mod tests {
    /// The install script patches exactly this text in the resident copy (`scripts/uiaccess-install.psm1`).
    #[test]
    fn manifest_has_the_ui_access_marker_once() {
        let manifest = include_str!("../assets/app.manifest");
        assert_eq!(manifest.matches(r#"uiAccess="false""#).count(), 1);
    }
}
