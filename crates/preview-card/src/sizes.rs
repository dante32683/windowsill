//! Card sizes remembered per kind of content. Each app keeps them in its own settings file under a key it names in
//! its file's own style (Peep's snake_case `card_sizes`, Scout's and Stash's camelCase `cardSizes`): an object with
//! one `{"w": DIPs, "h": DIPs}` entry per `SizeSlot` key, title row included. The app owns the file and calls `read`
//! and `save` with its path and key, and the card hears about a new size through `Config::sized`.

use peep_viewer::{Kind, style};
use serde_json::{Map, Value, json};
use std::{
    fs,
    io::{self, Write},
    path::Path,
};

/// The kinds of content that remember a card size each: the viewers that share a look share a size (SVG is an
/// image), and every file with no viewer shares the icon card's.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SizeSlot {
    Image,
    Pdf,
    Text,
    Markdown,
    Media,
    Fallback,
    Archive,
    Folder,
    Table,
    Font,
    Hex,
    Program,
    Object,
    Package,
    IntelHex,
    Sqlite,
    Certificate,
    Apk,
}

impl SizeSlot {
    const ALL: [SizeSlot; 18] = [
        SizeSlot::Image,
        SizeSlot::Pdf,
        SizeSlot::Text,
        SizeSlot::Markdown,
        SizeSlot::Media,
        SizeSlot::Fallback,
        SizeSlot::Archive,
        SizeSlot::Folder,
        SizeSlot::Table,
        SizeSlot::Font,
        SizeSlot::Hex,
        SizeSlot::Program,
        SizeSlot::Object,
        SizeSlot::Package,
        SizeSlot::IntelHex,
        SizeSlot::Sqlite,
        SizeSlot::Certificate,
        SizeSlot::Apk,
    ];

    pub fn of(kind: Kind) -> SizeSlot {
        match kind {
            Kind::Image | Kind::Svg => SizeSlot::Image,
            Kind::Pdf => SizeSlot::Pdf,
            Kind::Text => SizeSlot::Text,
            Kind::Markdown => SizeSlot::Markdown,
            Kind::Media => SizeSlot::Media,
            Kind::Other => SizeSlot::Fallback,
            Kind::Archive => SizeSlot::Archive,
            Kind::Folder => SizeSlot::Folder,
            Kind::Table => SizeSlot::Table,
            Kind::Font => SizeSlot::Font,
            Kind::Hex => SizeSlot::Hex,
            Kind::Program => SizeSlot::Program,
            Kind::Object => SizeSlot::Object,
            Kind::Package => SizeSlot::Package,
            Kind::IntelHex => SizeSlot::IntelHex,
            Kind::Sqlite => SizeSlot::Sqlite,
            Kind::Certificate => SizeSlot::Certificate,
            Kind::Apk => SizeSlot::Apk,
        }
    }

    fn key(self) -> &'static str {
        match self {
            SizeSlot::Image => "image",
            SizeSlot::Pdf => "pdf",
            SizeSlot::Text => "text",
            SizeSlot::Markdown => "markdown",
            SizeSlot::Media => "media",
            SizeSlot::Fallback => "fallback",
            SizeSlot::Archive => "archive",
            SizeSlot::Folder => "folder",
            SizeSlot::Table => "table",
            SizeSlot::Font => "font",
            SizeSlot::Hex => "hex",
            SizeSlot::Program => "program",
            SizeSlot::Object => "object",
            SizeSlot::Package => "package",
            // One word, so the same key suits Peep's snake_case and Scout's and Stash's camelCase files.
            SizeSlot::IntelHex => "intelhex",
            SizeSlot::Sqlite => "sqlite",
            SizeSlot::Certificate => "certificate",
            SizeSlot::Apk => "apk",
        }
    }

    fn index(self) -> usize {
        self as usize
    }
}

/// The remembered card size (width and height in DIPs, title row included) for each kind of content.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct CardSizes([Option<(f32, f32)>; SizeSlot::ALL.len()]);

/// A card is never smaller than this (the viewers' minimum content plus the title row); a smaller saved size
/// can only come from a hand-edited or damaged file.
fn smallest_card() -> (f32, f32) {
    (style::MIN_W, style::MIN_H + style::HEADER_H)
}

impl CardSizes {
    pub fn get(&self, slot: SizeSlot) -> Option<(f32, f32)> {
        self.0[slot.index()]
    }

    /// Remembers `size`, whole DIPs.
    pub fn set(&mut self, slot: SizeSlot, size: (f32, f32)) {
        self.0[slot.index()] = Some((size.0.round(), size.1.round()));
    }

    /// Forgets the size for `slot`: the next card of that kind opens at the size its content asks for.
    pub fn clear(&mut self, slot: SizeSlot) {
        self.0[slot.index()] = None;
    }

    /// Reads a sizes object. An entry that isn't a pair of sane numbers is left out, so one bad entry
    /// costs only that kind its remembered size.
    pub fn from_json(value: &Value) -> CardSizes {
        let (min_w, min_h) = smallest_card();
        let mut sizes = CardSizes::default();
        for slot in SizeSlot::ALL {
            let entry = &value[slot.key()];
            let (Some(w), Some(h)) = (entry["w"].as_f64(), entry["h"].as_f64()) else { continue };
            let (w, h) = (w as f32, h as f32);
            let sane = |v: f32, min: f32| v.is_finite() && (min..=style::SAVED_CARD_MAX).contains(&v);
            if sane(w, min_w) && sane(h, min_h) {
                sizes.0[slot.index()] = Some((w, h));
            }
        }
        sizes
    }

    pub fn to_json(self) -> Value {
        let mut object = Map::new();
        for slot in SizeSlot::ALL {
            if let Some((w, h)) = self.get(slot) {
                object.insert(slot.key().to_string(), json!({ "w": w, "h": h }));
            }
        }
        Value::Object(object)
    }
}

/// The sizes under `key` in the app's settings file at `path`; none when it is missing or unreadable.
pub fn read(path: &Path, key: &str) -> CardSizes {
    fs::read(path)
        .ok()
        .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
        .map(|settings| CardSizes::from_json(&settings[key]))
        .unwrap_or_default()
}

/// Remembers the size for `slot` under `key` in the app's settings file at `path`, or forgets it (`None`: the user
/// reset the card's size), keeping the file's other keys. A file that exists but isn't a JSON object is left alone
/// (the user may be editing it) and reported as an error.
pub fn save(path: &Path, key: &str, slot: SizeSlot, size: Option<(f32, f32)>) -> io::Result<()> {
    let mut settings = match fs::read(path) {
        Ok(bytes) => match serde_json::from_slice::<Value>(&bytes) {
            Ok(Value::Object(map)) => map,
            _ => return Err(io::Error::new(io::ErrorKind::InvalidData, "settings.json is not a JSON object")),
        },
        Err(error) if error.kind() == io::ErrorKind::NotFound => Map::new(),
        Err(error) => return Err(error),
    };
    let mut sizes = settings.get(key).map(CardSizes::from_json).unwrap_or_default();
    match size {
        Some(size) => sizes.set(slot, size),
        None => sizes.clear(slot),
    }
    settings.insert(key.to_string(), sizes.to_json());
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let text = serde_json::to_string_pretty(&Value::Object(settings)).map_err(io::Error::other)?;
    sill::file::write_atomic(path, |file| file.write_all((text + "\n").as_bytes()))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A host's key, as Scout and Stash name it.
    const KEY: &str = "cardSizes";

    #[test]
    fn a_failed_replacement_leaves_the_original_settings_and_no_temp() {
        use std::os::windows::fs::OpenOptionsExt;
        // Win32 sharing flags: permit the save's read/write, but deny deletion/replacement while open.
        const FILE_SHARE_READ: u32 = 1;
        const FILE_SHARE_WRITE: u32 = 2;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.json");
        let original = br#"{"hotkey":"Win+F"}"#;
        fs::write(&path, original).unwrap();
        let _held = fs::OpenOptions::new().read(true).share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE).open(&path).unwrap();
        assert!(save(&path, KEY, SizeSlot::Image, Some((800.0, 600.0))).is_err());
        assert_eq!(fs::read(&path).unwrap(), original);
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[test]
    fn card_sizes_round_trip_per_kind_and_keep_other_keys() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("App").join("settings.json");
        assert_eq!(read(&path, KEY), CardSizes::default());
        save(&path, KEY, SizeSlot::Image, Some((800.4, 600.6))).unwrap();
        save(&path, KEY, SizeSlot::Text, Some((900.0, 700.0))).unwrap();
        let mut other: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        other["keepSearchSeconds"] = json!(90);
        fs::write(&path, other.to_string()).unwrap();
        save(&path, KEY, SizeSlot::Image, Some((1000.0, 640.0))).unwrap();
        let sizes = read(&path, KEY);
        assert_eq!(sizes.get(SizeSlot::Image), Some((1000.0, 640.0)));
        assert_eq!(sizes.get(SizeSlot::Text), Some((900.0, 700.0)));
        assert_eq!(sizes.get(SizeSlot::Pdf), None);
        let saved: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert_eq!(saved["keepSearchSeconds"], 90);
        // Resetting a kind's size forgets that kind only, and forgetting one that was never saved is fine.
        save(&path, KEY, SizeSlot::Image, None).unwrap();
        save(&path, KEY, SizeSlot::Pdf, None).unwrap();
        let sizes = read(&path, KEY);
        assert_eq!(sizes.get(SizeSlot::Image), None);
        assert_eq!(sizes.get(SizeSlot::Text), Some((900.0, 700.0)));
        let saved: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert_eq!(saved["keepSearchSeconds"], 90);
        // Another key in the same file is another app's sizes.
        assert_eq!(read(&path, "card_sizes"), CardSizes::default());
    }

    #[test]
    fn sizes_are_remembered_in_whole_dips() {
        let mut sizes = CardSizes::default();
        sizes.set(SizeSlot::Pdf, (800.4, 600.6));
        assert_eq!(sizes.get(SizeSlot::Pdf), Some((800.0, 601.0)));
    }

    #[test]
    fn invalid_saved_sizes_are_ignored_one_entry_at_a_time() {
        let (min_w, min_h) = smallest_card();
        let file = json!({ KEY: {
            "image": { "w": 800, "h": 600 },
            "pdf": { "w": 1e12, "h": 600 },
            "text": { "w": -5, "h": 600 },
            "markdown": { "w": min_w - 1.0, "h": min_h },
            "media": { "w": "wide", "h": 600 },
            "fallback": { "w": min_w, "h": min_h },
        }});
        let sizes = CardSizes::from_json(&file[KEY]);
        assert_eq!(sizes.get(SizeSlot::Image), Some((800.0, 600.0)));
        assert_eq!(sizes.get(SizeSlot::Fallback), Some((min_w, min_h)));
        for slot in [SizeSlot::Pdf, SizeSlot::Text, SizeSlot::Markdown, SizeSlot::Media] {
            assert_eq!(sizes.get(slot), None, "{slot:?}");
        }
    }

    #[test]
    fn a_card_sizes_value_of_the_wrong_shape_means_no_sizes() {
        for value in [json!(null), json!(7), json!([1, 2]), json!("x"), json!({ "image": 5 }), json!({ "image": [] })] {
            assert_eq!(CardSizes::from_json(&value), CardSizes::default(), "{value}");
        }
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.json");
        fs::write(&path, "{ not json").unwrap();
        assert_eq!(read(&path, KEY), CardSizes::default());
        fs::write(&path, r#"{"cardSizes": 3}"#).unwrap();
        assert_eq!(read(&path, KEY), CardSizes::default());
    }

    #[test]
    fn each_kind_of_content_maps_to_one_slot() {
        assert_eq!(SizeSlot::of(Kind::Image), SizeSlot::Image);
        assert_eq!(SizeSlot::of(Kind::Svg), SizeSlot::Image);
        assert_eq!(SizeSlot::of(Kind::Pdf), SizeSlot::Pdf);
        assert_eq!(SizeSlot::of(Kind::Text), SizeSlot::Text);
        assert_eq!(SizeSlot::of(Kind::Markdown), SizeSlot::Markdown);
        assert_eq!(SizeSlot::of(Kind::Media), SizeSlot::Media);
        assert_eq!(SizeSlot::of(Kind::Other), SizeSlot::Fallback);
        assert_eq!(SizeSlot::of(Kind::Hex), SizeSlot::Hex);
        assert_eq!(SizeSlot::of(Kind::Program), SizeSlot::Program);
        assert_eq!(SizeSlot::of(Kind::Object), SizeSlot::Object);
        assert_eq!(SizeSlot::of(Kind::Package), SizeSlot::Package);
        assert_eq!(SizeSlot::of(Kind::IntelHex), SizeSlot::IntelHex);
        assert_eq!(SizeSlot::of(Kind::Sqlite), SizeSlot::Sqlite);
        assert_eq!(SizeSlot::of(Kind::Certificate), SizeSlot::Certificate);
        assert_eq!(SizeSlot::of(Kind::Apk), SizeSlot::Apk);
        let keys: std::collections::HashSet<_> = SizeSlot::ALL.iter().map(|s| s.key()).collect();
        assert_eq!(keys.len(), SizeSlot::ALL.len());
        assert!(SizeSlot::ALL.iter().enumerate().all(|(i, s)| s.index() == i));
    }

    #[test]
    fn an_invalid_file_is_never_overwritten() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.json");
        fs::write(&path, "{ half-edited").unwrap();
        assert!(save(&path, KEY, SizeSlot::Image, Some((800.0, 600.0))).is_err());
        assert_eq!(fs::read_to_string(&path).unwrap(), "{ half-edited");
    }
}
