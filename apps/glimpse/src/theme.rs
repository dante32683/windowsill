//! Reads Banners' screen-edge gap.

use serde_json::Value;
use std::{env, fs, path::Path};

fn read_banner_file_in(local: &Path, relative: &Path) -> Option<String> {
    ["Banners", "NotifyBanners"].iter().find_map(|folder| fs::read_to_string(local.join(folder).join(relative)).ok())
}

fn read_banner_file(relative: &Path) -> Option<String> {
    let local = env::var_os("LOCALAPPDATA")?;
    read_banner_file_in(Path::new(&local), relative)
}

// Banners' default, placement.rs in Banners.
const DEFAULT_EDGE_GAP_PX: i32 = 9;

pub fn edge_gap_px() -> i32 {
    let parsed = read_banner_file(Path::new("settings.json")).and_then(|t| serde_json::from_str::<Value>(&t).ok());
    let gap = parsed.as_ref().and_then(|s| s.pointer("/placement/edgeGapPx")?.as_i64());
    checked_edge_gap(gap)
}

/// Match Flip's checked conversion for Banners' untrusted JSON integer.
fn checked_edge_gap(gap: Option<i64>) -> i32 {
    gap.and_then(|value| i32::try_from(value).ok()).unwrap_or(DEFAULT_EDGE_GAP_PX)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn out_of_range_edge_gaps_use_the_banner_default() {
        assert_eq!(checked_edge_gap(Some(i64::MAX)), DEFAULT_EDGE_GAP_PX);
        assert_eq!(checked_edge_gap(Some(i64::MIN)), DEFAULT_EDGE_GAP_PX);
        assert_eq!(checked_edge_gap(Some(12)), 12);
        assert_eq!(checked_edge_gap(None), DEFAULT_EDGE_GAP_PX);
    }

    #[test]
    fn banner_files_prefer_current_folder_and_fall_back_to_legacy() {
        let local = env::temp_dir().join(format!("glimpse-theme-folders-{}", std::process::id()));
        let relative = Path::new("themes").join("custom.json");
        for file in [Path::new("settings.json"), relative.as_path()] {
            let current = local.join("Banners").join(file);
            let legacy = local.join("NotifyBanners").join(file);
            fs::create_dir_all(current.parent().unwrap()).unwrap();
            fs::create_dir_all(legacy.parent().unwrap()).unwrap();
            fs::write(&current, "current").unwrap();
            fs::write(&legacy, "legacy").unwrap();
            assert_eq!(read_banner_file_in(&local, file).as_deref(), Some("current"));
            fs::remove_file(current).unwrap();
            assert_eq!(read_banner_file_in(&local, file).as_deref(), Some("legacy"));
            fs::remove_file(legacy).unwrap();
            assert!(read_banner_file_in(&local, file).is_none());
        }
        fs::remove_dir_all(local).unwrap();
    }
}
