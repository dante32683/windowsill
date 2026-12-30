//! Keeps one volume's store live: a follower thread reads the change journal with a blocking read, applies each
//! batch under the store's write lock, and merges the delta under a read lock when it grows. When the journal
//! can no longer bring the store up to date (a new journal ID, a wrap past the follower, or a rollback), the
//! follower rebuilds from `$MFT` on its own thread while queries keep reading the old store, catches the new
//! store up, and swaps it in.
//!
//! A change that fails to apply (a file busy or gone mid-read, a cancelled call) is kept and applied again on
//! the next pass; one that keeps failing, or a journal read that never parses, ends in a rebuild.
//!
//! The follower survives its own failures (`recover.rs`): a panic in a pass is caught and, since the store may
//! be half edited, answered with a rebuild; every failed pass waits longer than the one before, up to a cap,
//! so a rebuild that keeps failing is a slow poll instead of a full `$MFT` read every few seconds. `Status`
//! reports all of it.
//!
//! A batch is applied in slices (`apply::GROUPS_PER_LOCK` groups), each read from the volume before the write
//! lock is taken (`apply::gather`) and edited into the store under it, so queries run between slices and never
//! wait for disk reads.
//!
//! With a `SavePolicy`, `Live::start` loads the saved index instead of reading `$MFT` and the follower catches
//! it up from the saved journal position; the follower saves the store back between reads when the journal
//! has moved far enough (`save.rs`).
use crate::{
    apply::{ApplyStats, GROUPS_PER_LOCK, Prefetched, Retries, gather},
    exclude::Excludes,
    journal::{self, Gap, ParseFailures, Position},
    os::{self, JournalError, Volume},
    reader::{self, ReadStats},
    store::{FILETIME_TICKS_PER_SECOND, FILETIME_UNIX_EPOCH, Store},
};
use anyhow::{Result, bail, ensure};
use std::{
    sync::{
        Arc, Mutex, RwLock, RwLockReadGuard,
        atomic::{AtomicBool, Ordering},
    },
    thread::JoinHandle,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

/// Bytes per journal read. C: writes 1.5 to 13 KB of records a second under normal use and builds, so one read
/// holds several seconds of them; a burst just takes more reads.
pub const READ_BUFFER: usize = 64 << 10;
/// How often `wait_until_current` looks at the follower's position, and how often a stop repeats its cancel
/// until the follower has ended. Neither runs while the index idles.
const POLL: Duration = Duration::from_millis(10);
/// Threads in the rebuild's own rayon pool. A rebuild's sort on every core slowed queries to 0.9 s, since both
/// shared rayon's global pool (plan.md stage 3, "Cancellation"); two threads at below-normal priority leave the
/// rest to queries, and a rebuild is rare enough that taking longer doesn't matter.
const REBUILD_THREADS: usize = 2;

mod disk;
#[cfg(feature = "inject")]
mod inject;
mod recover;
mod save;
use disk::Disk;
#[cfg(feature = "inject")]
pub use inject::Inject;
use recover::{Backoff, Panicked, guard};
pub use save::{LoadStats, SavePolicy, SaveStats};

/// What the follower has done, for the host's status line and the reports.
#[derive(Clone, Debug, Default)]
pub struct Status {
    pub position: Option<Position>,
    /// What applying changes did since the store was last built (a rebuild starts the counts again).
    pub applied: ApplyStats,
    /// Journal reads that returned records, and the records in them.
    pub batches: u64,
    pub records: u64,
    /// From the newest record in a batch being written to the batch being searchable.
    pub last_lag: Duration,
    /// The largest `last_lag` since the startup catch-up finished: the batches applied while the follower caught
    /// up to the journal's end after a load are left out (they can be hours old), so after a reboot this shows
    /// whether the index keeps up now. Zero until then.
    pub max_lag: Duration,
    pub merges: u64,
    pub last_merge: Duration,
    /// When the follower last finished a pass (a batch applied, a retry, a rebuild). A host's watchdog reads
    /// it: a follower behind the journal's end with no finished pass for a while is stalled.
    pub last_progress: Option<Instant>,
    pub rebuilds: u64,
    pub last_gap: Option<Gap>,
    /// True while a rebuild runs; queries still read the old store.
    pub rebuilding: bool,
    pub last_build: Option<ReadStats>,
    /// Where the latest rebuild's time went, after the `$MFT` read in `last_build`.
    pub last_rebuild: Option<RebuildTimes>,
    pub errors: u64,
    pub last_error: Option<String>,
    /// Passes that panicked and were caught. Each was answered with a rebuild.
    pub panics: u64,
    /// Passes that failed in a row since the last one that worked, and how long the follower waits before
    /// the next try (zero when healthy). The wait doubles up to `recover::MAX_RETRY_DELAY`.
    pub consecutive_failures: u32,
    pub retry_in: Duration,
    /// A rebuild is owed and the latest try failed: the store is stale and the follower is backing off.
    pub rebuild_failing: bool,
    /// The follower thread has ended without being asked to. Queries still answer from a frozen store, so a
    /// host must report the index as unavailable. Set by `Live::status`; the thread survives panics, so
    /// this is only for a failure outside the guarded passes.
    pub stopped: bool,
    /// Changes that failed to apply and wait for another try.
    pub retrying: usize,
    /// The store misses something: the latest rebuild's catch-up left changes failing that are still being
    /// retried (it is saved only up to the build's position meanwhile), or the latest build couldn't read
    /// some records (`ReadStats::unreadable_records`; it isn't saved at all). A host reports this as stale.
    pub incomplete: bool,
    /// Set when the store came from the saved index rather than a `$MFT` read.
    pub loaded: Option<LoadStats>,
    /// Why a saved index wasn't used (missing, stale, corrupt, from another volume), when the start rebuilt.
    pub load_rejected: Option<String>,
    /// Saves that worked, the latest one, and the latest failure (a failed save is tried again later).
    pub saves: u64,
    pub last_save: Option<SaveStats>,
    pub save_failures: u64,
    pub last_save_error: Option<String>,
    /// What the read right after an injected gap answered, before the journal check named the gap.
    #[cfg(feature = "inject")]
    pub injected_read: Option<String>,
}

/// The parts of a rebuild after its `$MFT` read (`Status::last_build` has the read and sort).
#[derive(Clone, Copy, Debug, Default)]
pub struct RebuildTimes {
    /// The whole rebuild, from the gap being seen to the new store answering.
    pub total: Duration,
    /// Applying the journal records written while `$MFT` was read.
    pub catch_up: Duration,
    pub catch_up_records: u64,
    /// Waiting for the write lock, swapping the stores, and freeing the old one.
    pub swap: Duration,
}

struct Shared {
    store: RwLock<Store>,
    status: Mutex<Status>,
    /// Set to stop: the follower, and any `$MFT` build it runs, check it.
    stop: Arc<AtomicBool>,
    #[cfg(feature = "inject")]
    inject: Mutex<Option<Inject>>,
}

/// A store that follows its volume until stopped or dropped.
pub struct Live {
    letter: char,
    shared: Arc<Shared>,
    thread: Option<JoinHandle<()>>,
}

impl Live {
    /// Start following drive `letter`'s journal. Needs an elevated process. Without a `SavePolicy` the index is
    /// built from `$MFT`. With one, the saved index is loaded when it passes every check (`persist::read`) and
    /// the follower catches it up from its saved position; otherwise the file is deleted and the index built.
    /// Either way the follower then keeps the file current.
    pub fn start(letter: char, excludes: Excludes, save: Option<SavePolicy>) -> Result<Self> {
        Self::start_with_stop(letter, excludes, save, Arc::default())
    }

    /// As `start`, with a stop flag the caller can set while `start` is still building (a service told to stop
    /// mid-build): the build then fails with `reader::Cancelled` within one chunk. `stop` and `Live::stop` set
    /// the same flag.
    pub fn start_with_stop(
        letter: char,
        excludes: Excludes,
        save: Option<SavePolicy>,
        stop: Arc<AtomicBool>,
    ) -> Result<Self> {
        os::enable_backup_privilege()?;
        let disk = Disk::open(letter)?;
        let mut status = Status::default();
        let mut saving = match &save {
            Some(policy) => Some(save::Saving::prepare(
                policy.clone(),
                letter,
                disk.geometry.serial,
                &excludes,
            )?),
            None => None,
        };
        let loaded = match &mut saving {
            Some(saving) => {
                let journal = disk.volume.query_journal()?;
                match saving.load(journal) {
                    Ok((store, stats)) => {
                        status.loaded = Some(stats);
                        Some(store)
                    }
                    Err(reject) => {
                        status.load_rejected = Some(reject.to_string());
                        None
                    }
                }
            }
            None => None,
        };
        let (store, position) = match loaded {
            Some(store) => {
                let position = store
                    .position()
                    .ok_or_else(|| anyhow::anyhow!("a loaded store has no journal position"))?;
                (store, position)
            }
            None => {
                // An incomplete build leaves the store unmarked, so the follower takes the position from here.
                let (store, build, position) = reader::build_live(letter, &excludes, &stop)?;
                status.last_build = Some(build);
                (store, position)
            }
        };
        let rebuild_pool = rayon::ThreadPoolBuilder::new()
            .num_threads(REBUILD_THREADS)
            .thread_name(move |i| format!("scout-index rebuild {letter}: {i}"))
            .start_handler(|_| os::lower_thread_priority())
            .build()?;
        let incomplete_build = status
            .last_build
            .as_ref()
            .is_some_and(|build| build.unreadable_records > 0);
        status.incomplete = incomplete_build;
        status.position = Some(position);
        let shared = Arc::new(Shared {
            store: RwLock::new(store),
            status: Mutex::new(status),
            stop,
            #[cfg(feature = "inject")]
            inject: Mutex::new(None),
        });
        let follower = Follower {
            shared: shared.clone(),
            letter,
            excludes,
            disk,
            position,
            stats: ApplyStats::default(),
            buffer: vec![0; READ_BUFFER],
            retries: Retries::default(),
            parse_failures: ParseFailures::default(),
            backoff: Backoff::default(),
            pending_rebuild: None,
            held: None,
            incomplete_build,
            caught_up: false,
            saving,
            rebuild_pool,
            #[cfg(feature = "inject")]
            verify_injected: false,
        };
        let thread = std::thread::Builder::new()
            .name(format!("scout-index follow {letter}:"))
            .spawn(move || follower.run())?;
        Ok(Self {
            letter,
            shared,
            thread: Some(thread),
        })
    }

    /// Wait until the follower has applied everything the journal held when this was called (a loaded index
    /// catching up, or a fresh build replaying the changes made during its read). Returns how long it took.
    /// When the journal is replaced meanwhile, the follower rebuilds onto the new one, and the target becomes
    /// the new journal's end.
    pub fn wait_until_current(&self, timeout: Duration) -> Result<Duration> {
        let start = Instant::now();
        let volume = Volume::open(self.letter)?;
        let journal_end = || -> Result<Position> {
            let journal = volume
                .query_journal()?
                .ok_or_else(|| anyhow::anyhow!("{}: has no active change journal", self.letter))?;
            Ok(Position {
                journal_id: journal.id,
                next_usn: journal.next_usn,
            })
        };
        let mut target = journal_end()?;
        loop {
            let status = self.status();
            let position = status.position;
            if position.is_some_and(|p| p.journal_id != target.journal_id) {
                let now = journal_end()?;
                if now.journal_id != target.journal_id {
                    target = now;
                }
            }
            let reached = position.is_some_and(|p| {
                p.journal_id == target.journal_id && p.next_usn >= target.next_usn
            });
            if reached && status.retrying == 0 {
                return Ok(start.elapsed());
            }
            ensure!(
                !status.stopped,
                "the follower stopped: {:?}",
                status.last_error
            );
            ensure!(
                start.elapsed() < timeout,
                "not current after {timeout:?}: at {:?}, journal end {target:?}",
                status.position
            );
            std::thread::sleep(POLL);
        }
    }

    /// The store as of the last applied batch. Hold the guard only for a query: the follower waits for it.
    pub fn store(&self) -> RwLockReadGuard<'_, Store> {
        self.shared.store.read().unwrap_or_else(|e| e.into_inner())
    }

    pub fn status(&self) -> Status {
        let mut status = self
            .shared
            .status
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        status.stopped = self.thread.as_ref().is_some_and(|t| t.is_finished());
        status
    }

    /// Once a stop has been asked for (the stop flag `start_with_stop` was given is set), end the blocking
    /// call the follower is in, if any. A host calls this while it waits for its searches: a search can be
    /// waiting for the store behind a disk read the follower does under the write lock, and `stop`, which
    /// cancels too, comes only after the searches are done. Does nothing before a stop.
    pub fn cancel_io(&self) {
        if let (true, Some(thread)) = (self.shared.stop.load(Ordering::SeqCst), &self.thread) {
            os::cancel_blocking_io(thread);
            // The follower may be parked between passes instead (`Follower::wait`).
            thread.thread().unpark();
        }
    }

    /// Stop the follower and wait for it. A rebuild or a save in progress finishes first; nothing is saved
    /// because of the stop.
    pub fn stop(mut self) {
        self.shutdown();
    }

    fn shutdown(&mut self) {
        let Some(thread) = self.thread.take() else {
            return;
        };
        self.shared.stop.store(true, Ordering::SeqCst);
        // The cancel can land before the thread blocks in its next read, so repeat it until the thread ends.
        // The unpark ends a wait between passes (`Follower::wait`).
        while !thread.is_finished() {
            os::cancel_blocking_io(&thread);
            thread.thread().unpark();
            std::thread::sleep(POLL);
        }
        let _ = thread.join();
    }
}

impl Drop for Live {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// `Status::max_lag` after a batch whose newest record was `lag` old (None for a batch with no records).
/// The batch that ends the startup catch-up zeroes it: the lag of the catch-up itself isn't the index's lag.
fn max_lag_after(previous: Duration, lag: Option<Duration>, catch_up_ended: bool) -> Duration {
    if catch_up_ended {
        Duration::ZERO
    } else {
        previous.max(lag.unwrap_or_default())
    }
}

/// The follower thread's state.
struct Follower {
    shared: Arc<Shared>,
    letter: char,
    excludes: Excludes,
    disk: Disk,
    position: Position,
    stats: ApplyStats,
    buffer: Vec<u8>,
    /// Changes that failed to apply, tried again before the next batch.
    retries: Retries,
    /// Unparseable reads at the current position.
    parse_failures: ParseFailures,
    /// How long to wait after the latest failure.
    backoff: Backoff,
    /// A rebuild that has begun and not finished: the next pass retries it first, whatever the journal says,
    /// since a panic or an apply failure leaves nothing for the journal check to see.
    pending_rebuild: Option<Gap>,
    /// The build's position, when the latest rebuild's catch-up left changes failing: the store is complete
    /// only up to it, though the follower reads on past those changes, so the store stays marked there until
    /// they apply (they wait in `retries`) or another rebuild replaces it. A save then keeps that position,
    /// and a restart replays from it (or rebuilds, once the journal has wrapped past it) instead of trusting a
    /// store that misses those changes.
    held: Option<Position>,
    /// The latest build left records it couldn't read (`ReadStats::unreadable_records`): the store misses
    /// them, perhaps with whole subtrees, until a build reads them, so it is never marked complete or saved.
    incomplete_build: bool,
    /// The follower has reached the journal's end since it started, ending the startup catch-up
    /// (`Status::max_lag` starts counting then).
    caught_up: bool,
    /// Where and when to save the store; None without a `SavePolicy`.
    saving: Option<save::Saving>,
    /// The rebuild's own threads (`REBUILD_THREADS`), so its sort doesn't take the cores queries use.
    rebuild_pool: rayon::ThreadPool,
    /// An injected gap's first read goes to the volume before the journal check, to record its real answer.
    #[cfg(feature = "inject")]
    verify_injected: bool,
}

impl Follower {
    fn stopping(&self) -> bool {
        self.shared.stop.load(Ordering::SeqCst)
    }

    fn status(&self) -> std::sync::MutexGuard<'_, Status> {
        self.shared.status.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn run(mut self) {
        while !self.stopping() {
            match guard(|| self.pass()) {
                Ok(()) => {
                    self.status().last_progress = Some(Instant::now());
                    self.backoff.succeeded();
                    self.report_health(false);
                    // Changes waiting for a retry get one pass a second, not a spin.
                    if !self.retries.is_empty() {
                        self.wait(recover::FIRST_RETRY_DELAY);
                    }
                }
                Err(e) => {
                    let panicked = e.is::<Panicked>();
                    if panicked {
                        // Whatever the pass was editing is suspect: only a rebuild makes the store right.
                        self.pending_rebuild.get_or_insert(Gap::Panicked);
                        self.distrust_store();
                        self.backoff.panicked(Instant::now());
                    } else {
                        self.backoff.failed();
                    }
                    {
                        let mut status = self.status();
                        status.errors += 1;
                        status.panics += u64::from(panicked);
                        status.last_error = Some(format!("{e:#}"));
                        status.rebuilding = false;
                    }
                    self.report_health(true);
                    self.wait(self.backoff.delay());
                    // A dismounted or replaced volume leaves the old handles dead.
                    if let Ok(disk) = Disk::open(self.letter) {
                        self.disk = disk;
                    }
                }
            }
        }
        // A save's flush and rename finish before the follower ends; nothing is saved because of the stop.
        if let Some(saving) = &mut self.saving {
            saving.collect(&self.shared, true);
        }
    }

    /// Mark the shared store as complete up to the follower's position (or `held`), so a save pairs the two.
    /// Once nothing waits for a retry, the changes a rebuild's catch-up left have applied, so `held` ends.
    fn mark_store_current(&mut self) {
        if self.retries.is_empty() {
            self.held = None;
        }
        let unfinished = !self.retries.is_empty() || self.incomplete_build;
        if let Some(position) = completed_position(self.position, self.held, unfinished) {
            let mut store = self.shared.store.write().unwrap_or_else(|e| e.into_inner());
            store.set_position(Some(position));
        }
    }

    /// The shared store can't be trusted (a pass panicked mid-edit, or a rebuild is owed): clear its position so
    /// it isn't saved until a rebuild replaces it.
    fn distrust_store(&self) {
        let mut store = self.shared.store.write().unwrap_or_else(|e| e.into_inner());
        store.set_position(None);
    }

    /// Put the failure streak and the wait in the status.
    fn report_health(&self, failed: bool) {
        let rebuild_failing = failed && self.pending_rebuild.is_some();
        let (failures, delay) = (self.backoff.failures(), self.backoff.delay());
        let mut status = self.status();
        status.consecutive_failures = failures;
        status.retry_in = if failed { delay } else { Duration::ZERO };
        status.rebuild_failing = rebuild_failing;
    }

    /// Sleep for `delay`, or until the follower is told to stop: one sleep, not a poll of the stop flag, so a
    /// follower waiting out a retry or a backoff costs one wake per wait. Whoever sets the stop flag unparks
    /// this thread (`Live::cancel_io`, `Live::shutdown`); a park can also return early for no reason, hence
    /// the loop.
    fn wait(&self, delay: Duration) {
        let until = Instant::now() + delay;
        while !self.stopping() {
            let left = until.saturating_duration_since(Instant::now());
            if left.is_zero() {
                break;
            }
            std::thread::park_timeout(left);
        }
    }

    /// One read of the journal and the batch it returns, or one rebuild.
    fn pass(&mut self) -> Result<()> {
        #[cfg(feature = "inject")]
        self.inject_pass()?;
        if let Some(gap) = self.pending_rebuild {
            return self.rebuild(gap);
        }
        let journal = self.disk.volume.query_journal()?;
        if let Some(gap) = journal::check(self.position, journal) {
            return self.rebuild(gap);
        }
        // `check` passed, so the journal is there. Saving here, between reads, keeps it off the query path.
        if let (Some(saving), Some(journal)) = (&mut self.saving, &journal) {
            saving.save_if_due(&self.shared, journal);
        }
        // With changes waiting for a retry, don't block for new records: apply the retries now.
        match self.read(self.retries.is_empty()) {
            Ok(n) => self.apply_read(n),
            Err(JournalError::Cancelled) => Ok(()),
            Err(e) => {
                // The journal moved under the read: check it again now, and wait first if nothing explains it.
                if let Some(gap) = journal::check(self.position, self.disk.volume.query_journal()?)
                {
                    return self.rebuild(gap);
                }
                bail!("{e}")
            }
        }
    }

    /// Whether the follower's position is the journal's end now. A journal that can't be queried counts as not
    /// at the end; the next batch asks again.
    fn at_journal_end(&self) -> bool {
        let Ok(Some(journal)) = self.disk.volume.query_journal() else {
            return false;
        };
        self.position.journal_id == journal.id && self.position.next_usn >= journal.next_usn
    }

    fn read(&mut self, wait: bool) -> std::result::Result<usize, JournalError> {
        let Position {
            journal_id,
            next_usn,
        } = self.position;
        self.disk
            .volume
            .read_journal(next_usn, journal_id, wait, &mut self.buffer)
    }

    /// Whether the follower is being told to stop or to take an injected gap: both cancel the follower's
    /// blocking calls, and the cancel can land on a disk read inside `apply` instead of the journal read.
    fn cancelling(&self) -> bool {
        #[cfg(feature = "inject")]
        if self.injection_pending() {
            return true;
        }
        self.stopping()
    }

    fn apply_read(&mut self, bytes: usize) -> Result<()> {
        let (next, changes) = match journal::parse_read(&self.buffer[..bytes]) {
            Ok(read) => {
                self.parse_failures.clear();
                read
            }
            Err(e) => {
                // The same bytes fail the same way on every retry, so after a few tries rebuild from the
                // journal's current end instead of waiting for the journal to wrap past them.
                if self.parse_failures.record(self.position.next_usn) {
                    return self.rebuild(Gap::Unreadable);
                }
                return Err(e);
            }
        };
        let records = changes.len() as u64;
        let newest = changes.iter().map(|c| c.timestamp).max();
        let groups = journal::group(changes);
        let earlier_retries = self.retries.clone();
        let exhausted = self.apply_in_slices(groups);
        if !self.retries.is_empty() && self.cancelling() {
            // A cancel meant for the journal read probably failed these. Leave the position where it was so
            // the batch is read and applied again: replaying converges.
            self.retries = earlier_retries;
            return Ok(());
        }
        self.position.next_usn = next;
        if exhausted && self.held.is_some() {
            // A change the latest rebuild's catch-up left failing has failed again here. Another rebuild
            // starts past it, so `$MFT` answers it, but it waits for the backoff (`Backoff::repeated` makes
            // the wait grow with each such rebuild) instead of following at once.
            self.pending_rebuild = Some(Gap::ApplyFailed);
            {
                let mut status = self.status();
                status.position = Some(self.position);
                status.retrying = self.retries.len();
            }
            bail!(
                "{} changes left by the latest rebuild still fail; rebuilding again",
                self.retries.len()
            );
        }
        if exhausted {
            return self.rebuild(Gap::ApplyFailed);
        }
        self.mark_store_current();
        let merge = self.merge_if_needed()?;
        let catch_up_ended = !self.caught_up && self.at_journal_end();
        self.caught_up |= catch_up_ended;
        let mut status = self.status();
        status.position = Some(self.position);
        status.applied = self.stats.clone();
        status.retrying = self.retries.len();
        status.incomplete = self.held.is_some() || self.incomplete_build;
        if records > 0 {
            status.batches += 1;
            status.records += records;
        }
        let lag =
            newest.map(|newest| Duration::from_nanos(filetime_now().saturating_sub(newest) * 100));
        if let Some(lag) = lag {
            status.last_lag = lag;
        }
        status.max_lag = max_lag_after(status.max_lag, lag, catch_up_ended);
        if let Some(took) = merge {
            status.merges += 1;
            status.last_merge = took;
            drop(status);
            os::release_free_heap();
        }
        Ok(())
    }

    /// Apply a batch (and the changes waiting for a retry) slice by slice: each slice's reads happen before the
    /// write lock is taken, and the lock is released between slices. Returns true when a change has used all
    /// its attempts and the store must be rebuilt.
    fn apply_in_slices(&mut self, groups: Vec<journal::Group>) -> bool {
        let pending = self.retries.begin(groups);
        let mut exhausted = false;
        for slice in pending.chunks(GROUPS_PER_LOCK) {
            let gathered = {
                let store = self.shared.store.read().unwrap_or_else(|e| e.into_inner());
                gather(
                    &mut self.disk,
                    &store,
                    &self.excludes,
                    slice.iter().map(|(group, _)| group),
                )
            };
            let mut volume = Prefetched::new(gathered, &mut self.disk);
            let mut store = self.shared.store.write().unwrap_or_else(|e| e.into_inner());
            exhausted |= self.retries.apply_chunk(
                &mut store,
                &self.excludes,
                &mut volume,
                &mut self.stats,
                slice,
            );
            self.stats.reads_under_lock += volume.live_reads;
        }
        exhausted
    }

    /// Merge the shared store's delta when it has grown: built under a read lock, so queries continue, then
    /// installed under the write lock. Only this thread writes, so nothing changes in between. When a checkpoint
    /// may run, the next pass's checkpoint merges instead, into a mapped base (`save.rs`).
    fn merge_if_needed(&mut self) -> Result<Option<Duration>> {
        let start = Instant::now();
        let merged = {
            let store = self.shared.store.read().unwrap_or_else(|e| e.into_inner());
            if !store.needs_merge() {
                return Ok(None);
            }
            if self
                .saving
                .as_ref()
                .is_some_and(|s| s.may_checkpoint(&store))
            {
                return Ok(None);
            }
            store.merged()?
        };
        self.shared
            .store
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .install(merged);
        Ok(Some(start.elapsed()))
    }

    /// Build a new store from `$MFT`, catch it up with the journal, and swap it in. Queries read the old store
    /// throughout. A rebuild that fails stays owed (`pending_rebuild`): the next pass, after the backoff,
    /// tries it again.
    fn rebuild(&mut self, gap: Gap) -> Result<()> {
        let started = Instant::now();
        self.pending_rebuild = Some(gap);
        self.distrust_store();
        {
            let mut status = self.status();
            status.rebuilding = true;
            status.last_gap = Some(gap);
        }
        let (letter, excludes, stop) = (self.letter, &self.excludes, &self.shared.stop);
        let (mut store, build, mut position) = self
            .rebuild_pool
            .install(|| reader::build_live(letter, excludes, stop))?;
        let built_at = position;
        // Catch-up stops at the journal's end as it is now: under steady writes, "until a read finds nothing
        // new" can chase the journal forever (Everything's reader batches and waits for the same reason).
        // Whatever is written after this point, the normal follower reads once the store is in.
        let target = self
            .disk
            .volume
            .query_journal()?
            .map(|journal| journal.next_usn)
            .ok_or_else(|| anyhow::anyhow!("the volume's change journal went away"))?;
        let mut stats = ApplyStats::default();
        // Failures while catching up are retried at once, and what still fails is handed to the live follower
        // (`Retries::carried_over`), which retries it like any failed change.
        let mut retries = Retries::default();
        let catch_up_started = Instant::now();
        let mut catch_up_records = 0u64;
        loop {
            let n = self
                .disk
                .volume
                .read_journal(
                    position.next_usn,
                    position.journal_id,
                    false,
                    &mut self.buffer,
                )
                .map_err(|e| anyhow::anyhow!("catching up after a rebuild: {e}"))?;
            let (next, changes) = journal::parse_read(&self.buffer[..n])?;
            position.next_usn = next;
            let drained = changes.is_empty();
            catch_up_records += changes.len() as u64;
            let groups = journal::group(changes);
            retries.apply(
                &mut store,
                &self.excludes,
                &mut self.disk,
                &mut stats,
                groups,
            );
            if store.needs_merge() {
                let merged = store.merged()?;
                store.install(merged);
            }
            if drained || position.next_usn >= target {
                break;
            }
        }
        while !retries.is_empty()
            && !retries.apply(
                &mut store,
                &self.excludes,
                &mut self.disk,
                &mut stats,
                Vec::new(),
            )
        {}
        // Complete up to the caught-up position, unless a change was left failing: then only up to the build's
        // own position, held there until those changes apply.
        let held = (!retries.is_empty()).then_some(built_at);
        let carried = retries.carried_over();
        let incomplete_build = build.unreadable_records > 0;
        store.set_position(completed_position(position, held, incomplete_build));
        let catch_up = catch_up_started.elapsed();
        let swap_started = Instant::now();
        let old = {
            let mut shared = self.shared.store.write().unwrap_or_else(|e| e.into_inner());
            std::mem::replace(&mut *shared, store)
        };
        drop(old);
        // A panic under the write lock poisons it; the store it guarded is gone now.
        self.shared.store.clear_poison();
        // The build's buffers and the old store are freed; let the heaps return their pages.
        os::release_free_heap();
        let times = RebuildTimes {
            total: started.elapsed(),
            catch_up,
            catch_up_records,
            swap: swap_started.elapsed(),
        };
        self.pending_rebuild = None;
        self.held = held;
        self.incomplete_build = incomplete_build;
        if let Some(saving) = &mut self.saving {
            saving.rebuilt(&self.shared);
        }
        self.position = position;
        self.stats = stats;
        self.retries = carried;
        if held.is_some() {
            self.backoff.repeated(Instant::now());
        }
        self.parse_failures.clear();
        let mut status = self.status();
        status.rebuilding = false;
        status.retrying = self.retries.len();
        status.incomplete = held.is_some() || incomplete_build;
        status.rebuilds += 1;
        status.position = Some(position);
        status.applied = self.stats.clone();
        status.last_build = Some(build);
        status.last_rebuild = Some(times);
        Ok(())
    }
}

/// What the store is complete up to after the follower applied everything before `follower`: nothing new while
/// a change waits for a retry (until it applies, the store is complete only up to where it was last marked,
/// and replaying from there converges), and `held` while a rebuild's failed catch-up holds it back.
fn completed_position(
    follower: Position,
    held: Option<Position>,
    retrying: bool,
) -> Option<Position> {
    if retrying {
        return None;
    }
    Some(held.unwrap_or(follower))
}

fn filetime_now() -> u64 {
    let since = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    FILETIME_UNIX_EPOCH
        + since.as_secs() * FILETIME_TICKS_PER_SECOND
        + since.subsec_nanos() as u64 / 100
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::apply::VolumeState;

    #[test]
    fn max_lag_counts_only_batches_after_the_startup_catch_up() {
        let ms = Duration::from_millis;
        // During the catch-up the max grows as usual (hours-old records after a reboot).
        let during = max_lag_after(Duration::ZERO, Some(Duration::from_secs(7200)), false);
        assert_eq!(during, Duration::from_secs(7200));
        // The batch that reaches the journal's end ends it, whatever its own lag.
        assert_eq!(max_lag_after(during, Some(ms(900)), true), Duration::ZERO);
        // Afterwards it is the largest lag since, and a batch with no records changes nothing.
        let after = max_lag_after(Duration::ZERO, Some(ms(160)), false);
        assert_eq!(max_lag_after(after, Some(ms(40)), false), ms(160));
        assert_eq!(max_lag_after(after, None, false), ms(160));
        assert_eq!(max_lag_after(after, Some(ms(250)), false), ms(250));
    }

    #[test]
    fn a_failed_catch_up_holds_the_store_at_the_build_until_the_next_rebuild() {
        let at = |next_usn| Position {
            journal_id: 7,
            next_usn,
        };
        let (built, caught_up, later) = (at(100), at(200), at(300));
        // The rebuild's catch-up left a change failing: the new store is marked at the build.
        let held = Some(built);
        assert_eq!(completed_position(caught_up, held, false), Some(built));
        // A good batch afterwards doesn't move it past the changes it misses.
        assert_eq!(completed_position(later, held, false), Some(built));
        // A change waiting for a retry leaves the mark alone.
        assert_eq!(completed_position(later, None, true), None);
        // After a clean rebuild the store follows the follower again.
        assert_eq!(completed_position(later, None, false), Some(later));
    }

    /// Links to the test file before the loop adds more. Hundreds of names do not fit in the file's record, so
    /// NTFS moves its `$ATTRIBUTE_LIST` into clusters of its own.
    const STARTING_LINKS: usize = 900;
    /// Links added one at a time, each read back at once. NTFS allows 1,023 per file.
    const ADDED_LINKS: usize = 20;

    /// Needs an elevated process and a folder on an NTFS volume: `cargo test -p scout-index -- --ignored`.
    /// Before the fix, a raw read of the list's clusters showed the list as it was before each added link.
    #[test]
    #[ignore = "makes a file with 900 hard links on a real volume"]
    fn a_file_with_hundreds_of_links_is_read_whole_after_each_new_link() {
        let root =
            std::env::temp_dir().join(format!("scout-index-links-test-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        let link = |i: usize| root.join(format!("l{i:04}"));
        std::fs::write(link(0), "x").unwrap();
        for i in 1..STARTING_LINKS {
            std::fs::hard_link(link(0), link(i)).unwrap();
        }
        let letter = root.to_string_lossy().chars().next().unwrap();
        os::enable_backup_privilege().unwrap();
        let mut disk = Disk::open(letter).unwrap();
        let reference = os::reference_of(&link(0));
        let mut names = || disk.record(reference).unwrap().unwrap().names.len();

        assert_eq!(names(), STARTING_LINKS);
        for added in 1..=ADDED_LINKS {
            std::fs::hard_link(link(0), link(STARTING_LINKS + added - 1)).unwrap();
            assert_eq!(names(), STARTING_LINKS + added, "after {added} more links");
        }
        std::fs::remove_dir_all(&root).unwrap();
    }
}
