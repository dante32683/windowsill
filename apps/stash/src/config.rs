//! Options in `%APPDATA%\Stash\settings.json`, written with the defaults on first run.
//! Saved history lives apart, in `%LOCALAPPDATA%\Stash`.

use crate::extension::Extension;
use serde_json::{Value, json};
use sill::hotkey::{self, Chord};
use std::{
    collections::{HashMap, HashSet},
    env, fs,
    path::PathBuf,
};

// Stash's existing history and key-retention policy, in entries and minutes.
const DEFAULT_MAX_ENTRIES: u64 = 500;
const MIN_MAX_ENTRIES: u64 = 10;
const MAX_MAX_ENTRIES: u64 = 5000;
const DEFAULT_KEY_MINUTES: u64 = 60;
const MAX_KEY_MINUTES: u64 = 24 * 60;
// RFC 9562 UUIDv4: 128 bits, with the version in octet 6 and variant in octet 8.
const UUID_BYTES: usize = 16;
const UUID_VERSION_OCTET: usize = 6;
const UUID_VARIANT_OCTET: usize = 8;
const UUID_VERSION_MASK: u8 = 0x0f;
const UUID_VERSION_4: u8 = 0x40;
const UUID_VARIANT_MASK: u8 = 0x3f;
const UUID_VARIANT_RFC: u8 = 0x80;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PasteKeys {
    CtrlV,
    ShiftInsert,
}

pub struct Config {
    pub load_failed: bool,
    /// The key that opens the panel (`"hotkey"`), or None for no key (`"none"`; `stash open` still works).
    pub hotkey: Option<Chord>,
    /// Set when `"hotkey"` didn't parse and the default is in use: the sentence to log and show.
    pub hotkey_problem: Option<String>,
    /// The whole file as read, for an extension's own settings (`crate::extension::Start`); None when it couldn't
    /// be read.
    pub settings: Option<Value>,
    pub max_entries: usize,
    pub key_minutes: u64,
    /// Programs that paste with a different shortcut, by lowercase file name.
    pub paste_keys: HashMap<String, PasteKeys>,
    /// Programs whose copies are never saved (`"neverSave"`), by lowercase file name.
    pub never_save: HashSet<String>,
}

/// Windows' system RNG; failure must never produce predictable identities or secrets.
pub fn random_bytes() -> [u8; UUID_BYTES] {
    use windows::Win32::Security::Cryptography::{BCRYPT_USE_SYSTEM_PREFERRED_RNG, BCryptGenRandom};
    let mut bytes = [0; UUID_BYTES];
    // Fail closed: there is no safe fallback for secrets or persisted identity.
    unsafe { BCryptGenRandom(None, &mut bytes, BCRYPT_USE_SYSTEM_PREFERRED_RNG).ok().expect("Windows RNG failed") };
    bytes
}

pub fn random_id() -> String {
    let mut bytes = random_bytes();
    bytes[UUID_VERSION_OCTET] = (bytes[UUID_VERSION_OCTET] & UUID_VERSION_MASK) | UUID_VERSION_4;
    bytes[UUID_VARIANT_OCTET] = (bytes[UUID_VARIANT_OCTET] & UUID_VARIANT_MASK) | UUID_VARIANT_RFC;
    let hex: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
    format!("{}-{}-{}-{}-{}", &hex[..8], &hex[8..12], &hex[12..16], &hex[16..20], &hex[20..])
}

pub fn settings_path() -> Option<PathBuf> {
    Some(PathBuf::from(env::var_os("APPDATA")?).join("Stash").join("settings.json"))
}

pub fn data_dir() -> PathBuf {
    let base = env::var_os("LOCALAPPDATA").map(PathBuf::from).unwrap_or_else(env::temp_dir);
    base.join("Stash")
}

fn defaults() -> Value {
    json!({
        "hotkey": crate::hook::DEFAULT_HOTKEY,
        "maxEntries": DEFAULT_MAX_ENTRIES,
        "keyMinutes": DEFAULT_KEY_MINUTES,
        // mintty (Git Bash) pastes with Shift+Insert; Ctrl+V there is a literal key.
        "pasteWith": { "mintty.exe": "shift+insert" }
    })
}

/// Reads settings.json at `path`, writing it when it is missing or the extension added its own defaults.
pub(crate) fn load_path(path: &std::path::Path, extension: Option<&dyn Extension>) -> std::io::Result<Config> {
    let (mut value, mut changed) = match fs::read(path) {
        Ok(bytes) => (serde_json::from_slice::<Value>(&bytes)?, false),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => (defaults(), true),
        Err(e) => return Err(e),
    };
    if !value.is_object() {
        return Err(std::io::Error::other("settings must be a JSON object"));
    }
    if let Some(extension) = extension {
        changed |= extension.fill_settings(&mut value);
    }
    if changed {
        sill::file::write_bytes_atomic(path, &serde_json::to_vec_pretty(&value)?)?;
    }
    let mut config = parse(Some(&value));
    config.settings = Some(value);
    Ok(config)
}

/// The copy of the last settings that loaded, in the data folder.
const LAST_GOOD_FILE: &str = "settings.last-good.json";

/// The settings. When the file can't be read or saved, the last ones that loaded, with `load_failed` set.
pub fn load(extension: Option<&dyn Extension>) -> Config {
    let Some(path) = settings_path() else { return Config { load_failed: true, ..parse(None) } };
    load_or_last_good(&path, &data_dir().join(LAST_GOOD_FILE), extension)
}

/// A typo in settings.json must not bring back the defaults: the default `maxEntries` would delete the history past
/// 500 entries for good, and the default `neverSave` would save a password manager's copies.
fn load_or_last_good(path: &std::path::Path, last_good: &std::path::Path, extension: Option<&dyn Extension>) -> Config {
    match load_path(path, extension) {
        Ok(config) => {
            if let Err(e) = keep_last_good(path, last_good) {
                crate::app::log(&format!("the copy of the settings couldn't be saved: {e}"));
            }
            config
        }
        Err(e) => {
            crate::app::log(&format!("settings couldn't be loaded or saved: {e}"));
            let last = fs::read(last_good).ok().and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok());
            let mut config = parse(last.as_ref());
            if last.is_none() {
                config.max_entries = MAX_MAX_ENTRIES as usize;
            }
            config.load_failed = true;
            config
        }
    }
}

fn keep_last_good(path: &std::path::Path, last_good: &std::path::Path) -> std::io::Result<()> {
    let bytes = fs::read(path)?;
    if fs::read(last_good).is_ok_and(|kept| kept == bytes) {
        return Ok(());
    }
    if let Some(dir) = last_good.parent() {
        fs::create_dir_all(dir)?;
    }
    sill::file::write_bytes_atomic(last_good, &bytes)
}

/// How many entries to keep. A value Stash can't use keeps the most it can, since a smaller guess would delete
/// history at the next save.
fn max_entries(value: Option<&Value>) -> usize {
    let entries = match value {
        None => DEFAULT_MAX_ENTRIES,
        Some(value) => value.as_u64().filter(|n| (MIN_MAX_ENTRIES..=MAX_MAX_ENTRIES).contains(n)).unwrap_or(MAX_MAX_ENTRIES),
    };
    entries as usize
}

/// The programs in `neverSave`, lowercase: a list, or one name written without the brackets.
fn never_save(value: Option<&Value>) -> HashSet<String> {
    match value {
        Some(Value::String(app)) => HashSet::from([app.to_lowercase()]),
        Some(Value::Array(apps)) => apps.iter().filter_map(Value::as_str).map(str::to_lowercase).collect(),
        _ => HashSet::new(),
    }
}

pub(crate) fn parse(value: Option<&Value>) -> Config {
    let get = |k: &str| value.and_then(|v| v.get(k));
    let mut paste_keys = HashMap::new();
    if let Some(map) = get("pasteWith").and_then(Value::as_object) {
        for (app, keys) in map {
            let keys = match keys.as_str().map(str::to_lowercase).as_deref() {
                Some("shift+insert") => PasteKeys::ShiftInsert,
                Some("ctrl+v") => PasteKeys::CtrlV,
                _ => continue,
            };
            paste_keys.insert(app.to_lowercase(), keys);
        }
    } else {
        paste_keys.insert("mintty.exe".to_owned(), PasteKeys::ShiftInsert);
    }
    let hotkey = hotkey::read_setting("hotkey", get("hotkey").and_then(Value::as_str), crate::hook::DEFAULT_HOTKEY);
    Config {
        load_failed: false,
        hotkey: hotkey.chord,
        hotkey_problem: hotkey.problem,
        settings: None,
        max_entries: max_entries(get("maxEntries")),
        key_minutes: get("keyMinutes")
            .and_then(Value::as_u64)
            .filter(|n| (1..=MAX_KEY_MINUTES).contains(n))
            .unwrap_or(DEFAULT_KEY_MINUTES),
        paste_keys,
        never_save: never_save(get("neverSave")),
    }
}

/// Observe the saved bytes without parsing or applying edits to the running configuration.
pub(crate) struct SettingsWatch {
    path: Option<PathBuf>,
    contents: Option<Vec<u8>>,
    pub changed: bool,
}

impl SettingsWatch {
    pub fn new(path: Option<PathBuf>) -> Self {
        let contents = path.as_deref().and_then(|p| read_settings(p).ok()).flatten();
        Self { path, contents, changed: false }
    }

    /// Takes the file as it is now without counting it as an edit: Stash wrote it itself (a card size).
    pub fn accept_own_write(&mut self) {
        if let Some(path) = &self.path
            && let Ok(contents) = read_settings(path)
        {
            self.contents = contents;
        }
    }

    pub fn poll(&mut self) -> std::io::Result<bool> {
        let Some(path) = &self.path else { return Ok(false) };
        let contents = read_settings(path)?;
        let changed = self.contents != contents;
        self.contents = contents;
        self.changed |= changed;
        Ok(changed)
    }
}

fn read_settings(path: &std::path::Path) -> std::io::Result<Option<Vec<u8>>> {
    match fs::read(path) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_watch_detects_edits_replacement_and_deletion_without_reloading() {
        let path = env::temp_dir().join(format!("stash-watch-{}.json", random_id()));
        let mut watch = SettingsWatch::new(Some(path.clone()));
        assert!(!watch.poll().unwrap());
        fs::write(&path, b"{}").unwrap();
        assert!(watch.poll().unwrap());
        assert!(watch.changed);
        assert!(!watch.poll().unwrap());
        // Invalid JSON is still an edit that requires restart; the watcher never parses it.
        fs::write(&path, b"invalid").unwrap();
        assert!(watch.poll().unwrap());
        fs::remove_file(&path).unwrap();
        assert!(watch.poll().unwrap());
        assert!(!watch.poll().unwrap());
        assert!(watch.changed);
    }

    #[test]
    fn missing_or_bad_values_use_defaults() {
        let c = parse(Some(&json!({ "maxEntries": 0, "keyMinutes": "x" })));
        assert_eq!(c.max_entries, 5000, "a value Stash can't use must not delete history");
        assert_eq!(c.key_minutes, 60);
        assert_eq!(parse(Some(&json!({ "maxEntries": "2000" }))).max_entries, 5000);
        assert_eq!(parse(Some(&json!({}))).max_entries, 500);
        assert!(parse(Some(&json!({ "neverSave": "KeePassXC.exe" }))).never_save.contains("keepassxc.exe"));
        assert_eq!(parse(None).paste_keys.get("mintty.exe"), Some(&PasteKeys::ShiftInsert));
    }

    #[test]
    fn the_hotkey_defaults_to_win_v_and_reads_none_or_another_chord() {
        let win_v: Chord = "Win+V".parse().unwrap();
        assert_eq!(parse(None).hotkey, Some(win_v));
        assert_eq!(parse(Some(&json!({}))).hotkey_problem, None);
        assert_eq!(parse(Some(&json!({ "hotkey": "none" }))).hotkey, None);
        assert_eq!(parse(Some(&json!({ "hotkey": "ctrl+alt+v" }))).hotkey, Some("Ctrl+Alt+V".parse().unwrap()));
        let bad = parse(Some(&json!({ "hotkey": "Ctrl+" })));
        assert_eq!(bad.hotkey, Some(win_v));
        assert!(bad.hotkey_problem.unwrap().contains("\"hotkey\""));
        // A value that is not text counts as absent: the default, with nothing to report.
        assert_eq!(parse(Some(&json!({ "hotkey": 5 }))).hotkey, Some(win_v));
    }

    #[test]
    fn first_run_writes_defaults_and_existing_settings_stay_stable() {
        let path = env::temp_dir().join(format!("stash-settings-{}.json", random_id()));
        let first = load_path(&path, None).unwrap();
        assert_eq!(first.max_entries, 500);
        let saved = fs::read(&path).unwrap();
        let value: Value = serde_json::from_slice(&saved).unwrap();
        for (key, expected) in defaults().as_object().unwrap() {
            assert_eq!(&value[key], expected);
        }
        assert_eq!(value, defaults());
        load_path(&path, None).unwrap();
        assert_eq!(fs::read(&path).unwrap(), saved);
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn a_typo_keeps_the_last_settings_that_loaded() {
        let dir = env::temp_dir().join(format!("stash-settings-{}", random_id()));
        fs::create_dir_all(&dir).unwrap();
        let (path, last_good) = (dir.join("settings.json"), dir.join("data").join(LAST_GOOD_FILE));
        let load = || load_or_last_good(&path, &last_good, None);
        fs::write(&path, r#"{ "maxEntries": 2000 "neverSave": ["keepassxc.exe"] }"#).unwrap();
        let first = load();
        assert!(first.load_failed);
        assert_eq!(first.max_entries, 5000, "nothing to go by, so nothing is deleted");
        fs::write(&path, r#"{ "maxEntries": 2000, "neverSave": ["keepassxc.exe"] }"#).unwrap();
        assert!(!load().load_failed);
        fs::write(&path, r#"{ "maxEntries": 2000, "neverSave": ["keepassxc.exe",, "a.exe"] }"#).unwrap();
        let config = load();
        assert!(config.load_failed);
        assert_eq!(config.max_entries, 2000);
        assert!(config.never_save.contains("keepassxc.exe"));
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn unknown_settings_survive_and_public_reads_do_not_rewrite_the_file() {
        let path = env::temp_dir().join(format!("stash-settings-{}.json", random_id()));
        let original = br#"{ "maxEntries": 42, "future": {"enabled": true, "token": "keep", "port": "opaque"} }"#;
        fs::write(&path, original).unwrap();
        assert_eq!(load_path(&path, None).unwrap().max_entries, 42);
        let saved = fs::read(&path).unwrap();
        let value: Value = serde_json::from_slice(&saved).unwrap();
        assert_eq!(value["future"], json!({"enabled": true, "token": "keep", "port": "opaque"}));
        assert_eq!(saved, original);
        fs::remove_file(path).unwrap();
    }

    /// Adds `"added": {"id": <random>}` when it is missing, as an extension's own settings would.
    struct Filler;

    impl Extension for Filler {
        fn fill_settings(&self, settings: &mut Value) -> bool {
            let missing = settings.get("added").is_none();
            if missing {
                settings["added"] = json!({ "id": random_id() });
            }
            missing
        }

        fn start(&mut self, _start: crate::extension::Start<'_>) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn an_extension_s_settings_are_saved_once_and_other_keys_stay() {
        let path = env::temp_dir().join(format!("stash-settings-{}.json", random_id()));
        fs::write(&path, r#"{"maxEntries":42,"extra":"keep"}"#).unwrap();
        let first = load_path(&path, Some(&Filler)).unwrap();
        let saved = fs::read(&path).unwrap();
        let second = load_path(&path, Some(&Filler)).unwrap();
        assert_eq!(fs::read(&path).unwrap(), saved, "the second read changes nothing");
        let id = |config: &Config| config.settings.as_ref().unwrap()["added"]["id"].clone();
        assert_eq!(id(&first), id(&second));
        assert_eq!(second.max_entries, 42);
        let value: Value = serde_json::from_slice(&saved).unwrap();
        assert_eq!(value["extra"], "keep");
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn reads_values() {
        let c = parse(Some(&json!({ "maxEntries": 200, "pasteWith": { "Foo.EXE": "Shift+Insert", "bad.exe": "x" } })));
        assert_eq!(c.max_entries, 200);
        assert_eq!(c.paste_keys.get("foo.exe"), Some(&PasteKeys::ShiftInsert));
        assert!(!c.paste_keys.contains_key("bad.exe"));
        assert!(!c.paste_keys.contains_key("mintty.exe"));
    }

    #[test]
    fn reads_never_save_by_lowercase_file_name() {
        let c = parse(Some(&json!({ "neverSave": ["KeePassXC.exe", 7, "notepad.exe"] })));
        assert!(c.never_save.contains("keepassxc.exe") && c.never_save.contains("notepad.exe"));
        assert_eq!(c.never_save.len(), 2);
        assert!(parse(None).never_save.is_empty());
    }
}
