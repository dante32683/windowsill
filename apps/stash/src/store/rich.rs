//! A text entry's HTML or RTF. Only a paste uses it, so once it is in `blobs\` memory keeps just its file name.

use super::{fnv, hex};
use std::{borrow::Cow, fs, io, path::Path};

/// HTML or RTF beside a text entry's plain text. A new copy is `Held` until the save that writes it; formatting
/// longer than `INLINE_LIMIT` then lives in `blobs\`, and memory keeps only its name and length (`Stored`). Short
/// formatting stays `Held`, since `history.json` keeps it inline and the limit bounds it (8 KiB per format).
#[derive(Clone, Debug)]
pub enum Rich {
    Held(String),
    Stored { file: String, len: usize },
}

impl Rich {
    /// Its length in bytes, for the pin and key budgets.
    pub fn bytes(&self) -> usize {
        match self {
            Rich::Held(text) => text.len(),
            Rich::Stored { len, .. } => *len,
        }
    }

    /// The formatting itself: from memory, or read from its blob in `dir`.
    pub fn read(&self, dir: &Path) -> io::Result<Cow<'_, str>> {
        match self {
            Rich::Held(text) => Ok(Cow::Borrowed(text)),
            Rich::Stored { file, .. } => fs::read_to_string(blob_path(dir, file)).map(Cow::Owned),
        }
    }
}

/// Equal content, whichever form holds it. A blob's name is the hash of its content (`blob_name`), so held and
/// stored formatting compare by name and length without reading the blob.
impl PartialEq for Rich {
    fn eq(&self, other: &Rich) -> bool {
        match (self, other) {
            (Rich::Held(a), Rich::Held(b)) => a == b,
            (Rich::Stored { file: a, len: la }, Rich::Stored { file: b, len: lb }) => a == b && la == lb,
            (Rich::Held(text), Rich::Stored { file, len }) | (Rich::Stored { file, len }, Rich::Held(text)) => {
                text.len() == *len && blob_name(text) == *file
            }
        }
    }
}

/// The blob file that holds `text`, named by its hash.
pub(super) fn blob_name(text: &str) -> String {
    format!("{}.txt", hex(fnv(&[text.as_bytes()])))
}

pub(super) fn blob_path(dir: &Path, file: &str) -> std::path::PathBuf {
    dir.join("blobs").join(file)
}
