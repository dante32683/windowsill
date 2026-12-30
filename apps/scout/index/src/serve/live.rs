//! The service's `Source`: one volume's `follow::Live`, unavailable until its first store is in, with the
//! freshness every results reply carries (plan.md stage 3, "Freshness") and the status reply's JSON.
use super::{ServerMemory, Source, Viewer, pages::Paging, write_results};
use crate::{
    follow::{Live, RebuildTimes, Status},
    journal::Position,
    os::{self, Volume},
    reader::ReadStats,
};
use scout_index_protocol::{ErrorCode, ErrorReply, Search, State, WAIT_CURRENT_LIMIT};
use serde_json::{Value, json};
use std::{
    sync::{Mutex, RwLock},
    time::{Duration, Instant},
};

/// Passes failed in a row before the index is reported stale: one or two failures are usually a busy file
/// or a cancelled call that the next pass fixes (`apply::MAX_APPLY_ATTEMPTS` is 3 for the same reason).
pub const STALE_AFTER_FAILURES: u32 = 3;
/// How long the follower may sit behind the journal's end with no progress before the index is stale. A
/// batch applies in milliseconds and even a large one in well under a second (`docs/performance.md`), so 5 s
/// behind with nothing applied means the follower is stuck.
pub const STALL_AFTER: Duration = Duration::from_secs(5);
/// How long a search waits for the follower to apply everything the journal held when the search began,
/// before deciding visibility from the folders' records instead of the store's security IDs. A batch applies
/// in milliseconds (`docs/performance.md`), so this is many batches.
pub const TRUST_WAIT: Duration = Duration::from_millis(250);
/// How often that wait looks at the follower's position.
const TRUST_POLL: Duration = Duration::from_millis(5);

/// What the source holds, in the order a service goes through it.
enum Index {
    /// The first build or load is running.
    Starting,
    /// The volume can't be indexed; the message says why.
    Failed(String),
    Running(Live),
    Stopping,
}

/// The watchdog's memory between checks: when it first saw the follower behind at its current progress,
/// and whether the follower has ever been at the journal's end.
#[derive(Default)]
pub struct Watch {
    behind_since: Option<(Instant, Option<Position>, Option<Instant>)>,
    reached_end: bool,
}

impl Watch {
    /// The state and lag to report, from the follower's status and the journal's end (None when it couldn't be
    /// read: then the follower's own failures say what's wrong). "Behind" is measured from the first check
    /// that saw it at this position and pass, so a volume idle for an hour isn't called stalled by the
    /// first query after a write.
    pub fn observe(
        &mut self,
        status: &Status,
        journal_end: Option<Position>,
        now: Instant,
    ) -> (State, u32) {
        let behind = match (status.position, journal_end) {
            (Some(at), Some(end)) => at.journal_id != end.journal_id || at.next_usn < end.next_usn,
            (None, Some(_)) => true,
            (_, None) => false,
        };
        let progress = (status.position, status.last_progress);
        let behind_for = if behind {
            let since = match self.behind_since {
                Some((since, position, pass)) if (position, pass) == progress => since,
                _ => now,
            };
            self.behind_since = Some((since, progress.0, progress.1));
            now.saturating_duration_since(since)
        } else {
            self.behind_since = None;
            self.reached_end = true;
            Duration::ZERO
        };
        let stale = status.stopped
            || status.rebuild_failing
            || status.consecutive_failures >= STALE_AFTER_FAILURES
            || status.incomplete
            // Changes that failed to apply wait for a retry, though the follower's position has moved past
            // them: the store misses them (a whole subtree, when a listing failed) until they apply
            // (review, index stage 3).
            || status.retrying > 0
            // A rebuild runs for seconds to a minute with no pass finished; its own failures are flagged.
            || (behind_for >= STALL_AFTER && !status.rebuilding);
        let state = if stale {
            State::Stale
        } else if status.rebuilding {
            State::Rebuilding
        } else if behind && !self.reached_end {
            State::CatchingUp
        } else {
            State::Ready
        };
        let lag = status.last_lag.max(behind_for);
        (state, u32::try_from(lag.as_millis()).unwrap_or(u32::MAX))
    }
}

/// One volume's index as the pipe serves it.
pub struct LiveSource {
    letter: char,
    started: Instant,
    index: RwLock<Index>,
    watch: Mutex<Watch>,
    /// For the watchdog's journal query; reopened after a failure.
    volume: Mutex<Option<Volume>>,
}

impl LiveSource {
    pub fn new(letter: char) -> Self {
        Self {
            letter,
            started: Instant::now(),
            index: RwLock::new(Index::Starting),
            watch: Mutex::new(Watch::default()),
            volume: Mutex::new(None),
        }
    }

    /// The first store is in: start answering.
    pub fn run(&self, live: Live) {
        *self.index.write().unwrap_or_else(|e| e.into_inner()) = Index::Running(live);
    }

    /// The first build failed; answer `Unavailable` with the reason.
    pub fn fail(&self, why: String) {
        *self.index.write().unwrap_or_else(|e| e.into_inner()) = Index::Failed(why);
    }

    /// Run `f` on the index when it is up.
    pub fn with_live<R>(&self, f: impl FnOnce(&Live) -> R) -> Option<R> {
        match &*self.index.read().unwrap_or_else(|e| e.into_inner()) {
            Index::Running(live) => Some(f(live)),
            _ => None,
        }
    }

    /// Stop answering and hand back the index to stop. Searches in progress finish first.
    pub fn take(&self) -> Option<Live> {
        let mut index = self.index.write().unwrap_or_else(|e| e.into_inner());
        match std::mem::replace(&mut *index, Index::Stopping) {
            Index::Running(live) => Some(live),
            _ => None,
        }
    }

    fn journal_end(&self) -> Option<Position> {
        let mut volume = self.volume.lock().unwrap_or_else(|e| e.into_inner());
        if volume.is_none() {
            *volume = Volume::open(self.letter).ok();
        }
        let journal = volume.as_ref()?.query_journal();
        match journal {
            Ok(Some(journal)) => Some(Position {
                journal_id: journal.id,
                next_usn: journal.next_usn,
            }),
            Ok(None) => None,
            Err(_) => {
                *volume = None;
                None
            }
        }
    }

    fn freshness(&self, status: &Status) -> (State, u32) {
        self.freshness_at(status, self.journal_end())
    }

    fn freshness_at(&self, status: &Status, end: Option<Position>) -> (State, u32) {
        let mut watch = self.watch.lock().unwrap_or_else(|e| e.into_inner());
        watch.observe(status, end, Instant::now())
    }
}

impl Source for LiveSource {
    fn search(
        &self,
        search: &Search,
        viewer: &Viewer<'_>,
        paging: Option<Paging<'_>>,
        frame: &mut Vec<u8>,
    ) -> Result<(), ErrorReply> {
        let index = self.index.read().unwrap_or_else(|e| e.into_inner());
        let live = match &*index {
            Index::Running(live) => live,
            Index::Starting => {
                return Err(ErrorReply::new(
                    ErrorCode::Unavailable,
                    scout_index_protocol::BUILDING_MESSAGE,
                ));
            }
            Index::Failed(why) => {
                return Err(ErrorReply::new(
                    ErrorCode::Unavailable,
                    format!("{}: can't be indexed: {why}", self.letter),
                ));
            }
            Index::Stopping => {
                return Err(ErrorReply::new(
                    ErrorCode::Unavailable,
                    "index service is stopping",
                ));
            }
        };
        // Past the limit, answer anyway: the reply's state and lag say how current it is.
        let current = !search.wait_current || live.wait_until_current(WAIT_CURRENT_LIMIT).is_ok();
        let end = self.journal_end();
        let (state, lag_ms) = self.freshness_at(&live.status(), end);
        let state = after_wait(state, current);
        // The store's security IDs are trusted only when the journal could be read and the store has applied
        // everything it held as this search began, with no change waiting for a retry: then every descriptor
        // change before the search is in the store (review, 2026-11-17).
        let applied = |status: &Status| {
            caught_up(status.position, end) && status.retrying == 0 && !status.incomplete
        };
        let waiting = Instant::now();
        while end.is_some()
            && state == State::Ready
            && !applied(&live.status())
            && waiting.elapsed() < TRUST_WAIT
        {
            std::thread::sleep(TRUST_POLL);
        }
        let status = live.status();
        let store = live.store();
        let ids_current =
            state == State::Ready && applied(&status) && caught_up(store.position(), end);
        let view = viewer.view(&store, ids_current);
        write_results(&store, search, &view, paging, state, lag_ms, frame)
    }

    fn status(&self, server: &ServerMemory, full: bool) -> String {
        let memory = os::process_memory().ok();
        let heaps = os::heap_totals();
        let index = self.index.read().unwrap_or_else(|e| e.into_inner());
        let volume = match &*index {
            Index::Starting => json!({ "letter": self.letter.to_string(), "index": "building" }),
            Index::Failed(why) => {
                json!({ "letter": self.letter.to_string(), "index": "failed", "error": why })
            }
            Index::Stopping => json!({ "letter": self.letter.to_string(), "index": "stopping" }),
            Index::Running(live) => {
                let status = live.status();
                let (state, lag_ms) = self.freshness(&status);
                let (entries, folders, delta, parts, mapped, mapped_bytes) = {
                    let store = live.store();
                    (
                        store.len(),
                        store.folder_count(),
                        store.delta_len(),
                        store.memory(),
                        store.base_is_mapped(),
                        store.mapped_bytes(),
                    )
                };
                let heap: usize = parts.iter().map(|&(_, bytes)| bytes).sum();
                let parts: serde_json::Map<String, Value> = parts
                    .into_iter()
                    .map(|(name, bytes)| (name.to_owned(), json!(bytes)))
                    .collect();
                json!({
                    "letter": self.letter.to_string(),
                    "index": "running",
                    "state": state_name(state),
                    "lag_ms": lag_ms,
                    "entries": entries,
                    "folders": folders,
                    "delta": delta,
                    "store_heap_bytes": heap,
                    "store_memory": parts,
                    "base_mapped": mapped,
                    "mapped_bytes": mapped_bytes,
                    "follow": follow_json(&status),
                })
            }
        };
        if !full {
            // Not an administrator: whether the index is usable, without counts, statistics, or memory, which
            // grow with files in folders the client may not list.
            let shown: serde_json::Map<String, Value> = ["letter", "index", "state", "lag_ms"]
                .into_iter()
                .filter_map(|key| Some((key.to_owned(), volume.get(key)?.clone())))
                .collect();
            return json!({
                "service_version": env!("CARGO_PKG_VERSION"),
                "protocol": scout_index_protocol::VERSION,
                "uptime_s": self.started.elapsed().as_secs(),
                "full": false,
                "volumes": [shown],
            })
            .to_string();
        }
        let json = json!({
            "service_version": env!("CARGO_PKG_VERSION"),
            "protocol": scout_index_protocol::VERSION,
            "uptime_s": self.started.elapsed().as_secs(),
            "full": true,
            "private_bytes": memory.map(|m| m.private_bytes),
            "peak_private_bytes": memory.map(|m| m.peak_private_bytes),
            "working_set": memory.map(|m| m.working_set),
            // Private bytes are the heaps' committed bytes plus what lies outside them (thread stacks, the
            // image's data, the system's own allocations); the store's parts and the server's buffers are
            // inside `heap_allocated` (performance.md, Memory budget).
            "memory": {
                "heaps": heaps.heaps,
                "heap_allocated": heaps.allocated,
                "heap_committed": heaps.committed,
                "outside_heaps": memory.map(|m| m.private_bytes.saturating_sub(heaps.committed)),
                "page_lists": server.page_lists,
                "reply_buffers": server.reply_buffers,
                "visibility": server.visibility,
                "follower_buffer": crate::follow::READ_BUFFER,
            },
            "volumes": [volume],
        });
        json.to_string()
    }
}

/// The state a search reports, given whether its `WAIT_CURRENT` wait (if it asked for one) saw the follower
/// current. One that didn't is stale whatever the watchdog says: its caller just changed a file and asked to
/// see it, and the index couldn't show it had (review, index stage 3), so the trial falls back.
/// Whether `at` has reached the journal `end` read before (same journal, at or past its next USN); false when
/// either is unknown.
fn caught_up(at: Option<Position>, end: Option<Position>) -> bool {
    match (at, end) {
        (Some(at), Some(end)) => at.journal_id == end.journal_id && at.next_usn >= end.next_usn,
        _ => false,
    }
}

fn after_wait(state: State, current: bool) -> State {
    if current { state } else { State::Stale }
}

pub fn state_name(state: State) -> &'static str {
    match state {
        State::Ready => "ready",
        State::CatchingUp => "catching up",
        State::Rebuilding => "rebuilding",
        State::Stale => "stale",
    }
}

fn ms(d: Duration) -> f64 {
    d.as_secs_f64() * 1000.0
}

fn position_json(p: &Position) -> Value {
    json!({ "journal_id": format!("{:#x}", p.journal_id), "next_usn": p.next_usn })
}

fn build_json(b: &ReadStats) -> Value {
    json!({
        "mft_bytes": b.mft_bytes,
        "records": b.records,
        "corrupt_records": b.corrupt_records,
        "unsigned_records": b.unsigned_records,
        "bitmap_error": b.bitmap_error,
        "repaired_records": b.repaired_records,
        "unreadable_records": b.unreadable_records,
        "read_and_parse_ms": ms(b.read_and_parse),
        "disk_read_ms": ms(b.disk_read),
        "slowest_read_ms": ms(b.slowest_read),
        "tree_and_sort_ms": ms(b.tree_and_sort),
        "entries": b.build.entries,
        "folders": b.build.folders,
        "excluded_folders": b.build.excluded_folders,
        "dropped_names": b.build.dropped_names,
    })
}

fn rebuild_json(r: &RebuildTimes) -> Value {
    json!({
        "total_ms": ms(r.total),
        "catch_up_ms": ms(r.catch_up),
        "catch_up_records": r.catch_up_records,
        "swap_ms": ms(r.swap),
    })
}

/// Every field of `follow::Status`, durations in milliseconds.
fn follow_json(s: &Status) -> Value {
    let a = &s.applied;
    json!({
        "position": s.position.as_ref().map(position_json),
        "applied": {
            "groups": a.groups,
            "reads_under_lock": a.reads_under_lock,
            "files_added": a.files_added,
            "files_removed": a.files_removed,
            "dates_changed": a.dates_changed,
            "sizes_changed": a.sizes_changed,
            "folders_added": a.folders_added,
            "folders_removed": a.folders_removed,
            "folders_moved": a.folders_moved,
            "folders_walked": a.folders_walked,
            "kept_for_holder": a.kept_for_holder,
            "unresolved_moves": a.unresolved_moves,
            "errors": a.errors,
            "last_error": a.last_error,
        },
        "batches": s.batches,
        "records": s.records,
        "last_lag_ms": ms(s.last_lag),
        "max_lag_ms": ms(s.max_lag),
        "merges": s.merges,
        "last_merge_ms": ms(s.last_merge),
        "last_progress_ms_ago": s.last_progress.map(|t| ms(t.elapsed())),
        "rebuilds": s.rebuilds,
        "last_gap": s.last_gap.map(|g| format!("{g:?}")),
        "rebuilding": s.rebuilding,
        "last_build": s.last_build.as_ref().map(build_json),
        "last_rebuild": s.last_rebuild.as_ref().map(rebuild_json),
        "errors": s.errors,
        "last_error": s.last_error,
        "panics": s.panics,
        "consecutive_failures": s.consecutive_failures,
        "retry_in_ms": ms(s.retry_in),
        "rebuild_failing": s.rebuild_failing,
        "stopped": s.stopped,
        "retrying": s.retrying,
        "incomplete": s.incomplete,
        "loaded": s.loaded.as_ref().map(|l| json!({
            "took_ms": ms(l.took),
            "bytes": l.bytes,
            "generation": l.generation,
            "position": position_json(&l.position),
        })),
        "load_rejected": s.load_rejected,
        "saves": s.saves,
        "last_save": s.last_save.as_ref().map(|v| json!({
            "locked_ms": ms(v.locked),
            "checked_ms": ms(v.checked),
            "took_ms": ms(v.took),
            "bytes": v.bytes,
            "generation": v.generation,
            "position": position_json(&v.position),
        })),
        "save_failures": s.save_failures,
        "last_save_error": s.last_save_error,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(usn: i64) -> Option<Position> {
        Some(Position {
            journal_id: 7,
            next_usn: usn,
        })
    }

    fn following(usn: i64) -> Status {
        Status {
            position: at(usn),
            last_lag: Duration::from_millis(12),
            ..Status::default()
        }
    }

    /// Stored security IDs are trusted only at or past a journal end that was read: an unreadable end, an
    /// unknown position, a position behind, or another journal all mean the records decide.
    #[test]
    fn stored_ids_need_a_read_journal_end_and_a_store_caught_up_to_it() {
        assert!(caught_up(at(200), at(200)));
        assert!(caught_up(at(300), at(200)));
        assert!(!caught_up(at(199), at(200)));
        assert!(!caught_up(at(200), None));
        assert!(!caught_up(None, at(200)));
        let other = Some(Position {
            journal_id: 8,
            next_usn: 500,
        });
        assert!(!caught_up(other, at(200)));
    }

    #[test]
    fn freshness_follows_the_watchdog_and_the_status_flags() {
        let t0 = Instant::now();
        let mut watch = Watch::default();
        // Loaded and behind: catching up, until it reaches the end once.
        assert_eq!(
            watch.observe(&following(100), at(200), t0),
            (State::CatchingUp, 12)
        );
        assert_eq!(watch.observe(&following(200), at(200), t0).0, State::Ready);
        // Behind again with no progress: ready, with the wait in the lag, then stale past `STALL_AFTER`.
        let t1 = t0 + Duration::from_secs(60);
        assert_eq!(
            watch.observe(&following(200), at(300), t1),
            (State::Ready, 12)
        );
        let t2 = t1 + Duration::from_secs(2);
        assert_eq!(
            watch.observe(&following(200), at(300), t2),
            (State::Ready, 2000)
        );
        let t3 = t1 + STALL_AFTER;
        assert_eq!(watch.observe(&following(200), at(300), t3).0, State::Stale);
        // Progress clears it.
        assert_eq!(watch.observe(&following(300), at(300), t3).0, State::Ready);
        // A replaced journal counts as behind.
        let replaced = Some(Position {
            journal_id: 8,
            next_usn: 0,
        });
        assert_eq!(watch.observe(&following(300), replaced, t3).0, State::Ready);
        assert_eq!(
            watch.observe(&following(300), replaced, t3 + STALL_AFTER).0,
            State::Stale
        );
        // The status flags.
        let flagged = |edit: fn(&mut Status)| {
            let mut status = following(300);
            edit(&mut status);
            Watch::default().observe(&status, at(300), t0).0
        };
        assert_eq!(flagged(|s| s.rebuilding = true), State::Rebuilding);
        let mut rebuilding = following(300);
        rebuilding.rebuilding = true;
        let mut watch = Watch::default();
        watch.observe(&rebuilding, at(400), t0);
        assert_eq!(
            watch.observe(&rebuilding, at(400), t0 + STALL_AFTER * 4).0,
            State::Rebuilding
        );
        assert_eq!(flagged(|s| s.stopped = true), State::Stale);
        assert_eq!(flagged(|s| s.rebuild_failing = true), State::Stale);
        assert_eq!(flagged(|s| s.incomplete = true), State::Stale);
        // Review (index stage 3), Medium: a failed change waiting for its retry left the state Ready.
        assert_eq!(flagged(|s| s.retrying = 1), State::Stale);
        assert_eq!(
            flagged(|s| s.consecutive_failures = STALE_AFTER_FAILURES - 1),
            State::Ready
        );
        assert_eq!(
            flagged(|s| s.consecutive_failures = STALE_AFTER_FAILURES),
            State::Stale
        );
        // An unreadable journal end leaves the follower's own flags to decide.
        assert_eq!(
            Watch::default().observe(&following(1), None, t0).0,
            State::Ready
        );
    }

    /// Review (index stage 3), Medium: a `WAIT_CURRENT` search that timed out still answered Ready.
    #[test]
    fn a_wait_that_runs_out_answers_stale() {
        for state in [
            State::Ready,
            State::CatchingUp,
            State::Rebuilding,
            State::Stale,
        ] {
            assert_eq!(after_wait(state, true), state);
            assert_eq!(after_wait(state, false), State::Stale);
        }
    }
}
