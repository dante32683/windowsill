//! Read-only access to Windows' own toast store, `wpndatabase.db`: which toasts exist, each
//! toast's notifier, and its XML payload (where a toast's picture path lives). The picture read is
//! ported from ToastPictures.cs.
//!
//! The SQLite calls go through `winsqlite3.dll`, which ships with Windows, so Banners carries no
//! SQLite of its own. Only the small `Store` and `Query` wrappers below touch raw pointers; the
//! public functions read as plain Rust. Every failure returns `None`: callers treat the store as
//! a best-effort shortcut and fall back to the notification listener.
use banners::toast_payload;
use std::{
    collections::HashSet,
    ffi::{CStr, CString, c_char, c_int, c_void},
    path::PathBuf,
    ptr,
    time::Duration,
};

/// How long a query waits for Windows to release its write lock before giving up.
const BUSY_TIMEOUT_MS: c_int = 100;
/// Windows writes the toast's row a moment after the listener reports the toast, so a notifier
/// or picture lookup retries for up to about a third of a second (8 tries, 40 ms apart).
const STORE_TRIES: u32 = 8;
const STORE_RETRY_DELAY: Duration = Duration::from_millis(40);

/// The store's folder, `%LOCALAPPDATA%\Microsoft\Windows\Notifications`. Windows writes `wpndatabase.db` and its
/// `-wal` there on every toast change, which is what the listener watches.
pub fn folder() -> Option<PathBuf> {
    Some(
        super::paths::data()
            .parent()?
            .join(r"Microsoft\Windows\Notifications"),
    )
}
/// Whether a changed file in `folder()` (lowercased) is one Windows writes a toast change to. The `-shm` index is
/// left out: readers, Banners' own poll included, touch it too.
pub fn is_store_file(name: &str) -> bool {
    name == "wpndatabase.db" || name == "wpndatabase.db-wal"
}

pub fn toast_ids() -> Option<HashSet<u32>> {
    let store = Store::open()?;
    let mut query = store.query(c"SELECT Id FROM Notification WHERE Type = 'toast'")?;
    let mut ids = HashSet::new();
    while let Some(row) = query.next_row()? {
        // Ids are u32 in the WinRT API. A row outside that range can't be a toast we track.
        if let Ok(id) = u32::try_from(row.int(0)) {
            ids.insert(id);
        }
    }
    Some(ids)
}

/// The picture a toast carries, once Windows has written it, within the size limit.
pub fn picture(id: u32) -> Option<Vec<u8>> {
    for attempt in 0..STORE_TRIES {
        if let Some(xml) = payload(id) {
            let path = toast_payload::picture_path(&xml)?;
            // Check the size before reading, so an oversized file is never loaded.
            let size = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
            if (1..=toast_payload::MAX_PICTURE_BYTES as u64).contains(&size)
                && let Ok(bytes) = std::fs::read(&path)
                && bytes.len() <= toast_payload::MAX_PICTURE_BYTES
                && toast_payload::is_picture(&bytes)
            {
                return Some(bytes);
            }
        }
        // No sleep after the last attempt: nothing would read the result of the wait.
        if attempt + 1 < STORE_TRIES {
            std::thread::sleep(STORE_RETRY_DELAY);
        }
    }
    None
}

/// The notifier (`NotificationHandler.PrimaryId`) a toast was filed under, once Windows has written the toast, with
/// the same retries as `picture`. For an Edge site this is the site's own notifier, while the listener reports only
/// Edge's AUMID.
pub fn notifier(id: u32) -> Option<String> {
    for attempt in 0..STORE_TRIES {
        if let Some(notifier) = handler(id) {
            return Some(notifier);
        }
        if attempt + 1 < STORE_TRIES {
            std::thread::sleep(STORE_RETRY_DELAY);
        }
    }
    None
}

fn handler(id: u32) -> Option<String> {
    let store = Store::open()?;
    let mut query = store.query(
        c"SELECT h.PrimaryId FROM Notification n JOIN NotificationHandler h ON n.HandlerId = h.RecordId \
          WHERE n.Id = ?1 AND n.Type = 'toast'",
    )?;
    query.bind_int(1, i64::from(id))?;
    let row = query.next_row()??;
    String::from_utf8(row.blob(0)?.to_vec())
        .ok()
        .filter(|s| !s.is_empty())
}

fn payload(id: u32) -> Option<String> {
    let store = Store::open()?;
    let mut query =
        store.query(c"SELECT Payload FROM Notification WHERE Id = ?1 AND Type = 'toast'")?;
    query.bind_int(1, i64::from(id))?;
    let row = query.next_row()??;
    String::from_utf8(row.blob(0)?.to_vec()).ok()
}

// ---- Thin safe wrappers over the SQLite C API --------------------------------------------------

/// Result codes and flags from sqlite3.h.
const SQLITE_OK: c_int = 0;
const SQLITE_ROW: c_int = 100;
const SQLITE_DONE: c_int = 101;
const SQLITE_OPEN_READONLY: c_int = 0x1;
/// Passed as a string length, tells SQLite to read up to the NUL terminator.
const NUL_TERMINATED: c_int = -1;

#[link(name = "winsqlite3")]
unsafe extern "C" {
    fn sqlite3_open_v2(
        path: *const c_char,
        db: *mut *mut c_void,
        flags: c_int,
        vfs: *const c_char,
    ) -> c_int;
    fn sqlite3_close(db: *mut c_void) -> c_int;
    fn sqlite3_busy_timeout(db: *mut c_void, ms: c_int) -> c_int;
    fn sqlite3_prepare_v2(
        db: *mut c_void,
        sql: *const c_char,
        len: c_int,
        statement: *mut *mut c_void,
        tail: *mut *const c_char,
    ) -> c_int;
    fn sqlite3_bind_int64(stmt: *mut c_void, index: c_int, value: i64) -> c_int;
    fn sqlite3_step(stmt: *mut c_void) -> c_int;
    fn sqlite3_column_blob(stmt: *mut c_void, column: c_int) -> *const u8;
    fn sqlite3_column_bytes(stmt: *mut c_void, column: c_int) -> c_int;
    fn sqlite3_column_int64(stmt: *mut c_void, column: c_int) -> i64;
    fn sqlite3_finalize(stmt: *mut c_void) -> c_int;
}

/// An open, read-only connection to the toast store. Closed on drop.
struct Store(*mut c_void);

impl Store {
    fn open() -> Option<Self> {
        let path = folder()?.join("wpndatabase.db");
        let path = CString::new(path.to_string_lossy().as_bytes()).ok()?;
        let mut raw = ptr::null_mut();
        // SAFETY: valid NUL-terminated path and out pointer. SQLite may hand back a handle even
        // on failure, so wrap it first and let Drop close it either way.
        let status =
            unsafe { sqlite3_open_v2(path.as_ptr(), &mut raw, SQLITE_OPEN_READONLY, ptr::null()) };
        let store = Store(raw);
        if status != SQLITE_OK {
            return None;
        }
        // SAFETY: the handle is open.
        unsafe { sqlite3_busy_timeout(store.0, BUSY_TIMEOUT_MS) };
        Some(store)
    }

    fn query(&self, sql: &CStr) -> Option<Query<'_>> {
        let mut raw = ptr::null_mut();
        // SAFETY: open handle, NUL-terminated SQL, valid out pointer.
        let status = unsafe {
            sqlite3_prepare_v2(
                self.0,
                sql.as_ptr(),
                NUL_TERMINATED,
                &mut raw,
                ptr::null_mut(),
            )
        };
        (status == SQLITE_OK).then_some(Query {
            raw,
            _store: std::marker::PhantomData,
        })
    }
}

impl Drop for Store {
    fn drop(&mut self) {
        // SAFETY: closing a handle from sqlite3_open_v2 (null is a no-op).
        unsafe { sqlite3_close(self.0) };
    }
}

/// A prepared statement. It borrows its `Store`, so it can't outlive the connection.
struct Query<'a> {
    raw: *mut c_void,
    _store: std::marker::PhantomData<&'a Store>,
}

impl Query<'_> {
    fn bind_int(&mut self, index: c_int, value: i64) -> Option<()> {
        // SAFETY: live statement; SQLite checks the index.
        (unsafe { sqlite3_bind_int64(self.raw, index, value) } == SQLITE_OK).then_some(())
    }

    /// `Some(Some(row))` for each row, `Some(None)` when the results end, `None` on an error.
    fn next_row(&mut self) -> Option<Option<Row<'_>>> {
        // SAFETY: live statement.
        match unsafe { sqlite3_step(self.raw) } {
            SQLITE_ROW => Some(Some(Row(self.raw, std::marker::PhantomData))),
            SQLITE_DONE => Some(None),
            _ => None,
        }
    }
}

impl Drop for Query<'_> {
    fn drop(&mut self) {
        // SAFETY: finalizing a statement from sqlite3_prepare_v2.
        unsafe { sqlite3_finalize(self.raw) };
    }
}

/// The current row. It borrows the query, so it is gone before the next step.
struct Row<'a>(*mut c_void, std::marker::PhantomData<&'a mut ()>);

impl Row<'_> {
    fn int(&self, column: c_int) -> i64 {
        // SAFETY: the statement is on a row.
        unsafe { sqlite3_column_int64(self.0, column) }
    }

    fn blob(&self, column: c_int) -> Option<&[u8]> {
        // SAFETY: the statement is on a row. SQLite keeps the bytes valid until the next step,
        // which the borrow on `Row` enforces.
        unsafe {
            let bytes = sqlite3_column_blob(self.0, column);
            let len = usize::try_from(sqlite3_column_bytes(self.0, column)).ok()?;
            (!bytes.is_null() && len > 0).then(|| std::slice::from_raw_parts(bytes, len))
        }
    }
}

#[cfg(test)]
mod tests {
    /// Live check against this machine's toast store: `cargo test -- --ignored`.
    #[test]
    #[ignore]
    fn reads_the_live_toast_store() {
        let ids = super::toast_ids().expect("wpndatabase.db should be readable");
        println!("{} toasts", ids.len());
    }

    #[test]
    fn only_the_database_and_its_log_count_as_store_writes() {
        assert!(super::is_store_file("wpndatabase.db"));
        assert!(super::is_store_file("wpndatabase.db-wal"));
        assert!(!super::is_store_file("wpndatabase.db-shm"));
        assert!(!super::is_store_file("wpnprmry.tmp"));
        assert!(!super::is_store_file("wpnidm\\image.png"));
    }
}
