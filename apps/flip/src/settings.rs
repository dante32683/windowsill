//! `%APPDATA%\Flip\settings.json` (design, Flip settings). Read once per job; written only by
//! `write_defaults`, when `flipw settings` finds no file to open. A missing file gives the defaults silently; a
//! file that can't be read or parsed gives the defaults and a `problem` the caller can show ("Couldn't read
//! settings; using defaults"). Unknown keys are ignored.
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

/// Whether "no loss" may change a file's type (PNG to WebP, WAV to FLAC).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum TypeChanges {
    #[default]
    Everywhere,
    Never,
}

/// The default sharing size, in decimal MB (design, Flip settings).
const DEFAULT_SHARING_MEGABYTES: u32 = 20;

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Settings {
    pub type_changes: TypeChanges,
    /// Not used before phase 6.
    pub newer_video_codecs: bool,
    /// Positive decimal MB. A zero budget is an invalid settings file.
    pub sharing_megabytes: u32,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            type_changes: TypeChanges::default(),
            newer_video_codecs: false,
            sharing_megabytes: DEFAULT_SHARING_MEGABYTES,
        }
    }
}
impl Settings {
    /// Sharing uses decimal MB, as the design's attachment limit specifies.
    pub fn sharing_bytes(&self) -> u64 {
        u64::from(self.sharing_megabytes) * 1_000_000
    }
}

/// The settings a job runs with and, when the file was there but unusable, why the defaults were used.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Loaded {
    pub settings: Settings,
    pub problem: Option<String>,
}

/// Parses the file's text. Text that isn't a JSON object of the right shapes gives the defaults and a problem.
pub fn parse(text: &str) -> Loaded {
    // serde would also accept a bare array as the struct's fields in order; the file must be an object.
    let parsed = serde_json::from_str::<serde_json::Value>(text)
        .map_err(|error| error.to_string())
        .and_then(|value| match value {
            serde_json::Value::Object(_) => serde_json::from_value::<Settings>(value)
                .map_err(|error| error.to_string())
                .and_then(|settings| {
                    if settings.sharing_megabytes == 0 {
                        Err("sharingMegabytes must be positive".to_owned())
                    } else {
                        Ok(settings)
                    }
                }),
            _ => Err("expected a JSON object".to_owned()),
        });
    match parsed {
        Ok(settings) => Loaded {
            settings,
            problem: None,
        },
        Err(error) => Loaded {
            settings: Settings::default(),
            problem: Some(format!("settings.json: {error}")),
        },
    }
}

/// Reads the file at `path`: absent is not a problem, unreadable is.
pub fn read(path: &Path) -> Loaded {
    match std::fs::read_to_string(path) {
        Ok(text) => parse(&text),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Loaded::default(),
        Err(error) => Loaded {
            settings: Settings::default(),
            problem: Some(format!("{}: {error}", path.display())),
        },
    }
}

/// Where the settings file lives. `FLIP_SETTINGS` overrides it, which is how tests (and a curious user
/// running the CLI) point a run at another file.
pub fn path() -> Option<PathBuf> {
    if let Some(over) = std::env::var_os("FLIP_SETTINGS") {
        return Some(PathBuf::from(over));
    }
    Some(
        PathBuf::from(std::env::var_os("APPDATA")?)
            .join("Flip")
            .join("settings.json"),
    )
}

/// The settings for the job about to start.
pub fn load() -> Loaded {
    path().map_or_else(Loaded::default, |path| read(&path))
}

/// The defaults as the file holds them: every key, pretty-printed as the suite's other apps write theirs (Glimpse's
/// `config.json`), so a user opening the file sees each choice there is.
pub fn defaults_text() -> String {
    serde_json::to_string_pretty(&Settings::default())
        .expect("a struct of plain fields always serializes")
        + "\n"
}

/// Writes the defaults to `path` when no file is there, creating its folder, so "Edit settings…" has a file to
/// open. Never replaces a file that exists, even one that doesn't parse: that is the user's to fix. A write that
/// fails after the file was made removes it again, since a partial file would then never be replaced.
pub fn write_defaults(path: &Path) -> std::io::Result<()> {
    if let Some(folder) = path.parent() {
        std::fs::create_dir_all(folder)?;
    }
    match std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
    {
        Ok(mut file) => {
            let written = std::io::Write::write_all(&mut file, defaults_text().as_bytes());
            drop(file);
            if written.is_err() {
                // Flip's own file, made a moment ago; best effort, as the write's error is what gets reported.
                let _ = std::fs::remove_file(path);
            }
            written
        }
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => Ok(()),
        Err(error) => Err(error),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_file_gives_defaults_without_a_problem() {
        let dir = tempfile::tempdir().unwrap();
        let loaded = read(&dir.path().join("settings.json"));
        assert_eq!(loaded, Loaded::default());
        assert_eq!(loaded.settings.type_changes, TypeChanges::Everywhere);
        assert_eq!(loaded.settings.sharing_megabytes, DEFAULT_SHARING_MEGABYTES);
    }

    #[test]
    fn unreadable_file_gives_defaults_and_a_problem() {
        let dir = tempfile::tempdir().unwrap();
        // A directory where the file should be cannot be read as text.
        let path = dir.path().join("settings.json");
        std::fs::create_dir(&path).unwrap();
        let loaded = read(&path);
        assert_eq!(loaded.settings, Settings::default());
        assert!(loaded.problem.is_some());
        // So does text that isn't UTF-8 JSON.
        std::fs::remove_dir(&path).unwrap();
        std::fs::write(&path, [0xff, 0xfe, 0x00]).unwrap();
        assert!(read(&path).problem.is_some());
    }

    #[test]
    fn unparsable_or_mistyped_text_gives_defaults_and_a_problem() {
        for text in [
            "",
            "{",
            "[]",
            r#"{"typeChanges":"sometimes"}"#,
            r#"{"sharingMegabytes":"big"}"#,
            r#"{"sharingMegabytes":0}"#,
        ] {
            let loaded = parse(text);
            assert_eq!(loaded.settings, Settings::default(), "{text}");
            assert!(loaded.problem.is_some(), "{text}");
        }
    }

    #[test]
    fn written_defaults_read_back_as_the_defaults_and_never_replace_a_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("Flip").join("settings.json");
        write_defaults(&path).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        for key in ["typeChanges", "newerVideoCodecs", "sharingMegabytes"] {
            assert!(text.contains(key), "{text}");
        }
        assert_eq!(read(&path), Loaded::default());
        std::fs::write(&path, "{ broken").unwrap();
        write_defaults(&path).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "{ broken");
    }

    #[test]
    fn unknown_keys_are_ignored_and_known_ones_apply() {
        let loaded = parse(
            r#"{"typeChanges":"never","sharingMegabytes":10,"newerVideoCodecs":true,"someFutureKey":[1,2]}"#,
        );
        assert_eq!(loaded.problem, None);
        assert_eq!(loaded.settings.type_changes, TypeChanges::Never);
        assert_eq!(loaded.settings.sharing_megabytes, 10);
        assert!(loaded.settings.newer_video_codecs);
        assert_eq!(parse("{}"), Loaded::default());
    }
}
