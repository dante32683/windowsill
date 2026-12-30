//! The More menu's About group: Open log, Copy diagnostics, and a grayed line with the version
//! (`sill::about`).

use super::*;
use sill::about::{self, About};

/// The file `log` appends to.
pub(super) fn log_path() -> PathBuf {
    config::data_dir().join("stash.log")
}

/// Stash's name, version, and log for the About group.
fn about() -> About {
    About { app: "Stash", log: log_path() }
}

/// The text of the grayed version line, which the caller keeps alive while the menu items borrow it.
pub(super) fn version_line() -> String {
    about().label()
}

/// The group's menu items, `(id, label, checked)`: Open log, Copy diagnostics, then the version line with id 0,
/// which `track_menu` draws grayed.
pub(super) fn menu_items(open_log: usize, copy_diagnostics: usize, version: &str) -> [(usize, &str, bool); 3] {
    [(open_log, about::OPEN_LOG, false), (copy_diagnostics, about::COPY_DIAGNOSTICS, false), (0, version, false)]
}

impl App {
    pub(super) fn open_log(&mut self) {
        let opened = about().open_log(|error| {
            log(&format!("{}: {error}", about::OPEN_LOG_FAILED));
            notification::late_failure(about::OPEN_LOG_FAILED);
        });
        if let Err(error) = opened {
            log(&format!("{}: {error}", about::OPEN_LOG_FAILED));
            self.fail(about::OPEN_LOG_FAILED.into());
        }
    }

    pub(super) fn copy_diagnostics(&mut self) {
        match about::copy_text(self.host, &about().diagnostics()) {
            Ok(()) => self.panel.set_info(about::DIAGNOSTICS_COPIED.into()),
            Err(error) => {
                log(&format!("{}: {error}", about::COPY_DIAGNOSTICS_FAILED));
                self.fail(about::COPY_DIAGNOSTICS_FAILED.into());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_group_is_open_log_copy_diagnostics_then_a_grayed_version_line() {
        let items = menu_items(5, 6, "Stash 0.1.0");
        assert_eq!(items, [(5, "Open log", false), (6, "Copy diagnostics", false), (0, "Stash 0.1.0", false)]);
    }
}
