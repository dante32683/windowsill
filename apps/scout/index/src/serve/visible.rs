//! Per-user visibility: each client sees only entries in folders its user may list (windowsill
//! `docs/decisions.md`, 2026-11-16). The security model is in `docs/plan.md`, "Who sees what"; the costs in
//! `docs/performance.md`, Visibility.
//!
//! The rule: an entry is shown when every folder from the volume root down to its parent grants the client
//! `FILE_LIST_DIRECTORY`. Listing a folder is what reveals the names in it, so the parent decides, not the entry
//! (a folder the client can't list still shows by name in a parent it can). Requiring the whole chain also hides
//! the names of folders below one the client can't list, which a path would otherwise spell out.
//!
//! The check runs once per folder slot per client and is kept in `Decisions`, one byte a slot. A slot never
//! changes its parent (a moved folder gets fresh slots, `store.rs`), so a slot's decision covers its whole chain.
//! A client's first search starts a warm-up thread that decides every folder in slot order (parents first).
//! Folders with the same NTFS security ID share one descriptor, and the store keeps each folder's ID
//! (`Store::folder_security`), so the client's checker answers most folders from its cache by ID and the
//! warm-up makes one `AccessCheck` per distinct ID, within a second or two. Until it ends a search checks at
//! most `SEARCH_CHECKS` folders itself; folders past that count as hidden for that reply, which then says
//! `CatchingUp` instead of `Ready`. Decisions are dropped when the store's layout changes (a merge, load, or
//! rebuild renumbers slots); when the follower applies new security IDs (`Store::security_changes`) only those
//! folders and their subtrees are forgotten. The store's IDs are trusted only while the index is `Ready`; otherwise
//! checks read each folder's record and their decisions last `LIVE_DECISIONS_MAX_AGE`. Every `DECISIONS_MAX_AGE`
//! a revalidation decides everything again from the records. A check that fails hides the folder (fail closed)
//! and is logged once per client's decisions. The security model is in `docs/plan.md`, Who sees what.
use crate::{
    os,
    store::{NONE, Store},
};
use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicI64, AtomicU8, AtomicU64, AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

/// Clients whose decisions are kept at once: each holds one byte per folder slot (0.7 MiB on a desktop PC's C:). A
/// signed-in user's Scout and `ff`, an elevated shell, and an agent's SSH session are four.
pub const KEPT_CLIENTS: usize = 4;
/// Decisions older than this are made again. The journal reports every descriptor change, so this is only a
/// backstop for one it didn't.
pub const DECISIONS_MAX_AGE: Duration = Duration::from_secs(2 * 60 * 60);
/// Folder checks one search may make itself while its client's warm-up hasn't reached them. A fresh client's
/// checks cost up to about 100 µs each inside a search (each new security ID reads a descriptor), so this
/// keeps a first search within about 100 ms of its usual time (`docs/performance.md`, Visibility).
pub const SEARCH_CHECKS: i64 = 1_000;
/// How long decisions made while the index isn't current (`Visibility::view`, `ids_current` false) are kept.
/// Each was checked from the folder's record, but with the follower behind no change reaches them.
pub const LIVE_DECISIONS_MAX_AGE: Duration = Duration::from_secs(30);
/// The least time between two warm-ups of one client's decisions. Security changes reset only the changed
/// folders, which searches check themselves, so this bounds the background work a user can cause by changing
/// ACLs over and over: at most one warm-up per kept client per interval.
pub const WARM_UP_INTERVAL: Duration = Duration::from_secs(5);
/// Warm-up threads that may run at once across every client, counted before a warm-up copies the folder table
/// (16 B a folder), so evicted clients' threads still finishing count too. One past this starts nothing; the
/// next due search tries again.
pub const MAX_WARM_UPS: usize = 2;

/// `Decisions::states` values.
const UNKNOWN: u8 = 0;
const SHOWN: u8 = 1;
const HIDDEN: u8 = 2;

/// A folder to check: its volume, file reference (record number and sequence), and the security ID the store
/// holds for it (`Store::folder_security`, 0 when unknown).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Folder {
    pub volume: char,
    pub reference: u64,
    pub security: u32,
}

/// Checks whether a connection's client may list a folder. The service's reads the folder's descriptor and
/// calls `AccessCheck` with the client's token (`pipe::token_client`); tests inject their own.
pub trait Access: Send + Sync {
    /// Whether the client may list `folder`: Ok(false) when it may not or the folder is gone, Err with the
    /// reason when the check couldn't be made (the folder is then hidden).
    fn may_list(&self, folder: Folder) -> Result<bool, String>;

    /// Forget anything kept between checks (the service's answers by security ID), before a revalidation.
    fn renew(&self) {}
}

/// The connection's client as the server sees it: who it is for caching, and how to check its access.
pub struct Client {
    /// Everything about the client's token that an access check reads (`os::ClientToken::identity`). Two
    /// connections with the same identity share decisions and paged lists.
    pub identity: Arc<[u8]>,
    /// Whether the client's user is an administrator (Administrators in its token, enabled or deny-only):
    /// only then does a status reply carry the index's counts (`Source::status`).
    pub admin: bool,
    /// Whether the client's identity is its own (`os::ClientToken::shares_answers` false): such a client gets a
    /// new identity on every connection, so it is never warmed up, which reconnecting would otherwise repeat;
    /// its searches decide what they meet.
    pub unshared: bool,
    /// Shared with the warm-up thread, which may outlive the connection.
    pub access: Arc<dyn Access>,
}

/// One client's decisions for one store layout.
struct Decisions {
    /// Unique to these decisions (`grown` keeps it, since growing adds slots and changes none): with `epoch` it
    /// tells a kept page list whether the decisions it was filtered by still stand (`View::version`).
    serial: u64,
    layout: u64,
    /// The store's `security_changes` count these decisions are current for.
    generation: AtomicU64,
    made: Instant,
    states: Vec<AtomicU8>,
    /// Checks that failed, and whether the first was logged.
    failures: AtomicU64,
    logged: AtomicBool,
    /// Set when newer decisions replace these, so their warm-up stops.
    retired: AtomicBool,
    /// Bumped by every `reset`: a warm-up started before it stops, and undoes the slot it was setting.
    epoch: AtomicU64,
    /// Held by `reset` and by a warm-up publishing a decision, so a warm-up's result lands only in the epoch it
    /// was computed in: never after a reset that invalidated it, not even for a moment.
    publishing: Mutex<()>,
    /// Whether a warm-up thread is deciding these, and whether one decided every slot since the last reset.
    warming: AtomicBool,
    complete: AtomicBool,
}

impl Decisions {
    fn new(layout: u64, generation: u64, slots: usize) -> Self {
        static SERIALS: AtomicU64 = AtomicU64::new(0);
        Self {
            serial: SERIALS.fetch_add(1, Ordering::Relaxed),
            layout,
            generation: AtomicU64::new(generation),
            made: Instant::now(),
            states: (0..slots).map(|_| AtomicU8::new(UNKNOWN)).collect(),
            failures: AtomicU64::new(0),
            logged: AtomicBool::new(false),
            retired: AtomicBool::new(false),
            epoch: AtomicU64::new(0),
            publishing: Mutex::new(()),
            warming: AtomicBool::new(false),
            complete: AtomicBool::new(false),
        }
    }

    /// The same decisions with room for `slots`: folders added since keep the store's layout. The old ones'
    /// warm-up stops; the slots it hadn't reached are checked by searches, or by the next warm-up.
    fn grown(&self, slots: usize) -> Self {
        let states = (0..slots)
            .map(|i| AtomicU8::new(self.state(i as u32)))
            .collect();
        Self {
            serial: self.serial,
            layout: self.layout,
            generation: AtomicU64::new(self.generation()),
            made: self.made,
            states,
            failures: AtomicU64::new(self.failures.load(Ordering::Relaxed)),
            logged: AtomicBool::new(self.logged.load(Ordering::Relaxed)),
            retired: AtomicBool::new(false),
            epoch: AtomicU64::new(0),
            publishing: Mutex::new(()),
            warming: AtomicBool::new(false),
            complete: AtomicBool::new(false),
        }
    }

    fn generation(&self) -> u64 {
        self.generation.load(Ordering::SeqCst)
    }

    fn state(&self, slot: u32) -> u8 {
        self.states
            .get(slot as usize)
            .map_or(UNKNOWN, |s| s.load(Ordering::SeqCst))
    }

    fn set(&self, slot: u32, state: u8) {
        if let Some(s) = self.states.get(slot as usize) {
            s.store(state, Ordering::SeqCst);
        }
    }

    /// Forget the decisions for `changed` folders and every folder below them, which their security ID changes
    /// may have changed, and make these current for `generation`. A running warm-up stops first (`epoch`).
    fn reset(&self, changed: &[u32], store: &Store, generation: u64) {
        let _publishing = self.publishing.lock().unwrap_or_else(|e| e.into_inner());
        self.epoch.fetch_add(1, Ordering::SeqCst);
        self.complete.store(false, Ordering::SeqCst);
        let slots = self.states.len().min(store.folder_parent.len());
        let mut below = vec![false; slots];
        for &slot in changed {
            if let Some(b) = below.get_mut(slot as usize) {
                *b = true;
            }
        }
        // A parent's slot is below its children's, so one forward pass marks every subtree.
        for slot in 0..slots {
            let parent = store.folder_parent[slot];
            if !below[slot] && parent != NONE && below.get(parent as usize) == Some(&true) {
                below[slot] = true;
            }
            if below[slot] {
                self.set(slot as u32, UNKNOWN);
            }
        }
        self.generation.store(generation, Ordering::SeqCst);
    }

    /// A warm-up's result for `slot`, computed in `epoch`: set only if no reset came since. False when one did.
    fn publish(&self, slot: u32, state: u8, epoch: u64) -> bool {
        let _publishing = self.publishing.lock().unwrap_or_else(|e| e.into_inner());
        let current = self.epoch.load(Ordering::SeqCst) == epoch;
        if current {
            self.set(slot, state);
        }
        current
    }

    /// Mark these complete if no reset came since `epoch`.
    fn finish(&self, epoch: u64) -> bool {
        let _publishing = self.publishing.lock().unwrap_or_else(|e| e.into_inner());
        let current = self.epoch.load(Ordering::SeqCst) == epoch;
        if current {
            self.complete.store(true, Ordering::SeqCst);
        }
        current
    }

    /// Check one folder, hiding it when the check fails; logs the first failure.
    fn check(&self, access: &dyn Access, folder: Folder, slot: u32, log: fn(&str)) -> bool {
        match access.may_list(folder) {
            Ok(allowed) => allowed,
            Err(why) => {
                self.failures.fetch_add(1, Ordering::Relaxed);
                if !self.logged.swap(true, Ordering::Relaxed) {
                    log(&format!(
                        "visibility: hiding folder slot {slot} ({:#x}) from a client, its access check failed: \
                         {why} (later failures for this client are counted, not logged)",
                        folder.reference
                    ));
                }
                false
            }
        }
    }

    fn retire(&self) {
        self.retired.store(true, Ordering::Relaxed);
    }
}

struct Kept {
    identity: Arc<[u8]>,
    /// The first connection's checker, kept for every later connection of the same identity, so its cache of
    /// answers by security ID outlives both the connection and the decisions.
    access: Arc<dyn Access>,
    /// Made from the store's security IDs, for requests while the index is current.
    decisions: Arc<Decisions>,
    /// Being made again from the folders' records once `decisions` reach the maximum age; replaces them when
    /// its warm-up ends.
    next: Option<Arc<Decisions>>,
    /// Made from the folders' records, for requests while the index isn't current (`View::ids_current`).
    live: Option<Arc<Decisions>>,
    /// When the store's security IDs were last checked against the folders' records for this client: its
    /// first view (`Visibility::validated`, so a client evicted and kept again inherits it), then the start of
    /// each finished revalidation. Nothing else moves it, so no reset or replacement of `decisions` can put a
    /// revalidation off.
    validated: Instant,
    /// `Client::unshared`: never warmed up.
    unshared: bool,
    /// When the last warm-up of `decisions` started (`WARM_UP_INTERVAL`).
    last_warm: Option<Instant>,
    used: Instant,
}

/// Every kept client's decisions, shared by the pipe instances.
pub struct Visibility {
    kept: Mutex<Vec<Kept>>,
    max_age: Duration,
    log: fn(&str),
    /// Whether new decisions start a warm-up thread; tests that count checks turn it off.
    warm: bool,
    /// Checks one search may make itself (`SEARCH_CHECKS`; tests lower it).
    search_checks: i64,
    /// The start of the latest finished revalidation of any client, or when this was made: what a newly kept
    /// client's `Kept::validated` starts from.
    validated: Mutex<Instant>,
    /// Warm-up threads running now (`MAX_WARM_UPS`).
    workers: Arc<AtomicUsize>,
}

impl Visibility {
    /// `log` gets one line per client's decisions when a check fails, and one when a warm-up ends.
    pub fn new(log: fn(&str)) -> Self {
        Self::with(log, DECISIONS_MAX_AGE, true)
    }

    /// As `new`, with another maximum age, and without the warm-up when `warm` is false (tests and
    /// `examples/visibility.rs` count the checks searches make on their own).
    pub fn with(log: fn(&str), max_age: Duration, warm: bool) -> Self {
        Self {
            kept: Mutex::new(Vec::new()),
            max_age,
            log,
            warm,
            search_checks: SEARCH_CHECKS,
            validated: Mutex::new(Instant::now()),
            workers: Arc::default(),
        }
    }

    /// What `client` may see of `store`. `ids_current` says whether the store's folder security IDs can be
    /// trusted: the follower is caught up and following (`State::Ready`). When they can't, every folder is
    /// checked from its record and the answers are kept only `LIVE_DECISIONS_MAX_AGE`.
    pub fn view<'a>(&self, client: &'a Client, store: &'a Store, ids_current: bool) -> View<'a> {
        let mut kept = self.kept.lock().unwrap_or_else(|e| e.into_inner());
        let at = match kept.iter().position(|k| k.identity == client.identity) {
            Some(i) => i,
            None => {
                // An unshared client has a new identity on every connection (`Token::identity`), so unshared
                // clients take turns in one slot, and are the first to go when the slots are full: a loop of them
                // can't push out other users' warmed decisions.
                let unshared = kept.iter().position(|k| k.unshared);
                let full = kept.len() >= KEPT_CLIENTS;
                let victim = if client.unshared && unshared.is_some() {
                    unshared
                } else if full {
                    unshared.or_else(|| (0..kept.len()).min_by_key(|&i| kept[i].used))
                } else {
                    None
                };
                if let Some(victim) = victim {
                    let evicted = kept.swap_remove(victim);
                    evicted.decisions.retire();
                    if let Some(next) = evicted.next {
                        next.retire();
                    }
                }
                kept.push(Kept {
                    identity: client.identity.clone(),
                    access: client.access.clone(),
                    decisions: Arc::new(Decisions::new(
                        store.layout(),
                        store.security_changes(),
                        store.folders.len(),
                    )),
                    next: None,
                    live: None,
                    validated: *self.validated.lock().unwrap_or_else(|e| e.into_inner()),
                    unshared: client.unshared,
                    last_warm: None,
                    used: Instant::now(),
                });
                kept.len() - 1
            }
        };
        let k = &mut kept[at];
        k.used = Instant::now();
        let stored = ids_current.then(|| self.stored(k, store));
        // Past twice the age the stored IDs haven't been checked against the records (the revalidation couldn't
        // start or keep up): decide from the records, as when the index is behind, until one finishes.
        let validated = k.validated.elapsed() < 2 * self.max_age;
        let ids_current = ids_current && validated;
        let decisions = match stored {
            Some(stored) if validated => stored,
            _ => live(k, store),
        };
        View {
            store,
            volume: volume_letter(store),
            access: k.access.clone(),
            decisions,
            ids_current,
            log: self.log,
            checks_left: AtomicI64::new(self.search_checks),
            incomplete: AtomicBool::new(false),
        }
    }

    /// `k`'s decisions from the store's security IDs, brought up to date with `store`: a finished
    /// revalidation swapped in, changed folders reset or everything made again, grown to the store's slots, and
    /// warm-ups started as due.
    fn stored(&self, k: &mut Kept, store: &Store) -> Arc<Decisions> {
        let layout = store.layout();
        let generation = store.security_changes();
        let slots = store.folders.len();
        if k.next
            .as_ref()
            .is_some_and(|next| next.complete.load(Ordering::SeqCst))
            && let Some(next) = k.next.take()
        {
            k.decisions.retire();
            k.validated = next.made;
            let mut latest = self.validated.lock().unwrap_or_else(|e| e.into_inner());
            *latest = (*latest).max(next.made);
            k.decisions = next;
        }
        let mut fresh = k.decisions.layout != layout;
        if !fresh && k.decisions.generation() != generation {
            match store.security_changed_since(k.decisions.generation()) {
                Some(changed) => {
                    k.decisions.reset(&changed, store, generation);
                    if let Some(next) = &k.next {
                        next.reset(&changed, store, generation);
                    }
                }
                None => fresh = true,
            }
        }
        if let Some(next) = &k.next
            && (fresh || next.layout != layout)
        {
            next.retire();
            k.next = None;
        }
        if fresh {
            k.decisions.retire();
            k.decisions = Arc::new(Decisions::new(layout, generation, slots));
        }
        if k.decisions.states.len() < slots {
            k.decisions.retire();
            k.decisions = Arc::new(k.decisions.grown(slots));
        }
        if self.warm && !k.unshared {
            if k.validated.elapsed() >= self.max_age && k.next.is_none() {
                // Revalidate: forget the answers by ID and decide every folder again from its record, not the
                // store's ID, so a binding the follower missed is caught within the age. The old decisions
                // serve until it ends.
                k.access.renew();
                let next = Arc::new(Decisions::new(layout, generation, slots));
                warm_up(
                    &next,
                    store,
                    k.access.clone(),
                    self.log,
                    &self.workers,
                    Ids::Records,
                );
                k.next = Some(next);
            }
            let due = k
                .last_warm
                .is_none_or(|at| at.elapsed() >= WARM_UP_INTERVAL);
            let idle = |d: &Decisions| {
                !d.complete.load(Ordering::SeqCst) && !d.warming.load(Ordering::SeqCst)
            };
            if due && idle(&k.decisions) {
                k.last_warm = Some(Instant::now());
                warm_up(
                    &k.decisions,
                    store,
                    k.access.clone(),
                    self.log,
                    &self.workers,
                    Ids::Store,
                );
            } else if due && let Some(next) = k.next.as_ref().filter(|n| idle(n)) {
                // A reset stopped the revalidation: go on with it.
                k.last_warm = Some(Instant::now());
                warm_up(
                    next,
                    store,
                    k.access.clone(),
                    self.log,
                    &self.workers,
                    Ids::Records,
                );
            }
        }
        k.decisions.clone()
    }
}

/// `k`'s decisions from the folders' records, for a store whose IDs may be behind: kept only
/// `LIVE_DECISIONS_MAX_AGE`, and never warmed up (searches decide what they meet, within their budget).
fn live(k: &mut Kept, store: &Store) -> Arc<Decisions> {
    let layout = store.layout();
    let generation = store.security_changes();
    let slots = store.folders.len();
    let current = k.live.as_ref().is_some_and(|d| {
        d.layout == layout
            && d.generation() == generation
            && d.made.elapsed() < LIVE_DECISIONS_MAX_AGE
    });
    if !current {
        k.live = Some(Arc::new(Decisions::new(layout, generation, slots)));
    }
    let decisions = k
        .live
        .get_or_insert_with(|| Arc::new(Decisions::new(layout, generation, slots)));
    if decisions.states.len() < slots {
        *decisions = Arc::new(decisions.grown(slots));
    }
    decisions.clone()
}

impl Visibility {
    /// Where the visibility lines go.
    pub fn log(&self) -> fn(&str) {
        self.log
    }

    /// Heap bytes of the kept decisions.
    pub fn bytes(&self) -> usize {
        let kept = self.kept.lock().unwrap_or_else(|e| e.into_inner());
        kept.iter()
            .flat_map(|k| [Some(&k.decisions), k.next.as_ref(), k.live.as_ref()])
            .flatten()
            .map(|d| d.states.capacity())
            .sum()
    }

    #[cfg(test)]
    pub(crate) fn kept(&self) -> usize {
        self.kept.lock().unwrap_or_else(|e| e.into_inner()).len()
    }

    /// The state of every slot in the first kept client's decisions.
    #[cfg(test)]
    fn states(&self) -> Vec<u8> {
        let kept = self.kept.lock().unwrap_or_else(|e| e.into_inner());
        (0..kept[0].decisions.states.len() as u32)
            .map(|s| kept[0].decisions.state(s))
            .collect()
    }
}

/// The drive letter of `store`'s volume ("C:" gives 'C').
fn volume_letter(store: &Store) -> char {
    store.volume.chars().next().unwrap_or('?')
}

/// What the warm-up needs of the store, copied under the caller's read lock so the checks run without it:
/// 16 bytes a folder slot (11 MB on a desktop PC's C:), freed when the warm-up ends.
struct Folders {
    volume: char,
    parents: Vec<u32>,
    /// 0 for a dead slot.
    references: Vec<u64>,
    securities: Vec<u32>,
}

/// Decide every folder slot of `store` for `decisions` on a background thread at below-normal priority, in slot
/// order, which puts a parent before its children: a folder is shown when its parent is and its own check
/// passes, and nothing below a hidden folder is checked. Most checks are answered by the client's cache of
/// security IDs (`pipe::token_client`), so a warm-up makes one `AccessCheck` per distinct ID, about 2,400 on
/// a desktop PC's C: (`docs/performance.md`, Visibility). A slot a search decided meanwhile is left as it is.
fn warm_up(
    decisions: &Arc<Decisions>,
    store: &Store,
    access: Arc<dyn Access>,
    log: fn(&str),
    workers: &Arc<AtomicUsize>,
    ids: Ids,
) {
    if workers.fetch_add(1, Ordering::SeqCst) >= MAX_WARM_UPS {
        workers.fetch_sub(1, Ordering::SeqCst);
        return;
    }
    // Counts this warm-up until its thread ends (or never starts), however it ends.
    let worker = Worker(workers.clone());
    let live = |s: usize| store.folders[s] != NONE;
    let folders = Folders {
        volume: volume_letter(store),
        parents: store.folder_parent.clone(),
        references: (0..store.folders.len())
            .map(|s| {
                if live(s) {
                    store.folder_reference[s]
                } else {
                    0
                }
            })
            .collect(),
        securities: match ids {
            Ids::Store => store.folder_security.clone(),
            Ids::Records => vec![0; store.folders.len()],
        },
    };
    let epoch = decisions.epoch.load(Ordering::SeqCst);
    decisions.warming.store(true, Ordering::SeqCst);
    let decisions = decisions.clone();
    let stopped = move |d: &Decisions| {
        d.retired.load(Ordering::Relaxed) || d.epoch.load(Ordering::SeqCst) != epoch
    };
    let thread_decisions = decisions.clone();
    let spawned = std::thread::Builder::new()
        .name("scout-index visibility".into())
        .spawn(move || {
            let _worker = worker;
            let decisions = thread_decisions;
            os::lower_thread_priority();
            let start = Instant::now();
            let mut finished = true;
            for slot in 0..folders.references.len() as u32 {
                if stopped(&decisions) {
                    finished = false;
                    break;
                }
                let reference = folders.references[slot as usize];
                if reference == 0 || decisions.state(slot) != UNKNOWN {
                    continue;
                }
                let parent = folders.parents[slot as usize];
                let above = parent == NONE || decisions.state(parent) == SHOWN;
                let folder = Folder {
                    volume: folders.volume,
                    reference,
                    security: folders.securities[slot as usize],
                };
                let shown = above && decisions.check(&*access, folder, slot, log);
                // A reset since this thread's copy came from newer IDs: its result is dropped, not published.
                if !decisions.publish(slot, if shown { SHOWN } else { HIDDEN }, epoch) {
                    finished = false;
                    break;
                }
            }
            if finished && decisions.finish(epoch) {
                log(&format!(
                    "visibility: a client's {} folders decided in {:.1} s from {} ({} failed checks)",
                    folders.references.len(),
                    start.elapsed().as_secs_f64(),
                    match ids {
                        Ids::Store => "the store's security IDs",
                        Ids::Records => "their records (revalidation)",
                    },
                    decisions.failures.load(Ordering::Relaxed)
                ));
            }
            decisions.warming.store(false, Ordering::SeqCst);
        });
    if let Err(e) = spawned {
        decisions.warming.store(false, Ordering::SeqCst);
        // Searches still check what they meet, within their budget.
        log(&format!("visibility: couldn't start a warm-up thread: {e}"));
    }
}

/// One running warm-up in `Visibility::workers`, released when dropped.
struct Worker(Arc<AtomicUsize>);

impl Drop for Worker {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

/// Where a warm-up takes each folder's security ID from.
#[derive(Clone, Copy)]
enum Ids {
    /// `Store::folder_security`, current while the follower is.
    Store,
    /// The folder's file record, read for each folder: what a revalidation trusts.
    Records,
}

/// One request's view of the store: decides, and remembers, which folders' entries the client may see.
pub struct View<'a> {
    store: &'a Store,
    volume: char,
    access: Arc<dyn Access>,
    decisions: Arc<Decisions>,
    /// Whether the store's security IDs are trusted (`Visibility::view`); when not, each check reads the
    /// folder's record.
    ids_current: bool,
    log: fn(&str),
    /// Checks this request may still make itself (`SEARCH_CHECKS`).
    checks_left: AtomicI64,
    /// Set when a folder went unchecked because the budget ran out: the reply may miss shown entries.
    incomplete: AtomicBool,
}

impl View<'_> {
    /// Whether entries whose parent is folder `slot` are shown: the slot and every folder above it may be
    /// listed. Unknown slots on the way up are checked top down, and none below a hidden one is checked.
    pub fn shows(&self, slot: u32) -> bool {
        match self.decisions.state(slot) {
            SHOWN => return true,
            HIDDEN => return false,
            _ => {}
        }
        let mut unknown = Vec::new();
        let mut above = true;
        let mut at = slot;
        loop {
            match self.decisions.state(at) {
                SHOWN => break,
                HIDDEN => {
                    above = false;
                    break;
                }
                _ => unknown.push(at),
            }
            let parent = self.store.folder_parent[at as usize];
            if parent == NONE {
                break;
            }
            at = parent;
        }
        for &folder in unknown.iter().rev() {
            if !above {
                self.decisions.set(folder, HIDDEN);
                continue;
            }
            if self.checks_left.fetch_sub(1, Ordering::Relaxed) <= 0 {
                // Out of checks: hidden for this reply only, and left for the warm-up.
                self.incomplete.store(true, Ordering::Relaxed);
                return false;
            }
            let target = Folder {
                volume: self.volume,
                reference: self.store.folder_reference[folder as usize],
                security: if self.ids_current {
                    self.store.folder_security[folder as usize]
                } else {
                    0
                },
            };
            above = self
                .decisions
                .check(&*self.access, target, folder, self.log);
            self.decisions
                .set(folder, if above { SHOWN } else { HIDDEN });
        }
        above
    }

    /// Whether every folder this request met was decided: false when the check budget ran out, so the reply
    /// may lack entries the client may see (it says `CatchingUp`).
    pub fn complete(&self) -> bool {
        !self.incomplete.load(Ordering::Relaxed)
    }

    /// Which decisions this view decides by, and how many resets they had: a kept page list is valid only
    /// for the version it was made under.
    pub fn version(&self) -> (u64, u64) {
        (
            self.decisions.serial,
            self.decisions.epoch.load(Ordering::SeqCst),
        )
    }

    /// Whether this view trusted the store's security IDs (`Visibility::view`).
    pub fn ids_current(&self) -> bool {
        self.ids_current
    }

    /// Checks that failed in this client's decisions so far.
    pub fn failures(&self) -> u64 {
        self.decisions.failures.load(Ordering::Relaxed)
    }
}

/// Every folder listable: for tests that serve a fixed store.
#[cfg(test)]
pub(crate) struct ShowAll;

#[cfg(test)]
impl Access for ShowAll {
    fn may_list(&self, _folder: Folder) -> Result<bool, String> {
        Ok(true)
    }
}

/// A client named `identity` that may list every folder.
#[cfg(test)]
pub(crate) fn shows_all(identity: &str) -> Client {
    Client {
        identity: identity.as_bytes().into(),
        admin: false,
        unshared: false,
        access: Arc::new(ShowAll),
    }
}

#[cfg(test)]
mod tests;
