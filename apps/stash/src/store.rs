//! The history: entries newest first, pins, the key bucket, and saving to `%LOCALAPPDATA%\Stash`.
//! Text lives in `history.json` (long text in `blobs\`), images in `images\` as PNG with a small thumbnail,
//! and copied files as their paths only. Keys are never written to disk, and loading drops any saved entry the current
//! key rules recognize (`load`). Plain text stays in memory for search; HTML and RTF in `blobs\` are read only when
//! pasted (`Rich`).

mod names;
mod rich;

pub use rich::Rich;

use serde_json::{Value, json};
use sill::file::write_bytes_atomic;
use std::{
    collections::HashSet,
    fs, io,
    path::{Path, PathBuf},
    time::Duration,
};

/// Text longer than this goes in its own file, so saving the index stays cheap.
const INLINE_LIMIT: usize = 8 * 1024;
/// FNV-1a's published 64-bit offset basis and prime; persisted fingerprints rely on these values.
const FNV_OFFSET_BASIS: u64 = 0xcbf2_9ce4_8422_2325;
const FNV_PRIME: u64 = 0x0000_0100_0000_01b3;
/// Stash separates hashed parts so appending fields differs from concatenating their bytes.
const FINGERPRINT_SEPARATOR: u8 = 0xff;
/// Version of Stash's existing history.json schema.
const HISTORY_VERSION: u64 = 1;

/// The most bytes of text (plain, HTML, and RTF, whether held in memory or in `blobs\`) and file paths that pins may
/// hold together, and likewise that keys may. The count limit leaves both outside it, and a pinned or key entry can
/// reach about 40 MiB by itself (clip.rs
/// caps text at 4 Mi UTF-16 units and HTML and RTF at 16 MiB each). The value is a choice, not a measurement: four
/// times that 16 MiB read cap, so ordinary text (kilobytes) never gets near it and a few maximal copies still fit.
/// Pinned images aren't counted: they live on disk as PNG files that `History` doesn't measure.
const PINNED_BYTES_BUDGET: usize = 64 * 1024 * 1024;
const KEY_BYTES_BUDGET: usize = 64 * 1024 * 1024;
/// At sign-in an antivirus or backup tool can hold `history.json` for a moment: retry the read for about two
/// seconds (ten tries, 200 ms apart) before treating it as a failed start.
const LOAD_RETRIES: u32 = 10;
const LOAD_RETRY_DELAY: Duration = Duration::from_millis(200);

#[derive(Clone, Debug, PartialEq)]
pub enum Body {
    Text { text: String, html: Option<Rich>, rtf: Option<Rich> },
    Image { hash: u64, width: u32, height: u32 },
    Files { paths: Vec<PathBuf> },
}

impl Body {
    fn budget_bytes(&self) -> usize {
        match self {
            Body::Text { text, html, rtf } => {
                text.len() + html.as_ref().map_or(0, Rich::bytes) + rtf.as_ref().map_or(0, Rich::bytes)
            }
            Body::Image { .. } => 0,
            Body::Files { paths } => paths.iter().map(|p| p.as_os_str().as_encoded_bytes().len()).sum(),
        }
    }
}

#[derive(Clone, Debug)]
pub struct Entry {
    pub id: u64,
    pub body: Body,
    pub pinned: bool,
    /// Full path of the program it was copied from, or empty.
    pub app: String,
    /// Milliseconds since the Unix epoch, of the latest copy.
    pub time: u64,
    /// A key or a password-manager copy: masked, memory only, gone after an hour.
    pub secret: bool,
    /// Identifies the content, so copying it again moves the entry instead of adding one.
    pub fingerprint: u64,
}

impl Entry {
    /// The bytes this entry holds for the budgets: its text, HTML, RTF (in memory or in a blob), and paths. Images
    /// count 0.
    fn budget_bytes(&self) -> usize {
        self.body.budget_bytes()
    }
    pub fn text(&self) -> Option<&str> {
        match &self.body {
            Body::Text { text, .. } => Some(text),
            _ => None,
        }
    }
}

pub fn fnv(parts: &[&[u8]]) -> u64 {
    let mut h = FNV_OFFSET_BASIS;
    for part in parts {
        for b in *part {
            h ^= u64::from(*b);
            h = h.wrapping_mul(FNV_PRIME);
        }
        h ^= u64::from(FINGERPRINT_SEPARATOR);
        h = h.wrapping_mul(FNV_PRIME);
    }
    h
}

pub fn fingerprint(body: &Body) -> u64 {
    match body {
        Body::Text { text, .. } => fnv(&[b"t", text.as_bytes()]),
        Body::Image { hash, .. } => fnv(&[b"i", &hash.to_le_bytes()]),
        Body::Files { paths } => {
            let joined: Vec<String> = paths.iter().map(|p| names::from_os(p).to_lowercase()).collect();
            fnv(&[b"f", joined.join("\n").as_bytes()])
        }
    }
}

#[derive(Debug, PartialEq)]
pub enum Added {
    New(u64),
    Moved(u64),
    /// The copy moved, but its previous rich formatting stayed to preserve the pin budget.
    FormattingKept(u64),
}

impl Added {
    pub fn id(&self) -> u64 {
        match *self {
            Self::New(id) | Self::Moved(id) | Self::FormattingKept(id) => id,
        }
    }
}

pub struct History {
    entries: Vec<Entry>,
    next_id: u64,
    pub limit: usize,
    pub key_life_ms: u64,
    /// Something was removed since the last save, so unused files should be swept.
    sweep: bool,
    /// An incomplete load disables asset collection for this entire session.
    pub recovered: bool,
    backup_pending: bool,
    generation: u64,
}

impl History {
    pub fn new(limit: usize, key_life_ms: u64) -> History {
        History {
            entries: Vec::new(),
            next_id: 1,
            limit,
            key_life_ms,
            sweep: false,
            recovered: false,
            backup_pending: false,
            generation: 0,
        }
    }

    pub fn entries(&self) -> &[Entry] {
        &self.entries
    }

    pub fn get(&self, id: u64) -> Option<&Entry> {
        self.entries.iter().find(|e| e.id == id)
    }

    fn place(&mut self, entry: Entry) {
        let at = self.entries.iter().position(|e| e.time <= entry.time).unwrap_or(self.entries.len());
        self.entries.insert(at, entry);
    }

    /// Adds a copy, or moves the matching entry to its new time. Returns what happened.
    pub fn add(&mut self, body: Body, app: String, time: u64, secret: bool) -> Added {
        let fingerprint = fingerprint(&body);
        if let Some(i) = self.entries.iter().position(|e| e.fingerprint == fingerprint && e.secret == secret) {
            let mut entry = self.entries.remove(i);
            let mut formatting_kept = false;
            entry.time = entry.time.max(time);
            if !app.is_empty() {
                entry.app = app;
            }
            // A new copy of the same text may carry different formatting; keep the latest.
            if matches!(body, Body::Text { .. }) && entry.body != body {
                let other_pins: usize = self.entries.iter().filter(|e| e.pinned).map(Entry::budget_bytes).sum();
                if entry.pinned && other_pins + body.budget_bytes() > PINNED_BYTES_BUDGET {
                    formatting_kept = true;
                } else {
                    self.sweep |= !secret;
                    entry.body = body;
                }
            }
            let id = entry.id;
            self.place(entry);
            if secret {
                self.trim_keys(id);
            }
            return if formatting_kept { Added::FormattingKept(id) } else { Added::Moved(id) };
        }
        let id = self.next_id;
        self.next_id += 1;
        self.place(Entry { id, body, pinned: false, app, time, secret, fingerprint });
        self.prune();
        if secret {
            self.trim_keys(id);
        }
        Added::New(id)
    }

    /// Drops the oldest unpinned entries past the limit. Keys don't count.
    fn prune(&mut self) {
        let mut kept = 0;
        let limit = self.limit;
        let before = self.entries.len();
        self.entries.retain(|e| {
            if e.secret || e.pinned {
                return true;
            }
            kept += 1;
            kept <= limit
        });
        self.sweep |= self.entries.len() != before;
    }

    /// Drops the oldest keys until the keys fit `KEY_BYTES_BUDGET`, never the key `newest` just added (it alone is
    /// under the budget). Keys are memory only, so this loses nothing saved.
    fn trim_keys(&mut self, newest: u64) {
        let mut total: usize = self.entries.iter().filter(|e| e.secret).map(Entry::budget_bytes).sum();
        // Entries are newest first, so the oldest key is the last one.
        while total > KEY_BYTES_BUDGET {
            let Some(i) = self.entries.iter().rposition(|e| e.secret && e.id != newest) else { return };
            total -= self.entries.remove(i).budget_bytes();
        }
    }

    /// Pasting an entry makes it the newest.
    pub fn touch(&mut self, id: u64, time: u64) {
        if let Some(i) = self.entries.iter().position(|e| e.id == id) {
            let mut entry = self.entries.remove(i);
            entry.time = entry.time.max(time);
            self.place(entry);
        }
    }

    pub fn remove(&mut self, id: u64) -> Option<Entry> {
        let i = self.entries.iter().position(|e| e.id == id)?;
        self.sweep = true;
        Some(self.entries.remove(i))
    }

    /// Pins or unpins. Keys can't be pinned, since a pin would keep them, and a pin that would take the pins past
    /// `PINNED_BYTES_BUDGET` is refused (false); existing pins are never dropped.
    pub fn set_pinned(&mut self, id: u64, pinned: bool) -> bool {
        if pinned {
            let held: usize = self.entries.iter().filter(|e| e.pinned).map(Entry::budget_bytes).sum();
            let adds = self.entries.iter().find(|e| e.id == id && !e.pinned).map_or(0, Entry::budget_bytes);
            if held + adds > PINNED_BYTES_BUDGET {
                return false;
            }
        }
        match self.entries.iter_mut().find(|e| e.id == id && !e.secret) {
            Some(e) => {
                e.pinned = pinned;
                if !pinned {
                    self.prune();
                }
                true
            }
            None => false,
        }
    }

    pub fn generation(&self) -> u64 {
        self.generation
    }

    /// Clears everything but pins.
    pub fn clear(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        self.entries.retain(|e| e.pinned);
        self.sweep = true;
    }

    /// Drops keys older than their lifetime. Returns true if any went.
    pub fn expire(&mut self, now: u64) -> bool {
        let life = self.key_life_ms;
        let before = self.entries.len();
        self.entries.retain(|e| !e.secret || now.saturating_sub(e.time) < life);
        self.entries.len() != before
    }

    /// When the next key expires, in Unix milliseconds.
    pub fn next_expiry(&self) -> Option<u64> {
        self.entries.iter().filter(|e| e.secret).map(|e| e.time.saturating_add(self.key_life_ms)).min()
    }
}

fn hex(n: u64) -> String {
    format!("{n:016x}")
}

pub fn image_path(dir: &Path, hash: u64) -> PathBuf {
    dir.join("images").join(format!("{}.png", hex(hash)))
}

pub fn thumb_path(dir: &Path, hash: u64) -> PathBuf {
    dir.join("images").join(format!("{}.thumb.png", hex(hash)))
}

/// A string field: inline when short, else a blob file named by its hash. Returns the blob's name when it went to one.
fn put_string(
    dir: &Path,
    map: &mut serde_json::Map<String, Value>,
    name: &str,
    text: &str,
    used: &mut HashSet<String>,
) -> io::Result<Option<String>> {
    if text.len() <= INLINE_LIMIT {
        map.insert(name.to_owned(), Value::from(text));
        return Ok(None);
    }
    let file = rich::blob_name(text);
    let path = rich::blob_path(dir, &file);
    // Only a new or damaged blob is written (and flushed) here, so a save's cost is `history.json` plus the clips
    // copied since the last save. A new blob is flushed before the index that names it is, or a power cut could leave
    // the index pointing at a zero-length blob.
    // A blob zeroed or cut short by a crash is rewritten, since its name (a hash of the text) is the same.
    if fs::metadata(&path).map(|m| m.len() != text.len() as u64).unwrap_or(true) {
        write_bytes_atomic(&path, text.as_bytes())?;
    }
    map.insert(format!("{name}File"), Value::from(file.clone()));
    used.insert(file.clone());
    Ok(Some(file))
}

/// Writes HTML or RTF like any string field. Formatting that went to a blob is dropped from memory and kept by name;
/// formatting already stored is only named again, so a save never reads a blob back.
fn put_rich(
    dir: &Path,
    map: &mut serde_json::Map<String, Value>,
    name: &str,
    rich: &mut Rich,
    used: &mut HashSet<String>,
) -> io::Result<()> {
    match rich {
        Rich::Held(text) => {
            let len = text.len();
            if let Some(file) = put_string(dir, map, name, text, used)? {
                *rich = Rich::Stored { file, len };
            }
        }
        Rich::Stored { file, .. } => {
            map.insert(format!("{name}File"), Value::from(file.clone()));
            used.insert(file.clone());
        }
    }
    Ok(())
}

/// A blob's name from `history.json`, refused if it could reach outside `blobs\`.
fn blob_field<'a>(v: &'a Value, name: &str) -> Option<&'a str> {
    v.get(format!("{name}File"))?.as_str().filter(|file| !file.contains(['/', '\\']))
}

fn get_string(dir: &Path, v: &Value, name: &str) -> Option<String> {
    if let Some(s) = v.get(name).and_then(Value::as_str) {
        return Some(s.to_owned());
    }
    fs::read_to_string(rich::blob_path(dir, blob_field(v, name)?)).ok()
}

/// HTML or RTF as loaded: inline formatting is held, and a blob is checked to exist but not read. Absent formatting is
/// valid; a referenced but missing blob is an incomplete load.
fn get_rich(dir: &Path, v: &Value, name: &str) -> Option<Option<Rich>> {
    if v.get(name).is_none() && v.get(format!("{name}File")).is_none() {
        return Some(None);
    }
    if let Some(s) = v.get(name).and_then(Value::as_str) {
        return Some(Some(Rich::Held(s.to_owned())));
    }
    let file = blob_field(v, name)?;
    let meta = fs::metadata(rich::blob_path(dir, file)).ok().filter(fs::Metadata::is_file)?;
    Some(Some(Rich::Stored { file: file.to_owned(), len: usize::try_from(meta.len()).ok()? }))
}

fn entry_json(dir: &Path, e: &mut Entry, used: &mut HashSet<String>) -> io::Result<Value> {
    let mut map = serde_json::Map::new();
    map.insert("id".into(), json!(e.id));
    map.insert("time".into(), json!(e.time));
    map.insert("app".into(), json!(e.app));
    map.insert("pinned".into(), json!(e.pinned));
    match &mut e.body {
        Body::Text { text, html, rtf } => {
            map.insert("kind".into(), json!("text"));
            put_string(dir, &mut map, "text", text, used)?;
            if let Some(h) = html {
                put_rich(dir, &mut map, "html", h, used)?;
            }
            if let Some(r) = rtf {
                put_rich(dir, &mut map, "rtf", r, used)?;
            }
        }
        Body::Image { hash, width, height } => {
            map.insert("kind".into(), json!("image"));
            map.insert("hash".into(), json!(hex(*hash)));
            map.insert("width".into(), json!(width));
            map.insert("height".into(), json!(height));
            used.insert(format!("{}.png", hex(*hash)));
            used.insert(format!("{}.thumb.png", hex(*hash)));
        }
        Body::Files { paths } => {
            map.insert("kind".into(), json!("files"));
            map.insert("paths".into(), json!(paths.iter().map(|p| names::from_os(p)).collect::<Vec<_>>()));
        }
    }
    Ok(Value::Object(map))
}

fn parse_entry(dir: &Path, v: &Value) -> Option<Entry> {
    let body = match v.get("kind")?.as_str()? {
        "text" => {
            Body::Text { text: get_string(dir, v, "text")?, html: get_rich(dir, v, "html")?, rtf: get_rich(dir, v, "rtf")? }
        }
        "image" => {
            let hash = u64::from_str_radix(v.get("hash")?.as_str()?, 16).ok()?;
            if !image_path(dir, hash).exists() {
                return None;
            }
            Body::Image {
                hash,
                width: u32::try_from(v.get("width")?.as_u64()?).ok()?,
                height: u32::try_from(v.get("height")?.as_u64()?).ok()?,
            }
        }
        "files" => Body::Files {
            paths: v
                .get("paths")?
                .as_array()?
                .iter()
                .map(|p| p.as_str().map(|text| PathBuf::from(names::to_os(text))))
                .collect::<Option<Vec<_>>>()?,
        },
        _ => return None,
    };
    let fingerprint = fingerprint(&body);
    Some(Entry {
        id: v.get("id")?.as_u64()?,
        body,
        pinned: v.get("pinned").and_then(Value::as_bool).unwrap_or(false),
        app: v.get("app").and_then(Value::as_str).unwrap_or_default().to_owned(),
        time: v.get("time")?.as_u64()?,
        secret: false,
        fingerprint,
    })
}

/// Saves everything but keys, then deletes files no entry uses if something was removed.
pub fn save(dir: &Path, history: &mut History, images_pending: bool) -> io::Result<()> {
    if history.backup_pending {
        let backup = dir.join(format!("history.{}.{}.backup.json", crate::app::now_ms(), crate::config::random_id()));
        fs::copy(dir.join("history.json"), &backup)?;
        history.backup_pending = false;
        crate::app::log(&format!("damaged history backed up to {}", backup.display()));
    }
    let mut used = HashSet::new();
    let mut list = Vec::new();
    for e in history.entries.iter_mut().filter(|e| !e.secret) {
        list.push(entry_json(dir, e, &mut used)?);
    }
    let doc = json!({ "version": HISTORY_VERSION, "entries": list });
    let encoded = serde_json::to_vec(&doc).map_err(io::Error::other)?;
    write_bytes_atomic(&dir.join("history.json"), &encoded)?;
    // Workers may have written files whose ImageDone event has not reached history yet.
    if history.sweep && !images_pending && !history.recovered {
        history.sweep = !sweep(dir, &used);
    }
    Ok(())
}

fn sweep(dir: &Path, used: &HashSet<String>) -> bool {
    // Damaged backups may not parse, so retain all assets while any recovery backup exists.
    let Ok(files) = fs::read_dir(dir) else { return false };
    for file in files {
        let Ok(file) = file else { return false };
        let name = file.file_name();
        let name = name.to_string_lossy();
        if name.starts_with("history.") && name.ends_with(".backup.json") {
            return true;
        }
    }
    let mut complete = true;
    for sub in ["images", "blobs"] {
        let list = match fs::read_dir(dir.join(sub)) {
            Ok(list) => list,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(_) => {
                complete = false;
                continue;
            }
        };
        for item in list {
            let Ok(item) = item else {
                complete = false;
                continue;
            };
            let name = item.file_name().to_string_lossy().into_owned();
            if !used.contains(&name) {
                // An in-use asset can survive until the next sweep; history no longer references it.
                if let Err(error) = fs::remove_file(item.path()) {
                    complete &= error.kind() == io::ErrorKind::NotFound;
                }
            }
        }
    }
    complete
}

/// Reads a file, retrying any error except "not found" up to `retries` times, `delay` apart: a sharing violation
/// from a scanner clears by itself, and a missing file is final.
fn read_with_retry(path: &Path, retries: u32, delay: Duration) -> io::Result<Vec<u8>> {
    let mut result = fs::read(path);
    for _ in 0..retries {
        match &result {
            Err(e) if e.kind() != io::ErrorKind::NotFound => {
                std::thread::sleep(delay);
                result = fs::read(path);
            }
            _ => break,
        }
    }
    result
}

/// Keep valid entries after damage. Back up the original before saving, and never sweep this session.
///
/// A saved text entry that the current key rules (`keys::is_key`) recognize is dropped and the cleaned history is
/// written back at once (its blob goes with the sweep), so each new key rule also clears keys saved before it existed.
/// Only the number dropped is logged, never their text.
pub fn load(dir: &Path, limit: usize, key_life_ms: u64) -> io::Result<History> {
    let mut history = History::new(limit, key_life_ms);
    let bytes = match read_with_retry(&dir.join("history.json"), LOAD_RETRIES, LOAD_RETRY_DELAY) {
        Ok(text) => text,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(history),
        Err(e) => return Err(e),
    };
    let doc: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    let list = if doc.get("version").and_then(Value::as_u64) == Some(HISTORY_VERSION) {
        doc.get("entries").and_then(Value::as_array)
    } else {
        None
    };
    history.recovered = list.is_none();
    let mut seen = HashSet::new();
    let mut keys_dropped = 0usize;
    for v in list.into_iter().flatten() {
        let Some(e) = parse_entry(dir, v) else {
            history.recovered = true;
            continue;
        };
        if e.text().is_some_and(crate::keys::is_key) {
            keys_dropped += 1;
            continue;
        }
        let Some(next_id) = e.id.checked_add(1) else {
            history.recovered = true;
            continue;
        };
        if seen.insert(e.fingerprint) {
            history.next_id = history.next_id.max(next_id);
            history.place(e);
        }
    }
    // Request a sweep after saving; recovery and pending image jobs defer asset removal.
    history.sweep = true;
    history.backup_pending = history.recovered;
    history.prune();
    if keys_dropped > 0 {
        // Nothing has queued an image yet, so no image is pending. A failed write leaves the keys on disk until the
        // next save, which the running app makes on the next copy; it doesn't stop Stash from starting.
        match save(dir, &mut history, false) {
            Ok(()) => crate::app::log(&format!("dropped {keys_dropped} saved entries that are keys")),
            Err(e) => crate::app::log(&format!("dropped {keys_dropped} saved keys but couldn't rewrite history: {e}")),
        }
    }
    Ok(history)
}

#[cfg(test)]
mod tests;
