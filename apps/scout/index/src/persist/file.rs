//! The saved index's files, `<letter>.<generation>.index` in the admin-only folder: saving, flushing, and loading them.
use super::*;
use crate::{mapped::MappedFile, settings};
use std::{
    fs::{File, OpenOptions},
    os::windows::fs::OpenOptionsExt,
    path::{Path, PathBuf},
};
use windows::Win32::Storage::FileSystem::FILE_SHARE_READ;

/// A saved index's file extension.
const EXTENSION: &str = "index";
/// A file being written shares nothing, so another writer (a second host saving the same volume) can't
/// delete, rename, or write it meanwhile; that writer's save fails instead.
const NO_SHARING: u32 = 0;

/// A volume's saved index files, `<letter>.<generation>.index` in `folder`, the highest generation the newest.
/// A loaded store maps its file, and Windows can't replace or delete a mapped file, so a save writes the next
/// generation beside it; the older ones are deleted once nothing maps them (`docs/performance.md`).
#[derive(Clone, Debug)]
pub struct Generations {
    pub folder: PathBuf,
    pub letter: char,
}

impl Generations {
    /// `%ProgramData%\Scout`, beside `index.json` in the admin-only folder.
    pub fn for_volume(letter: char) -> Result<Self> {
        Ok(Self {
            folder: settings::settings_folder()?,
            letter: letter.to_ascii_uppercase(),
        })
    }

    pub fn path(&self, generation: u64) -> PathBuf {
        self.folder
            .join(format!("{}.{generation}.{EXTENSION}", self.letter))
    }

    /// The generations in the folder, oldest first. Other files are ignored.
    pub fn list(&self) -> io::Result<Vec<u64>> {
        let prefix = format!("{}.", self.letter);
        let suffix = format!(".{EXTENSION}");
        let mut found = Vec::new();
        for item in std::fs::read_dir(&self.folder)? {
            let name = item?.file_name();
            let Some(name) = name.to_str() else {
                continue;
            };
            let number = name
                .strip_prefix(&prefix)
                .and_then(|rest| rest.strip_suffix(&suffix))
                .filter(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()));
            if let Some(generation) = number.and_then(|n| n.parse().ok()) {
                found.push(generation);
            }
        }
        found.sort_unstable();
        Ok(found)
    }

    /// Remove one generation's file, never what a link there points at.
    pub fn remove(&self, generation: u64) -> Result<()> {
        settings::remove_without_following(&self.path(generation))
    }

    /// The files the single-file saves before generations left (`C.index` and `C.index.tmp`), which a start
    /// deletes.
    pub fn legacy(&self) -> [PathBuf; 2] {
        let single = self.folder.join(format!("{}.{EXTENSION}", self.letter));
        let temp = self.folder.join(format!("{}.{EXTENSION}.tmp", self.letter));
        [single, temp]
    }
}

/// A saved index written to its file, still open for reading and writing, not yet flushed.
pub struct Written {
    file: File,
    pub path: PathBuf,
    pub bytes: u64,
}

/// Write `store` to a new file at `path` (a generation's), replacing a leftover there.
pub fn write_file(
    path: &Path,
    store: &Store,
    identity: &Identity,
    exclusions: u32,
) -> Result<Written> {
    // A file left at this number by a save that was cut short.
    settings::remove_without_following(path)?;
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .share_mode(NO_SHARING)
        .open(path)
        .with_context(|| format!("creating {}", path.display()))?;
    match write(&file, store, identity, exclusions) {
        Ok(bytes) => Ok(Written {
            file,
            path: path.to_owned(),
            bytes,
        }),
        Err(e) => {
            drop(file);
            let _ = std::fs::remove_file(path);
            Err(e.context(format!("writing {}", path.display())))
        }
    }
}

impl Written {
    /// Map the file. The mapping holds the only handle, which shares nothing, so nobody else can open the
    /// file while it is mapped; `MappedFile::sync` flushes through it.
    pub fn map(self) -> Result<Arc<MappedFile>> {
        let mapped = MappedFile::new(self.file)
            .with_context(|| format!("mapping {}", self.path.display()))?;
        Ok(Arc::new(mapped))
    }

    /// Put the file on disk and close it, for a save that won't be mapped.
    pub fn flush(self) -> Result<u64> {
        self.file
            .sync_all()
            .with_context(|| format!("flushing {}", self.path.display()))?;
        Ok(self.bytes)
    }
}

/// Flush a file written by an earlier process (its cached writes reach the disk), before a start deletes the
/// older generations it would fall back on: a checkpoint flushes its file after the swap, so a process killed
/// in between leaves a complete file that a power loss could still tear. The open asks for write access but
/// writes nothing; it runs as SYSTEM only in the admin-only folder, which a start resets when its owner or
/// rules aren't the expected ones (`settings`), so no other account can have planted a link there.
pub fn flush_existing(path: &Path) -> Result<()> {
    let file = OpenOptions::new()
        .write(true)
        .share_mode(NO_SHARING)
        .open(path)
        .with_context(|| format!("opening {} to flush it", path.display()))?;
    file.sync_all()
        .with_context(|| format!("flushing {}", path.display()))
}

/// Write `store` to `path` and flush it. Returns the file's length.
pub fn save(path: &Path, store: &Store, identity: &Identity, exclusions: u32) -> Result<u64> {
    write_file(path, store, identity, exclusions)?.flush()
}

/// Load the index saved at `path`, if it matches `expected` and passes every check. The store maps the file,
/// opened for reading with read sharing only, so nobody can write it while it is mapped.
pub fn load(path: &Path, expected: &Expected) -> Result<Store, Reject> {
    let file = match OpenOptions::new()
        .read(true)
        .share_mode(FILE_SHARE_READ.0)
        .open(path)
    {
        Ok(file) => file,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Err(Reject::Missing),
        Err(e) => return Err(Reject::Unreadable(e)),
    };
    let length = file.metadata()?.len();
    // Too short to hold a header (an empty file can't be mapped at all).
    if length < FIXED_HEADER as u64 + CHECKSUM_BYTES {
        return Err(Reject::Length {
            expected: FIXED_HEADER as u64 + CHECKSUM_BYTES,
            actual: length,
        });
    }
    read(Arc::new(MappedFile::new(file)?), expected)
}
