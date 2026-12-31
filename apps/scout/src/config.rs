//! Options in `%APPDATA%\Scout\settings.json`, reloaded whenever the popup opens.
use scout::index::Backend;
use serde_json::{Value, json};
use sill::hotkey::{self, Chord};
use std::{
    fs,
    path::{Path, PathBuf},
    time::Duration,
};

// Raycast's default Pop to Root Search delay (chosen 2026-11-12), in seconds.
pub const DEFAULT_KEEP_SEARCH_SECONDS: i64 = 90;
/// Win+F, chosen 2026-11-14: Windows 95 to XP's "find files" key, and Windows 11 gives it only to Feedback
/// Hub. Ctrl+Alt+Space was first, but the Claude desktop app holds it for quick entry. `"hotkey"` overrides it.
pub const DEFAULT_HOTKEY: &str = "Win+F";
// The two special `keepSearchSeconds` values chosen (2026-11-12).
const KEEP_UNTIL_CLEARED: i64 = -1;
const ALWAYS_START_EMPTY: i64 = 0;

#[derive(Debug, PartialEq)]
pub struct Config {
    pub keep_search_seconds: i64,
    /// `"index"`: which file index answers (`"everything"`, `"trial"`, `"native"`); the native index by default.
    pub index: Backend,
    /// Discover removable drives when the native popup is used. Never changes the service.
    pub search_removable: bool,
    /// `"hotkey"`: the global key that toggles the popup, or None for `"none"`. Read once, when the resident starts.
    pub hotkey: Option<Chord>,
    /// Set when `"hotkey"` didn't parse and the default is in use: the sentence to log and show.
    pub hotkey_problem: Option<String>,
    /// `"preferredFolders"`: folders whose files rank a little higher, full paths or under the profile folder;
    /// None (the built-in `ranking::DEFAULT_PREFERRED_FOLDERS`) when missing or not a list of strings. Read once,
    /// when Scout starts.
    pub preferred_folders: Option<Vec<String>>,
    /// `"defenderExclusionForSearch"`: the opt-in Defender process exclusion for the content search helper, off
    /// unless exactly `true`. Scout itself never changes Defender (it has no admin rights); the elevated
    /// `scripts/defender-exclusion.ps1`, which the installer runs, reads this and adds the exclusion while it's true.
    /// The popup reads it only to skip the slow-search hint when it's on.
    pub defender_exclusion_for_search: bool,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            keep_search_seconds: DEFAULT_KEEP_SEARCH_SECONDS,
            index: Backend::default(),
            search_removable: false,
            hotkey: hotkey::read_setting("hotkey", None, DEFAULT_HOTKEY).chord,
            hotkey_problem: None,
            preferred_folders: None,
            defender_exclusion_for_search: false,
        }
    }
}

impl Config {
    pub fn restores(&self, elapsed: Option<Duration>) -> bool {
        restores(self.keep_search_seconds, elapsed)
    }
}

/// Whether a search closed `elapsed` ago (None: never closed) is still kept under `keepSearchSeconds` = `seconds`.
pub fn restores(seconds: i64, elapsed: Option<Duration>) -> bool {
    match seconds {
        KEEP_UNTIL_CLEARED => elapsed.is_some(),
        ALWAYS_START_EMPTY => false,
        seconds => elapsed.is_some_and(|d| d < Duration::from_secs(seconds as u64)),
    }
}

pub fn settings_path() -> Option<PathBuf> {
    Some(PathBuf::from(std::env::var_os("APPDATA")?).join("Scout/settings.json"))
}

fn parse(value: &Value) -> Config {
    let seconds = value
        .get("keepSearchSeconds")
        .and_then(Value::as_i64)
        .filter(|n| *n >= KEEP_UNTIL_CLEARED)
        .unwrap_or(DEFAULT_KEEP_SEARCH_SECONDS);
    let index = value
        .get("index")
        .and_then(Value::as_str)
        .and_then(Backend::parse)
        .unwrap_or_default();
    let hotkey = hotkey::read_setting(
        "hotkey",
        value.get("hotkey").and_then(Value::as_str),
        DEFAULT_HOTKEY,
    );
    let preferred_folders = value
        .get("preferredFolders")
        .and_then(Value::as_array)
        .and_then(|list| {
            list.iter()
                .map(|folder| folder.as_str().map(str::to_owned))
                .collect::<Option<Vec<_>>>()
        });
    Config {
        keep_search_seconds: seconds,
        index,
        search_removable: value.get("searchRemovable") == Some(&Value::Bool(true)),
        hotkey: hotkey.chord,
        hotkey_problem: hotkey.problem,
        preferred_folders,
        defender_exclusion_for_search: value.get("defenderExclusionForSearch")
            == Some(&Value::Bool(true)),
    }
}

fn load_path(path: &Path) -> Config {
    fs::read(path)
        .ok()
        .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
        .as_ref()
        .map(parse)
        .unwrap_or_default()
}

pub fn load() -> Config {
    settings_path()
        .as_deref()
        .map(load_path)
        .unwrap_or_default()
}

/// Never overwrite an existing file, including invalid JSON the user may be editing.
pub fn ensure_settings(path: &Path) -> std::io::Result<()> {
    use std::io::Write;
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    match fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
    {
        Ok(mut file) => {
            let defaults = json!({
                "keepSearchSeconds": DEFAULT_KEEP_SEARCH_SECONDS,
                "hotkey": DEFAULT_HOTKEY,
            });
            file.write_all(serde_json::to_string_pretty(&defaults)?.as_bytes())
        }
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => Ok(()),
        Err(error) => Err(error),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn removable_media_must_be_enabled_explicitly() {
        assert!(parse(&json!({"searchRemovable":true})).search_removable);
        for settings in [
            json!({}),
            json!({"searchRemovable":"true"}),
            json!({"searchRemovable":false}),
        ] {
            assert!(!parse(&settings).search_removable);
        }
    }

    #[test]
    fn validates_settings_and_uses_defaults() {
        for value in [
            json!(null),
            json!([]),
            json!({}),
            json!({"keepSearchSeconds": -2}),
            json!({"keepSearchSeconds": "90"}),
            json!({"keepSearchSeconds": 1.5}),
            json!({"keepSearchSeconds": u64::MAX}),
            json!({"index": "Native"}),
            json!({"index": 2}),
            json!({"index": "es"}),
            json!({"preferredFolders": "Documents"}),
            json!({"preferredFolders": ["Documents", 2]}),
            json!({"defenderExclusionForSearch": "true"}),
            json!({"defenderExclusionForSearch": 1}),
            json!({"defenderExclusionForSearch": false}),
        ] {
            assert_eq!(parse(&value), Config::default());
        }
        for (name, backend) in [
            ("everything", Backend::Everything),
            ("trial", Backend::Trial),
            ("native", Backend::Native),
        ] {
            assert_eq!(parse(&json!({"index": name})).index, backend);
        }
        assert!(parse(&json!({"defenderExclusionForSearch": true})).defender_exclusion_for_search);
        for seconds in [-1, 0, 1, 90, i64::MAX] {
            assert_eq!(
                parse(&json!({"keepSearchSeconds": seconds})).keep_search_seconds,
                seconds
            );
        }
    }
    #[test]
    fn the_hotkey_defaults_to_win_f_and_reads_none_or_another_chord() {
        let default: Chord = "Win+F".parse().unwrap();
        assert!(default.needs_hook());
        assert_eq!(Config::default().hotkey, Some(default));
        assert_eq!(parse(&json!({})).hotkey, Some(default));
        assert_eq!(parse(&json!({"hotkey": "none"})).hotkey, None);
        assert_eq!(parse(&json!({"hotkey": "none"})).hotkey_problem, None);
        let win = parse(&json!({"hotkey": "win+shift+f9"}));
        assert_eq!(win.hotkey, Some("Win+Shift+F9".parse().unwrap()));
        assert!(win.hotkey.unwrap().needs_hook());
        let bad = parse(&json!({"hotkey": "Ctrl+Alt"}));
        assert_eq!(bad.hotkey, Some(default));
        assert!(bad.hotkey_problem.unwrap().contains("\"hotkey\""));
    }
    #[test]
    fn the_first_settings_file_includes_the_hotkey() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("Scout/settings.json");
        ensure_settings(&path).unwrap();
        let written: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert_eq!(written["hotkey"], DEFAULT_HOTKEY);
    }
    #[test]
    fn retention_expires_at_deadline_and_supports_both_special_values() {
        assert!(!Config::default().restores(None));
        assert!(Config::default().restores(Some(Duration::from_secs(89))));
        assert!(!Config::default().restores(Some(Duration::from_secs(90))));
        assert!(
            !Config {
                keep_search_seconds: 0,
                ..Config::default()
            }
            .restores(Some(Duration::ZERO))
        );
        assert!(
            Config {
                keep_search_seconds: -1,
                ..Config::default()
            }
            .restores(Some(Duration::MAX))
        );
        // A finished search (Open or Reveal) clears the close time; no setting keeps a search without one.
        for keep_search_seconds in [-1, 0, 90] {
            assert!(
                !Config {
                    keep_search_seconds,
                    ..Config::default()
                }
                .restores(None)
            );
        }
    }
    #[test]
    fn preferred_folders_are_a_list_of_strings() {
        let parsed = parse(&json!({"preferredFolders": ["Documents\\Notes", "D:\\Projects"]}));
        assert_eq!(
            parsed.preferred_folders,
            Some(vec![
                "Documents\\Notes".to_owned(),
                "D:\\Projects".to_owned()
            ])
        );
        assert_eq!(
            parse(&json!({"preferredFolders": []})).preferred_folders,
            Some(Vec::new())
        );
    }
    #[test]
    fn missing_invalid_and_edited_files_do_not_block_opening() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("Scout/settings.json");
        assert_eq!(load_path(&path), Config::default());
        ensure_settings(&path).unwrap();
        assert_eq!(load_path(&path), Config::default());
        fs::write(&path, br#"{"keepSearchSeconds":0}"#).unwrap();
        ensure_settings(&path).unwrap();
        assert_eq!(load_path(&path).keep_search_seconds, 0);
        fs::write(&path, "broken JSON").unwrap();
        assert_eq!(load_path(&path), Config::default());
        ensure_settings(&path).unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "broken JSON");
    }
}
