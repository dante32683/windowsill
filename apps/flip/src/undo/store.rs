//! Journal persistence, recovery, quarantine, and pruning under the volume lock.
use super::*;

struct RecordScan {
    records: Vec<(PathBuf, Record)>,
    notices: Vec<RecoveryNotice>,
}
/// Retries for a journal replace that Windows refused while another handle held the file, and the first wait (each
/// retry waits one step longer: 10, 20, ... 50 ms, about 150 ms in all). Chosen to cover a scan of a small file.
const PERSIST_RETRIES: u32 = 5;
const PERSIST_RETRY_DELAY: std::time::Duration = std::time::Duration::from_millis(10);
/// Win32 `ERROR_ACCESS_DENIED` and `ERROR_SHARING_VIOLATION`, how a rename over a file that's open elsewhere fails.
const ERROR_ACCESS_DENIED: i32 = 5;
const ERROR_SHARING_VIOLATION: i32 = 32;

fn is_transient_refusal(error: &std::io::Error) -> bool {
    matches!(
        error.raw_os_error(),
        Some(ERROR_ACCESS_DENIED | ERROR_SHARING_VIOLATION)
    )
}

pub(super) struct Store {
    pub(super) root: PathBuf,
    _lock: File,
    pub(super) notices: Vec<RecoveryNotice>,
}
impl Store {
    /// Recover under the cross-process volume lock on every open. A previous clean use in this
    /// process says nothing about a different process that may since have crashed.
    pub(super) fn open(path: &Path, options: &StoreOptions) -> Result<Self> {
        Self::open_recovering(path, options)
    }

    pub(super) fn open_recovering(path: &Path, options: &StoreOptions) -> Result<Self> {
        Self::open_at(root(path, options)?)
    }

    /// `open_recovering` for a store folder already known, such as one found on a volume with no input path.
    pub(super) fn open_at(root: PathBuf) -> Result<Self> {
        platform::private_dir(&root)?;
        let lock = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(root.join("lock"))?;
        lock.lock_exclusive()?;
        let mut store = Self {
            root,
            _lock: lock,
            notices: Vec::new(),
        };
        store.notices = store.recover()?;
        Ok(store)
    }
    pub(super) fn record_path(&self, id: &Identity) -> PathBuf {
        self.root.join(format!("{}.json", id.0))
    }
    pub(super) fn write_record(&self, record: &Record) -> Result<()> {
        let mut temp = tempfile::NamedTempFile::new_in(&self.root)?;
        serde_json::to_writer(&mut temp, record)?;
        temp.flush()?;
        temp.as_file().sync_all()?;
        let target = self.record_path(&record.id);
        // Replacing a journal written moments ago can be refused while a scanner (Defender, the indexer) still holds
        // it: seen 2026-11-14 as "Access is denied" in a 250-file batch once commits stopped rereading every journal.
        // A short retry rides that out; any other error, or a refusal that outlasts the retries, is returned.
        let mut attempt = 0;
        loop {
            match temp.persist(&target) {
                Ok(_) => return Ok(()),
                Err(error) if attempt < PERSIST_RETRIES && is_transient_refusal(&error.error) => {
                    attempt += 1;
                    temp = error.file;
                    std::thread::sleep(PERSIST_RETRY_DELAY * attempt);
                }
                Err(error) => return Err(error.error.into()),
            }
        }
    }
    fn records(&self) -> Result<RecordScan> {
        let mut records = Vec::new();
        let mut notices = Vec::new();
        for entry in fs::read_dir(&self.root)? {
            let p = entry?.path();
            if p.extension().is_some_and(|x| x == "json") {
                let file = match File::open(&p) {
                    Ok(file) => file,
                    Err(error) => {
                        eprintln!("Opening {} needs attention: {error:#}", p.display());
                        notices.push(RecoveryNotice {
                            journal: p,
                            original: None,
                            status: RecoveryStatus::NeedsAttention,
                        });
                        continue;
                    }
                };
                // Buffered: serde_json reads an unbuffered File a byte per system call, which made every menu
                // that shows the undo totals wait about 200 ms for 42 records.
                let record = serde_json::from_reader::<_, Record>(std::io::BufReader::new(file))
                    .ok()
                    .filter(|record| {
                        record.well_formed()
                            && record
                                .undoing
                                .as_ref()
                                .is_none_or(|undo| valid_removed(&undo.removed))
                            && p == self.record_path(&record.id)
                    });
                let Some(record) = record else {
                    // Leave every backup untouched. A bad journal must not block
                    // recovery or pruning of unrelated, proven transactions.
                    let quarantine = p.with_extension(format!("quarantine-{}", Uuid::new_v4()));
                    if let Err(error) = fs::rename(&p, &quarantine) {
                        eprintln!("Quarantining {} needs attention: {error:#}", p.display());
                        notices.push(RecoveryNotice {
                            journal: p,
                            original: None,
                            status: RecoveryStatus::NeedsAttention,
                        });
                        continue;
                    }
                    notices.push(RecoveryNotice {
                        journal: quarantine,
                        original: None,
                        status: RecoveryStatus::QuarantinedJournal,
                    });
                    continue;
                };
                records.push((p, record));
            }
        }
        Ok(RecordScan { records, notices })
    }
    pub(super) fn recover(&self) -> Result<Vec<RecoveryNotice>> {
        let RecordScan {
            records,
            mut notices,
        } = self.records()?;
        for (p, record) in records {
            let journal = p.clone();
            let original_path = record.original_path.clone();
            if let Err(error) = self.recover_one(p, record, &mut notices) {
                eprintln!(
                    "Recovery of {} needs attention: {error:#}",
                    journal.display()
                );
                notices.push(RecoveryNotice {
                    journal,
                    original: Some(original_path),
                    status: RecoveryStatus::NeedsAttention,
                });
            }
        }
        Ok(notices)
    }
    fn recover_one(
        &self,
        p: PathBuf,
        mut record: Record,
        notices: &mut Vec<RecoveryNotice>,
    ) -> Result<()> {
        if record.added {
            return self.recover_added(p, record);
        }
        let backup = self.root.join(&record.backup);
        if let Some(undo) = &record.undoing {
            ensure!(valid_removed(&undo.removed), "invalid undo transaction");
            let removed = self.root.join(&undo.removed);
            if !backup.exists() {
                // Restoration completed before a crash during cleanup.
                ensure!(
                    path_identity(&undo.restored) == Some(record.original_id.clone()),
                    "interrupted undo needs manual recovery: {}",
                    p.display()
                );
                if removed.exists() {
                    ensure!(
                        path_identity(&removed) == Some(record.id.clone()),
                        "converted backup identity changed"
                    );
                    settle_parked(&removed, undo)?;
                }
                fs::remove_file(p)?;
            } else if removed.exists() {
                ensure!(
                    path_identity(&backup) == Some(record.original_id.clone()),
                    "undo backup identity changed"
                );
                ensure!(
                    path_identity(&removed) == Some(record.id.clone()),
                    "converted backup identity changed"
                );
                let file = protected(&backup)?;
                platform::apply_security(&file, &record.permissions)?;
                platform::rename(&file, &backup, &undo.restored)?;
                drop(file);
                settle_parked(&removed, undo)?;
                fs::remove_file(p)?;
            } else {
                ensure!(
                    path_identity(&undo.current) == Some(record.id.clone()),
                    "interrupted undo needs manual recovery: {}",
                    p.display()
                );
                record.undoing = None;
                self.write_record(&record)?;
            }
            return Ok(());
        }
        if record.installed {
            if !backup.exists() {
                fs::remove_file(p)?;
            }
            return Ok(());
        }
        if !backup.exists() {
            // A writer may still have the untouched original open. Defer
            // this journal without blocking unrelated work on the volume.
            let original = match protected(&record.original_path) {
                Ok(original) => original,
                Err(error) => {
                    eprintln!("Deferring recovery of {}: {error:#}", p.display());
                    notices.push(RecoveryNotice {
                        journal: p,
                        original: Some(record.original_path.clone()),
                        status: RecoveryStatus::NeedsAttention,
                    });
                    return Ok(());
                }
            };
            // Prepared journal, but the source was never moved.
            ensure!(
                identity(&original)? == record.original_id,
                "interrupted conversion needs manual recovery: {}",
                p.display()
            );
            // Also covers a failed ACL restore after rollback made the
            // original visible again; retry before retiring the journal.
            platform::apply_security(&original, &record.permissions)?;
            drop(original);
            remove_unpublished_temp(&record)?;
            fs::remove_file(p)?;
            return Ok(());
        }
        ensure!(
            path_identity(&backup) == Some(record.original_id.clone()),
            "undo backup identity changed"
        );
        if path_identity(&record.output_path) == Some(record.id.clone()) {
            record.installed = true;
            self.write_record(&record)?;
        } else if !record.original_path.exists()
            && path_identity(&record.temp_path) == Some(record.id.clone())
        {
            let file = protected(&backup)?;
            platform::apply_security(&file, &record.permissions)?;
            platform::rename(&file, &backup, &record.original_path)?;
            drop(file);
            remove_unpublished_temp(&record)?;
            fs::remove_file(p)?;
        } else {
            notices.push(RecoveryNotice {
                journal: p,
                original: Some(record.original_path.clone()),
                status: if record.original_path.exists() || record.temp_path.exists() {
                    RecoveryStatus::NeedsAttention
                } else {
                    RecoveryStatus::PendingRenamedOutput
                },
            });
        }
        Ok(())
    }
    /// An added file has no backup, so recovery only finishes a publish or a delete.
    fn recover_added(&self, p: PathBuf, mut record: Record) -> Result<()> {
        if let Some(undo) = &record.undoing {
            ensure!(valid_removed(&undo.removed), "invalid undo transaction");
            let removed = self.root.join(&undo.removed);
            if removed.exists() {
                ensure!(
                    path_identity(&removed) == Some(record.id.clone()),
                    "converted backup identity changed"
                );
                fs::remove_file(removed)?;
                fs::remove_file(p)?;
            } else if path_identity(&undo.current) == Some(record.id.clone()) {
                // Undo stopped before parking the file; it is still undoable.
                record.undoing = None;
                self.write_record(&record)?;
            } else {
                // Parked and deleted; only the journal was left.
                fs::remove_file(p)?;
            }
            return Ok(());
        }
        if record.installed {
            return Ok(());
        }
        if path_identity(&record.output_path) == Some(record.id.clone()) {
            record.installed = true;
            self.write_record(&record)?;
        } else {
            // Prepared but never published: drop the journal and Flip's own temp file.
            remove_unpublished_temp(&record)?;
            fs::remove_file(p)?;
        }
        Ok(())
    }
    /// The records that are done: installed, with no undo under way. Everything else is a transaction in flight
    /// (or one recovery has yet to resolve), which prune, expiry, and clear never touch.
    pub(super) fn completed(&self) -> Result<Vec<(PathBuf, Record)>> {
        let mut records = self.records()?.records;
        records.retain(|(_, r)| r.installed && r.undoing.is_none());
        records.sort_by_key(|(_, r)| r.created);
        Ok(records)
    }
    /// Removes a completed record's kept original and its journal. A backup already gone is no error: the journal
    /// is all that is left to remove.
    fn remove(path: &Path, record: &Record, root: &Path) -> Result<()> {
        if !record.added {
            match fs::remove_file(root.join(&record.backup)) {
                Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
                    return Err(error.into());
                }
                _ => {}
            }
        }
        fs::remove_file(path)?;
        Ok(())
    }
    /// Drops the completed records past their retention at `now` (nanoseconds since the Unix epoch). One that can't
    /// be removed now (a scanner holding its backup) stays for the next pass and the rest still go, as in `prune`,
    /// so it can't make the whole history unreadable.
    pub(super) fn expire(&self, now: u128) -> Result<()> {
        for (path, r) in self.completed()? {
            if expired(r.created, r.retention, now) {
                let _ = Self::remove(&path, &r, &self.root);
            }
        }
        Ok(())
    }
    pub(super) fn prune(&self, cap: u64, now: u128) -> Result<()> {
        let mut records = self.completed()?;
        records.retain(|(path, r)| {
            if !expired(r.created, r.retention, now) {
                return true;
            }
            // Failing to remove one expired record leaves it for the next pruning; the rest still go.
            let _ = Self::remove(path, r, &self.root);
            false
        });
        let candidates: Vec<_> = records.iter().map(|(_, r)| (r.created, r.bytes)).collect();
        for index in prune_indices(&candidates, cap, MAX_RECORDS) {
            let (path, r) = &records[index];
            Self::remove(path, r, &self.root)?;
        }
        Ok(())
    }
    pub(super) fn totals(&self) -> Result<Totals> {
        let records = self.completed()?;
        Ok(Totals {
            files: records.len(),
            bytes: records.iter().map(|(_, r)| r.bytes).sum(),
        })
    }
    /// Removes every completed record, one failure not stopping the rest; the first failure is returned after.
    pub(super) fn clear(&self) -> Result<usize> {
        let mut removed = 0;
        let mut first_error = None;
        for (path, r) in self.completed()? {
            match Self::remove(&path, &r, &self.root) {
                Ok(()) => removed += 1,
                Err(error) => {
                    first_error.get_or_insert(error);
                }
            }
        }
        first_error.map_or(Ok(removed), Err)
    }
}

/// The journal proves ownership by file identity, rather than by the temporary name alone.
fn remove_unpublished_temp(record: &Record) -> Result<()> {
    let file = match protected(&record.temp_path) {
        Ok(file) => file,
        Err(error)
            if error
                .downcast_ref::<std::io::Error>()
                .is_some_and(|e| e.kind() == std::io::ErrorKind::NotFound) =>
        {
            return Ok(());
        }
        Err(error) => return Err(error),
    };
    if identity(&file)? == record.id && platform::created(&file)? == record.new_created {
        check_source(&record.temp_path, &file)?;
        platform::delete_owned(&file, &record.temp_path)?;
    }
    Ok(())
}
