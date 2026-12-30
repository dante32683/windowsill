//! The page cache behind paged searches (kind 3, `SEARCH_FROM`). Content search reads a whole match set one page
//! at a time; without this cache each page reran the search and picked `skip + cap` ids, so the 27 pages of a
//! whole-drive set cost 5.7 to 6.0 s of a 6.1 to 6.7 s scan on a desktop PC (`docs/content-search-plan.md`). Now the
//! first page keeps the whole ordered id list, and a request that continues where its last reply stopped takes
//! its rows from that list.
//!
//! Ids keep naming the same entries while the store keeps its layout (`Store::layout`). A merge, a load, or a
//! rebuild renumbers them and starts a new layout, which misses the cache: that page reruns the search, as
//! every page did before. Within a layout an entry can be removed (it is passed over, since its folder slots may
//! be dead) or get a new date (it keeps its place). So a long read sees the set as it was at its first page,
//! minus what was removed since; files added since are not in it. A rerun page has the same limits the other
//! way round (`PagedSearch` in the protocol crate).
//!
//! A list holds only the ids its client may see (`visible.rs`), and is kept for that client's token identity,
//! not its user SID, so an elevated and an unelevated window of one user never share one. It is also kept only
//! for the store's count of folder security changes (`Store::security_changes`) it was made under: a change
//! may hide ids further down the list, which its total would still count. And it is valid only for the client's
//! decisions it was filtered by (`View::version`: a revalidation or a reset may hide more), and only while the
//! store's security IDs are trusted.
use super::{
    ErrorReply, ResultsWriter, Search, State, Store, View, search_shown, visible_state, write_row,
};
use std::{
    sync::{
        Arc, Mutex, MutexGuard,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

/// Lists kept at once, so two users' content searches don't evict each other. Each list is 4 bytes per match:
/// about 1 MiB for a whole-drive content search on a desktop PC (267,630 files), 13.6 MiB at most on its 3.4 million
/// entries.
const KEPT: usize = 2;
/// A list unused this long is dropped by the sweeper thread (`PageCache::start_sweeper`), or sooner by the next
/// paged request. A content search asks for its next page as soon
/// as its readers start on the one before (`apps/scout/src/content/files.rs`), well within this.
const IDLE: Duration = Duration::from_secs(30);

/// One paged search's ordered ids and how far its client has read them.
struct List {
    /// The client's token identity (`Client::identity`).
    client: Vec<u8>,
    search: Search,
    /// The store's layout and security change count the list was made under (`Version`).
    version: Version,
    ids: Vec<u32>,
    /// The next id to send.
    position: usize,
    /// Rows sent so far: the `skip` the request continuing this list carries.
    sent: u64,
    /// Removed entries passed over, left out of the total so `MORE` clears with the last row.
    dropped: u64,
    used: Instant,
}

/// The kept lists, shared by every pipe instance and by the sweeper thread.
struct Inner {
    lists: Mutex<Vec<List>>,
    /// How long a list may sit unused.
    idle: Duration,
    /// Whether a sweeper thread is running. It runs only while a list is kept, so an idle service has no timer.
    sweeping: AtomicBool,
}

impl Inner {
    fn lock(&self) -> MutexGuard<'_, Vec<List>> {
        self.lists.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Drop lists unused for `idle` as of `now`; the time until the next one expires, if any remain.
    fn expire(&self, lists: &mut Vec<List>, now: Instant) -> Option<Duration> {
        lists.retain(|l| now.duration_since(l.used) < self.idle);
        lists
            .iter()
            .map(|l| (l.used + self.idle).saturating_duration_since(now))
            .min()
    }
}

/// The kept lists.
pub struct PageCache {
    inner: Arc<Inner>,
}

impl Default for PageCache {
    fn default() -> Self {
        Self::with_idle(IDLE)
    }
}

impl PageCache {
    fn with_idle(idle: Duration) -> Self {
        Self {
            inner: Arc::new(Inner {
                lists: Mutex::new(Vec::new()),
                idle,
                sweeping: AtomicBool::new(false),
            }),
        }
    }

    /// Take out the list that `client`'s `search` at `skip` continues, if one is kept for `version`. Drops lists
    /// idle past `IDLE`, lists of another store version, and this client's lists made under other decisions
    /// (other clients' decisions have versions of their own).
    fn take(&self, client: &[u8], search: &Search, skip: u64, version: Version) -> Option<List> {
        let mut lists = self.inner.lock();
        let store = |v: &Version| (v.0, v.1);
        lists.retain(|l| {
            store(&l.version) == store(&version) && (l.client != client || l.version == version)
        });
        self.inner.expire(&mut lists, Instant::now());
        let at = lists
            .iter()
            .position(|l| l.client == client && l.sent == skip && l.search == *search)?;
        Some(lists.swap_remove(at))
    }

    /// Keep `list` for its next page, replacing the least recently used beyond `KEPT`.
    fn put(&self, mut list: List) {
        list.used = Instant::now();
        let mut lists = self.inner.lock();
        // A client that started its search over leaves the old list behind; the new one replaces it.
        lists.retain(|l| !(l.client == list.client && l.search == list.search));
        if lists.len() >= KEPT
            && let Some(oldest) = (0..lists.len()).min_by_key(|&i| lists[i].used)
        {
            lists.swap_remove(oldest);
        }
        lists.push(list);
        // Held across the call, so a sweeper that just found the cache empty can't exit unseen.
        self.start_sweeper();
    }

    /// Make sure a thread is waiting to drop the kept lists when they expire. A client that read part of a set and
    /// left (a cancelled content search) sends no further request to trigger the drop, and a list is up to
    /// 13.6 MiB. The thread sleeps until the next expiry and ends when nothing is kept.
    fn start_sweeper(&self) {
        if self.inner.sweeping.swap(true, Ordering::SeqCst) {
            return;
        }
        let inner = self.inner.clone();
        let spawned = std::thread::Builder::new()
            .name("scout-index pages".into())
            .spawn(move || {
                let mut wait = inner.idle;
                loop {
                    std::thread::sleep(wait);
                    let mut lists = inner.lock();
                    match inner.expire(&mut lists, Instant::now()) {
                        Some(next) => wait = next,
                        None => {
                            inner.sweeping.store(false, Ordering::SeqCst);
                            return;
                        }
                    }
                }
            });
        if spawned.is_err() {
            // Without the thread the next request still drops what expired.
            self.inner.sweeping.store(false, Ordering::SeqCst);
        }
    }

    /// Heap bytes of the kept lists' ids.
    pub fn bytes(&self) -> usize {
        self.inner
            .lock()
            .iter()
            .map(|l| l.ids.capacity() * size_of::<u32>())
            .sum()
    }

    #[cfg(test)]
    pub(crate) fn kept(&self) -> usize {
        self.inner.lock().len()
    }
}

/// A store's layout, its count of folder security changes, and the client's decisions and their resets
/// (`View::version`): a kept list is valid for one.
type Version = (u64, u64, (u64, u64));

/// Which client asked for a page (its token identity), and where in its search the page starts.
pub struct Paging<'a> {
    pub cache: &'a PageCache,
    pub client: &'a [u8],
    pub skip: u64,
}

/// Write one page of `search` into `frame`: from the kept list when the request continues one, otherwise from a
/// fresh search, whose list is kept when rows remain after this page.
pub(super) fn write_page(
    store: &Store,
    search: &Search,
    view: &View<'_>,
    paging: Paging<'_>,
    state: State,
    lag_ms: u32,
    frame: &mut Vec<u8>,
) -> Result<(), ErrorReply> {
    let version = (store.layout(), store.security_changes(), view.version());
    // A list is continued only under the decisions it was made with, and while the stored IDs are trusted.
    let kept = view
        .ids_current()
        .then(|| {
            paging
                .cache
                .take(paging.client, search, paging.skip, version)
        })
        .flatten();
    let mut list = match kept {
        Some(list) => list,
        None => {
            // Every shown match, in order: `usize::MAX` keeps them all.
            let (mut ids, _total) = search_shown(store, search, view, usize::MAX)?;
            // The list may be kept for minutes; a newest-first one comes back with up to twice its length in
            // capacity (the delta's matches are appended to the base's).
            ids.shrink_to_fit();
            let position = usize::try_from(paging.skip)
                .unwrap_or(usize::MAX)
                .min(ids.len());
            List {
                client: paging.client.to_owned(),
                search: search.clone(),
                version,
                ids,
                position,
                sent: paging.skip,
                dropped: 0,
                used: Instant::now(),
            }
        }
    };
    let mut writer = ResultsWriter::new(frame, state, lag_ms);
    while list.position < list.ids.len() && writer.rows() < search.cap {
        let id = list.ids[list.position];
        let entry = store.entry(id);
        // A kept list was filtered at its first page; checking again costs one lookup a row and keeps a folder
        // hidden since (its decisions dropped and made again) out of the later pages.
        let hidden = entry.parent != crate::store::NONE && !view.shows(entry.parent);
        if entry.is_deleted() || hidden {
            list.dropped += 1;
        } else if !write_row(&mut writer, store, id) {
            break;
        }
        list.position += 1;
    }
    let rows = u64::from(writer.rows());
    list.sent += rows;
    // Sent plus still to send, so `finish` sets `MORE` exactly when ids remain.
    let total = (list.ids.len() as u64).saturating_sub(list.dropped);
    writer.set_state(visible_state(state, view));
    writer.finish(total, paging.skip);
    // A list made while the client's folders weren't all decided may lack shown ids, and one made while the index
    // is behind may outlive a change nobody applied: the next page searches again rather than continue either.
    if list.position < list.ids.len() && view.complete() && view.ids_current() {
        paging.cache.put(list);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        serve::{Visibility, visible::shows_all},
        store::tests::sample,
    };
    use scout_index_protocol::{HEADER_BYTES, Header, Kind, Order, Results};

    fn every(cap: u32) -> Search {
        Search {
            wait_current: false,
            order: Order::Name,
            kind: Kind::Any,
            cap,
            terms: Vec::new(),
            size: None,
        }
    }

    fn decode(frame: &[u8]) -> Results {
        let header = Header::from_bytes(frame[..HEADER_BYTES].try_into().unwrap()).unwrap();
        Results::decode(header.flags, &frame[HEADER_BYTES..]).unwrap()
    }

    thread_local! {
        /// One test's decisions, kept across its pages as the server keeps them (tests run a thread each).
        static VISIBILITY: Visibility = Visibility::with(
            super::super::no_log,
            crate::serve::visible::DECISIONS_MAX_AGE,
            false,
        );
    }

    fn page(store: &Store, cache: &PageCache, user: &str, skip: u64, cap: u32) -> Results {
        VISIBILITY.with(|visibility| page_trusted(visibility, store, cache, user, skip, cap, true))
    }

    fn page_trusted(
        visibility: &Visibility,
        store: &Store,
        cache: &PageCache,
        user: &str,
        skip: u64,
        cap: u32,
        ids_current: bool,
    ) -> Results {
        let client = shows_all(user);
        let view = visibility.view(&client, store, ids_current);
        let mut frame = Vec::new();
        let paging = Paging {
            cache,
            client: user.as_bytes(),
            skip,
        };
        write_page(
            store,
            &every(cap),
            &view,
            paging,
            State::Ready,
            0,
            &mut frame,
        )
        .unwrap();
        decode(&frame)
    }

    fn whole(store: &Store) -> Results {
        let visibility = Visibility::new(super::super::no_log);
        let client = shows_all("whole");
        let view = visibility.view(&client, store, true);
        let mut frame = Vec::new();
        super::super::write_results(store, &every(100), &view, None, State::Ready, 0, &mut frame)
            .unwrap();
        decode(&frame)
    }

    fn paths(results: &Results) -> Vec<String> {
        results.rows.iter().map(|r| r.path.clone()).collect()
    }

    /// The rest of `user`'s set, three rows a page, after the `skip` rows it has read.
    fn read_rest(store: &Store, cache: &PageCache, user: &str, skip: usize) -> Vec<String> {
        let mut read = Vec::new();
        loop {
            let results = page(store, cache, user, (skip + read.len()) as u64, 3);
            read.extend(results.rows.into_iter().map(|r| r.path));
            if !results.more {
                return read;
            }
        }
    }

    #[test]
    fn kept_pages_join_into_the_whole_set_and_the_list_goes_with_the_last_page() {
        let store = sample();
        let cache = PageCache::default();
        let full = whole(&store);
        assert!(full.rows.len() > 6, "the sample needs three pages");
        let first = page(&store, &cache, "u", 0, 3);
        assert_eq!(first.total, full.total);
        assert!(first.more);
        assert_eq!(cache.kept(), 1);
        let mut joined = paths(&first);
        joined.extend(read_rest(&store, &cache, "u", joined.len()));
        assert_eq!(joined, paths(&full));
        assert_eq!(cache.kept(), 0);
    }

    #[test]
    fn an_entry_removed_between_pages_is_passed_over_and_more_still_clears() {
        let mut store = sample();
        let cache = PageCache::default();
        let full = paths(&whole(&store));
        let first = paths(&page(&store, &cache, "u", 0, 3));
        // A file the first page didn't send.
        let gone = store
            .ids()
            .find(|&id| {
                let path = store.full_path(id);
                !store.entry(id).is_directory() && !first.contains(&path) && full.contains(&path)
            })
            .unwrap();
        let gone_path = store.full_path(gone);
        store.remove_file(gone);
        store.settle();
        let mut joined = first.clone();
        joined.extend(read_rest(&store, &cache, "u", first.len()));
        let expected: Vec<String> = full.into_iter().filter(|p| *p != gone_path).collect();
        assert_eq!(joined, expected);
        assert_eq!(cache.kept(), 0);
    }

    #[test]
    fn a_merge_renumbers_the_ids_so_the_next_page_reruns_the_search() {
        let mut store = sample();
        let cache = PageCache::default();
        page(&store, &cache, "u", 0, 3);
        let merged = store.merged().unwrap();
        store.install(merged);
        let rerun = page(&store, &PageCache::default(), "u", 3, 3);
        let after = page(&store, &cache, "u", 3, 3);
        assert_eq!(after.rows, rerun.rows);
        assert_eq!(after.more, rerun.more);
    }

    /// Review: after a folder security change a kept list's total still counted ids hidden further down.
    #[test]
    fn a_folder_security_change_drops_the_kept_lists() {
        let mut store = sample();
        let cache = PageCache::default();
        page(&store, &cache, "u", 0, 3);
        assert_eq!(cache.kept(), 1);
        store.set_folder_security(crate::store::ROOT_SLOT, 0x4242);
        page(&store, &cache, "u", 3, 3);
        assert_eq!(cache.kept(), 1, "the old list dropped, a fresh one kept");
        let lists = cache.inner.lock();
        assert_eq!(lists[0].version.1, store.security_changes());
    }

    /// Second review: a list made under trusted IDs isn't continued while they aren't.
    #[test]
    fn a_list_is_not_continued_while_the_stored_ids_are_untrusted() {
        let store = sample();
        let cache = PageCache::default();
        page(&store, &cache, "u", 0, 3);
        assert_eq!(cache.kept(), 1);
        VISIBILITY.with(|v| page_trusted(v, &store, &cache, "u", 3, 3, false));
        assert_eq!(cache.kept(), 1, "kept, not taken");
        // Continued again once trusted: the same list.
        page(&store, &cache, "u", 3, 3);
        assert_eq!(cache.kept(), 1);
        assert_eq!(cache.inner.lock()[0].sent, 6);
    }

    #[test]
    fn a_request_that_does_not_continue_a_list_gets_a_fresh_page() {
        let store = sample();
        let cache = PageCache::default();
        let full = paths(&whole(&store));
        page(&store, &cache, "u", 0, 3);
        // Not where the list stopped (3): answered from a fresh search, rows 1 to 3.
        assert_eq!(paths(&page(&store, &cache, "u", 1, 3)), full[1..4]);
        // Another user's request at 3 doesn't take this user's list.
        assert_eq!(paths(&page(&store, &cache, "v", 3, 3)), full[3..6]);
        assert_eq!(cache.kept(), 2);
        // Past the end: no rows, nothing more, nothing kept.
        let past = page(&store, &cache, "w", 50, 3);
        assert!(past.rows.is_empty() && !past.more);
        assert_eq!(cache.kept(), 2);
    }

    #[test]
    fn at_most_kept_lists_stay() {
        let store = sample();
        let cache = PageCache::default();
        for user in ["a", "b", "c"] {
            page(&store, &cache, user, 0, 3);
        }
        assert_eq!(cache.kept(), KEPT);
        // "a" was the least recently used, so its next page is a fresh search, which still answers right.
        let full = paths(&whole(&store));
        assert_eq!(paths(&page(&store, &cache, "a", 3, 3)), full[3..6]);
    }

    #[test]
    fn an_idle_list_is_released_without_another_request() {
        let store = sample();
        let cache = PageCache::with_idle(Duration::from_millis(50));
        page(&store, &cache, "u", 0, 3);
        assert_eq!(cache.kept(), 1);
        // No further request: the sweeper alone drops it.
        let deadline = Instant::now() + crate::UNHURRIED;
        while cache.kept() > 0 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(cache.kept(), 0);
        // The sweeper ended, and a later list starts a new one.
        let end = Instant::now() + crate::UNHURRIED;
        while cache.inner.sweeping.load(Ordering::SeqCst) && Instant::now() < end {
            std::thread::sleep(Duration::from_millis(10));
        }
        page(&store, &cache, "u", 0, 3);
        assert_eq!(cache.kept(), 1);
        let deadline = Instant::now() + crate::UNHURRIED;
        while cache.kept() > 0 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(cache.kept(), 0);
    }

    #[test]
    fn expire_reports_when_the_next_list_goes() {
        let store = sample();
        let cache = PageCache::default();
        page(&store, &cache, "u", 0, 3);
        let mut lists = cache.inner.lock();
        let used = lists[0].used;
        assert!(cache.inner.expire(&mut lists, used + IDLE / 2).is_some());
        assert_eq!(cache.inner.expire(&mut lists, used + IDLE), None);
        assert!(lists.is_empty());
    }
}
