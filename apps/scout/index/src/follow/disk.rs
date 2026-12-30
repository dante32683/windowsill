//! The live volume as the follower reads it: file records through `FSCTL_GET_NTFS_FILE_RECORD` with their
//! attribute lists, and folders listed and dated through the file system.
use crate::{
    apply::VolumeState,
    mft::{self, AttributeValue, Record, Skip},
    os::{self, Files, NtfsGeometry, Volume},
};
use anyhow::{Result, bail, ensure};

/// The live volume as `apply` sees it: file records re-read with `FSCTL_GET_NTFS_FILE_RECORD`, folders listed
/// and dated through the file system.
pub(super) struct Disk {
    letter: char,
    pub(super) volume: Volume,
    files: Files,
    pub(super) geometry: NtfsGeometry,
    buffer: Vec<u8>,
}

impl Disk {
    pub(super) fn open(letter: char) -> Result<Self> {
        let volume = Volume::open(letter)?;
        let geometry = volume.ntfs_geometry()?;
        Ok(Self {
            letter,
            volume,
            files: Files::open(letter)?,
            geometry,
            buffer: Vec::with_capacity(geometry.bytes_per_record),
        })
    }

    /// One record as it is now; None when it isn't in use. The call returns records with their update
    /// sequence fixups already applied (checked on C:, where `mft::apply_fixups` rejects its output).
    fn read(&mut self, number: u64) -> Result<Option<Record>> {
        if !self
            .volume
            .file_record(number, &mut self.buffer, self.geometry.bytes_per_record)?
        {
            return Ok(None);
        }
        match mft::parse_record(&self.buffer) {
            Ok(record) => Ok(Some(record)),
            Err(Skip::Unused) => Ok(None),
            Err(Skip::Corrupt) => bail!("file record {number} is corrupt"),
        }
    }

    /// A record's attribute list. A non-resident one is read from its clusters through the raw volume handle,
    /// which can show a list older than the record that sized it (NTFS writes lists back lazily). The list is
    /// checked against that size; a short one gets one flush and re-read, and if it is still short the record
    /// fails, so its group is retried later instead of missing the newest hard links.
    fn attribute_list(&self, list: AttributeValue) -> Result<Vec<u8>> {
        let (runs, size) = match list {
            AttributeValue::Resident(bytes) => return Ok(bytes),
            AttributeValue::NonResident { runs, size } => (runs, size),
        };
        let bytes = self.read_list_clusters(&runs, size)?;
        if mft::list_is_complete(&bytes) {
            return Ok(bytes);
        }
        os::flush_volume(self.letter)?;
        let bytes = self.read_list_clusters(&runs, size)?;
        ensure!(
            mft::list_is_complete(&bytes),
            "an attribute list read from disk is older than its record"
        );
        Ok(bytes)
    }

    /// The first `size` bytes of the clusters in `runs` (a sparse run reads as zeros).
    fn read_list_clusters(&self, runs: &[mft::Run], size: u64) -> Result<Vec<u8>> {
        let cluster = self.geometry.bytes_per_cluster;
        let mut bytes = Vec::new();
        for run in runs {
            let mut extent = vec![0u8; (run.clusters * cluster) as usize];
            if let Some(lcn) = run.lcn {
                self.volume.read_at(lcn * cluster, &mut extent)?;
            }
            bytes.extend_from_slice(&extent);
            if bytes.len() as u64 >= size {
                break;
            }
        }
        bytes.truncate(size as usize);
        Ok(bytes)
    }
}

impl VolumeState for Disk {
    fn record(&mut self, reference: u64) -> Result<Option<Record>> {
        let number = mft::record_number(reference);
        let Some(mut record) = self.read(number)? else {
            return Ok(None);
        };
        let sequence = (reference >> mft::SEQUENCE_SHIFT) as u16;
        if record.base.is_some() || (sequence != 0 && record.sequence != sequence) {
            return Ok(None);
        }
        // With many hard links, some `$FILE_NAME`s live in extension records the attribute list names.
        if let Some(list) = record.attribute_list.take() {
            let list = self.attribute_list(list)?;
            for extension in mft::name_records(&list, number) {
                if let Some(part) = self.read(extension)?
                    && part.base == Some(number)
                {
                    record.names.extend(part.names);
                }
            }
        }
        // NTFS writes a file's dates back to its record lazily, so the record often trails the file system
        // when its journal record arrives: on C:, 142 of 451 file changes in 4 minutes (logs and databases kept
        // open, by up to 3.5 days), and every folder whose children changed. So the date comes from the file
        // system, and a file's size with it. A file deleted in between keeps its record's.
        if record.is_directory {
            if let Some(modified) = self.files.modified(reference)? {
                record.modified = Some(modified);
            }
        } else if let Some((modified, size)) = self.files.stat(reference)? {
            record.modified = Some(modified);
            record.size = Some(size);
        }
        Ok(Some(record))
    }

    fn children(&mut self, folder: u64) -> Result<Vec<u64>> {
        self.files.children(folder)
    }

    fn holder(&mut self, parent: u64, name: &str) -> Option<u64> {
        self.files.holder(parent, name)
    }

    fn modified(&mut self, reference: u64) -> Option<u64> {
        self.files.modified(reference).ok().flatten()
    }
}
