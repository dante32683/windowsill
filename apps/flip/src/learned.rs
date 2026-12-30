//! Learned starting points for the quality search: `%LOCALAPPDATA%\Flip\learned.json`, the last nine
//! values that would have landed on the aim per kind, read under a file lock and written to a temporary
//! file that is renamed in. Design: apps/flip/docs/design.md, "Learned starting points".
use anyhow::{Context, Result};
use fs2::FileExt;
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    fs::{self, File},
    path::{Path, PathBuf},
};

/// Values kept per kind: a chosen size, enough for a median that shrugs off one odd file.
pub const WINDOW: usize = 9;
/// A kind starts from its fixed default until it has this many values.
pub const MIN_VALUES_FOR_MEDIAN: usize = 3;
/// The file's schema; a bump invalidates nothing yet, since the values are only starting points.
pub const SCHEMA: u32 = 1;
/// Tests and harnesses point the store elsewhere with this variable, so they never touch the real file.
pub const PATH_OVERRIDE: &str = "FLIP_LEARNED_PATH";
/// A rename over the file can fail for a moment on Windows while an indexer or antivirus holds it open;
/// a few short retries cover that (seen once in the gate, under load).
const RENAME_RETRIES: u32 = 5;
const RENAME_RETRY_WAIT: std::time::Duration = std::time::Duration::from_millis(20);

/// The image kinds and their defaults before three values: at or just above what the flip test passed.
pub const JPEG_KIND: &str = "photo/jpg";
pub const WEBP_KIND: &str = "photo/webp";
pub const AVIF_KIND: &str = "photo/avif";
pub const JPEG_DEFAULT_START: u8 = 82;
pub const WEBP_DEFAULT_START: u8 = 90;
pub const AVIF_DEFAULT_START: u8 = 80;

#[derive(Debug, Default, Serialize, Deserialize)]
struct Contents {
    #[serde(default)]
    schema: u32,
    #[serde(default)]
    images: BTreeMap<String, Vec<u8>>,
    /// Encoder/resolution starting values. The on-disk integer shape stays compatible with phase 3.
    #[serde(default)]
    video: BTreeMap<String, Vec<u32>>,
}

/// The learned file at one path.
#[derive(Debug, Clone)]
pub struct Store {
    path: PathBuf,
}

impl Store {
    pub fn at(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }
    /// `FLIP_LEARNED_PATH`, else `%LOCALAPPDATA%\Flip\learned.json`. None when neither is set.
    pub fn default_location() -> Option<Self> {
        if let Some(path) = std::env::var_os(PATH_OVERRIDE) {
            return Some(Self::at(path));
        }
        let local = std::env::var_os("LOCALAPPDATA")?;
        Some(Self::at(
            Path::new(&local).join("Flip").join("learned.json"),
        ))
    }
    pub fn path(&self) -> &Path {
        &self.path
    }
    /// The starting quality for `kind`: the median of its values once it has three, else `default`.
    /// A missing or corrupt file gives the default.
    pub fn start(&self, kind: &str, default: u8) -> u8 {
        let contents = self.read().unwrap_or_default();
        starting_point(
            contents.images.get(kind).map_or(&[], Vec::as_slice),
            default,
        )
    }
    pub fn video_start(&self, kind: &str, default: u8) -> u8 {
        let contents = self.read().unwrap_or_default();
        let values: Vec<u8> = contents
            .video
            .get(kind)
            .into_iter()
            .flatten()
            .filter_map(|value| u8::try_from(*value).ok())
            .collect();
        starting_point(&values, default)
    }
    /// Adds an inverse video quality (lower means better) without changing the image history.
    pub fn push_video(&self, kind: &str, value: u8) -> Result<()> {
        if let Some(parent) = self.path.parent() {
            fs::create_dir_all(parent)?;
        }
        let lock = File::create(self.lock_path())?;
        lock.lock_exclusive()?;
        let mut contents = self.read().unwrap_or_default();
        contents.schema = SCHEMA;
        let values = contents.video.entry(kind.to_owned()).or_default();
        values.push(u32::from(value));
        if values.len() > WINDOW {
            values.drain(..values.len() - WINDOW);
        }
        let result = self.write(&contents);
        let _ = fs2::FileExt::unlock(&lock);
        result
    }
    /// Appends `value` to `kind`, keeping the last `WINDOW`. The whole file is rewritten under its lock,
    /// which also replaces a corrupt file with a valid one.
    pub fn push(&self, kind: &str, value: u8) -> Result<()> {
        if let Some(parent) = self.path.parent() {
            fs::create_dir_all(parent)?;
        }
        let lock = File::create(self.lock_path())?;
        lock.lock_exclusive()?;
        let mut contents = self.read().unwrap_or_default();
        contents.schema = SCHEMA;
        let values = contents.images.entry(kind.to_owned()).or_default();
        values.push(value);
        if values.len() > WINDOW {
            values.drain(..values.len() - WINDOW);
        }
        let result = self.write(&contents);
        let _ = fs2::FileExt::unlock(&lock);
        result
    }
    fn lock_path(&self) -> PathBuf {
        let mut name = self.path.file_name().unwrap_or_default().to_os_string();
        name.push(".lock");
        self.path.with_file_name(name)
    }
    fn read(&self) -> Result<Contents> {
        let text = fs::read(&self.path)?;
        let contents: Contents = serde_json::from_slice(&text)?;
        Ok(contents)
    }
    fn write(&self, contents: &Contents) -> Result<()> {
        let dir = self.path.parent().context("learned file has no parent")?;
        let mut temp = tempfile::Builder::new()
            .prefix(".learned-")
            .tempfile_in(dir)?;
        serde_json::to_writer_pretty(&mut temp, contents)?;
        temp.as_file().sync_all()?;
        let mut attempt = 0;
        loop {
            match temp.persist(&self.path) {
                Ok(_) => return Ok(()),
                Err(error) if attempt < RENAME_RETRIES => {
                    attempt += 1;
                    temp = error.file;
                    std::thread::sleep(RENAME_RETRY_WAIT);
                }
                Err(error) => {
                    return Err(error.error)
                        .with_context(|| format!("writing {}", self.path.display()));
                }
            }
        }
    }
}

/// Buckets are the design's frame heights: up to 720, 1080, 1440, and larger (named 2160).
pub fn video_kind(encoder: &str, height: u32) -> String {
    let bucket = match height {
        0..=720 => 720,
        721..=1080 => 1080,
        1081..=1440 => 1440,
        _ => 2160,
    };
    format!("{encoder}/{bucket}")
}

/// The median of `values`; an even count averages the two middle values, rounded to nearest.
pub fn median(values: &[u8]) -> Option<u8> {
    if values.is_empty() {
        return None;
    }
    let mut sorted = values.to_vec();
    sorted.sort_unstable();
    let mid = sorted.len() / 2;
    Some(if sorted.len() % 2 == 1 {
        sorted[mid]
    } else {
        ((u16::from(sorted[mid - 1]) + u16::from(sorted[mid])).div_ceil(2)) as u8
    })
}

/// The median once there are `MIN_VALUES_FOR_MEDIAN` values, else `default`.
pub fn starting_point(values: &[u8], default: u8) -> u8 {
    if values.len() < MIN_VALUES_FOR_MEDIAN {
        return default;
    }
    median(values).unwrap_or(default)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn median_and_the_default_before_three_values() {
        assert_eq!(median(&[]), None);
        assert_eq!(median(&[84]), Some(84));
        assert_eq!(median(&[90, 80]), Some(85));
        assert_eq!(median(&[80, 83]), Some(82));
        assert_eq!(median(&[86, 84, 83, 85]), Some(85));
        assert_eq!(median(&[99, 70, 84]), Some(84));
        assert_eq!(starting_point(&[], 82), 82);
        assert_eq!(starting_point(&[70, 71], 82), 82);
        assert_eq!(starting_point(&[70, 71, 72], 82), 71);
    }

    #[test]
    fn the_window_keeps_the_last_nine_and_a_corrupt_file_is_replaced() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::at(dir.path().join("nested").join("learned.json"));
        assert_eq!(
            store.start(JPEG_KIND, JPEG_DEFAULT_START),
            JPEG_DEFAULT_START
        );
        for value in 70..=81 {
            store.push(JPEG_KIND, value).unwrap();
        }
        let contents = store.read().unwrap();
        assert_eq!(contents.schema, SCHEMA);
        assert_eq!(contents.images[JPEG_KIND], (73..=81).collect::<Vec<_>>());
        assert_eq!(store.start(JPEG_KIND, JPEG_DEFAULT_START), 77);
        assert_eq!(
            store.start(WEBP_KIND, WEBP_DEFAULT_START),
            WEBP_DEFAULT_START
        );

        fs::write(store.path(), b"{ not json").unwrap();
        assert_eq!(
            store.start(JPEG_KIND, JPEG_DEFAULT_START),
            JPEG_DEFAULT_START
        );
        store.push(WEBP_KIND, 88).unwrap();
        let contents = store.read().unwrap();
        assert_eq!(contents.images[WEBP_KIND], [88]);
        assert!(!contents.images.contains_key(JPEG_KIND));
    }

    #[test]
    fn video_entries_survive_a_rewrite() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::at(dir.path().join("learned.json"));
        fs::write(
            store.path(),
            r#"{ "schema": 1, "images": { "photo/jpg": [84] }, "video": { "hevc_qsv/1080": [24, 25] } }"#,
        )
        .unwrap();
        store.push(JPEG_KIND, 85).unwrap();
        let contents = store.read().unwrap();
        assert_eq!(contents.images[JPEG_KIND], [84, 85]);
        assert_eq!(contents.video["hevc_qsv/1080"], [24, 25]);
    }

    #[test]
    fn video_history_keeps_nine_values_and_preserves_image_history() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::at(dir.path().join("learned.json"));
        let kind = video_kind("hevc_qsv", 1080);
        assert_eq!(store.video_start(&kind, 25), 25);
        store.push(JPEG_KIND, 84).unwrap();
        store.push_video(&kind, 20).unwrap();
        store.push_video(&kind, 22).unwrap();
        assert_eq!(store.video_start(&kind, 25), 25);
        for value in 24..=34 {
            store.push_video(&kind, value).unwrap();
        }
        let contents = store.read().unwrap();
        assert_eq!(contents.video[&kind], (26..=34).collect::<Vec<_>>());
        assert_eq!(store.video_start(&kind, 25), 30);
        assert_eq!(contents.images[JPEG_KIND], [84]);
        for (height, bucket) in [
            (720, 720),
            (721, 1080),
            (1080, 1080),
            (1081, 1440),
            (1441, 2160),
        ] {
            assert_eq!(video_kind("encoder", height), format!("encoder/{bucket}"));
        }
    }
}
