//! Loading a `Live` store from its saved index and the checkpoint that saves it (`persist.rs` has the file format
//! and checks).
//!
//! A checkpoint is a save and a merge in one (`docs/performance.md`, The proposed layout): the follower writes
//! the store, merged, to the next generation's file, maps that file and runs every load check on it, and swaps the
//! loaded store in, so the base is the mapped file from then on (private memory falls by the mapped part). The
//! follower is the store's only writer and does all of this on its own thread between journal reads: it writes
//! under the store's read lock, so queries run on, maps and checks with no lock, and swaps under the write lock.
//! Changes wait for the whole checkpoint. `FlushFileBuffers` and deleting the older generations then run on a
//! short-lived thread, since the flush can take over a second while the disk is busy (1.4 s once on a desktop PC under
//! churn); a generation is deleted only after a newer one is flushed and nothing maps it.
//!
//! What a save is for: a restart loads the newest file and catches up from its journal position, which works only
//! while the journal still holds that position. So a checkpoint is due once the journal has moved half its maximum
//! size past the saved position, which leaves the other half as margin; right after a build or rebuild, whose file
//! is missing or stale; and when the store needs a merge or its base isn't mapped (an in-memory merge's). Never
//! more often than `min_interval`, and never at shutdown: a service stopping has little time, and a stale file is
//! fine, since replays from its position converge (Everything 1.5 fixed "the client service not saving the
//! database to disk on exit"). At C:'s usual 1.5 KB/s of records that is a checkpoint about every 3 hours; under
//! build load (13 KB/s), about every 20 minutes. A merge due within `min_interval` of the last attempt, or while
//! the store has no trusted position, runs in memory instead (`Follower::merge_if_needed`).
use super::{Shared, guard};
use crate::{
    base::Backing,
    exclude::Excludes,
    journal::{JournalInfo, Position},
    os, persist,
    persist::{Expected, Generations, Identity, Reject},
    store::Store,
};
use anyhow::{Context, Result, ensure};
use std::{
    sync::Arc,
    thread::JoinHandle,
    time::{Duration, Instant},
};

/// The shortest time between checkpoints, successful or not. Each writes the whole file (about 120 MiB for C:),
/// so this caps the writes at 12 files an hour however fast the journal moves, and spaces out retries of one that
/// fails (a full disk, say).
pub const MIN_SAVE_INTERVAL: Duration = Duration::from_secs(5 * 60);
/// A save is due once the journal has moved past the saved position by its maximum size divided by this. NTFS
/// keeps at least `JournalInfo::maximum_size` bytes of records, so half of it still covers the saved position
/// when the next save is due, and a crash just before that save still catches up instead of rebuilding.
const JOURNAL_SHARE_PER_SAVE: u64 = 2;

/// Where a `Live` keeps its saved index and how often it saves.
#[derive(Clone, Debug)]
pub struct SavePolicy {
    pub files: Generations,
    /// The file's folder must already be admin-only (`os::check_admin_only_folder`): `%ProgramData%\Scout`,
    /// where the SYSTEM service keeps it. Off only for test folders, whose ACLs must not be changed.
    pub admin_only_folder: bool,
    pub min_interval: Duration,
    /// The journal bytes past the saved position that make a save due; None for half the journal's maximum
    /// size (`JOURNAL_SHARE_PER_SAVE`). Tests set a small one to save often.
    pub journal_distance: Option<u64>,
}

impl SavePolicy {
    /// `%ProgramData%\Scout\<letter>.<generation>.index`, admin-only, with the schedule above.
    pub fn for_volume(letter: char) -> Result<Self> {
        Ok(Self {
            files: Generations::for_volume(letter)?,
            admin_only_folder: true,
            min_interval: MIN_SAVE_INTERVAL,
            journal_distance: None,
        })
    }
}

/// How a load went.
#[derive(Clone, Debug)]
pub struct LoadStats {
    pub took: Duration,
    pub bytes: u64,
    pub generation: u64,
    /// The saved position, where catching up starts.
    pub position: Position,
}

/// How a checkpoint went. Queries never wait for it; changes wait for `locked` plus `checked`.
#[derive(Clone, Debug)]
pub struct SaveStats {
    /// Writing the file, under the store's read lock.
    pub locked: Duration,
    /// Mapping the new file, running the load checks on it (no lock), and swapping it in (the write lock).
    pub checked: Duration,
    /// Everything: the write, the checks, `FlushFileBuffers`, and deleting older generations.
    pub took: Duration,
    pub bytes: u64,
    pub generation: u64,
    pub position: Position,
}

/// The follower's saving state: what a file must match, and what was last saved when.
pub(super) struct Saving {
    policy: SavePolicy,
    identity: Identity,
    exclusions: u32,
    /// When the file was last loaded or saved, or a save last failed; None until the first try after a build.
    last_attempt: Option<Instant>,
    /// The position the newest file holds; None when it holds no store the current one grew from (after a
    /// build or rebuild), so a checkpoint is due at once.
    saved: Option<Position>,
    /// The highest generation number on disk or being written: the next checkpoint writes the one after it.
    generation: u64,
    /// A checkpoint whose file is swapped in and is being flushed.
    committing: Option<Committing>,
}

/// A checkpoint's flush and cleanup, on their own thread.
struct Committing {
    /// Returns when the flush finished.
    thread: JoinHandle<Result<Instant>>,
    start: Instant,
    locked: Duration,
    checked: Duration,
    bytes: u64,
    generation: u64,
    position: Position,
}

impl Saving {
    /// Read the volume's identity, which a file must match.
    pub fn prepare(
        policy: SavePolicy,
        letter: char,
        serial: u64,
        excludes: &Excludes,
    ) -> Result<Self> {
        let identity = Identity {
            guid_path: os::volume_guid_path(letter)?,
            serial,
        };
        Ok(Self {
            policy,
            identity,
            exclusions: excludes.fingerprint(),
            last_attempt: None,
            saved: None,
            generation: 0,
            committing: None,
        })
    }

    /// Check the folder before it is read or written: an admin-only one must be trusted as it is (the installer
    /// made it; this never changes its owner or ACL), and anything else is an error.
    fn secure_folder(&self) -> Result<()> {
        let folder = &self.policy.files.folder;
        if self.policy.admin_only_folder {
            os::check_admin_only_folder(folder)
        } else {
            std::fs::create_dir_all(folder)
                .with_context(|| format!("creating {}", folder.display()))
        }
    }

    /// Load the newest saved generation that passes every check against the journal as it is now, and delete
    /// the others. A file that fails a check of its contents is deleted and the next older one tried; with none
    /// left the caller builds from `$MFT`. One that couldn't be read (a sharing or disk error, or a folder that
    /// isn't trusted, such as a junction) is left alone and the start builds: the file may be fine, and
    /// deleting through a folder we couldn't check could delete another folder's files. Later checkpoints write
    /// past it and delete it.
    pub fn load(&mut self, journal: Option<JournalInfo>) -> Result<(Store, LoadStats), Reject> {
        let start = Instant::now();
        let files = self.policy.files.clone();
        self.secure_folder()
            .map_err(|e| Reject::Unreadable(std::io::Error::other(format!("{e:#}"))))?;
        let generations = files.list()?;
        self.generation = generations.last().copied().unwrap_or(0);
        // The single file saves wrote before generations; never read.
        for path in files.legacy() {
            let _ = crate::settings::remove_without_following(&path);
        }
        let expected = Expected {
            identity: &self.identity,
            exclusions: self.exclusions,
            journal,
        };
        let mut newest_reject = None;
        for &generation in generations.iter().rev() {
            let path = files.path(generation);
            // Older generations are kept unless this one is known to be on disk.
            let durable = persist::flush_existing(&path).is_ok();
            let store = match persist::load(&path, &expected) {
                Ok(store) => store,
                Err(reject @ Reject::Unreadable(_)) => return Err(reject),
                Err(Reject::Missing) => continue,
                Err(reject) => {
                    let _ = files.remove(generation);
                    newest_reject.get_or_insert(reject);
                    continue;
                }
            };
            for &other in generations
                .iter()
                .filter(|&&g| g > generation || (durable && g < generation))
            {
                let _ = files.remove(other);
            }
            let bytes = std::fs::metadata(&path)
                .map(|m| m.len())
                .unwrap_or_default();
            let position = store.position().ok_or(Reject::Missing)?;
            // The file is as current as the store: no checkpoint is due until the journal moves on.
            self.last_attempt = Some(Instant::now());
            self.saved = Some(position);
            return Ok((
                store,
                LoadStats {
                    took: start.elapsed(),
                    bytes,
                    generation,
                    position,
                },
            ));
        }
        Err(newest_reject.unwrap_or(Reject::Missing))
    }

    /// The store was replaced by a rebuild: the file holds an older store, so the next save is due at once. A
    /// commit of the old store finishes first, so it can't mark the new store saved.
    pub fn rebuilt(&mut self, shared: &Shared) {
        self.collect(shared, true);
        self.saved = None;
    }

    /// Checkpoint the shared store if one is due, given the journal as it is now, and report it in the status.
    /// Called by the follower between journal reads. A panic here is a failed save, not a failed pass: the store
    /// is only read until the swap, which replaces it whole with a store that passed every load check.
    pub fn save_if_due(&mut self, shared: &Shared, journal: &JournalInfo) {
        if !self.collect(shared, false) {
            return;
        }
        match guard(|| self.begin(shared, journal)) {
            Ok(Some(committing)) => self.committing = Some(committing),
            Ok(None) => {}
            Err(e) => self.record(shared, Err(e)),
        }
    }

    /// Record a commit whose thread has ended, or with `wait`, wait for one first. Returns whether no commit is
    /// left running. The follower waits for one when it stops, so a stop never leaves a flush half done.
    pub fn collect(&mut self, shared: &Shared, wait: bool) -> bool {
        let Some(committing) = self.committing.take_if(|c| wait || c.thread.is_finished()) else {
            return self.committing.is_none();
        };
        let Committing {
            thread,
            start,
            locked,
            checked,
            bytes,
            generation,
            position,
        } = committing;
        let result = match thread.join() {
            Ok(result) => result,
            Err(_) => Err(anyhow::anyhow!("a checkpoint's flush panicked")),
        };
        let stats = result.map(|finished| SaveStats {
            locked,
            checked,
            took: finished.duration_since(start),
            bytes,
            generation,
            position,
        });
        self.record(shared, stats);
        true
    }

    fn record(&mut self, shared: &Shared, result: Result<SaveStats>) {
        self.last_attempt = Some(Instant::now());
        let mut status = shared.status.lock().unwrap_or_else(|e| e.into_inner());
        match result {
            Ok(stats) => {
                self.saved = Some(stats.position);
                status.saves += 1;
                status.last_save = Some(stats);
                drop(status);
                // The checkpoint's per-entry lists are freed; let the heaps return their pages.
                os::release_free_heap();
            }
            Err(e) => {
                status.save_failures += 1;
                status.last_save_error = Some(format!("{e:#}"));
            }
        }
    }

    /// Whether a checkpoint may run now: none is flushing, the last attempt is `min_interval` old, and the store
    /// has a trusted position. `Follower::merge_if_needed` leaves a due merge to it when it may.
    pub fn may_checkpoint(&self, store: &Store) -> bool {
        self.committing.is_none()
            && store.position().is_some()
            && !self
                .last_attempt
                .is_some_and(|at| at.elapsed() < self.policy.min_interval)
    }

    /// Whether `store`, complete up to `position`, should be checkpointed now (the module header has the rule).
    fn due(&self, store: &Store, position: Position, journal: &JournalInfo) -> bool {
        if !self.may_checkpoint(store) {
            return false;
        }
        if store.needs_merge() || !store.base_is_mapped() {
            return true;
        }
        let Some(saved) = self.saved else {
            return true;
        };
        let distance = self
            .policy
            .journal_distance
            .unwrap_or(journal.maximum_size / JOURNAL_SHARE_PER_SAVE);
        position.next_usn.saturating_sub(saved.next_usn) >= distance as i64
    }

    /// Run a checkpoint when the store has a trusted position and one is due (the module header has the steps),
    /// then hand the flush and the older generations' deletion to a thread.
    fn begin(&mut self, shared: &Shared, journal: &JournalInfo) -> Result<Option<Committing>> {
        let start = Instant::now();
        let generation = self.generation + 1;
        let path = self.policy.files.path(generation);
        let (written, position) = {
            let store = shared.store.read().unwrap_or_else(|e| e.into_inner());
            // No position: a rebuild is owed, and the store isn't saved until it is replaced.
            let Some(position) = store.position() else {
                return Ok(None);
            };
            if !self.due(&store, position, journal) {
                return Ok(None);
            }
            self.secure_folder()?;
            self.generation = generation;
            let written = persist::write_file(&path, &store, &self.identity, self.exclusions)?;
            (written, position)
        };
        let locked = start.elapsed();
        let bytes = written.bytes;
        let remove_new = || {
            let _ = crate::settings::remove_without_following(&path);
        };
        let mapped = written.map().inspect_err(|_| remove_new())?;
        let backing: Arc<dyn Backing> = mapped.clone();
        // The follower is the only writer, so the store is still the one just written; the checks prove the file
        // says what a start would load. The journal is the one this pass checked the follower's position against.
        let expected = Expected {
            identity: &self.identity,
            exclusions: self.exclusions,
            journal: Some(*journal),
        };
        let loaded = match persist::read(backing, &expected) {
            Ok(loaded) => loaded,
            Err(reject) => {
                drop(mapped);
                remove_new();
                anyhow::bail!("the checkpoint's own file failed its load checks: {reject}");
            }
        };
        let old = {
            let mut store = shared.store.write().unwrap_or_else(|e| e.into_inner());
            ensure!(
                store.position() == Some(position),
                "the store changed during its checkpoint"
            );
            std::mem::replace(&mut *store, loaded)
        };
        // Outside the lock: this unmaps the older generation, so the commit can delete it.
        drop(old);
        let checked = start.elapsed() - locked;
        let files = self.policy.files.clone();
        let thread = std::thread::Builder::new()
            .name("scout-index save".into())
            .spawn(move || {
                mapped
                    .sync()
                    .with_context(|| format!("flushing generation {generation}"))?;
                drop(mapped);
                // Best effort: a start deletes whatever is left.
                for older in files.list()?.into_iter().filter(|&g| g < generation) {
                    let _ = files.remove(older);
                }
                Ok(Instant::now())
            })
            .context("starting the checkpoint's flush thread")?;
        Ok(Some(Committing {
            thread,
            start,
            locked,
            checked,
            bytes,
            generation,
            position,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        apply::tests::{answers, excludes, snapshot},
        journal::Gap,
        persist::tests::{POSITION, churned, covering_journal, identity, load, saved},
    };
    use std::{os::windows::fs::OpenOptionsExt, path::Path};

    fn test_folder(name: &str) -> std::path::PathBuf {
        std::env::temp_dir().join(format!("scout-index-{name}-{}", std::process::id()))
    }

    fn saving(folder: &Path) -> Saving {
        Saving {
            policy: SavePolicy {
                files: Generations {
                    folder: folder.to_owned(),
                    letter: 'C',
                },
                admin_only_folder: false,
                min_interval: MIN_SAVE_INTERVAL,
                journal_distance: None,
            },
            identity: identity(),
            exclusions: excludes().fingerprint(),
            last_attempt: None,
            saved: None,
            generation: 0,
            committing: None,
        }
    }

    fn shared(store: Store) -> Shared {
        Shared {
            store: std::sync::RwLock::new(store),
            status: std::sync::Mutex::new(super::super::Status::default()),
            stop: Default::default(),
            #[cfg(feature = "inject")]
            inject: std::sync::Mutex::new(None),
        }
    }

    #[test]
    fn a_start_loads_the_newest_good_generation_and_deletes_the_rest() {
        let folder = test_folder("save-test");
        let mut saving = saving(&folder);
        let files = saving.policy.files.clone();
        let (store, _) = churned();
        assert!(matches!(
            saving.load(Some(covering_journal())),
            Err(Reject::Missing)
        ));
        let save = |generation: u64| {
            persist::save(
                &files.path(generation),
                &store,
                &identity(),
                excludes().fingerprint(),
            )
            .unwrap()
        };
        save(1);
        let (loaded, stats) = saving.load(Some(covering_journal())).unwrap();
        assert_eq!(
            (loaded.len(), stats.position, stats.generation),
            (store.len(), POSITION, 1)
        );
        assert!(loaded.base_is_mapped());
        assert_eq!(saving.saved, Some(POSITION));
        // The loaded store maps its file; drop it before anything else touches the files.
        drop(loaded);

        let wrapped = JournalInfo {
            first_usn: POSITION.next_usn + 8,
            ..covering_journal()
        };
        assert!(matches!(
            saving.load(Some(wrapped)),
            Err(Reject::Journal(Gap::Wrapped))
        ));
        assert!(!files.path(1).exists(), "a rejected file is deleted");

        save(2);
        let replaced = JournalInfo {
            id: POSITION.journal_id + 1,
            ..covering_journal()
        };
        assert!(matches!(
            saving.load(Some(replaced)),
            Err(Reject::Journal(Gap::Replaced))
        ));
        assert!(!files.path(2).exists());

        // A torn newer generation (a checkpoint cut short) is deleted, and the one before it loads.
        save(3);
        std::fs::write(files.path(4), b"torn").unwrap();
        let (_, stats) = saving.load(Some(covering_journal())).unwrap();
        assert_eq!(stats.generation, 3);
        assert!(!files.path(4).exists());
        assert_eq!(
            saving.generation, 4,
            "the next checkpoint writes past the torn one"
        );

        // The newest of several loads, and the older ones and the single-file names from before go.
        save(5);
        save(6);
        let [single, temp] = files.legacy();
        std::fs::write(&single, b"old").unwrap();
        std::fs::write(&temp, b"old").unwrap();
        let (_, stats) = saving.load(Some(covering_journal())).unwrap();
        assert_eq!(stats.generation, 6);
        assert_eq!(files.list().unwrap(), [6]);
        assert!(!single.exists() && !temp.exists());

        // A generation that loads but can't be flushed (here read-only) may not be on disk yet, so the one before
        // it stays until a flushed one replaces it.
        save(7);
        let read_only = |yes: bool| {
            let mut permissions = std::fs::metadata(files.path(7)).unwrap().permissions();
            permissions.set_readonly(yes);
            std::fs::set_permissions(files.path(7), permissions).unwrap();
        };
        read_only(true);
        let (_, stats) = saving.load(Some(covering_journal())).unwrap();
        assert_eq!(stats.generation, 7);
        assert_eq!(files.list().unwrap(), [6, 7], "kept until 7 is flushed");
        read_only(false);
        let (_, stats) = saving.load(Some(covering_journal())).unwrap();
        assert_eq!(stats.generation, 7);
        assert_eq!(files.list().unwrap(), [7]);

        // A file that can't be opened now (another handle holds it unshared) isn't deleted: it may be fine.
        let held = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(files.path(7))
            .unwrap();
        assert!(matches!(
            saving.load(Some(covering_journal())),
            Err(Reject::Unreadable(_))
        ));
        drop(held);
        assert!(files.path(7).exists(), "an unreadable file is kept");
        assert!(saving.load(Some(covering_journal())).is_ok());
        std::fs::remove_dir_all(&folder).unwrap();
    }

    /// A checkpoint leaves the store a merge would, with its base mapped from the file it wrote, and deletes the
    /// generation before it once flushed.
    #[test]
    fn a_checkpoint_swaps_in_the_mapped_merge_and_deletes_older_generations() {
        let folder = test_folder("checkpoint-test");
        let mut saving = saving(&folder);
        saving.secure_folder().unwrap();
        let (store, _) = churned();
        let (mut expected, _) = churned();
        let merged = expected.merged().unwrap();
        expected.install(merged);
        let shared = shared(store);
        saving.save_if_due(&shared, &covering_journal());
        assert!(
            saving.committing.is_some(),
            "the flush runs on its own thread: {:?}",
            shared.status.lock().unwrap().last_save_error
        );
        let same_as_merged = |shared: &Shared| {
            let store = shared.store.read().unwrap();
            assert!(store.base_is_mapped());
            assert_eq!(store.delta_len(), 0);
            assert_eq!(snapshot(&store), snapshot(&expected));
            assert_eq!(answers(&store), answers(&expected));
            assert_eq!(store.position(), Some(POSITION));
            assert_eq!(store.folder_by_record, expected.folder_by_record);
            assert!(store.heap_bytes() < expected.heap_bytes());
        };
        same_as_merged(&shared);
        saving.save_if_due(&shared, &covering_journal());
        assert!(saving.collect(&shared, true));
        let status = shared.status.lock().unwrap().clone();
        assert_eq!((status.saves, status.save_failures), (1, 0), "{status:?}");
        assert_eq!(status.last_save.map(|s| s.generation), Some(1));
        assert_eq!(saving.saved, Some(POSITION));

        // Within the shortest interval nothing more is checkpointed, even after a rebuild.
        saving.rebuilt(&shared);
        saving.save_if_due(&shared, &covering_journal());
        assert!(saving.committing.is_none());

        // Once due again, the next generation replaces the first, which is deleted after the flush.
        saving.policy.min_interval = Duration::ZERO;
        saving.save_if_due(&shared, &covering_journal());
        assert!(saving.collect(&shared, true));
        assert_eq!(shared.status.lock().unwrap().save_failures, 0);
        assert_eq!(saving.policy.files.list().unwrap(), [2]);
        same_as_merged(&shared);

        // A start takes the newest.
        drop(shared);
        let (_, stats) = saving.load(Some(covering_journal())).unwrap();
        assert_eq!(stats.generation, 2);
        std::fs::remove_dir_all(&folder).unwrap();
    }

    #[test]
    fn checkpoints_follow_builds_merges_and_the_journal_distance() {
        let mut saving = saving(&std::env::temp_dir());
        let journal = JournalInfo {
            maximum_size: 1000,
            ..covering_journal()
        };
        let ahead = |bytes: i64| Position {
            next_usn: POSITION.next_usn + bytes,
            ..POSITION
        };
        // A loaded store: mapped, nothing to merge.
        let (built, _) = churned();
        let store = load(&saved(&built)).unwrap();
        assert!(store.base_is_mapped() && !store.needs_merge());
        assert!(
            saving.due(&store, POSITION, &journal),
            "the first checkpoint after a build is due at once"
        );
        saving.last_attempt = Some(Instant::now());
        assert!(
            !saving.due(&store, POSITION, &journal),
            "nothing checkpoints twice within the shortest interval, even after a build"
        );
        saving.policy.min_interval = Duration::ZERO;
        saving.saved = Some(POSITION);
        assert!(!saving.due(&store, ahead(499), &journal));
        assert!(
            saving.due(&store, ahead(500), &journal),
            "half the journal past the saved position"
        );
        assert!(
            saving.due(&built, POSITION, &journal),
            "a base on the heap (built or merged in memory) is mapped at the next checkpoint"
        );
        saving.policy.journal_distance = Some(1);
        assert!(saving.due(&store, ahead(1), &journal));
        saving.saved = None;
        assert!(
            saving.due(&store, POSITION, &journal),
            "a rebuild checkpoints at once"
        );
    }
}
