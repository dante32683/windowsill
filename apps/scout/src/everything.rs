use crate::Candidate;
use anyhow::{Result, bail};

mod watchdog;

#[derive(Debug)]
pub struct Pool {
    pub files: Vec<Candidate>,
    pub total: u32,
    /// What the status slot should say about where these rows came from (`crate::index::Note`); None for
    /// Everything answering as itself.
    pub note: Option<crate::index::Note>,
}

/// Search failures whose recovery advice is safe to show without SDK diagnostics.
#[derive(Debug)]
pub enum SearchFailure {
    Unavailable,
    IndexNotReady,
    /// A backend didn't answer within its deadline: Everything past `QUERY_DEADLINE`. The native index
    /// reports its own as `index::Problem::TooSlow`.
    NotResponding,
}
impl std::fmt::Display for SearchFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Unavailable => "Couldn't connect to Everything. Check that it's running",
            Self::IndexNotReady => "Couldn't search yet. Everything's index isn't ready",
            Self::NotResponding => "Couldn't search. Everything isn't responding",
        })
    }
}
impl std::error::Error for SearchFailure {}

/// How long one Everything query may run before Scout gives up on it. Everything busy absorbing a build's
/// changes has stalled searches for 59 and 152 s, so the number trades those
/// rare long answers for a clear message when Everything is wedged: 15 s, chosen 2026-11-14. The
/// native index has its own, shorter deadline (`scout_index_protocol::QUERY_DEADLINE`).
pub const QUERY_DEADLINE: std::time::Duration = std::time::Duration::from_secs(15);

/// SDK dates are FILETIME ticks since 1601; u64::MAX denotes an unavailable date.
#[cfg(any(windows, test))]
fn modified_seconds(time: u64) -> Option<u64> {
    const FILETIME_UNIX_EPOCH_100NS: u64 = 116_444_736_000_000_000;
    const FILETIME_TICKS_PER_SECOND: u64 = 10_000_000;
    if (FILETIME_UNIX_EPOCH_100NS..u64::MAX).contains(&time) {
        Some((time - FILETIME_UNIX_EPOCH_100NS) / FILETIME_TICKS_PER_SECOND)
    } else {
        None
    }
}

#[cfg(windows)]
mod sdk {
    use super::watchdog::Watchdog;
    use super::*;
    use std::{
        ffi::c_void,
        ptr,
        sync::{Mutex, OnceLock},
        time::Duration,
    };
    type Handle = *mut c_void;
    struct Client(Handle);
    // The SDK client has no thread affinity. All calls and result copying are
    // serialized by SDK, including when separate Engines use different threads.
    unsafe impl Send for Client {}
    static SDK: Mutex<Client> = Mutex::new(Client(ptr::null_mut()));

    unsafe extern "system" {
        fn Everything3_ConnectW(instance: *const u16) -> Handle;
        fn Everything3_DestroyClient(client: Handle) -> i32;
        fn Everything3_ShutdownClient(client: Handle) -> i32;
        fn Everything3_GetLastError() -> u32;
        fn Everything3_IsDBLoaded(client: Handle) -> i32;
        fn Everything3_CreateSearchState() -> Handle;
        fn Everything3_DestroySearchState(state: Handle) -> i32;
        fn Everything3_SetSearchTextW(state: Handle, text: *const u16) -> i32;
        fn Everything3_SetSearchViewportCount(state: Handle, count: usize) -> i32;
        fn Everything3_SetSearchViewportOffset(state: Handle, offset: usize) -> i32;
        fn Everything3_GetSearchViewportCount(state: Handle) -> usize;
        fn Everything3_SetSearchSort(state: Handle, property: u32, ascending: i32) -> i32;
        fn Everything3_AddSearchPropertyRequest(state: Handle, property: u32) -> i32;
        fn Everything3_Search(client: Handle, state: Handle) -> Handle;
        fn Everything3_DestroyResultList(list: Handle) -> i32;
        fn Everything3_GetResultListCount(list: Handle) -> usize;
        fn Everything3_GetResultListViewportCount(list: Handle) -> usize;
        fn Everything3_GetResultPropertyTextW(
            list: Handle,
            index: usize,
            property: u32,
            buffer: *mut u16,
            size: usize,
        ) -> usize;
        fn Everything3_GetResultDateModified(list: Handle, index: usize) -> u64;
        fn Everything3_IsFolderResult(list: Handle, index: usize) -> i32;
        fn Everything3_IsRootResult(list: Handle, index: usize) -> i32;
    }
    // SDK sort's third argument is an ascending BOOL, not a sort selector.
    const SORT_ASCENDING: i32 = 1;
    const SORT_DESCENDING: i32 = 0;
    // One reconnect after a stale persistent client fails.
    const SEARCH_ATTEMPTS: usize = 2;
    // Win32 extended-length path ceiling, including the terminating UTF-16 NUL.
    const PATH_BUFFER_UNITS: usize = 32_768;

    /// Breaks a client's blocked call from another thread. After this the client fails every later call, so it
    /// must be destroyed. Its error code afterwards is the SDK's own cancel (`ERROR_OPERATION_ABORTED`), not a
    /// timeout marker: the watchdog's `fired` flag is the only record.
    fn shut_down(client: usize) {
        // SAFETY: the watchdog calls this only under its mutex while the query still has the call armed, and
        // the query disarms (under the same mutex) before it destroys the client, so the handle is live.
        unsafe {
            Everything3_ShutdownClient(client as Handle);
        }
    }
    fn watchdog() -> &'static Watchdog {
        static WATCHDOG: OnceLock<Watchdog> = OnceLock::new();
        WATCHDOG.get_or_init(|| Watchdog::new(shut_down))
    }

    /// Where and for how long a query runs. Production is `Target::default()`; the live hang test points
    /// it at a fake instance with a short deadline.
    pub struct Target {
        /// Everything instance name; None is the installed unnamed instance.
        pub instance: Option<Vec<u16>>,
        pub deadline: Duration,
    }
    impl Default for Target {
        fn default() -> Self {
            Self {
                instance: None,
                deadline: super::QUERY_DEADLINE,
            }
        }
    }

    struct State(Handle);
    impl Drop for State {
        fn drop(&mut self) {
            unsafe {
                Everything3_DestroySearchState(self.0);
            }
        }
    }
    struct Results(Handle);
    impl Drop for Results {
        fn drop(&mut self) {
            unsafe {
                Everything3_DestroyResultList(self.0);
            }
        }
    }
    impl Client {
        fn disconnect(&mut self) {
            if !self.0.is_null() {
                unsafe {
                    Everything3_DestroyClient(self.0);
                }
                self.0 = ptr::null_mut();
            }
        }
    }
    fn checked(value: i32, operation: &str) -> Result<()> {
        if value == 0 {
            bail!("Everything {operation} failed (SDK3 error {})", unsafe {
                Everything3_GetLastError()
            });
        }
        Ok(())
    }
    unsafe fn text(
        list: Handle,
        index: usize,
        property: u32,
        buffer: &mut [u16],
    ) -> Result<String> {
        let len = unsafe {
            Everything3_GetResultPropertyTextW(
                list,
                index,
                property,
                buffer.as_mut_ptr(),
                buffer.len(),
            )
        };
        if len >= buffer.len() || (len == 0 && property != PROPERTY_PATH) {
            bail!("Everything returned an invalid or oversized name/path");
        }
        Ok(crate::names::from_utf16(buffer[..len].iter().copied()))
    }
    pub fn query(search: &str, skip: u32, cap: u32, order: Order) -> Result<Pool> {
        query_on(search, skip, cap, order, &Target::default())
    }
    pub fn query_on(
        search: &str,
        skip: u32,
        cap: u32,
        order: Order,
        target: &Target,
    ) -> Result<Pool> {
        if search.contains('\0') {
            bail!("query contains a NUL character");
        }
        let mut client = SDK
            .lock()
            .map_err(|_| anyhow::anyhow!("Everything SDK lock poisoned"))?;
        let search: Vec<u16> = search.encode_utf16().chain(Some(0)).collect();
        // SAFETY: signatures match the vendored SDK3 header. Handles are checked,
        // buffers stay live, and the process-wide lock spans setup through copying.
        unsafe {
            let state = State(Everything3_CreateSearchState());
            if state.0.is_null() {
                bail!("Everything could not allocate a search state");
            }
            checked(
                Everything3_SetSearchTextW(state.0, search.as_ptr()),
                "search text",
            )?;
            // Upstream 3.0.1.12 applies the count but always returns FALSE.
            // Verify the stored value instead of trusting that broken BOOL.
            Everything3_SetSearchViewportCount(state.0, cap as usize);
            anyhow::ensure!(
                Everything3_GetSearchViewportCount(state.0) == cap as usize,
                "Everything could not set its candidate viewport"
            );
            // Like the count, the offset's BOOL is always FALSE upstream; the window it sets is what the
            // result list reports back.
            Everything3_SetSearchViewportOffset(state.0, skip as usize);
            let (property, ascending) = match order {
                Order::Name => (PROPERTY_NAME, SORT_ASCENDING),
                Order::RecentFirst => (PROPERTY_DATE_MODIFIED, SORT_DESCENDING),
            };
            checked(
                Everything3_SetSearchSort(state.0, property, ascending),
                "sort",
            )?;
            for property in [PROPERTY_NAME, PROPERTY_PATH, PROPERTY_DATE_MODIFIED] {
                // NAME, PATH, DATE_MODIFIED. Folder identity is in every row.
                checked(
                    Everything3_AddSearchPropertyRequest(state.0, property),
                    "property request",
                )?;
            }
            let mut list = ptr::null_mut();
            for attempt in 0..SEARCH_ATTEMPTS {
                let fresh = client.0.is_null();
                if fresh {
                    let instance = target
                        .instance
                        .as_ref()
                        .map_or(ptr::null(), |name| name.as_ptr());
                    // Not covered by the deadline: no client exists yet to shut down, and the SDK bounds
                    // its own wait for a busy pipe (30 s).
                    client.0 = Everything3_ConnectW(instance);
                    if client.0.is_null() {
                        return Err(anyhow::Error::new(SearchFailure::Unavailable).context(
                            format!(
                                "Everything connection failed (SDK3 error {})",
                                Everything3_GetLastError()
                            ),
                        ));
                    }
                }
                // The deadline covers the calls that wait on Everything: the loaded check and the search.
                let armed = watchdog().arm(client.0 as usize, target.deadline);
                let loaded = !fresh || Everything3_IsDBLoaded(client.0) != 0;
                list = if loaded {
                    Everything3_Search(client.0, state.0)
                } else {
                    ptr::null_mut()
                };
                if watchdog().disarm(armed) {
                    // The client is shut down for good. No retry: a second attempt would hang again.
                    client.disconnect();
                    if !list.is_null() {
                        drop(Results(list));
                    }
                    return Err(SearchFailure::NotResponding.into());
                }
                if !loaded {
                    client.disconnect();
                    if attempt == 0 {
                        continue;
                    }
                    return Err(SearchFailure::IndexNotReady.into());
                }
                if !list.is_null() {
                    break;
                }
                let error = Everything3_GetLastError();
                client.disconnect();
                if attempt + 1 == SEARCH_ATTEMPTS {
                    bail!("Everything search failed after reconnecting (SDK3 error {error})");
                }
            }
            let list = Results(list);
            let total = Everything3_GetResultListCount(list.0).min(u32::MAX as usize) as u32;
            let count = Everything3_GetResultListViewportCount(list.0);
            if count > cap as usize {
                bail!("Everything returned more rows than requested");
            }
            let mut files = Vec::with_capacity(count);
            let mut buffer = vec![0u16; PATH_BUFFER_UNITS];
            for i in 0..count {
                let name = text(list.0, i, PROPERTY_NAME, &mut buffer)?;
                let parent = text(list.0, i, PROPERTY_PATH, &mut buffer)?;
                // FULL_PATH is a separate property; join the requested PATH/NAME.
                let path = if parent.is_empty() && Everything3_IsRootResult(list.0, i) != 0 {
                    if name.ends_with('\\') {
                        name.clone()
                    } else {
                        format!("{name}\\")
                    }
                } else if parent.is_empty() {
                    bail!("Everything returned a non-root result without a parent");
                } else if parent.ends_with('\\') {
                    format!("{parent}{name}")
                } else {
                    format!("{parent}\\{name}")
                };
                let time = Everything3_GetResultDateModified(list.0, i);
                let modified = modified_seconds(time);
                let attributes = if Everything3_IsFolderResult(list.0, i) != 0 {
                    crate::DIRECTORY_ATTRIBUTE
                } else {
                    0
                };
                files.push(Candidate {
                    path,
                    name,
                    modified,
                    attributes,
                    run_count: 0,
                });
            }
            Ok(Pool {
                files,
                total,
                note: None,
            })
        }
    }
}

/// Everything SDK3 property ids (Everything3.h): the sort keys Scout uses.
#[cfg(windows)]
const PROPERTY_NAME: u32 = 0;
/// SDK3 PATH property from Everything3.h.
#[cfg(windows)]
const PROPERTY_PATH: u32 = 1;
/// SDK3 DATE_MODIFIED property from vendor/sdk3/include/Everything3.h.
#[cfg(windows)]
const PROPERTY_DATE_MODIFIED: u32 = 5;

/// Which candidates fill the capped pool before Scout ranks them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Order {
    /// Everything's name order; the query text already narrows the pool.
    Name,
    /// Newest first, for a type chip with no words (`img` alone), so the pool is recent files, not the
    /// alphabetically first 10,000.
    RecentFirst,
}

/// Raw Everything syntax for diagnostics and baseline comparisons.
pub fn query(search: &str, cap: u32) -> Result<Pool> {
    query_in_order(search, cap, Order::Name)
}

pub fn query_in_order(search: &str, cap: u32, order: Order) -> Result<Pool> {
    query_page(search, 0, cap, order)
}

/// `query_in_order` starting after the first `skip` matches. `Pool::total` is still the whole match count.
pub fn query_page(search: &str, skip: u32, cap: u32, order: Order) -> Result<Pool> {
    #[cfg(windows)]
    {
        sdk::query(search, skip, cap, order)
    }
    #[cfg(not(windows))]
    {
        let _ = (search, skip, cap, order);
        bail!("Everything requires Windows")
    }
}

/// Translate Scout's phrases, exclusions, and type prefix into Everything syntax.
pub fn literal_query(text: &str) -> Result<String> {
    if text.contains('\0') {
        bail!("search text cannot contain NUL characters");
    }
    Ok(crate::search::parse(text).everything)
}

#[cfg(test)]
mod tests {
    use super::modified_seconds;

    /// A fake Everything that accepts a connection, reads the request, and never answers (the hang from the
    /// brief's experiment 1). The query must come back as `NotResponding` at the injected deadline, with the
    /// SDK's infinite wait broken by the watchdog, and the next query must reconnect.
    #[cfg(windows)]
    #[test]
    #[ignore = "creates a named pipe and runs a 500 ms hang"]
    fn a_server_that_never_answers_ends_in_not_responding_at_the_deadline() {
        use super::{Order, SearchFailure, sdk};
        use std::{
            sync::mpsc,
            time::{Duration, Instant},
        };
        use windows::{
            Win32::{
                Foundation::CloseHandle,
                Storage::FileSystem::{PIPE_ACCESS_DUPLEX, ReadFile},
                System::Pipes::{ConnectNamedPipe, CreateNamedPipeW, PIPE_TYPE_BYTE, PIPE_WAIT},
            },
            core::w,
        };
        const DEADLINE: Duration = Duration::from_millis(500);
        const SLACK: Duration = Duration::from_secs(3);
        let (ready_tx, ready_rx) = mpsc::channel();
        let (done_tx, done_rx) = mpsc::channel::<()>();
        let server = std::thread::spawn(move || unsafe {
            let pipe = CreateNamedPipeW(
                w!(r"\\.\PIPE\Everything IPC (scout-hang-test)"),
                PIPE_ACCESS_DUPLEX,
                PIPE_TYPE_BYTE | PIPE_WAIT,
                1,
                4096,
                4096,
                0,
                None,
            );
            ready_tx.send(()).unwrap();
            // The client may connect first; either order reaches the same state.
            let _ = ConnectNamedPipe(pipe, None);
            let mut request = [0u8; 8];
            let _ = ReadFile(pipe, Some(&mut request), None, None);
            // Hold the pipe open and silent until the test is over.
            let _ = done_rx.recv();
            let _ = CloseHandle(pipe);
        });
        ready_rx.recv_timeout(crate::UNHURRIED).unwrap();
        let target = sdk::Target {
            instance: Some("scout-hang-test".encode_utf16().chain(Some(0)).collect()),
            deadline: DEADLINE,
        };
        let started = Instant::now();
        let error = sdk::query_on("anything", 0, 10, Order::Name, &target).unwrap_err();
        let took = started.elapsed();
        done_tx.send(()).unwrap();
        server.join().unwrap();
        assert!(
            matches!(
                error.downcast_ref::<SearchFailure>(),
                Some(SearchFailure::NotResponding)
            ),
            "got {error:#}"
        );
        assert!(took >= DEADLINE && took < DEADLINE + SLACK, "took {took:?}");
    }

    #[test]
    fn filetime_epoch_pre_epoch_subsecond_and_extremes() {
        assert_eq!(modified_seconds(0), None); // 1601 epoch
        assert_eq!(modified_seconds(116_444_735_999_999_999), None);
        assert_eq!(modified_seconds(116_444_736_000_000_000), Some(0)); // 1970 epoch
        assert_eq!(modified_seconds(116_444_736_009_999_999), Some(0));
        assert_eq!(modified_seconds(116_444_736_010_000_000), Some(1));
        assert_eq!(modified_seconds(u64::MAX - 1), Some(1_833_029_933_770));
        assert_eq!(modified_seconds(u64::MAX), None);
    }
}
