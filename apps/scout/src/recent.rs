//! Retrieval for a search with a date word: read the index newest first, page by page, until the window's start.
//!
//! One pool of `MAX_POOL_SIZE` newest files is not enough: on a busy machine app caches alone fill it with
//! today's files, so a bare `yesterday` would find nothing. The native protocol has no date term, and its
//! `PagedSearch` and Everything's viewport offset both page, so one loop serves both backends and
//! `Search::keeps` stays the one date rule (shared with content search); Everything's `dm:` filter would
//! cover only one backend and add a second date rule to keep exact.
use crate::{
    Candidate,
    everything::Pool,
    index::Note,
    search::{Clock, Search},
};
use anyhow::Result;

/// Most pages read for one search. Pages are `pool_size` rows (10,000 by default), so this reaches the newest
/// 1,000,000 files. Measured on a laptop on 2026-11-16 (`live_page_depth` in `recent/tests.rs`): the start of
/// `yesterday` is 38,848 rows in (4 pages), of `week` 182,279 (19 pages), of `month` 842,892 (85 pages, mostly
/// build output). So 100 pages reach every window here. The cap only matters when few rows pass the filter (a
/// wildcard word), since the pool filling or an older row ends the read first; it bounds that read to about
/// 4 s here (all 85 pages took 3.8 s).
pub const MAX_DATE_PAGES: u32 = 100;

/// What a date search read.
pub struct Gathered {
    /// Rows inside the window, newest first, at most `pool_size`.
    pub files: Vec<Candidate>,
    /// Rows inside the window may remain unread: the pool filled, or the page cap came first.
    pub truncated: bool,
    /// The caveat from the last page.
    pub note: Option<Note>,
}

/// Read pages with `fetch(skip, cap)` (newest first) until a row is older than the window, the index runs out,
/// the kept rows fill `pool_size`, or `max_pages` pages are read. A row with no date doesn't end the read.
pub fn gather(
    search: &Search,
    clock: &Clock,
    pool_size: u32,
    max_pages: u32,
    mut fetch: impl FnMut(u32, u32) -> Result<Pool>,
) -> Result<Gathered> {
    let from = search.since.map_or(0, |since| since.window(clock).0);
    let mut files = Vec::new();
    let mut note = None;
    let mut skip = 0u32;
    let mut done = false;
    for _ in 0..max_pages {
        let page = fetch(skip, pool_size)?;
        note = page.note;
        let read = page.files.len() as u32;
        done = read < pool_size
            || u64::from(skip) + u64::from(read) >= u64::from(page.total)
            || page
                .files
                .iter()
                .any(|file| file.modified.is_some_and(|m| m < from));
        files.extend(
            page.files
                .into_iter()
                .filter(|file| search.keeps(&file.path, file.modified, clock)),
        );
        if done || files.len() >= pool_size as usize {
            break;
        }
        skip += read;
    }
    let truncated = files.len() > pool_size as usize || !done;
    files.truncate(pool_size as usize);
    Ok(Gathered {
        files,
        truncated,
        note,
    })
}

#[cfg(test)]
mod tests;
