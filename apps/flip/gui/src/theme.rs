//! Reads Banners' screen-edge gap.

use serde_json::Value;
use std::{
    env, fs,
    path::{Path, PathBuf},
};

fn read_banners_file_at(local: &Path, relative: &Path) -> Option<String> {
    ["Banners", "NotifyBanners"]
        .into_iter()
        .find_map(|directory| fs::read_to_string(local.join(directory).join(relative)).ok())
}

fn read_banners_file(relative: &Path) -> Option<String> {
    let local = PathBuf::from(env::var_os("LOCALAPPDATA")?);
    read_banners_file_at(&local, relative)
}

// Banners' default, `placement.rs` in Banners.
const DEFAULT_EDGE_GAP_PX: i32 = 9;
fn edge_gap(value: Option<i64>) -> i32 {
    value
        .and_then(|gap| i32::try_from(gap).ok())
        .filter(|gap| *gap >= 0)
        .unwrap_or(DEFAULT_EDGE_GAP_PX)
}

/// Banners' gap from the screen edge in pixels.
pub fn edge_gap_px() -> i32 {
    let parsed = read_banners_file(Path::new("settings.json"))
        .and_then(|t| serde_json::from_str::<Value>(&t).ok());
    let gap = parsed
        .as_ref()
        .and_then(|s| s.pointer("/placement/edgeGapPx")?.as_i64());
    edge_gap(gap)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn banners_files_prefer_current_directory_and_fall_back_to_legacy() {
        let dir = tempfile::tempdir().unwrap();
        for relative in ["settings.json", "themes/custom.json"] {
            let relative = Path::new(relative);
            let legacy = dir.path().join("NotifyBanners").join(relative);
            fs::create_dir_all(legacy.parent().unwrap()).unwrap();
            fs::write(&legacy, "legacy").unwrap();
            assert_eq!(
                read_banners_file_at(dir.path(), relative).as_deref(),
                Some("legacy")
            );
            let current = dir.path().join("Banners").join(relative);
            fs::create_dir_all(current.parent().unwrap()).unwrap();
            fs::write(&current, "current").unwrap();
            assert_eq!(
                read_banners_file_at(dir.path(), relative).as_deref(),
                Some("current")
            );
        }
    }

    #[test]
    fn edge_gap_rejects_out_of_range_values() {
        // A valid custom gap, and the first value beyond i32's range.
        const CUSTOM_GAP: i32 = 12;
        const OUT_OF_RANGE: i64 = i32::MAX as i64 + 1;
        const NEGATIVE_GAP: i64 = -1;
        assert_eq!(edge_gap(None), DEFAULT_EDGE_GAP_PX);
        assert_eq!(edge_gap(Some(NEGATIVE_GAP)), DEFAULT_EDGE_GAP_PX);
        assert_eq!(edge_gap(Some(OUT_OF_RANGE)), DEFAULT_EDGE_GAP_PX);
        assert_eq!(edge_gap(Some(i64::from(CUSTOM_GAP))), CUSTOM_GAP);
    }
}
