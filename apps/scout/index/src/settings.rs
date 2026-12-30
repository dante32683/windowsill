//! The index's machine-wide settings, `%ProgramData%\Scout\index.json`:
//!
//! ```json
//! { "excludeFolders": [".git", "C:\\Windows\\WinSxS", "C:\\Users\\ellis\\dev\\*\\target"] }
//! ```
//!
//! `excludeFolders` uses Everything's pattern rules (`exclude.rs`). The first run seeds the file once from
//! Everything's `exclude_folders` (`%APPDATA%\Everything\Everything.ini`, read-only); from then on the index
//! reads only this file. The folder is owned by Administrators and open only to SYSTEM and Administrators, since
//! the settings decide what the SYSTEM service will reveal, and stage 2's saved index goes beside them. Every
//! load checks that, because a standard user can create `%ProgramData%\Scout` first and would own it.
use crate::exclude::{Excludes, everything_patterns};
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

#[derive(Serialize, Deserialize, Debug, Clone, Default, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct IndexSettings {
    /// Folders skipped with everything under them: a pattern without `\` matches a folder's name anywhere, one
    /// with `\` its full path; `*` and `?` are wildcards that don't cross `\`.
    pub exclude_folders: Vec<String>,
}

impl IndexSettings {
    pub fn excludes(&self) -> Excludes {
        Excludes::from_patterns(&self.exclude_folders)
    }

    pub fn from_json(text: &str) -> Result<Self> {
        serde_json::from_str(text).context("index.json is not valid index settings")
    }

    pub fn to_json(&self) -> String {
        // Serializing a struct of strings can't fail.
        serde_json::to_string_pretty(self).unwrap_or_default() + "\n"
    }

    /// The one-time import: Everything's exclusions as its ini lists them.
    pub fn from_everything_ini(text: &str) -> Self {
        Self {
            exclude_folders: everything_patterns(text),
        }
    }
}

/// Where the settings came from on this run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Origin {
    /// The index's own file, as on every run after the first.
    Existing,
    /// Seeded now from Everything's ini at this path.
    ImportedFromEverything(std::path::PathBuf),
    /// Seeded now with no exclusions, since Everything's ini wasn't there.
    Empty,
}

#[cfg(windows)]
mod disk {
    use super::*;
    use std::os::windows::fs::FileTypeExt;
    use std::path::{Path, PathBuf};

    /// Under `%ProgramData%`.
    const SETTINGS_FOLDER: &str = "Scout";
    const SETTINGS_FILE: &str = "index.json";
    /// Under `%APPDATA%`: the installed (unnamed) Everything 1.5 instance's settings.
    const EVERYTHING_INI: &str = r"Everything\Everything.ini";

    pub fn settings_folder() -> Result<PathBuf> {
        let data = std::env::var("ProgramData").context("ProgramData is missing")?;
        Ok(PathBuf::from(data).join(SETTINGS_FOLDER))
    }

    pub fn settings_path() -> Result<PathBuf> {
        Ok(settings_folder()?.join(SETTINGS_FILE))
    }

    pub fn everything_ini_path() -> Result<PathBuf> {
        let appdata = std::env::var("APPDATA").context("APPDATA is missing")?;
        Ok(PathBuf::from(appdata).join(EVERYTHING_INI))
    }

    /// Read the settings, seeding them from Everything's ini the first time. For an elevated administrator's
    /// process (the examples, `scout-index install`): the service runs as SYSTEM, whose `%APPDATA%` has no
    /// Everything ini, so it uses `load_or_default` and never writes an import.
    pub fn load_or_import() -> Result<(IndexSettings, Origin)> {
        load_in(&settings_folder()?, Some(&everything_ini_path()?))
    }

    /// Read the settings without importing: no file means no exclusions, and nothing is written. For the
    /// service.
    pub fn load_or_default() -> Result<(IndexSettings, Origin)> {
        load_in(&settings_folder()?, None)
    }

    /// Read `folder`'s settings file, seeding it from `ini` (Everything's) when there is none and `ini` is
    /// given. A file that exists but doesn't parse is an error, not a silent default: it decides what is
    /// indexed.
    ///
    /// With an `ini` (an elevated administrator's run) the folder is prepared first: a trusted one is used,
    /// anything else (a link, or a folder someone else owns) is replaced by a fresh one, so the import runs as
    /// on a first run (`os::prepare_admin_only_folder`). Without one (the SYSTEM service) the folder is only
    /// checked, and anything but a trusted folder is an error: nothing is repaired in place.
    pub fn load_in(folder: &Path, ini: Option<&Path>) -> Result<(IndexSettings, Origin)> {
        let path = folder.join(SETTINGS_FILE);
        if ini.is_some() {
            crate::os::prepare_admin_only_folder(folder)?;
        } else {
            crate::os::check_admin_only_folder(folder)?;
        }
        match std::fs::read_to_string(&path) {
            Ok(text) => {
                let settings = IndexSettings::from_json(&text)
                    .with_context(|| format!("reading {}", path.display()))?;
                return Ok((settings, Origin::Existing));
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
        }
        let Some(ini) = ini else {
            return Ok((IndexSettings::default(), Origin::Empty));
        };
        let (settings, origin) = match std::fs::read_to_string(ini) {
            Ok(text) => (
                IndexSettings::from_everything_ini(&text),
                Origin::ImportedFromEverything(ini.to_owned()),
            ),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                (IndexSettings::default(), Origin::Empty)
            }
            Err(e) => return Err(e).with_context(|| format!("reading {}", ini.display())),
        };
        save_in(folder, &settings)?;
        Ok((settings, origin))
    }

    /// Write the settings to `%ProgramData%\Scout`.
    pub fn save(settings: &IndexSettings) -> Result<()> {
        save_in(&settings_folder()?, settings)
    }

    /// Write the settings: the folder is prepared admin-only (`os::prepare_admin_only_folder`), then a fresh
    /// temporary file is renamed over the old one. Whatever sits at the temporary name is removed first without
    /// following it, and the file is created exclusively, so a link planted there (even one to a path that
    /// doesn't exist yet) is never written through.
    pub fn save_in(folder: &Path, settings: &IndexSettings) -> Result<()> {
        use std::io::Write;
        crate::os::prepare_admin_only_folder(folder)?;
        let path = folder.join(SETTINGS_FILE);
        let temp = folder.join(format!("{SETTINGS_FILE}.tmp"));
        remove_without_following(&temp)?;
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp)
            .with_context(|| format!("creating {}", temp.display()))?;
        file.write_all(settings.to_json().as_bytes())
            .and_then(|()| file.sync_all())
            .with_context(|| format!("writing {}", temp.display()))?;
        drop(file);
        crate::os::replace_file(&temp, &path)
    }

    /// Delete everything in `folder` (which the caller has found trusted), never following a link: a file or
    /// file link is removed itself, a junction or folder link is removed without touching its target, and a
    /// plain folder is removed with its contents (`remove_dir_all` doesn't follow links inside either).
    pub fn empty_folder(folder: &Path) -> Result<()> {
        for entry in
            std::fs::read_dir(folder).with_context(|| format!("listing {}", folder.display()))?
        {
            remove_without_following(&entry?.path())?;
        }
        Ok(())
    }

    /// Remove `path` itself, whatever it is, without following it; nothing there is fine.
    pub fn remove_without_following(path: &Path) -> Result<()> {
        let kind = match std::fs::symlink_metadata(path) {
            Ok(meta) => meta.file_type(),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
        };
        // On Windows a junction or folder symlink reads as a symlink that is a directory; `remove_dir` takes
        // the link away and leaves its target.
        let removed = if kind.is_symlink_dir() || (kind.is_dir() && kind.is_symlink()) {
            std::fs::remove_dir(path)
        } else if kind.is_dir() {
            std::fs::remove_dir_all(path)
        } else {
            std::fs::remove_file(path)
        };
        removed.with_context(|| format!("removing {}", path.display()))
    }
}

#[cfg(windows)]
pub use disk::{
    empty_folder, everything_ini_path, load_in, load_or_default, load_or_import,
    remove_without_following, save, save_in, settings_folder, settings_path,
};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn imports_everything_and_round_trips() {
        let ini = "exclude_list_enabled=1\nexclude_folders=.git,C:\\Windows\\WinSxS,C:\\Users\\ellis\\dev\\*\\target\n";
        let settings = IndexSettings::from_everything_ini(ini);
        assert_eq!(
            settings.exclude_folders,
            [
                ".git",
                "C:\\Windows\\WinSxS",
                "C:\\Users\\ellis\\dev\\*\\target"
            ]
        );
        let json = settings.to_json();
        assert!(json.contains("\"excludeFolders\""));
        assert_eq!(IndexSettings::from_json(&json).unwrap(), settings);
        assert_eq!(settings.excludes(), Excludes::from_ini(ini));
        assert!(IndexSettings::from_json("{\"excludeFolders\": 3}").is_err());
        assert_eq!(
            IndexSettings::from_everything_ini("exclude_list_enabled=0\nexclude_folders=.git\n"),
            IndexSettings::default()
        );
    }

    /// A file symlink at `link` to `target`, or None when this process may not make one (it needs an elevated
    /// process or Developer Mode).
    #[cfg(windows)]
    fn file_link(target: &std::path::Path, link: &std::path::Path) -> Option<()> {
        match std::os::windows::fs::symlink_file(target, link) {
            Ok(()) => Some(()),
            Err(e) => {
                eprintln!("skipped: can't make a symlink here ({e})");
                None
            }
        }
    }

    #[cfg(windows)]
    fn junction(target: &std::path::Path, link: &std::path::Path) {
        let made = std::process::Command::new("cmd")
            .args(["/c", "mklink", "/J"])
            .arg(link)
            .arg(target)
            .output()
            .unwrap();
        assert!(made.status.success(), "{made:?}");
    }

    /// An attack a review found: a standard user creates `%ProgramData%\Scout` first, plants settings and
    /// links in it, and waits for SYSTEM to work through them. The installer moves the whole folder aside and
    /// imports into a fresh one; the service's load only checks, and refuses.
    /// Needs an elevated process: `cargo test -p scout-index -- --ignored`.
    #[cfg(windows)]
    #[test]
    #[ignore = "needs an elevated process"]
    fn a_planted_folder_is_moved_aside_with_its_links_and_imported_again() {
        let root = std::env::temp_dir().join(format!("scout-index-reset-{}", std::process::id()));
        let folder = root.join("Scout");
        std::fs::create_dir_all(&folder).unwrap();
        let victim = root.join("victim.txt");
        std::fs::write(&victim, "victim").unwrap();
        let victim_folder = root.join("victim-folder");
        std::fs::create_dir_all(&victim_folder).unwrap();
        std::fs::write(victim_folder.join("kept.txt"), "kept").unwrap();
        let ghost = root.join("ghost.txt");

        std::fs::write(
            folder.join("index.json"),
            r#"{"excludeFolders": ["planted"]}"#,
        )
        .unwrap();
        junction(&victim_folder, &folder.join("C.index"));
        if file_link(&victim, &folder.join("index.json.tmp")).is_none() {
            return;
        }
        file_link(&ghost, &folder.join("D.index.tmp")).unwrap();
        let ini = root.join("Everything.ini");
        std::fs::write(&ini, "exclude_list_enabled=1\nexclude_folders=.git\n").unwrap();

        // The service's load (no ini) refuses the folder and changes nothing.
        assert!(load_in(&folder, None).is_err());
        assert!(folder.join("index.json").exists());

        let (settings, origin) = load_in(&folder, Some(&ini)).unwrap();
        // The planted settings weren't trusted: the import ran again.
        assert_eq!(settings.exclude_folders, [".git"]);
        assert_eq!(origin, Origin::ImportedFromEverything(ini.clone()));
        // Nothing a link pointed at was written, created, or deleted.
        assert_eq!(std::fs::read_to_string(&victim).unwrap(), "victim");
        assert_eq!(
            std::fs::read_to_string(victim_folder.join("kept.txt")).unwrap(),
            "kept"
        );
        assert!(!ghost.exists());
        // The folder holds only the new settings, as a plain file.
        let names: Vec<_> = std::fs::read_dir(&folder)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        assert_eq!(names, ["index.json"]);
        assert!(
            !std::fs::symlink_metadata(folder.join("index.json"))
                .unwrap()
                .file_type()
                .is_symlink()
        );
        // The planted folder is beside it, untouched, for someone to look at.
        let aside: Vec<_> = std::fs::read_dir(&root)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .filter(|n| n.starts_with("Scout.untrusted-"))
            .collect();
        assert_eq!(aside.len(), 1, "{aside:?}");
        assert!(root.join(&aside[0]).join("index.json").exists());
        // Then the service's load reads what the import wrote.
        assert_eq!(load_in(&folder, None).unwrap().1, Origin::Existing);
        std::fs::remove_dir_all(&root).unwrap();
    }

    /// A link at the temporary name, to a file or to nothing yet, is replaced, not written through.
    /// Needs an elevated process: `cargo test -p scout-index -- --ignored`.
    #[cfg(windows)]
    #[test]
    #[ignore = "needs an elevated process"]
    fn save_never_writes_through_a_link_at_the_temporary_name() {
        let root = std::env::temp_dir().join(format!("scout-index-save-{}", std::process::id()));
        let folder = root.join("Scout");
        let settings = IndexSettings {
            exclude_folders: vec!["x".into()],
        };
        save_in(&folder, &settings).unwrap();
        let victim = root.join("victim.txt");
        std::fs::write(&victim, "victim").unwrap();
        let ghost = root.join("ghost.txt");
        for target in [&victim, &ghost] {
            let temp = folder.join("index.json.tmp");
            if file_link(target, &temp).is_none() {
                return;
            }
            save_in(&folder, &settings).unwrap();
            assert!(!temp.exists());
        }
        assert_eq!(std::fs::read_to_string(&victim).unwrap(), "victim");
        assert!(!ghost.exists());
        let (loaded, origin) = load_in(&folder, None).unwrap();
        assert_eq!((loaded, origin), (settings, Origin::Existing));
        std::fs::remove_dir_all(&root).unwrap();
    }
}
