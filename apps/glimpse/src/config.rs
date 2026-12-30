//! Options in `%APPDATA%\Glimpse\config.json`, written with the defaults on first run.

use serde_json::{Value, json};
use sill::hotkey::{self, Chord};
use std::{env, fs, path::PathBuf, time::Duration};

/// The default keys, in the spelling the settings take.
const DEFAULT_SCREENSHOT_KEY: &str = "Win+Shift+S";
const DEFAULT_RECORD_KEY: &str = "Win+Shift+R";
/// Alt+Shift+C was the shortcut set for PowerToys Color Picker, which Glimpse replaces.
const DEFAULT_COLOR_PICKER_KEY: &str = "Alt+Shift+C";
/// The capture timer's key (chosen 2026-11-15): Print Screen's own key, with Ctrl so plain Print Screen still captures.
const DEFAULT_TIMER_KEY: &str = "Ctrl+PrintScreen";

/// Screenshot lifetime chosen 2026-11-10.
const PREVIEW_SECONDS: f64 = 3.5;
/// Recording cards allow longer for dragging a completed video.
const RECORDING_PREVIEW_SECONDS: f64 = 5.0;
/// Existing config policy: half a second through two minutes.
const PREVIEW_RANGE: std::ops::RangeInclusive<f64> = 0.5..=120.0;

pub struct Config {
    /// Empty means the Windows Screenshots folder.
    pub save_folder: String,
    pub preview: Duration,
    /// Print Screen also takes a screenshot.
    pub print_screen: bool,
    /// `"screenshotKey"`, `"recordKey"`, and `"colorPickerKey"`; None when the setting is `"none"`.
    pub screenshot_key: Option<Chord>,
    pub record_key: Option<Chord>,
    pub color_picker_key: Option<Chord>,
    /// `"timerKey"`: starts a 3 s capture timer (`countdown.rs`).
    pub timer_key: Option<Chord>,
    /// One sentence for each setting problem, to show once at start: an unreadable file (every setting uses its
    /// default) or a key setting that didn't parse (that key uses its default).
    pub problems: Vec<String>,
    /// Empty means `Videos\Screen Recordings`.
    pub recording_folder: String,
    pub recording_preview: Duration,
    /// `"mostCompatibleRecording"`: record H.264 only, which plays on every device, instead of the best encoder
    /// the GPU has (HEVC, then AV1) that this PC can also play back.
    pub most_compatible_recording: bool,
}

/// `%APPDATA%\Glimpse\config.json`, whether or not it exists yet (the update switch creates it).
pub fn path() -> Option<PathBuf> {
    Some(PathBuf::from(env::var_os("APPDATA")?).join("Glimpse").join("config.json"))
}

/// `config.json`, if it's there to open (the tray's Edit settings…). `load` writes it on first run.
pub fn settings_file() -> Option<PathBuf> {
    path().filter(|path| path.exists())
}

pub fn load() -> Config {
    let Some(path) = path() else { return parse(None) };
    if !path.exists() {
        write_defaults(&path);
    }
    let read = fs::read_to_string(&path).map_err(|e| e.to_string()).and_then(|text| parse_json(&text));
    match read {
        Ok(value) => parse(Some(&value)),
        Err(error) => {
            crate::app::log(&format!("settings unreadable, using the defaults: {error}"));
            let mut config = parse(None);
            config.problems.insert(0, SETTINGS_UNREADABLE.to_owned());
            config
        }
    }
}

/// The balloon's sentence when `config.json` exists but can't be used; the log line has the cause.
const SETTINGS_UNREADABLE: &str = "Couldn't read config.json. Using the default settings.";

fn write_defaults(path: &std::path::Path) {
    let defaults = json!({
        "saveFolder": "",
        "previewSeconds": PREVIEW_SECONDS,
        "printScreen": true,
        "screenshotKey": DEFAULT_SCREENSHOT_KEY,
        "recordKey": DEFAULT_RECORD_KEY,
        "colorPickerKey": DEFAULT_COLOR_PICKER_KEY,
        "timerKey": DEFAULT_TIMER_KEY,
        "recordingFolder": "",
        "recordingPreviewSeconds": RECORDING_PREVIEW_SECONDS,
        "mostCompatibleRecording": false
    });
    let saved = path
        .parent()
        .map_or(Ok(()), fs::create_dir_all)
        .and_then(|()| fs::write(path, serde_json::to_string_pretty(&defaults).unwrap_or_default()));
    if let Err(error) = saved {
        crate::app::log(&format!("config defaults couldn't be saved: {error}"));
    }
}

/// The settings object in `text`, or why it isn't one.
fn parse_json(text: &str) -> std::result::Result<Value, String> {
    let value: Value = serde_json::from_str(text).map_err(|e| e.to_string())?;
    if value.is_object() { Ok(value) } else { Err("the top level is not an object".to_owned()) }
}

fn parse(value: Option<&Value>) -> Config {
    let seconds = |key: &str, default: f64| {
        let s = value.and_then(|v| v.get(key)?.as_f64()).filter(|s| PREVIEW_RANGE.contains(s)).unwrap_or(default);
        Duration::from_secs_f64(s)
    };
    let text = |key: &str| value.and_then(|v| v.get(key)?.as_str().map(str::to_owned)).unwrap_or_default();
    let flag = |key: &str| value.and_then(|v| v.get(key)?.as_bool()).unwrap_or(true);
    // Old files have an on/off flag per key (`legacy`); one set to false means "none" while the key's own setting is
    // absent. New files are written with the key settings only.
    let mut problems = Vec::new();
    let mut key = |name: &str, legacy: Option<&str>, default: &str| {
        let text = value.and_then(|v| v.get(name)?.as_str());
        if text.is_none() && legacy.is_some_and(|legacy| !flag(legacy)) {
            return None;
        }
        let setting = hotkey::read_setting(name, text, default);
        problems.extend(setting.problem);
        setting.chord
    };
    let screenshot_key = key("screenshotKey", Some("winShiftS"), DEFAULT_SCREENSHOT_KEY);
    let record_key = key("recordKey", Some("winShiftR"), DEFAULT_RECORD_KEY);
    let color_picker_key = key("colorPickerKey", Some("altShiftC"), DEFAULT_COLOR_PICKER_KEY);
    let timer_key = key("timerKey", None, DEFAULT_TIMER_KEY);
    Config {
        save_folder: text("saveFolder"),
        preview: seconds("previewSeconds", PREVIEW_SECONDS),
        print_screen: flag("printScreen"),
        screenshot_key,
        record_key,
        color_picker_key,
        timer_key,
        problems,
        recording_folder: text("recordingFolder"),
        // A video is more likely to be dragged somewhere at once, so its card stays longer.
        recording_preview: seconds("recordingPreviewSeconds", RECORDING_PREVIEW_SECONDS),
        most_compatible_recording: value.and_then(|v| v.get("mostCompatibleRecording")?.as_bool()).unwrap_or(false),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_or_bad_values_use_defaults() {
        let c = parse(Some(&json!({ "previewSeconds": 0 })));
        assert_eq!(c.preview, Duration::from_millis(3500));
        assert!(c.print_screen);
        assert!(parse(None).save_folder.is_empty());
        assert_eq!(parse(None).recording_preview, Duration::from_secs(5));
        assert_eq!(parse(None).record_key, Some("Win+Shift+R".parse().unwrap()));
        assert_eq!(parse(None).color_picker_key, Some("Alt+Shift+C".parse().unwrap()));
        assert_eq!(parse(None).timer_key, Some("Ctrl+PrintScreen".parse().unwrap()));
        assert_eq!(parse(Some(&json!({ "timerKey": "none" }))).timer_key, None);
        assert_eq!(parse(None).screenshot_key, Some("Win+Shift+S".parse().unwrap()));
        assert!(parse(None).problems.is_empty());
        assert!(!parse(None).most_compatible_recording);
    }

    #[test]
    fn most_compatible_recording_is_read_and_ignores_other_types() {
        assert!(parse(Some(&json!({ "mostCompatibleRecording": true }))).most_compatible_recording);
        assert!(!parse(Some(&json!({ "mostCompatibleRecording": "yes" }))).most_compatible_recording);
    }

    #[test]
    fn keys_can_be_set_to_another_chord_or_none() {
        let c = parse(Some(&json!({ "screenshotKey": "ctrl+alt+s", "recordKey": "none", "colorPickerKey": "F20" })));
        assert_eq!(c.screenshot_key, Some("Ctrl+Alt+S".parse().unwrap()));
        assert_eq!(c.record_key, None);
        assert_eq!(c.color_picker_key, Some("F20".parse().unwrap()));
        assert!(c.problems.is_empty());
    }

    #[test]
    fn an_old_file_with_a_false_flag_turns_that_key_off_until_the_new_setting_exists() {
        let old = parse(Some(&json!({ "winShiftS": false, "winShiftR": false, "altShiftC": false, "printScreen": false })));
        assert_eq!((old.screenshot_key, old.record_key, old.color_picker_key), (None, None, None));
        assert!(!old.print_screen);
        let on = parse(Some(&json!({ "winShiftS": true })));
        assert_eq!(on.screenshot_key, Some("Win+Shift+S".parse().unwrap()));
        // The new setting wins over the old flag.
        let both = parse(Some(&json!({ "winShiftS": false, "screenshotKey": "Win+Shift+S" })));
        assert_eq!(both.screenshot_key, Some("Win+Shift+S".parse().unwrap()));
    }

    #[test]
    fn a_key_that_doesnt_parse_uses_its_default_and_is_reported() {
        let c = parse(Some(&json!({ "screenshotKey": "Hyper+S", "recordKey": "Ctrl+" })));
        assert_eq!(c.screenshot_key, Some("Win+Shift+S".parse().unwrap()));
        assert_eq!(c.record_key, Some("Win+Shift+R".parse().unwrap()));
        assert_eq!(c.problems.len(), 2);
        assert!(c.problems[0].contains("\"screenshotKey\"") && c.problems[0].contains("Hyper"));
    }

    #[test]
    fn preview_seconds_outside_the_range_or_of_the_wrong_type_use_defaults() {
        for bad in [json!(0.4), json!(120.5), json!(-3), json!("8"), json!(null)] {
            let c = parse(Some(&json!({ "previewSeconds": bad, "recordingPreviewSeconds": bad })));
            assert_eq!(c.preview, Duration::from_secs_f64(PREVIEW_SECONDS), "{bad}");
            assert_eq!(c.recording_preview, Duration::from_secs_f64(RECORDING_PREVIEW_SECONDS), "{bad}");
        }
        let edges = parse(Some(&json!({ "previewSeconds": 0.5, "recordingPreviewSeconds": 120 })));
        assert_eq!((edges.preview, edges.recording_preview), (Duration::from_millis(500), Duration::from_secs(120)));
    }

    #[test]
    fn settings_that_are_not_a_json_object_are_rejected() {
        assert!(parse_json("{ \"previewSeconds\": 8 }").is_ok());
        for bad in ["", "{ \"previewSeconds\": ", "[1, 2]", "8", "null"] {
            assert!(parse_json(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn reads_values() {
        let c = parse(Some(&json!({ "saveFolder": "D:\\s", "previewSeconds": 8, "printScreen": false })));
        assert_eq!(c.save_folder, "D:\\s");
        assert_eq!(c.preview, Duration::from_secs(8));
        assert!(!c.print_screen);
    }
}
