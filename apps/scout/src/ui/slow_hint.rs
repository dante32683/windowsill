//! The one-time hint after a slow content search: Defender scanning each opened file is what makes a large
//! search slow (`docs/content-search-plan.md`, "Defender is the cost"), and the opt-in setting
//! `defenderExclusionForSearch` removes that cost. Shown once ever, remembered in Scout's own state file, and
//! never while the setting is on.
use serde_json::{Map, Value};
use std::{
    fs,
    path::{Path, PathBuf},
    time::Duration,
};

/// A search that runs at least this long gets the hint. Every measured search with the files already scanned
/// by Defender finished under it (repeats: 3.9 s for a laptop's whole `dev` tree, 3.8 s for a desktop PC's home
/// folder), and the first runs over a large tree, where Defender scans each file, took 4.6 to 300 s (plan,
/// "What was measured"). So a search this slow is very likely paying Defender's cost.
pub(super) const SLOW_SEARCH: Duration = Duration::from_secs(5);
pub(super) const TEXT: &str = "Defender may be slowing this search. See Scout's settings";
/// The key in `%LOCALAPPDATA%\Scout\state.json` that remembers the hint was shown.
const SHOWN_KEY: &str = "slowSearchHintShown";

/// Whether a search that took `elapsed` gets the hint.
pub(super) fn shows(elapsed: Duration, exclusion_on: bool, shown_before: bool) -> bool {
    elapsed >= SLOW_SEARCH && !exclusion_on && !shown_before
}

/// Scout's own state file, beside its pick history.
pub(super) fn state_path() -> Option<PathBuf> {
    Some(PathBuf::from(std::env::var_os("LOCALAPPDATA")?).join("Scout/state.json"))
}

/// Whether the hint was shown before. A missing or unreadable file says no.
pub(super) fn shown_before(path: &Path) -> bool {
    read(path)
        .get(SHOWN_KEY)
        .and_then(Value::as_bool)
        .unwrap_or(false)
}

/// Records that the hint was shown, keeping whatever else the file holds.
pub(super) fn remember(path: &Path) -> std::io::Result<()> {
    let mut state = read(path);
    state.insert(SHOWN_KEY.into(), Value::Bool(true));
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(path, serde_json::to_vec_pretty(&Value::Object(state))?)
}

fn read(path: &Path) -> Map<String, Value> {
    fs::read(path)
        .ok()
        .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
        .and_then(|value| match value {
            Value::Object(map) => Some(map),
            _ => None,
        })
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_slow_search_without_the_exclusion_gets_the_hint_and_only_once() {
        assert!(shows(SLOW_SEARCH, false, false));
        assert!(!shows(SLOW_SEARCH - Duration::from_millis(1), false, false));
        assert!(!shows(SLOW_SEARCH * 4, true, false));
        assert!(!shows(SLOW_SEARCH * 4, false, true));
    }

    #[test]
    fn the_shown_mark_persists_beside_other_state() {
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("Scout").join("state.json");
        assert!(!shown_before(&path));
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, br#"{ "other": 3 }"#).unwrap();
        remember(&path).unwrap();
        assert!(shown_before(&path));
        let saved: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert_eq!(saved["other"], 3);
        // A damaged file reads as not shown and is replaced on the next mark.
        fs::write(&path, b"not json").unwrap();
        assert!(!shown_before(&path));
        remember(&path).unwrap();
        assert!(shown_before(&path));
    }
}
