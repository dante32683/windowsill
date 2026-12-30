//! The few SQLite calls the database viewer needs, over `winsqlite3.dll`, which ships with Windows (Banners binds
//! the same DLL for its toast store). The DLL is loaded on the first database preview, not linked: Peep runs all
//! day and most days never opens a database.
//!
//! Everything unsafe is in this file. A [`Database`] opens a file read-only and immutable, so SQLite takes no lock
//! and never creates a `-wal` or `-shm` file beside it, and it stops any statement that runs past a deadline.

use std::{
    ffi::{CStr, CString, c_char, c_int, c_void},
    mem, ptr,
    sync::OnceLock,
    time::Instant,
};
use windows::{
    Win32::System::LibraryLoader::{GetProcAddress, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW},
    core::{PCSTR, w},
};

// Result codes, flags, and limits from sqlite3.h.
const SQLITE_OK: c_int = 0;
const SQLITE_ROW: c_int = 100;
const SQLITE_DONE: c_int = 101;
const SQLITE_OPEN_READONLY: c_int = 0x0000_0001;
const SQLITE_OPEN_URI: c_int = 0x0000_0040;
const SQLITE_OPEN_NOMUTEX: c_int = 0x0000_8000;
const SQLITE_NULL: c_int = 5;
/// Passed as a length, tells SQLite to read up to the NUL terminator.
const NUL_TERMINATED: c_int = -1;
const SQLITE_LIMIT_LENGTH: c_int = 0;
/// `sqlite3_db_config` options that make a hostile schema less able to do anything: no unsafe SQL functions from
/// a view or trigger (`TRUSTED_SCHEMA` off) and no writes to the schema itself (`DEFENSIVE` on).
const SQLITE_DBCONFIG_DEFENSIVE: c_int = 1010;
const SQLITE_DBCONFIG_TRUSTED_SCHEMA: c_int = 1017;
/// The longest string, blob, or row SQLite will handle on this connection. A row over it is an error (`TOOBIG`)
/// instead of a gigabyte read into memory for a preview.
const MAX_VALUE_BYTES: c_int = 4 * 1024 * 1024;
/// SQLite calls the deadline check once per this many virtual machine instructions.
const PROGRESS_INTERVAL_OPS: c_int = 1000;

type ProgressFn = unsafe extern "C" fn(*mut c_void) -> c_int;

/// The DLL's functions, by their C names. A pointer is only called through the wrappers below.
struct Api {
    open_v2: unsafe extern "C" fn(*const c_char, *mut *mut c_void, c_int, *const c_char) -> c_int,
    close: unsafe extern "C" fn(*mut c_void) -> c_int,
    limit: unsafe extern "C" fn(*mut c_void, c_int, c_int) -> c_int,
    db_config: unsafe extern "C" fn(*mut c_void, c_int, ...) -> c_int,
    progress_handler: unsafe extern "C" fn(*mut c_void, c_int, Option<ProgressFn>, *mut c_void),
    prepare_v2: unsafe extern "C" fn(*mut c_void, *const c_char, c_int, *mut *mut c_void, *mut *const c_char) -> c_int,
    step: unsafe extern "C" fn(*mut c_void) -> c_int,
    finalize: unsafe extern "C" fn(*mut c_void) -> c_int,
    column_type: unsafe extern "C" fn(*mut c_void, c_int) -> c_int,
    column_text: unsafe extern "C" fn(*mut c_void, c_int) -> *const u8,
    column_bytes: unsafe extern "C" fn(*mut c_void, c_int) -> c_int,
    column_int64: unsafe extern "C" fn(*mut c_void, c_int) -> i64,
    #[cfg(test)]
    exec: unsafe extern "C" fn(*mut c_void, *const c_char, *const c_void, *mut c_void, *mut *mut c_char) -> c_int,
}

/// The function `name` from `module`, as the pointer type `F`.
///
/// # Safety
/// `F` must be the function pointer type the C function really has.
unsafe fn symbol<F: Copy>(module: windows::Win32::Foundation::HMODULE, name: &CStr) -> Option<F> {
    assert_eq!(mem::size_of::<F>(), mem::size_of::<usize>());
    // SAFETY: the module is loaded and the name is NUL-terminated.
    let address = unsafe { GetProcAddress(module, PCSTR(name.as_ptr().cast())) }?;
    // SAFETY: a function pointer and `F` are the same size (asserted), and the caller vouches for the type.
    Some(unsafe { mem::transmute_copy::<_, F>(&address) })
}

/// The loaded library, or None when this Windows doesn't have it.
fn api() -> Option<&'static Api> {
    static API: OnceLock<Option<Api>> = OnceLock::new();
    API.get_or_init(load).as_ref()
}

fn load() -> Option<Api> {
    // SAFETY: loading a system DLL by name, from System32 only.
    let module = unsafe { LoadLibraryExW(w!("winsqlite3.dll"), None, LOAD_LIBRARY_SEARCH_SYSTEM32) }.ok()?;
    macro_rules! get {
        ($name:literal) => {
            // SAFETY: each field's type is the C signature of the function it is named for (sqlite3.h).
            unsafe { symbol(module, $name) }?
        };
    }
    Some(Api {
        open_v2: get!(c"sqlite3_open_v2"),
        close: get!(c"sqlite3_close"),
        limit: get!(c"sqlite3_limit"),
        db_config: get!(c"sqlite3_db_config"),
        progress_handler: get!(c"sqlite3_progress_handler"),
        prepare_v2: get!(c"sqlite3_prepare_v2"),
        step: get!(c"sqlite3_step"),
        finalize: get!(c"sqlite3_finalize"),
        column_type: get!(c"sqlite3_column_type"),
        column_text: get!(c"sqlite3_column_text"),
        column_bytes: get!(c"sqlite3_column_bytes"),
        column_int64: get!(c"sqlite3_column_int64"),
        #[cfg(test)]
        exec: get!(c"sqlite3_exec"),
    })
}

/// Why a call failed. The viewer treats every kind alike (the file falls back to hex), so there is nothing to tell.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Failed;

/// `file:///C:/dir/name.db?mode=ro&immutable=1` for a local drive path; None for anything else (a UNC path, a
/// relative one). `immutable=1` is what keeps SQLite from locking the file or opening its write-ahead log.
fn immutable_uri(path: &std::path::Path) -> Option<CString> {
    let text = path.to_str()?;
    let text = text.strip_prefix(r"\\?\").unwrap_or(text);
    let bytes = text.as_bytes();
    let on_a_drive = bytes.len() > 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' && matches!(bytes[2], b'\\' | b'/');
    if !on_a_drive {
        return None;
    }
    let mut uri = String::from("file:///");
    for byte in text.bytes() {
        match byte {
            b'\\' => uri.push('/'),
            b'/' | b':' | b'-' | b'_' | b'.' | b'~' => uri.push(byte as char),
            _ if byte.is_ascii_alphanumeric() => uri.push(byte as char),
            // Everything else, `?` and `#` and `%` included, as its UTF-8 bytes, so it can't end the path early.
            _ => uri.push_str(&format!("%{byte:02X}")),
        }
    }
    uri.push_str("?mode=ro&immutable=1");
    CString::new(uri).ok()
}

/// An open database. Closed on drop. It is used on the one thread that opened it.
pub(crate) struct Database {
    api: &'static Api,
    raw: *mut c_void,
    /// What the progress callback reads. Boxed so its address stays put when the `Database` moves.
    deadline: Box<Instant>,
}

/// Called by SQLite every `PROGRESS_INTERVAL_OPS` instructions: nonzero ends the running statement.
unsafe extern "C" fn past_deadline(context: *mut c_void) -> c_int {
    // SAFETY: the context is the `Database`'s boxed deadline, which outlives the handler (cleared before drop).
    let deadline = unsafe { *context.cast::<Instant>() };
    c_int::from(Instant::now() >= deadline)
}

impl Database {
    /// Opens `path` read-only and immutable. Statements that run past `deadline` are cut off.
    pub fn open(path: &std::path::Path, deadline: Instant) -> Result<Database, Failed> {
        let api = api().ok_or(Failed)?;
        let uri = immutable_uri(path).ok_or(Failed)?;
        let mut raw = ptr::null_mut();
        // SAFETY: a NUL-terminated URI and a valid out pointer. SQLite can return a handle even when it fails, so
        // it is wrapped before the status is checked and closed by `Drop` either way.
        let status = unsafe {
            (api.open_v2)(uri.as_ptr(), &mut raw, SQLITE_OPEN_READONLY | SQLITE_OPEN_URI | SQLITE_OPEN_NOMUTEX, ptr::null())
        };
        let mut database = Database { api, raw, deadline: Box::new(deadline) };
        if status != SQLITE_OK || raw.is_null() {
            return Err(Failed);
        }
        // SAFETY: the handle is open. The configuration calls may fail on an old library, which only means less
        // hardening, so their results are not checked. The callback's context is the boxed deadline.
        unsafe {
            (api.limit)(raw, SQLITE_LIMIT_LENGTH, MAX_VALUE_BYTES);
            (api.db_config)(raw, SQLITE_DBCONFIG_DEFENSIVE, 1 as c_int, ptr::null_mut::<c_int>());
            (api.db_config)(raw, SQLITE_DBCONFIG_TRUSTED_SCHEMA, 0 as c_int, ptr::null_mut::<c_int>());
            (api.progress_handler)(
                raw,
                PROGRESS_INTERVAL_OPS,
                Some(past_deadline),
                ptr::from_mut(&mut *database.deadline).cast(),
            );
        }
        Ok(database)
    }

    /// Whether the deadline has passed, so results may be incomplete.
    pub fn expired(&self) -> bool {
        Instant::now() >= *self.deadline
    }

    pub fn query(&self, sql: &str) -> Result<Statement<'_>, Failed> {
        let sql = CString::new(sql).map_err(|_| Failed)?;
        let mut raw = ptr::null_mut();
        // SAFETY: an open handle, NUL-terminated SQL, and valid out pointers.
        let status = unsafe { (self.api.prepare_v2)(self.raw, sql.as_ptr(), NUL_TERMINATED, &mut raw, ptr::null_mut()) };
        if status != SQLITE_OK || raw.is_null() {
            return Err(Failed);
        }
        Ok(Statement { api: self.api, raw, database: std::marker::PhantomData })
    }
}

impl Drop for Database {
    fn drop(&mut self) {
        // SAFETY: closing a handle from `sqlite3_open_v2` (null is a no-op). The handler is removed first because
        // its context is freed with `self`.
        unsafe {
            (self.api.progress_handler)(self.raw, 0, None, ptr::null_mut());
            (self.api.close)(self.raw);
        }
    }
}

/// A prepared statement; it borrows its database, so it can't outlive the connection.
pub(crate) struct Statement<'a> {
    api: &'static Api,
    raw: *mut c_void,
    database: std::marker::PhantomData<&'a Database>,
}

impl Statement<'_> {
    /// Moves to the next row: Ok(true) on a row, Ok(false) at the end, Err on any error (an interrupted or
    /// corrupt statement included).
    pub fn next_row(&mut self) -> Result<bool, Failed> {
        // SAFETY: a live statement.
        match unsafe { (self.api.step)(self.raw) } {
            SQLITE_ROW => Ok(true),
            SQLITE_DONE => Ok(false),
            _ => Err(Failed),
        }
    }

    pub fn is_null(&self, column: c_int) -> bool {
        // SAFETY: a live statement on a row; SQLite checks the index.
        unsafe { (self.api.column_type)(self.raw, column) == SQLITE_NULL }
    }

    pub fn int(&self, column: c_int) -> i64 {
        // SAFETY: a live statement on a row.
        unsafe { (self.api.column_int64)(self.raw, column) }
    }

    /// The column as text (a number is converted), at most `max_bytes` of it.
    pub fn text(&self, column: c_int, max_bytes: usize) -> String {
        // SAFETY: a live statement on a row. The bytes stay valid until the next step or finalize, and are copied
        // before either. `column_text` comes first, because the byte count is of the converted text.
        unsafe {
            let bytes = (self.api.column_text)(self.raw, column);
            let len = usize::try_from((self.api.column_bytes)(self.raw, column)).unwrap_or(0);
            if bytes.is_null() {
                return String::new();
            }
            String::from_utf8_lossy(std::slice::from_raw_parts(bytes, len.min(max_bytes))).into_owned()
        }
    }
}

impl Drop for Statement<'_> {
    fn drop(&mut self) {
        // SAFETY: finalizing a statement from `sqlite3_prepare_v2`.
        unsafe { (self.api.finalize)(self.raw) };
    }
}

/// A database file made by running `sql` on a new connection, for the viewer's tests.
#[cfg(test)]
pub(crate) fn create_for_test(path: &std::path::Path, sql: &str) {
    const SQLITE_OPEN_READWRITE: c_int = 0x2;
    const SQLITE_OPEN_CREATE: c_int = 0x4;
    let api = api().expect("winsqlite3.dll");
    let name = CString::new(path.to_str().unwrap()).unwrap();
    let sql = CString::new(sql).unwrap();
    let mut raw = ptr::null_mut();
    // SAFETY: valid NUL-terminated strings and out pointers; the handle is closed before returning.
    unsafe {
        let status = (api.open_v2)(name.as_ptr(), &mut raw, SQLITE_OPEN_READWRITE | SQLITE_OPEN_CREATE, ptr::null());
        assert_eq!(status, SQLITE_OK);
        let status = (api.exec)(raw, sql.as_ptr(), ptr::null(), ptr::null_mut(), ptr::null_mut());
        assert_eq!(status, SQLITE_OK, "sql: {sql:?}");
        (api.close)(raw);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    fn far() -> Instant {
        Instant::now() + crate::style::UNHURRIED
    }

    #[test]
    fn a_drive_path_becomes_an_immutable_read_only_uri() {
        let uri = |p: &str| immutable_uri(Path::new(p)).unwrap().into_string().unwrap();
        assert_eq!(uri(r"C:\Users\me\data.db"), "file:///C:/Users/me/data.db?mode=ro&immutable=1");
        assert_eq!(uri(r"\\?\D:\a b\c#d?e%f.sqlite"), "file:///D:/a%20b/c%23d%3Fe%25f.sqlite?mode=ro&immutable=1");
        // Non-ASCII is sent as UTF-8 bytes.
        assert_eq!(uri("C:\\caf\u{e9}.db"), "file:///C:/caf%C3%A9.db?mode=ro&immutable=1");
    }

    #[test]
    fn paths_that_are_not_on_a_drive_are_refused() {
        for path in [r"\\server\share\x.db", "relative.db", "", r"C:", r"\\?\UNC\server\share\x.db"] {
            assert!(immutable_uri(Path::new(path)).is_none(), "{path}");
        }
    }

    #[test]
    fn a_database_is_read_without_creating_files_beside_it() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("kv.db");
        create_for_test(
            &path,
            "PRAGMA journal_mode=WAL; CREATE TABLE kv(k TEXT, v); INSERT INTO kv VALUES('a', 1), ('b', NULL);",
        );
        let before: Vec<_> = std::fs::read_dir(dir.path()).unwrap().map(|e| e.unwrap().file_name()).collect();
        {
            let database = Database::open(&path, far()).unwrap();
            let mut statement = database.query("SELECT k, v FROM kv").unwrap();
            assert!(statement.next_row().unwrap());
            assert_eq!(statement.text(0, 100), "a");
            assert_eq!(statement.int(1), 1);
            assert!(statement.next_row().unwrap());
            assert!(statement.is_null(1));
            assert!(!statement.next_row().unwrap());
            // A write is refused.
            assert!(database.query("CREATE TABLE x(y)").is_ok_and(|mut s| s.next_row().is_err()));
        }
        let after: Vec<_> = std::fs::read_dir(dir.path()).unwrap().map(|e| e.unwrap().file_name()).collect();
        assert_eq!(before.len(), after.len(), "{before:?} then {after:?}");
    }

    #[test]
    fn text_is_cut_to_the_limit() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.db");
        create_for_test(&path, "CREATE TABLE t(x); INSERT INTO t VALUES('abcdefghij');");
        let database = Database::open(&path, far()).unwrap();
        let mut statement = database.query("SELECT x FROM t").unwrap();
        assert!(statement.next_row().unwrap());
        assert_eq!(statement.text(0, 4), "abcd");
    }

    #[test]
    fn a_statement_past_the_deadline_is_stopped() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("big.db");
        create_for_test(
            &path,
            "CREATE TABLE t(x); WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 20000) \
             INSERT INTO t SELECT i FROM n;",
        );
        let database = Database::open(&path, Instant::now()).unwrap();
        assert!(database.expired());
        let mut statement = database.query("SELECT count(*) FROM (SELECT 1 FROM t LIMIT 100000)").unwrap();
        assert_eq!(statement.next_row(), Err(Failed));
    }

    #[test]
    fn files_that_are_not_databases_fail_cleanly() {
        let dir = tempfile::tempdir().unwrap();
        for (name, bytes) in [
            ("empty.db", &b""[..]),
            ("text.db", b"hello world, this is not a database at all........"),
            ("junk.db", &[0xAB; 4096]),
        ] {
            let path = dir.path().join(name);
            std::fs::write(&path, bytes).unwrap();
            // Opening can succeed (the file is read lazily); reading the schema is what fails.
            let outcome = Database::open(&path, far()).and_then(|db| {
                let mut statement = db.query("SELECT name FROM sqlite_master")?;
                statement.next_row()
            });
            assert!(outcome.is_err() || outcome == Ok(false), "{name}");
        }
        assert!(
            Database::open(&dir.path().join("missing.db"), far())
                .and_then(|db| db.query("SELECT 1 FROM sqlite_master").map(drop))
                .is_err()
        );
    }
}
