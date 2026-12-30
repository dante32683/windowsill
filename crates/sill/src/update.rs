//! The daily update check: notify-only, as `docs/decisions.md` decides (2026-11-14 "v1 release shape", 2026-11-16
//! "v1 release details"). Once a day a resident asks GitHub's Releases API whether a newer suite version is out and,
//! if so, shows one tray balloon that opens the release page; nothing downloads or installs itself. Each app's
//! menu has a "Check for updates daily" switch (`MENU_ITEM`), stored as `"checkForUpdates"` in that app's own
//! settings file; on unless it is exactly `false`.
//!
//! The apps share one check: the time of the last one and the newest version already announced live in
//! `%LOCALAPPDATA%\windowsill\update-check.json`, and a named mutex lets one app check at a time, so the suite makes
//! at most one request a day and shows one balloon per new version, whichever app found it.
//!
//! It runs on a thread of its own (`start`), never the UI thread. Network failures are silent apart from one log
//! line per check; the next try is the next day.

mod http;
mod notice;

use serde_json::Value;
use std::{
    fs,
    path::{Path, PathBuf},
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use windows::{
    Win32::{
        Foundation::{CloseHandle, HANDLE, WAIT_ABANDONED, WAIT_OBJECT_0},
        System::Threading::{CreateMutexW, ReleaseMutex, WaitForSingleObject},
    },
    core::w,
};

/// The suite's release version, the one home for it: the installer's displayed version (`installer/build.ps1`
/// reads it from this line) and what the check compares GitHub's releases against. Windows file versions stay
/// numeric (1.0.0.0), per `docs/decisions.md`, 2026-11-16.
pub const SUITE_VERSION: &str = "1.0.0-beta.2";
/// The GitHub repository whose releases the check reads: `docs/decisions.md` names the repo `windowsill` under
/// `dante32683` (2026-11-11), and the public one keeps that name (2026-11-14). Empty turns the check into a no-op.
pub const RELEASES_REPO: &str = "dante32683/windowsill";
/// The menu item each app shows, checked while the check is on.
pub const MENU_ITEM: &str = "Check for updates daily";
/// What every app says when `toggle` fails (cohesion rule 10: one failure, one wording); the log keeps why.
pub const TOGGLE_FAILED: &str = "Couldn't change the update check";
/// The settings key the switch is stored under, in each app's own settings file.
pub const SETTING: &str = "checkForUpdates";

/// How long after a check the next one is due.
const CHECK_EVERY: Duration = Duration::from_secs(24 * 60 * 60);
/// The first look waits this long after the app starts, so a check never competes with signing in.
const FIRST_LOOK_AFTER: Duration = Duration::from_secs(2 * 60);
/// How often the thread looks whether a check is due. A look reads two small files and sleeps again, so an hour
/// costs nothing while letting a laptop that slept through the due time catch up within the hour.
const LOOK_EVERY: Duration = Duration::from_secs(60 * 60);
/// The thread's stack: it parses one small JSON reply and runs a message loop while a balloon shows.
const STACK_BYTES: usize = 256 * 1024;
/// The check's mutex, so apps starting together don't each make the request.
const MUTEX_NAME: windows::core::PCWSTR = w!("Local\\WindowsillUpdateCheck");

/// What the app gives the check.
pub struct App {
    /// The app's name, the balloon's title.
    pub name: &'static str,
    /// Whether the app's switch is on now, read at each look. Apps whose settings are plain JSON pass a function
    /// calling `enabled` with their settings file; Banners reads its own settings type.
    pub enabled: fn() -> bool,
    /// Where the check's one line per failure goes: the app's own log.
    pub log: fn(&str),
}

/// A release newer than this one.
#[derive(Debug, PartialEq)]
pub struct Release {
    /// The version, without the tag's `v`.
    pub version: String,
    /// The release page.
    pub url: String,
}

/// Starts the check's thread. Call once, from the resident.
pub fn start(app: App) {
    if RELEASES_REPO.is_empty() {
        return;
    }
    let log = app.log;
    let spawned = std::thread::Builder::new()
        .name("update-check".into())
        .stack_size(STACK_BYTES)
        .spawn(move || {
            std::thread::sleep(FIRST_LOOK_AFTER);
            loop {
                look(&app);
                std::thread::sleep(LOOK_EVERY);
            }
        });
    if let Err(error) = spawned {
        log(&format!("update check: couldn't start its thread: {error}"));
    }
}

/// Whether the check is on in the settings file at `path`: anything but an exact `false` (a missing file, key, or
/// unreadable file included) leaves it on, as the default the installer promises.
pub fn enabled(path: Option<&Path>) -> bool {
    path.and_then(|path| fs::read_to_string(path).ok())
        .is_none_or(|text| enabled_in(&text))
}

/// Turns the check on or off in the settings file at `path`, keeping the rest of the file as it is.
pub fn set_enabled(path: &Path, on: bool) -> Result<(), String> {
    let text = match fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(error) => return Err(format!("couldn't read {}: {error}", path.display())),
    };
    let edited = with_setting(&text, on)?;
    if let Some(folder) = path.parent() {
        fs::create_dir_all(folder)
            .map_err(|e| format!("couldn't create {}: {e}", folder.display()))?;
    }
    // Atomic: the same file holds the app's other settings (Peep's card sizes), which a torn write would lose.
    crate::file::write_bytes_atomic(path, edited.as_bytes())
        .map_err(|e| format!("couldn't write {}: {e}", path.display()))
}

/// The menu item's action: turns the check off when it's on and on when it's off.
pub fn toggle(path: Option<&Path>) -> Result<(), String> {
    let path = path.ok_or("the settings folder is unknown")?;
    set_enabled(path, !enabled(Some(path)))
}

fn enabled_in(text: &str) -> bool {
    let value: Option<Value> = serde_json::from_str(text).ok();
    value.and_then(|v| v.get(SETTING).and_then(Value::as_bool)) != Some(false)
}

/// `text` (a settings file's JSON object, or empty for none) with `SETTING` set to `on`. Edits the text rather than
/// rewriting the object, so the user's order, spacing, and other keys stay; the result is parsed back before it is
/// returned, so a file is never written in a shape the app can't read.
fn with_setting(text: &str, on: bool) -> Result<String, String> {
    let value = if on { "true" } else { "false" };
    let edited = if text.trim().is_empty() {
        format!("{{\n  \"{SETTING}\": {value}\n}}\n")
    } else {
        let parsed: Value = serde_json::from_str(text)
            .map_err(|e| format!("the settings file isn't valid JSON: {e}"))?;
        let object = parsed
            .as_object()
            .ok_or("the settings file isn't a JSON object")?;
        if object.contains_key(SETTING) {
            replace_value(text, value).ok_or("couldn't find the setting's value to change")?
        } else {
            let open = text.find('{').ok_or("the settings file has no '{'")?;
            let separator = if object.is_empty() { "" } else { "," };
            format!(
                "{}\n  \"{SETTING}\": {value}{separator}{}",
                &text[..=open],
                &text[open + 1..]
            )
        }
    };
    let check: Value =
        serde_json::from_str(&edited).map_err(|e| format!("the edit didn't parse: {e}"))?;
    if check.get(SETTING).and_then(Value::as_bool) != Some(on) {
        return Err("the edit didn't take".into());
    }
    Ok(edited)
}

/// Replaces the literal after `"checkForUpdates":` with `value`. None when it isn't a plain literal.
fn replace_value(text: &str, value: &str) -> Option<String> {
    let key = format!("\"{SETTING}\"");
    let after_key = text.find(&key)? + key.len();
    let colon = after_key + text[after_key..].find(':')? + 1;
    let start = colon + (text[colon..].len() - text[colon..].trim_start().len());
    let end = start + text[start..].find(|c: char| !c.is_ascii_alphanumeric())?;
    Some(format!("{}{value}{}", &text[..start], &text[end..]))
}

/// The shared record of the suite's checks, `%LOCALAPPDATA%\windowsill\update-check.json`.
#[derive(Debug, Default, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct State {
    /// When the last check started, in seconds since 1970.
    #[serde(default)]
    last_check: u64,
    /// The newest version a balloon already announced.
    #[serde(default)]
    notified: String,
}

fn state_path() -> Option<PathBuf> {
    Some(
        PathBuf::from(std::env::var_os("LOCALAPPDATA")?)
            .join("windowsill")
            .join("update-check.json"),
    )
}

/// The most the state file is read to: it holds two short fields, and its folder is writable by Medium-integrity
/// processes while the residents may run High, so a larger file is treated as absent rather than read whole.
const MAX_STATE_BYTES: u64 = 64 * 1024;
// The state's reads and writes refuse a reparse point (a symlink or junction) at the folder or the file: the folder
// is user-writable, so a link there could point a High-integrity resident's write at another file.
use crate::file::is_reparse_point;

fn read_state(path: &Path) -> State {
    use std::io::Read;
    let folder_linked = path.parent().is_some_and(is_reparse_point);
    if folder_linked || is_reparse_point(path) {
        return State::default();
    }
    let mut bytes = Vec::new();
    let read = fs::File::open(path)
        .and_then(|file| file.take(MAX_STATE_BYTES + 1).read_to_end(&mut bytes));
    if read.is_err() || bytes.len() as u64 > MAX_STATE_BYTES {
        return State::default();
    }
    serde_json::from_slice(&bytes).unwrap_or_default()
}

/// Writes the state whole (`file::write_atomic_with`), refusing when the folder or the state file is a reparse
/// point; the temporary file is new and never a followed link.
fn write_state(path: &Path, state: &State) -> std::io::Result<()> {
    let options = crate::file::Options { refuse_links: true };
    let text = serde_json::to_string(state).unwrap_or_default();
    crate::file::write_bytes_atomic_with(path, options, text.as_bytes())
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// Whether a check is due at `now`: with none on record, a day after the last, or at once if the clock went back
/// past it.
fn due(state: &State, now: u64) -> bool {
    state.last_check == 0
        || now < state.last_check
        || now - state.last_check >= CHECK_EVERY.as_secs()
}

/// One look: when the check is on and due, and no other app is checking, check and announce what's new.
fn look(app: &App) {
    if !(app.enabled)() {
        return;
    }
    let Some(path) = state_path() else { return };
    if !due(&read_state(&path), now()) {
        return;
    }
    let Some(_turn) = Turn::take() else { return };
    // Read again inside the turn: another app may have just finished a check.
    let mut state = read_state(&path);
    if !due(&state, now()) {
        return;
    }
    // Recorded before the request, so a failing network costs one try a day, not one an hour.
    state.last_check = now();
    if let Err(error) = write_state(&path, &state) {
        (app.log)(&format!(
            "update check: couldn't save {}: {error}",
            path.display()
        ));
        return;
    }
    let release = match http::get_json(&format!("/repos/{RELEASES_REPO}/releases?per_page=20")) {
        Ok(body) => newest(&body, SUITE_VERSION),
        Err(error) => {
            (app.log)(&format!("update check: {error}"));
            return;
        }
    };
    let Some(release) = release else { return };
    if release.version == state.notified {
        return;
    }
    state.notified = release.version.clone();
    if let Err(error) = write_state(&path, &state) {
        (app.log)(&format!(
            "update check: couldn't save {}: {error}",
            path.display()
        ));
    }
    (app.log)(&format!(
        "update check: windowsill {} is out ({})",
        release.version, release.url
    ));
    notice::show(app, &release);
}

/// The check's turn: the named mutex, held while one app checks. None while another app holds it.
struct Turn(HANDLE);

impl Turn {
    fn take() -> Option<Self> {
        // SAFETY: plain kernel object calls; the handle is closed in Drop, and the wait doesn't block.
        unsafe {
            let handle = CreateMutexW(None, false, MUTEX_NAME).ok()?;
            let wait = WaitForSingleObject(handle, 0);
            if wait == WAIT_OBJECT_0 || wait == WAIT_ABANDONED {
                Some(Self(handle))
            } else {
                let _ = CloseHandle(handle);
                None
            }
        }
    }
}

impl Drop for Turn {
    fn drop(&mut self) {
        // SAFETY: this thread owns the mutex (take waited on it) and the handle is its own.
        unsafe {
            let _ = ReleaseMutex(self.0);
            let _ = CloseHandle(self.0);
        }
    }
}

/// The newest release in a GitHub `GET /repos/{repo}/releases` reply that is newer than `current`. Drafts and tags
/// that aren't versions (the native bundles' `bundles-<date>`) are skipped, and a prerelease counts only while
/// `current` is one too, so a stable install isn't offered betas.
fn newest(body: &[u8], current: &str) -> Option<Release> {
    let current = Version::parse(current)?;
    let releases: Vec<Value> = serde_json::from_slice(body).ok()?;
    releases
        .iter()
        .filter(|r| !r.get("draft").and_then(Value::as_bool).unwrap_or(true))
        .filter_map(|r| {
            let tag = r.get("tag_name")?.as_str()?;
            let version = Version::parse(tag)?;
            let url = r.get("html_url")?.as_str()?;
            Some((
                version,
                tag.trim_start_matches('v').to_owned(),
                url.to_owned(),
            ))
        })
        .filter(|(version, _, _)| version.pre.is_empty() || !current.pre.is_empty())
        .filter(|(version, _, _)| *version > current)
        .max_by(|a, b| a.0.cmp(&b.0))
        .filter(|(_, _, url)| url.starts_with("https://github.com/"))
        .map(|(_, version, url)| Release { version, url })
}

/// A semantic version (semver.org): numbers, then prerelease identifiers, which rank below the plain release.
#[derive(Debug, PartialEq, Eq)]
struct Version {
    core: [u64; 3],
    pre: Vec<String>,
}

impl Version {
    /// `1.2.3` or `1.2.3-beta.1`, with an optional leading `v`; build metadata (`+...`) is ignored.
    fn parse(text: &str) -> Option<Self> {
        let text = text.strip_prefix('v').unwrap_or(text);
        let text = text.split('+').next()?;
        let (core, pre) = match text.split_once('-') {
            Some((core, pre)) => (core, pre.split('.').map(str::to_owned).collect()),
            None => (text, Vec::new()),
        };
        let mut numbers = core.split('.').map(|n| n.parse::<u64>().ok());
        let core = [numbers.next()??, numbers.next()??, numbers.next()??];
        if numbers.next().is_some() || pre.iter().any(String::is_empty) {
            return None;
        }
        Some(Self { core, pre })
    }
}

impl Ord for Version {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        use std::cmp::Ordering;
        self.core
            .cmp(&other.core)
            .then_with(|| match (self.pre.is_empty(), other.pre.is_empty()) {
                (true, true) => Ordering::Equal,
                (true, false) => Ordering::Greater,
                (false, true) => Ordering::Less,
                (false, false) => {
                    for (a, b) in self.pre.iter().zip(&other.pre) {
                        let order = match (a.parse::<u64>(), b.parse::<u64>()) {
                            (Ok(a), Ok(b)) => a.cmp(&b),
                            (Ok(_), Err(_)) => Ordering::Less,
                            (Err(_), Ok(_)) => Ordering::Greater,
                            (Err(_), Err(_)) => a.cmp(b),
                        };
                        if order != Ordering::Equal {
                            return order;
                        }
                    }
                    self.pre.len().cmp(&other.pre.len())
                }
            })
    }
}

impl PartialOrd for Version {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

#[cfg(test)]
mod tests;
