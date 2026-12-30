use crate::{
    now,
    ranking::{normalize, normalized_query},
};
use anyhow::{Context, Result, bail};
use fs2::FileExt;
use serde::{Deserialize, Serialize};
use std::{
    fs::{File, OpenOptions},
    io::{BufRead, BufReader, Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
};

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Pick {
    pub path: String,
    pub time: u64,
    pub query: String,
}

/// Append-only JSONL, locked for the whole read or write across processes.
/// No background autosave that can overwrite a newer CLI pick.
#[derive(Clone, Debug)]
pub struct History {
    pub path: PathBuf,
}

impl History {
    pub fn new(path: PathBuf) -> Self {
        Self { path }
    }

    pub fn local() -> Result<Self> {
        let root = std::env::var_os("LOCALAPPDATA").context("LOCALAPPDATA is missing")?;
        Ok(Self::new(PathBuf::from(root).join("Scout/picks.jsonl")))
    }

    fn open(&self) -> Result<File> {
        if let Some(parent) = self.path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        OpenOptions::new()
            .create(true)
            .read(true)
            .append(true)
            .open(&self.path)
            .with_context(|| format!("open pick history {}", self.path.display()))
    }

    /// The readable picks, and how many damaged lines were skipped.
    pub fn read(&self) -> Result<(Vec<Pick>, usize)> {
        let file = self.open()?;
        FileExt::lock_shared(&file)?;
        let mut picks = Vec::new();
        let mut skipped = 0;
        for line in BufReader::new(&file).split(b'\n') {
            let line = line?;
            let line = line.strip_suffix(b"\r").unwrap_or(&line);
            if line.is_empty() {
                continue;
            }
            // A damaged line (say, half-written when the PC lost power) costs only that pick,
            // not the whole history. The file is never rewritten here.
            match serde_json::from_slice::<Pick>(line) {
                Ok(pick) => picks.push(pick),
                Err(_) => skipped += 1,
            }
        }
        Ok((picks, skipped))
    }

    pub fn pick(&self, path: &Path, query: &str) -> Result<()> {
        if !path.is_absolute() {
            bail!("pick needs an absolute path");
        }
        if !path.exists() {
            bail!("pick path does not exist: {}", path.display());
        }
        let pick = Pick {
            path: normalize(&crate::names::from_os(path)),
            time: now(),
            query: normalized_query(query),
        };
        let mut file = self.open()?;
        file.lock_exclusive()?;
        let mut line = serde_json::to_vec(&pick)?;
        // If a torn write left the last record without its newline, close it off first so this
        // pick starts its own line. The file is opened with append(true), so the write below
        // still lands at the end after this seek.
        if file.metadata()?.len() > 0 {
            let mut last = [0u8];
            file.seek(SeekFrom::End(-1))?;
            file.read_exact(&mut last)?;
            if last != *b"\n" {
                line.insert(0, b'\n');
            }
        }
        line.push(b'\n');
        file.write_all(&line)?;
        file.sync_data()?;
        Ok(())
    }
}
