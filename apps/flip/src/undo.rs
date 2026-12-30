//! Same-volume rename transactions. Each durable journal is named by the new
//! file's volume serial and 128-bit Windows file ID, so lookup is constant-time.
use anyhow::{Context, Result, ensure};
use fs2::FileExt;
use serde::{Deserialize, Serialize};
use std::{
    fs::{self, File, OpenOptions},
    io::Write,
    path::{Path, PathBuf},
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use uuid::Uuid;

use crate::plan::{MAX_NAME_NUMBER, numbered_name};

// Flip's design.md undo-store policy: 5 GB, in decimal bytes.
pub const DEFAULT_CAP: u64 = 5_000_000_000;
/// Most completed undo records kept per volume, oldest dropped first. A chosen limit (FLIP-34): the byte cap
/// alone lets thousands of tiny conversions pile up journals that every scan reads under the store lock.
/// Undo is per file, so this is how many recently converted files stay undoable. 2,000 keeps a 500-file batch
/// from losing undo for its own first files, and the 5 GB byte cap (`DEFAULT_CAP`) still bounds the disk.
pub const MAX_RECORDS: usize = 2_000;
const SECONDS_PER_DAY: u64 = 24 * 60 * 60;
/// How long a record's original stays undoable: 30 days (decided 2026-11-16).
pub const NORMAL_RETENTION: Duration = Duration::from_secs(30 * SECONDS_PER_DAY);
/// How long the original of a saved Black out stays: one day (decided 2026-11-16). It holds the
/// unredacted content, so it goes much sooner than the rest.
pub const REDACTION_RETENTION: Duration = Duration::from_secs(SECONDS_PER_DAY);
/// Why a record's original is kept, which sets how long (`NORMAL_RETENTION`, `REDACTION_RETENTION`). Journals
/// written before this existed have no field and read as `Normal`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Retention {
    #[default]
    Normal,
    /// The save was a Black out, so the kept original is the unredacted file.
    Redaction,
}
impl Retention {
    pub const fn max_age(self) -> Duration {
        match self {
            Self::Normal => NORMAL_RETENTION,
            Self::Redaction => REDACTION_RETENTION,
        }
    }
}
/// Whether a record made at `created` (nanoseconds since the Unix epoch, as `Record::created`) is past its
/// retention at `now` (the same unit). A clock that went backwards never expires anything.
fn expired(created: u128, retention: Retention, now: u128) -> bool {
    now.saturating_sub(created) >= retention.max_age().as_nanos()
}
fn now_nanos() -> Result<u128> {
    Ok(SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos())
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Identity(pub String);
#[derive(Debug, Clone, Serialize, Deserialize)]
struct Record {
    version: u32,
    id: Identity,
    original_id: Identity,
    original_path: PathBuf,
    output_path: PathBuf,
    original_extension: Option<std::ffi::OsString>,
    backup: String,
    bytes: u64,
    created: u128,
    installed: bool,
    undoing: Option<Undoing>,
    permissions: Vec<u8>,
    temp_path: PathBuf,
    new_created: u64,
    /// The published file's last write (nanoseconds since the Unix epoch) and its size, so Undo can tell an edited
    /// file. Absent in journals written before this existed.
    #[serde(default)]
    written: Option<Written>,
    /// A "More formats" output saved beside an untouched original. It has no
    /// backup (`backup` is empty) and undo deletes the file.
    #[serde(default)]
    added: bool,
    /// How long the original is kept. Absent in journals written before expiry existed: `Normal`.
    #[serde(default)]
    retention: Retention,
}
impl Record {
    fn well_formed(&self) -> bool {
        self.version == 1
            && if self.added {
                self.backup.is_empty()
            } else {
                valid_backup(&self.backup)
            }
    }
}
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
struct Written {
    at: u128,
    bytes: u64,
}
impl Written {
    fn of(file: &File) -> Result<Written> {
        let metadata = file.metadata()?;
        // A time before 1970 counts as 1970.
        let at = metadata
            .modified()?
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        Ok(Written {
            at,
            bytes: metadata.len(),
        })
    }
}
#[derive(Debug, Clone, Serialize, Deserialize)]
struct Undoing {
    current: PathBuf,
    restored: PathBuf,
    removed: String,
    /// The converted file was changed after Flip saved it, so it goes back beside the original instead of being
    /// deleted. Recovery reads it too. Absent in journals written before this existed: not edited.
    #[serde(default)]
    edited: bool,
}
/// The error of an Undo that would delete an added file changed since; the card turns it into its own words.
pub const ADDED_FILE_EDITED: &str = "the file was edited since Flip made it";
/// How far apart two last-write times may be and still be the same write. Windows may record a write a moment after
/// its handle closed, and FAT keeps times to two seconds.
const EDIT_SLACK: Duration = Duration::from_secs(2);
/// Whether the converted file was written since `record` was made: a later write, or an older file copied over it,
/// which keeps its own older time. (A program that saves by replacing the file leaves a new file with no record, so
/// there is no Undo to lose it to.)
fn edited_since(converted: &File, record: &Record) -> Result<bool> {
    let now = Written::of(converted)?;
    let slack = EDIT_SLACK.as_nanos();
    Ok(match record.written {
        Some(then) => now.bytes != then.bytes || now.at.abs_diff(then.at) > slack,
        // Flip finishes writing a file before it makes the record.
        None => now.at > record.created + slack,
    })
}
/// Finishes with the converted file an undo parked at `removed`: an edited one goes back to its folder, under its
/// own name or the next free one, and its new path is returned; any other is deleted.
fn settle_parked(removed: &Path, undo: &Undoing) -> Result<Option<PathBuf>> {
    if !undo.edited {
        fs::remove_file(removed)?;
        return Ok(None);
    }
    let file = protected(removed)?;
    for number in 1..=MAX_NAME_NUMBER {
        let kept = numbered_name(&undo.current, number);
        if !name_taken(&kept) {
            platform::rename(&file, removed, &kept)?;
            return Ok(Some(kept));
        }
    }
    anyhow::bail!("no free name for the edited {}", undo.current.display())
}
#[derive(Debug, Clone)]
pub struct StoreOptions {
    pub root: Option<PathBuf>,
    pub cap: u64,
    /// The retention class of records committed with these options. A caller saving a Black out sets
    /// `Retention::Redaction` on a copy of its options.
    pub retention: Retention,
}
impl Default for StoreOptions {
    fn default() -> Self {
        Self {
            root: None,
            cap: DEFAULT_CAP,
            retention: Retention::Normal,
        }
    }
}
/// Recovery never guesses where a published output was moved.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RecoveryStatus {
    PendingRenamedOutput,
    NeedsAttention,
    QuarantinedJournal,
}
#[derive(Debug, Clone, Serialize)]
pub struct RecoveryNotice {
    pub journal: PathBuf,
    pub original: Option<PathBuf>,
    pub status: RecoveryStatus,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CommitWarningKind {
    JournalFinalization,
    Pruning,
}

#[derive(Debug, Clone, Serialize)]
#[serde(transparent)]
pub struct CommitWarning {
    #[serde(skip)]
    pub kind: CommitWarningKind,
    pub message: String,
}

impl CommitWarning {
    /// Pruning ran after the conversion was saved and failed.
    pub fn pruning(error: &anyhow::Error) -> Self {
        Self {
            kind: CommitWarningKind::Pruning,
            message: format!("converted successfully, but undo pruning failed: {error:#}"),
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct CommitResult {
    pub output: PathBuf,
    pub undo_id: Identity,
    pub warnings: Vec<CommitWarning>,
}

#[derive(Debug, Clone, Serialize)]
pub struct UndoResult {
    /// The original's path. For an added file (`removed`), the untouched input.
    pub restored: PathBuf,
    /// Undo deleted an added "More formats" file; the original was never replaced.
    pub removed: bool,
    /// Where the converted file is now, when it was edited since and so was kept.
    pub kept: Option<PathBuf>,
    pub warnings: Vec<String>,
}

#[cfg(windows)]
mod platform;
#[cfg(not(windows))]
#[path = "undo/portable.rs"]
mod platform;
mod store;
use store::Store;
#[cfg(feature = "engine")]
pub(crate) mod encoding;

pub use platform::identity;
pub use platform::protected;
#[derive(Debug, PartialEq, Eq)]
pub struct SourceStamp {
    id: Identity,
    size: u64,
    modified: SystemTime,
    changed: i64,
}
pub fn stamp(file: &File) -> Result<SourceStamp> {
    let m = file.metadata()?;
    Ok(SourceStamp {
        id: identity(file)?,
        size: m.len(),
        modified: m.modified()?,
        changed: platform::changed(file)?,
    })
}
/// `stamp` of the file at `path` now: taken when an edit starts, so `Engine::replace_with_since` can tell
/// whether the file changed or was replaced before the edit is saved.
pub fn stamp_path(path: &Path) -> Result<SourceStamp> {
    stamp(&File::open(path)?)
}
/// The file changed, was replaced, or went away since an edit's stamp was taken (`Engine::replace_with_since`),
/// so the edit wasn't saved over it.
#[derive(Debug)]
pub struct SourceChanged;
impl std::fmt::Display for SourceChanged {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the file changed while it was being edited")
    }
}
impl std::error::Error for SourceChanged {}
pub fn read_guard(path: &Path) -> Result<File> {
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        options.share_mode(1);
    }
    Ok(options.open(path)?)
}
pub fn check_source(path: &Path, file: &File) -> Result<()> {
    ensure!(file.metadata()?.is_file(), "input must be a regular file");
    platform::check_regular(path, file)
}
fn root(path: &Path, options: &StoreOptions) -> Result<PathBuf> {
    let volume = platform::volume(path)?;
    if let Some(root) = &options.root {
        let parent = root.parent().context("undo root needs a parent")?;
        ensure!(
            platform::volume(parent)? == volume,
            "undo store must be on the input volume"
        );
        return Ok(root.clone());
    }
    Ok(volume.join(format!(".flip-undo-{}", platform::sid()?)))
}
fn valid_backup(name: &str) -> bool {
    name.ends_with(".original") && name.len() == 45 && Uuid::parse_str(&name[..36]).is_ok()
}
fn valid_removed(name: &str) -> bool {
    name.ends_with(".converted") && name.len() == 46 && Uuid::parse_str(&name[..36]).is_ok()
}
fn path_identity(path: &Path) -> Option<Identity> {
    identity(&File::open(path).ok()?).ok()
}
/// Indices to drop, oldest first, until the records fit both `cap` bytes and `max_records`.
/// The newest record always stays.
pub fn prune_indices(records: &[(u128, u64)], cap: u64, max_records: usize) -> Vec<usize> {
    let mut order: Vec<_> = (0..records.len()).collect();
    order.sort_by_key(|i| records[*i].0);
    let mut total: u128 = records.iter().map(|x| x.1 as u128).sum();
    let mut result = Vec::new();
    for index in order.iter().take(order.len().saturating_sub(1)) {
        let kept = records.len() - result.len();
        if total <= cap as u128 && kept <= max_records {
            break;
        }
        total -= records[*index].1 as u128;
        result.push(*index);
    }
    result
}
// Process-exit fault injection is test-only: no environment switch ships in Flip.
#[cfg(test)]
fn crash_cutpoint(name: &str) {
    const CRASH_EXIT_CODE: i32 = 71;
    if std::env::var("FLIP_TEST_CUTPOINT").as_deref() == Ok(name) {
        std::process::exit(CRASH_EXIT_CODE);
    }
}

/// Restore the visible source before propagating an ACL error. The Prepared
/// journal remains until permissions are restored, so reopening can retry them.
fn rollback_source(
    original: &File,
    saved: &Path,
    store: &Store,
    record: &Record,
    restore_permissions: impl FnOnce(&File, &[u8]) -> Result<()>,
) -> Result<()> {
    let permissions = restore_permissions(original, &record.permissions);
    platform::rename(original, saved, &record.original_path)
        .with_context(|| format!("rollback failed; original is safe at {}", saved.display()))?;
    permissions.context("original restored; restoring its permissions needs recovery")?;
    fs::remove_file(store.record_path(&record.id))?;
    Ok(())
}

/// Publishes `temp` over `input` (or as `output`) with the original kept in the store. `cancel` is asked twice,
/// and an error from it stops the commit with `input` untouched: once the volume's store lock is taken (another
/// Flip process can hold it for a while, and a Cancel pressed meanwhile must still count), and just before the
/// first rename that moves the original. Past that rename the transaction finishes or rolls back as a whole. The
/// engine passes its `batch::Cancellation::check`; a caller with no Cancel passes `&|| Ok(())`.
pub fn commit(
    input: &Path,
    output: &Path,
    mut temp: tempfile::TempPath,
    current: File,
    options: &StoreOptions,
    cancel: &dyn Fn() -> Result<()>,
) -> Result<CommitResult> {
    let store = Store::open(input, options)?;
    cancel()?;
    check_source(input, &current)?;
    let expected = identity(&current)?;
    ensure!(
        path_identity(input) == Some(expected.clone()),
        "source path changed while converting"
    );
    let converted = protected(&temp)?;
    let new_id = identity(&converted)?;
    let permissions = platform::security(&current)?;
    platform::apply_security(&converted, &permissions)?;
    let backup = format!("{}.original", Uuid::new_v4());
    let mut record = Record {
        version: 1,
        id: new_id.clone(),
        original_id: expected,
        original_path: input.into(),
        output_path: output.into(),
        original_extension: input.extension().map(Into::into),
        backup: backup.clone(),
        bytes: current.metadata()?.len(),
        created: now_nanos()?,
        installed: false,
        undoing: None,
        permissions,
        temp_path: temp.to_path_buf(),
        new_created: platform::created(&converted)?,
        written: Some(Written::of(&converted)?),
        added: false,
        retention: options.retention,
    };
    ensure!(
        !store.record_path(&new_id).exists(),
        "file identity already has an undo journal"
    );
    store.write_record(&record)?;
    #[cfg(test)]
    crash_cutpoint("commit.prepared");
    if let Err(error) = cancel() {
        // The temporary output goes through the handle that proved its identity, and the Prepared journal only
        // after that worked: if the delete fails, the journal stays so the next open's recovery retries it.
        platform::delete_owned(&converted, &temp)
            .context("removing the canceled output; recovery will retry")?;
        drop(converted);
        temp.disable_cleanup(true);
        fs::remove_file(store.record_path(&new_id))?;
        return Err(error);
    }
    let saved = store.root.join(backup);
    if let Err(error) = platform::rename(&current, input, &saved) {
        fs::remove_file(store.record_path(&new_id))?;
        return Err(error);
    }
    #[cfg(test)]
    crash_cutpoint("commit.backed_up");
    if let Err(error) = platform::make_private(&current) {
        rollback_source(&current, &saved, &store, &record, platform::apply_security)?;
        return Err(error);
    }
    #[cfg(test)]
    crash_cutpoint("commit.private");
    // A recompression replaces the input, whose name is free now that the input sits in the store.
    let naming = if input == output {
        Naming::Exact
    } else {
        Naming::NumberIfTaken
    };
    // Past the original's rename, nothing stops the transaction: it publishes or rolls back whole.
    if let Err(error) = publish(&store, &mut record, &converted, &temp, naming, &|| Ok(())) {
        rollback_source(&current, &saved, &store, &record, platform::apply_security)
            .with_context(|| format!("output publish failed: {error:#}"))?;
        return Err(error);
    }
    #[cfg(test)]
    crash_cutpoint("commit.published");
    temp.disable_cleanup(true);
    drop(current);
    drop(converted);
    // The path no longer exists; dropping TempPath now only attempts cleanup.
    drop(temp);
    Ok(finalize_commit(&store, record))
}

/// Saves a "More formats" output beside `input` without touching the input.
/// The journal is written before publishing, like `commit`, so a crash between
/// the two steps is recoverable.
pub fn commit_added(
    input: &Path,
    output: &Path,
    temp: tempfile::TempPath,
    options: &StoreOptions,
) -> Result<CommitResult> {
    commit_added_cancellable(input, output, temp, options, &|| Ok(()))
}

/// `commit_added` that asks `cancel` once the store lock is taken, as `commit` does; an error there leaves no new
/// file. Publishing never touches the input, so there is no later point to stop at.
pub fn commit_added_cancellable(
    input: &Path,
    output: &Path,
    mut temp: tempfile::TempPath,
    options: &StoreOptions,
    cancel: &dyn Fn() -> Result<()>,
) -> Result<CommitResult> {
    let store = Store::open(input, options)?;
    cancel()?;
    let converted = protected(&temp)?;
    let new_id = identity(&converted)?;
    let mut record = Record {
        version: 1,
        id: new_id.clone(),
        original_id: identity(&File::open(input)?)?,
        original_path: input.into(),
        output_path: output.into(),
        original_extension: input.extension().map(Into::into),
        backup: String::new(),
        bytes: 0,
        created: now_nanos()?,
        installed: false,
        undoing: None,
        permissions: Vec::new(),
        temp_path: temp.to_path_buf(),
        new_created: platform::created(&converted)?,
        written: Some(Written::of(&converted)?),
        added: true,
        retention: options.retention,
    };
    ensure!(
        !store.record_path(&new_id).exists(),
        "file identity already has an undo journal"
    );
    store.write_record(&record)?;
    #[cfg(test)]
    crash_cutpoint("commit_added.prepared");
    // `cancel` is asked again right before each rename `publish` tries, since journal writes and numbered names
    // take time.
    if let Err(error) = publish(
        &store,
        &mut record,
        &converted,
        &temp,
        Naming::NumberIfTaken,
        cancel,
    ) {
        // As in `commit`: the unpublished output goes through its protected handle, and the journal only once
        // that worked, so a failed delete leaves the journal for recovery to retry.
        platform::delete_owned(&converted, &temp).with_context(|| {
            format!("{error:#}; removing the unpublished output failed, recovery will retry")
        })?;
        drop(converted);
        temp.disable_cleanup(true);
        fs::remove_file(store.record_path(&new_id))?;
        return Err(error);
    }
    #[cfg(test)]
    crash_cutpoint("commit_added.published");
    temp.disable_cleanup(true);
    drop(converted);
    drop(temp);
    Ok(finalize_commit(&store, record))
}

/// Whether a published output may take another name when its own is taken.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Naming {
    /// Only `record.output_path`; a taken name is an error (a recompression's own name).
    Exact,
    /// The first free `numbered_name` from `record.output_path` on.
    NumberIfTaken,
}

fn name_taken(path: &Path) -> bool {
    // symlink_metadata also sees a dangling link, which would still block the rename.
    fs::symlink_metadata(path).is_ok()
}

/// Renames the converted file to `record.output_path`, or with `Naming::NumberIfTaken` to the first free
/// numbered name after it, and leaves the name it took in `record.output_path`.
///
/// Race-safe: the rename never replaces (`platform::rename` leaves `ReplaceIfExists` false), and the
/// caller holds the volume's store lock, so batch workers publish one at a time. A name that appears
/// between the check and the rename makes the rename fail; the loop then sees it taken and moves on to
/// the next number. The journal is rewritten with each new name before it is tried, so recovery after a
/// crash looks for the file where it would have been published. `before_rename` runs right before each rename;
/// an error from it stops without publishing.
fn publish(
    store: &Store,
    record: &mut Record,
    file: &File,
    temp: &Path,
    naming: Naming,
    before_rename: &dyn Fn() -> Result<()>,
) -> Result<()> {
    let preferred = record.output_path.clone();
    let mut number = 1;
    loop {
        if naming == Naming::NumberIfTaken {
            let tried = number;
            while name_taken(&record.output_path) {
                number += 1;
                ensure!(
                    number <= MAX_NAME_NUMBER,
                    "no free name for {} up to ({MAX_NAME_NUMBER})",
                    preferred.display()
                );
                record.output_path = numbered_name(&preferred, number);
            }
            if number != tried {
                store.write_record(record)?;
            }
        }
        before_rename()?;
        match platform::rename(file, temp, &record.output_path) {
            Ok(()) => {
                // NTFS "tunneling" gives a file renamed into a name vacated in the last 15 seconds the old file's
                // creation time, which every in-place replacement (Rotate, Smaller, a recompress) does; a desktop PC's C:
                // tunnels, a laptop's doesn't. The record must hold the time the published file really has, or
                // `can_undo` and `undo` take it for a reused identity and refuse. The file is published by now, so a
                // failed read keeps the earlier time rather than undoing the publish.
                if let Ok(created) = platform::created(file) {
                    record.new_created = created;
                }
                return Ok(());
            }
            // Lost a race for the name: loop on to the next free one.
            Err(_) if naming == Naming::NumberIfTaken && name_taken(&record.output_path) => {}
            Err(error) => return Err(error),
        }
    }
}

/// Drops the completed records past their retention (`Retention`), then the oldest past the byte and record
/// caps, in the store of `path`'s volume. Callers run it once after a batch (or a single conversion), not after
/// every commit: it reads every record. Past the caps the newest record and any unresolved transaction always
/// stay.
pub fn prune(path: &Path, options: &StoreOptions) -> Result<()> {
    let store = Store::open(path, options)?;
    store.prune(options.cap, now_nanos()?)?;
    Ok(())
}

/// What the undo stores hold: completed records, and the bytes of the originals they keep.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Totals {
    pub files: usize,
    pub bytes: u64,
}

/// Decimal megabytes, like the store's 5 GB cap.
const BYTES_PER_MB: f64 = 1_000_000.0;

/// The question before Clear. It and the two below, like `Totals::line`, are shared by Flip's About card and the
/// hosts' menus (`preview_card::undo_history`), so they read the same in every app.
pub const CLEAR_QUESTION: &str =
    "Clear the undo history? Edits and conversions can't be undone after this.";
/// What every app shows when clearing fails; the log keeps the error itself (cohesion rule 10: no raw errors).
pub const CLEAR_FAILED: &str = "Couldn't clear the undo history";
/// The About line when the stores can't be read.
pub const UNREADABLE_LINE: &str = "Undo history: unavailable";

impl Totals {
    /// Whether Clear has anything to clear, so a menu or the About card can gray it otherwise.
    pub fn clearable(&self) -> bool {
        self.files > 0
    }

    /// The suite's About line: "Undo history: 12 files, 3.4 MB", in Flip's About card and in Peep's, Scout's, and
    /// Stash's (`preview_card::undo_history`).
    pub fn line(&self) -> String {
        let files = if self.files == 1 { "file" } else { "files" };
        let mb = self.bytes as f64 / BYTES_PER_MB;
        format!("Undo history: {} {files}, {mb:.1} MB", self.files)
    }
}

/// The totals of every volume's store that exists (`options.root`, when set, is the only store). Records past
/// their retention are dropped first, so what it reports is what Undo can still restore.
pub fn totals(options: &StoreOptions) -> Result<Totals> {
    totals_at(options, now_nanos()?)
}

/// Drops the records past their retention in every volume's store, so a Black out's unredacted original goes after
/// its day even when no conversion or menu opens the store (`preview_card::undo_history::keep_expiring`).
pub fn expire_all(options: &StoreOptions) -> Result<()> {
    expire_all_at(options, now_nanos()?)
}

fn expire_all_at(options: &StoreOptions, now: u128) -> Result<()> {
    for root in store_roots(options)? {
        Store::open_at(root)?.expire(now)?;
    }
    Ok(())
}

fn totals_at(options: &StoreOptions, now: u128) -> Result<Totals> {
    let mut total = Totals::default();
    for root in store_roots(options)? {
        let store = Store::open_at(root)?;
        store.expire(now)?;
        let found = store.totals()?;
        total.files += found.files;
        total.bytes += found.bytes;
    }
    Ok(total)
}

/// Deletes every completed record and its kept original from every volume's store (`totals` says which), and
/// returns how many records went. It takes each store's lock like pruning does and leaves unresolved
/// transactions alone, so a conversion running in another process finishes and stays undoable.
pub fn clear_all(options: &StoreOptions) -> Result<usize> {
    let mut removed = 0;
    for root in store_roots(options)? {
        removed += Store::open_at(root)?.clear()?;
    }
    Ok(removed)
}

/// The stores that exist now: the one at `options.root`, or each volume's `.flip-undo-<sid>` folder.
fn store_roots(options: &StoreOptions) -> Result<Vec<PathBuf>> {
    if let Some(root) = &options.root {
        return Ok(root.is_dir().then(|| root.clone()).into_iter().collect());
    }
    let name = format!(".flip-undo-{}", platform::sid()?);
    Ok(platform::volumes()
        .into_iter()
        .map(|volume| volume.join(&name))
        .filter(|root| root.is_dir())
        .collect())
}

/// The undo store directory for `path`'s volume, to group a batch's files by store before pruning.
pub fn store_root(path: &Path, options: &StoreOptions) -> Result<PathBuf> {
    root(path, options)
}

/// Marks the journal installed. The output is already published, so a failure
/// here becomes a warning instead of an error. Pruning is the caller's, once per batch.
fn finalize_commit(store: &Store, mut record: Record) -> CommitResult {
    let output = record.output_path.clone();
    let new_id = record.id.clone();
    let mut warnings = Vec::new();
    record.installed = true;
    if let Err(e) = store.write_record(&record) {
        warnings.push(CommitWarning {
            kind: CommitWarningKind::JournalFinalization,
            message: format!("conversion saved; journal finalization needs recovery: {e:#}"),
        });
        return CommitResult {
            output,
            undo_id: new_id,
            warnings,
        };
    }
    #[cfg(test)]
    crash_cutpoint("commit.committed");
    CommitResult {
        output,
        undo_id: new_id,
        warnings,
    }
}
// Check the selected leaf before canonicalize can hide a reparse point. Retaining
// this handle also lets undo compare the selection with its protected handle.
fn checked_selection(path: &Path) -> Result<File> {
    let file = File::open(path)?;
    check_source(path, &file)?;
    Ok(file)
}
/// Recover proven interrupted transactions and report journals left unresolved.
/// A pending renamed output remains undoable by selecting its current path.
pub fn recovery_status(path: &Path, options: &StoreOptions) -> Result<Vec<RecoveryNotice>> {
    let store = Store::open_recovering(path, options)?;
    let notices = store.notices.clone();
    Ok(notices)
}

pub fn can_undo(path: &Path, options: &StoreOptions) -> Result<bool> {
    let file = checked_selection(path)?;
    let path = fs::canonicalize(path)?;
    let id = identity(&file)?;
    let r = root(&path, options)?;
    let record_path = r.join(format!("{}.json", id.0));
    if !record_path.is_file() {
        return Ok(false);
    }
    let record: Record =
        serde_json::from_reader(std::io::BufReader::new(File::open(record_path)?))?;
    ensure!(
        record.well_formed() && record.id == id,
        "invalid undo journal"
    );
    Ok(record.undoing.is_none()
        && platform::created(&file)? == record.new_created
        && (record.added || r.join(record.backup).is_file()))
}
pub fn undo(path: &Path, options: &StoreOptions) -> Result<PathBuf> {
    Ok(undo_report(path, options)?.restored)
}

pub fn undo_report(path: &Path, options: &StoreOptions) -> Result<UndoResult> {
    undo_with_restore(
        path,
        options,
        |original, permissions, backup, restored| {
            platform::apply_security(original, permissions)
                .context("restoring original permissions")?;
            #[cfg(test)]
            crash_cutpoint("undo.permissions");
            platform::rename(original, backup, restored)
        },
        platform::make_private,
        cleanup_undo,
    )
}

fn cleanup_undo(removed: &Path, journal: &Path) -> Result<()> {
    fs::remove_file(removed).context("removing converted backup")?;
    #[cfg(test)]
    crash_cutpoint("undo.cleaned");
    // Keep the durable Undoing record until the converted backup is gone.
    fs::remove_file(journal).context("removing completed undo journal")?;
    Ok(())
}

/// Deletes an added file through the same park-then-delete steps as a normal
/// undo, so a crash in between is finished by recovery.
fn undo_added(
    store: &Store,
    converted: File,
    mut record: Record,
    record_path: &Path,
    cleanup: impl FnOnce(&Path, &Path) -> Result<()>,
) -> Result<UndoResult> {
    // Undo would only delete this file: nothing is restored in exchange, so an edited one stays.
    ensure!(!edited_since(&converted, &record)?, ADDED_FILE_EDITED);
    let path = record.output_path.clone();
    let removed_name = format!("{}.converted", Uuid::new_v4());
    let removed = store.root.join(&removed_name);
    record.undoing = Some(Undoing {
        current: path.clone(),
        restored: record.original_path.clone(),
        removed: removed_name,
        edited: false,
    });
    store.write_record(&record)?;
    #[cfg(test)]
    crash_cutpoint("undo.prepared");
    if let Err(error) = platform::rename(&converted, &path, &removed) {
        record.undoing = None;
        store.write_record(&record)?;
        return Err(error);
    }
    #[cfg(test)]
    crash_cutpoint("undo.parked");
    drop(converted);
    let warnings = match cleanup(&removed, record_path) {
        Ok(()) => Vec::new(),
        Err(error) => vec![format!("Removed; cleanup pending: {error:#}")],
    };
    Ok(UndoResult {
        restored: record.original_path,
        removed: true,
        kept: None,
        warnings,
    })
}

fn undo_with_restore(
    path: &Path,
    options: &StoreOptions,
    restore: impl FnOnce(&File, &[u8], &Path, &Path) -> Result<()>,
    make_private: impl FnOnce(&File) -> Result<()>,
    cleanup: impl FnOnce(&Path, &Path) -> Result<()>,
) -> Result<UndoResult> {
    let selected = checked_selection(path)?;
    let selected_id = identity(&selected)?;
    let path = fs::canonicalize(path)?;
    let store = Store::open(&path, options).context("opening undo store")?;
    let converted = protected(&path).context("protecting converted file")?;
    check_source(&path, &converted)?;
    let id = identity(&converted)?;
    ensure!(id == selected_id, "selected file changed before undo");
    let record_path = store.record_path(&id);
    let mut record: Record = serde_json::from_reader(std::io::BufReader::new(
        File::open(&record_path).context("no undo for this file")?,
    ))?;
    ensure!(
        record.well_formed() && record.id == id,
        "invalid undo journal"
    );
    ensure!(
        platform::created(&converted)? == record.new_created,
        "converted file identity was reused"
    );
    if record.added {
        return undo_added(&store, converted, record, &record_path, cleanup);
    }
    let restored = if let Some(ext) = &record.original_extension {
        path.with_extension(ext)
    } else {
        path.with_extension("")
    };
    ensure!(
        restored == path || !restored.exists(),
        "restore destination already exists: {}",
        restored.display()
    );
    let backup = store.root.join(&record.backup);
    let original = protected(&backup).context("protecting undo backup")?;
    ensure!(
        identity(&original)? == record.original_id,
        "undo backup identity changed"
    );
    let removed_name = format!("{}.converted", Uuid::new_v4());
    let removed = store.root.join(&removed_name);
    let undoing = Undoing {
        current: path.clone(),
        restored: restored.clone(),
        removed: removed_name,
        edited: edited_since(&converted, &record)?,
    };
    record.undoing = Some(undoing.clone());
    store.write_record(&record)?;
    #[cfg(test)]
    crash_cutpoint("undo.prepared");
    if let Err(error) = platform::rename(&converted, &path, &removed) {
        record.undoing = None;
        store.write_record(&record)?;
        return Err(error);
    }
    #[cfg(test)]
    crash_cutpoint("undo.parked");
    if let Err(error) = restore(&original, &record.permissions, &backup, &restored) {
        // Re-privatizing the backup must never prevent restoring the visible file.
        let _ = make_private(&original);
        platform::rename(&converted, &removed, &path)
            .context("undo rollback failed; converted file remains in undo store")?;
        record.undoing = None;
        store.write_record(&record)?;
        return Err(error);
    }
    #[cfg(test)]
    crash_cutpoint("undo.restored");
    drop(original);
    drop(converted);
    // At this point the original is restored. Failed cleanup must not turn it
    // back into a failed conversion or delete the restored source.
    let mut kept = None;
    let cleaned = if undoing.edited {
        settle_parked(&removed, &undoing).and_then(|path| {
            kept = path;
            fs::remove_file(&record_path).context("removing completed undo journal")
        })
    } else {
        cleanup(&removed, &record_path)
    };
    let warnings = match cleaned {
        Ok(()) => Vec::new(),
        Err(error) => vec![format!("Restored; cleanup pending: {error:#}")],
    };
    Ok(UndoResult {
        restored,
        removed: false,
        kept,
        warnings,
    })
}
#[cfg(test)]
mod tests;
