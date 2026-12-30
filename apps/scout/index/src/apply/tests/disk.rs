//! The fake volume the change tests apply against: files and folders by record, the journal records each change
//! would write, and `VolumeState` reads of the result.
use super::*;

/// 2024-01-01 as FILETIME ticks, the fake volume's clock start.
pub(super) const T0: u64 = 133_485_408_000_000_000;
/// One second in FILETIME ticks.
pub(super) const SECOND: u64 = 10_000_000;
/// NTFS gives the root folder's record sequence number 5, the same as its record number.
const ROOT_SEQUENCE: u16 = 5;
/// Bytes a written file holds per FILETIME tick of the fake clock: 100 a tick is 1 GB a second.
const WRITE_GROWTH: u64 = 100;
/// `FILE_ATTRIBUTE_ARCHIVE`, what a journal record carries for a plain file.
const ATTRIBUTE_ARCHIVE: u32 = 0x20;
/// How many security IDs new files cycle through, from `FIRST_SECURITY_ID` (NTFS numbers its own from 0x100).
const CREATED_SECURITY_IDS: u64 = 5;
const FIRST_SECURITY_ID: u32 = 0x100;

#[derive(Clone)]
pub(crate) struct File {
    pub(crate) sequence: u16,
    pub(crate) directory: bool,
    pub(crate) modified: u64,
    /// Bytes: a new file's is its record number, and each write grows it with the clock, past 4 GiB after a few
    /// writes, so sizes in the base's side table (`base::Sizes`) are applied too.
    pub(crate) size: u64,
    /// The `$STANDARD_INFORMATION` security ID: a new file's is one of `CREATED_SECURITY_IDS` by record, so
    /// folders differ and a move has an ID to carry; `secure` changes it.
    pub(crate) security: u32,
    /// (parent record, name)
    pub(crate) names: Vec<(u64, String)>,
}

/// A volume as far as the follower can see it, plus the journal records each change would write.
pub(crate) struct Disk {
    pub(crate) files: BTreeMap<u64, File>,
    last_sequence: HashMap<u64, u16>,
    clock: u64,
    usn: i64,
    log: Vec<Change>,
}

impl Disk {
    pub(crate) fn new() -> Self {
        let root = File {
            sequence: ROOT_SEQUENCE,
            directory: true,
            modified: T0,
            size: 0,
            security: FIRST_SECURITY_ID,
            names: vec![(ROOT_RECORD as u64, ".".into())],
        };
        Self {
            files: BTreeMap::from([(ROOT_RECORD as u64, root)]),
            last_sequence: HashMap::new(),
            clock: 0,
            usn: 0,
            log: Vec::new(),
        }
    }

    pub(crate) fn reference(&self, record: u64) -> u64 {
        mft::reference(record, self.files[&record].sequence)
    }

    pub(crate) fn now(&mut self) -> u64 {
        self.clock += SECOND;
        T0 + self.clock
    }

    pub(crate) fn bump(&mut self, folder: u64) {
        let now = self.now();
        if let Some(f) = self.files.get_mut(&folder) {
            f.modified = now;
        }
    }

    pub(crate) fn record_change(
        &mut self,
        reference: u64,
        directory: bool,
        parent: u64,
        reason: u32,
        name: &str,
    ) {
        self.usn += 64;
        let parent = self.reference(parent);
        let timestamp = T0 + self.clock;
        self.log.push(Change {
            usn: self.usn,
            file: reference,
            parent,
            reason,
            attributes: if directory {
                ATTRIBUTE_DIRECTORY
            } else {
                ATTRIBUTE_ARCHIVE
            },
            timestamp,
            name: name.into(),
        });
    }

    /// Create a file or folder in `record` (reusing a record bumps its sequence).
    pub(crate) fn create(&mut self, record: u64, parent: u64, name: &str, directory: bool) {
        assert!(!self.files.contains_key(&record));
        let sequence = self.last_sequence.get(&record).map_or(1, |s| s + 1);
        let modified = self.now();
        self.files.insert(
            record,
            File {
                sequence,
                directory,
                modified,
                size: if directory { 0 } else { record },
                security: FIRST_SECURITY_ID + (record % CREATED_SECURITY_IDS) as u32,
                names: vec![(parent, name.into())],
            },
        );
        self.bump(parent);
        let reference = self.reference(record);
        self.record_change(reference, directory, parent, REASON_FILE_CREATE, name);
        self.record_change(
            reference,
            directory,
            parent,
            REASON_FILE_CREATE | REASON_CLOSE,
            name,
        );
    }

    pub(crate) fn write(&mut self, record: u64) {
        let now = self.now();
        let file = self.files.get_mut(&record).unwrap();
        file.modified = now;
        file.size = (now - T0) * WRITE_GROWTH;
        let (parent, name) = file.names[0].clone();
        let reference = self.reference(record);
        self.record_change(reference, false, parent, REASON_DATA_EXTEND, &name);
        self.record_change(
            reference,
            false,
            parent,
            REASON_DATA_EXTEND | REASON_CLOSE,
            &name,
        );
    }

    /// Rename or move a file's first name (a folder's only one).
    pub(crate) fn rename(&mut self, record: u64, parent: u64, name: &str) {
        let reference = self.reference(record);
        let directory = self.files[&record].directory;
        let (old_parent, old_name) = self.files[&record].names[0].clone();
        self.record_change(
            reference,
            directory,
            old_parent,
            REASON_RENAME_OLD_NAME,
            &old_name,
        );
        self.files.get_mut(&record).unwrap().names[0] = (parent, name.into());
        self.bump(old_parent);
        self.bump(parent);
        self.record_change(reference, directory, parent, REASON_RENAME_NEW_NAME, name);
        self.record_change(
            reference,
            directory,
            parent,
            REASON_RENAME_NEW_NAME | REASON_CLOSE,
            name,
        );
    }

    pub(crate) fn link(&mut self, record: u64, parent: u64, name: &str) {
        self.files
            .get_mut(&record)
            .unwrap()
            .names
            .push((parent, name.into()));
        self.bump(parent);
        let reference = self.reference(record);
        self.record_change(
            reference,
            false,
            parent,
            REASON_HARD_LINK_CHANGE | REASON_CLOSE,
            name,
        );
    }

    pub(crate) fn unlink(&mut self, record: u64, parent: u64, name: &str) {
        let file = self.files.get_mut(&record).unwrap();
        file.names.retain(|(p, n)| !(*p == parent && n == name));
        self.bump(parent);
        let reference = self.reference(record);
        self.record_change(
            reference,
            false,
            parent,
            REASON_HARD_LINK_CHANGE | REASON_CLOSE,
            name,
        );
    }

    /// Give a file or folder another descriptor: a new security ID, and one security-change record.
    pub(crate) fn secure(&mut self, record: u64, security: u32) {
        let file = self.files.get_mut(&record).unwrap();
        file.security = security;
        let directory = file.directory;
        let (parent, name) = file.names[0].clone();
        let reference = self.reference(record);
        self.record_change(
            reference,
            directory,
            parent,
            REASON_SECURITY_CHANGE | REASON_CLOSE,
            &name,
        );
    }

    /// Delete a file or an empty folder: every name goes in one record per name.
    pub(crate) fn delete(&mut self, record: u64) {
        assert!(
            self.children_of(record).is_empty(),
            "NTFS deletes only empty folders"
        );
        let reference = self.reference(record);
        let file = self.files.remove(&record).unwrap();
        self.last_sequence.insert(record, file.sequence);
        for (parent, name) in &file.names {
            self.bump(*parent);
            self.record_change(
                reference,
                file.directory,
                *parent,
                REASON_FILE_DELETE | REASON_CLOSE,
                name,
            );
        }
    }

    /// Delete a folder and everything in it, deepest first, the way Explorer or `rd /s` does.
    pub(crate) fn delete_tree(&mut self, record: u64) {
        for child in self.children_of(record) {
            if self.files.get(&child).is_some_and(|f| f.directory) {
                self.delete_tree(child);
            } else if self.files.contains_key(&child) {
                self.delete(child);
            }
        }
        self.delete(record);
    }

    pub(crate) fn children_of(&self, folder: u64) -> Vec<u64> {
        self.files
            .iter()
            .filter(|(r, f)| **r != folder && f.names.iter().any(|(p, _)| *p == folder))
            .map(|(r, _)| *r)
            .collect()
    }

    pub(crate) fn take(&mut self) -> Vec<Change> {
        std::mem::take(&mut self.log)
    }

    pub(crate) fn mft_record(&self, record: u64) -> Record {
        let file = &self.files[&record];
        Record {
            base: None,
            sequence: file.sequence,
            is_directory: file.directory,
            modified: Some(file.modified),
            security: Some(file.security),
            size: (!file.directory).then_some(file.size),
            names: file
                .names
                .iter()
                .map(|(parent, name)| Name {
                    parent: *parent,
                    name: name.clone(),
                })
                .collect(),
            attribute_list: None,
        }
    }

    pub(crate) fn build(&self, excludes: &Excludes) -> Store {
        let mut builder = Builder::with_capacity(64);
        for &record in self.files.keys() {
            builder.add(record, self.mft_record(record)).unwrap();
        }
        builder.finish("C:", excludes).unwrap().0
    }
}

impl VolumeState for Disk {
    fn record(&mut self, reference: u64) -> Result<Option<Record>> {
        let record = mft::record_number(reference);
        Ok(self
            .files
            .get(&record)
            .filter(|f| f.sequence == (reference >> mft::SEQUENCE_SHIFT) as u16)
            .map(|_| self.mft_record(record)))
    }

    fn children(&mut self, folder: u64) -> Result<Vec<u64>> {
        Ok(self
            .children_of(mft::record_number(folder))
            .into_iter()
            .map(|r| self.reference(r))
            .collect())
    }

    /// Name lookup in one folder without case, as NTFS does it for Win32 names.
    fn holder(&mut self, parent: u64, name: &str) -> Option<u64> {
        let parent = mft::record_number(parent);
        let record = *self.files.iter().find_map(|(r, f)| {
            f.names
                .iter()
                .any(|(p, n)| *p == parent && n.to_lowercase() == name.to_lowercase())
                .then_some(r)
        })?;
        Some(self.reference(record))
    }
}
