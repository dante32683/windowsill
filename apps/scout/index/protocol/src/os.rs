//! The Win32 calls under the pipe, in small wrappers so `client.rs` and the service's server stay safe code:
//! an overlapped pipe handle whose reads and writes take a deadline and a stop event, the client's open, and the
//! SID lookups the owner check and the server's admission need.
use std::time::Instant;
use windows::{
    Win32::{
        Foundation::{
            CloseHandle, ERROR_BROKEN_PIPE, ERROR_FILE_NOT_FOUND, ERROR_IO_PENDING, ERROR_NO_DATA,
            ERROR_OPERATION_ABORTED, ERROR_PIPE_BUSY, ERROR_PIPE_NOT_CONNECTED, HANDLE, HLOCAL,
            LocalFree, WAIT_OBJECT_0, WAIT_TIMEOUT,
        },
        Security::{
            Authorization::{ConvertSidToStringSidW, GetSecurityInfo, SE_KERNEL_OBJECT},
            GetTokenInformation, OWNER_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, PSID,
            TOKEN_QUERY, TOKEN_USER, TokenUser,
        },
        Storage::FileSystem::{
            CreateFileW, FILE_FLAG_OVERLAPPED, FILE_GENERIC_READ, FILE_SHARE_NONE, FILE_WRITE_DATA,
            OPEN_EXISTING, ReadFile, SECURITY_IDENTIFICATION, SECURITY_SQOS_PRESENT, WriteFile,
        },
        System::{
            IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED},
            Pipes::WaitNamedPipeW,
            Threading::{
                CreateEventW, GetCurrentProcess, OpenProcessToken, SetEvent, WaitForMultipleObjects,
            },
        },
    },
    core::{HRESULT, PCWSTR, PWSTR},
};

/// Why a pipe read, write, or wait ended without finishing.
#[derive(Debug)]
pub enum IoError {
    /// The deadline passed; the operation was cancelled.
    Timeout,
    /// The stop event was set; the operation was cancelled.
    Stopped,
    /// The other end closed or disconnected.
    Closed,
    Os(windows::core::Error),
}

impl std::fmt::Display for IoError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Timeout => write!(f, "timed out"),
            Self::Stopped => write!(f, "stopped"),
            Self::Closed => write!(f, "the other end closed the pipe"),
            Self::Os(e) => write!(f, "{e}"),
        }
    }
}

fn is(e: &windows::core::Error, code: windows::Win32::Foundation::WIN32_ERROR) -> bool {
    e.code() == code.to_hresult()
}

fn classify(e: windows::core::Error) -> IoError {
    if is(&e, ERROR_BROKEN_PIPE) || is(&e, ERROR_PIPE_NOT_CONNECTED) || is(&e, ERROR_NO_DATA) {
        IoError::Closed
    } else {
        IoError::Os(e)
    }
}

/// A manual-reset event: the server's stop signal, which every one of its waits includes.
pub struct Event(HANDLE);

// SAFETY: an event handle may be waited on and set from any thread.
unsafe impl Send for Event {}
unsafe impl Sync for Event {}

impl Event {
    pub fn new() -> windows::core::Result<Self> {
        // SAFETY: no attributes, no name; the handle is closed by `Drop`.
        let handle = unsafe { CreateEventW(None, true, false, PCWSTR::null()) }?;
        Ok(Self(handle))
    }

    pub fn set(&self) {
        // SAFETY: the handle is a live event. Setting one can't fail short of a bad handle.
        let _ = unsafe { SetEvent(self.0) };
    }

    fn raw(&self) -> HANDLE {
        self.0
    }
}

impl Drop for Event {
    fn drop(&mut self) {
        // SAFETY: the handle came from CreateEventW and is closed once.
        let _ = unsafe { CloseHandle(self.0) };
    }
}

/// One end of a pipe opened for overlapped I/O, with the event its operations signal. Every operation waits
/// for its own completion before returning, cancelling it first on a timeout or a stop, so the buffer and the
/// `OVERLAPPED` never outlive it.
pub struct Pipe {
    handle: HANDLE,
    done: Event,
}

// SAFETY: the handle is used by one thread at a time (`&mut self` for I/O) and may move between threads.
unsafe impl Send for Pipe {}

impl Pipe {
    /// Take ownership of an overlapped pipe handle.
    pub fn from_raw(handle: HANDLE) -> windows::core::Result<Self> {
        let done = match Event::new() {
            Ok(done) => done,
            Err(e) => {
                // SAFETY: the caller handed the handle over; it is closed once here.
                let _ = unsafe { CloseHandle(handle) };
                return Err(e);
            }
        };
        Ok(Self { handle, done })
    }

    /// The raw handle, for the server's connect and disconnect calls. It stays owned by this `Pipe`.
    pub fn raw(&self) -> HANDLE {
        self.handle
    }

    /// Start an overlapped operation with `start` and wait for it until `deadline` (none: forever) or `stop`.
    /// Returns the bytes it transferred. `start` gets the handle and the `OVERLAPPED` to pass on, and returns
    /// what the call returned: success (done at once, its event set) and `ERROR_IO_PENDING` are waited on; any
    /// other error is returned at once, since it started nothing.
    pub fn overlapped(
        &mut self,
        deadline: Option<Instant>,
        stop: Option<&Event>,
        start: impl FnOnce(HANDLE, *mut OVERLAPPED) -> windows::core::Result<()>,
    ) -> Result<u32, IoError> {
        let mut overlapped = OVERLAPPED {
            hEvent: self.done.raw(),
            ..Default::default()
        };
        match start(self.handle, &mut overlapped) {
            Ok(()) => {}
            Err(e) if is(&e, ERROR_IO_PENDING) => {}
            Err(e) => return Err(classify(e)),
        }
        let mut waits = vec![self.done.raw()];
        if let Some(stop) = stop {
            waits.push(stop.raw());
        }
        let ending = loop {
            let wait_ms = match deadline {
                None => u32::MAX,
                Some(deadline) => {
                    let left = deadline.saturating_duration_since(Instant::now());
                    if left.is_zero() {
                        break IoError::Timeout;
                    }
                    // Round up, so a wait never ends just before its deadline and spins.
                    u32::try_from(left.as_millis() + 1).unwrap_or(u32::MAX - 1)
                }
            };
            // SAFETY: every handle in `waits` is a live event owned by this pipe or the caller.
            let woke = unsafe { WaitForMultipleObjects(&waits, false, wait_ms) };
            if woke == WAIT_OBJECT_0 {
                let mut moved = 0u32;
                // SAFETY: the operation has completed (its event is set); the OVERLAPPED is the one it used.
                return match unsafe {
                    GetOverlappedResult(self.handle, &overlapped, &mut moved, false)
                } {
                    Ok(()) => Ok(moved),
                    Err(e) if is(&e, ERROR_OPERATION_ABORTED) => Err(IoError::Stopped),
                    Err(e) => Err(classify(e)),
                };
            }
            if woke.0 == WAIT_OBJECT_0.0 + 1 {
                break IoError::Stopped;
            }
            if woke != WAIT_TIMEOUT {
                break IoError::Os(windows::core::Error::from_thread());
            }
        };
        let mut moved = 0u32;
        // SAFETY: cancel this operation alone, then wait for it to end, so the kernel no longer holds the
        // OVERLAPPED or the buffer when this returns. Either call failing means the operation already ended.
        unsafe {
            let _ = CancelIoEx(self.handle, Some(&overlapped));
            let _ = GetOverlappedResult(self.handle, &overlapped, &mut moved, true);
        }
        Err(ending)
    }

    /// Read whatever has arrived, at least one byte. `Closed` when the other end has gone.
    pub fn read_some(
        &mut self,
        buf: &mut [u8],
        deadline: Option<Instant>,
        stop: Option<&Event>,
    ) -> Result<usize, IoError> {
        let read = self.overlapped(deadline, stop, |handle, overlapped| {
            // SAFETY: `buf` and `overlapped` outlive the operation: `overlapped` waits for it to end.
            unsafe { ReadFile(handle, Some(buf), None, Some(overlapped)) }
        })?;
        if read == 0 {
            return Err(IoError::Closed);
        }
        Ok(read as usize)
    }

    pub fn read_exact(
        &mut self,
        mut buf: &mut [u8],
        deadline: Option<Instant>,
        stop: Option<&Event>,
    ) -> Result<(), IoError> {
        while !buf.is_empty() {
            let read = self.read_some(buf, deadline, stop)?;
            buf = &mut buf[read..];
        }
        Ok(())
    }

    pub fn write_all(
        &mut self,
        mut buf: &[u8],
        deadline: Option<Instant>,
        stop: Option<&Event>,
    ) -> Result<(), IoError> {
        while !buf.is_empty() {
            let chunk = &buf[..buf.len().min(u32::MAX as usize)];
            let wrote = self.overlapped(deadline, stop, |handle, overlapped| {
                // SAFETY: as in `read_some`.
                unsafe { WriteFile(handle, Some(chunk), None, Some(overlapped)) }
            })?;
            if wrote == 0 {
                return Err(IoError::Closed);
            }
            buf = &buf[wrote as usize..];
        }
        Ok(())
    }
}

impl Drop for Pipe {
    fn drop(&mut self) {
        // SAFETY: the handle is owned by this pipe and closed once; no operation is in flight (each waits).
        let _ = unsafe { CloseHandle(self.handle) };
    }
}

/// Why the client couldn't open the pipe.
#[derive(Debug)]
pub enum OpenError {
    /// No such pipe: the service isn't installed, is stopped, or is restarting.
    NotFound,
    /// Every instance stayed busy until the deadline.
    Timeout,
    Os(windows::core::Error),
}

/// Open the pipe `name` as a client, waiting while every instance is busy, until `deadline`.
///
/// The access asked for is exactly what the service's DACL grants authenticated users,
/// `FILE_GENERIC_READ | FILE_WRITE_DATA`: the usual `GENERIC_READ | GENERIC_WRITE` maps to `FILE_GENERIC_WRITE`,
/// whose `FILE_APPEND_DATA` and `FILE_WRITE_ATTRIBUTES` the DACL withholds, so a standard user would be denied.
/// `SECURITY_SQOS_PRESENT | SECURITY_IDENTIFICATION` lets a server see who the client is but never act as it.
pub fn open(name: &str, deadline: Instant) -> Result<Pipe, OpenError> {
    let name = wide(name);
    let access = FILE_GENERIC_READ.0 | FILE_WRITE_DATA.0;
    let flags = FILE_FLAG_OVERLAPPED | SECURITY_SQOS_PRESENT | SECURITY_IDENTIFICATION;
    loop {
        // SAFETY: `name` is NUL-terminated; the handle is owned by the returned `Pipe`.
        let opened = unsafe {
            CreateFileW(
                PCWSTR(name.as_ptr()),
                access,
                FILE_SHARE_NONE,
                None,
                OPEN_EXISTING,
                flags,
                None,
            )
        };
        match opened {
            Ok(handle) => return Pipe::from_raw(handle).map_err(OpenError::Os),
            Err(e) if is(&e, ERROR_FILE_NOT_FOUND) => return Err(OpenError::NotFound),
            Err(e) if is(&e, ERROR_PIPE_BUSY) => {
                let left = deadline.saturating_duration_since(Instant::now());
                if left.is_zero() {
                    return Err(OpenError::Timeout);
                }
                let wait_ms = u32::try_from(left.as_millis().max(1)).unwrap_or(u32::MAX - 1);
                // SAFETY: `name` is NUL-terminated. It returns false on a timeout or when the pipe went away;
                // the next open tells the two apart.
                let _ = unsafe { WaitNamedPipeW(PCWSTR(name.as_ptr()), wait_ms) };
            }
            Err(e) => return Err(OpenError::Os(e)),
        }
    }
}

/// The owner of the pipe `pipe` is connected to, as a SID string (`S-1-5-18`).
pub fn pipe_owner(pipe: &Pipe) -> windows::core::Result<String> {
    let mut owner = PSID::default();
    let mut descriptor = PSECURITY_DESCRIPTOR::default();
    // SAFETY: the handle is live and was opened with READ_CONTROL (in FILE_GENERIC_READ); `owner` points into
    // the descriptor the call allocates, which is freed below with LocalFree.
    let status = unsafe {
        GetSecurityInfo(
            pipe.raw(),
            SE_KERNEL_OBJECT,
            OWNER_SECURITY_INFORMATION,
            Some(&mut owner),
            None,
            None,
            None,
            Some(&mut descriptor),
        )
    };
    let text = status.ok().and_then(|()| sid_string(owner));
    // SAFETY: a non-null descriptor was allocated by GetSecurityInfo and is freed once.
    if !descriptor.0.is_null() {
        unsafe { LocalFree(Some(HLOCAL(descriptor.0))) };
    }
    text
}

/// A SID as its string form.
fn sid_string(sid: PSID) -> windows::core::Result<String> {
    let mut text = PWSTR::null();
    // SAFETY: `sid` is a live SID; the string the call allocates is freed below with LocalFree.
    unsafe { ConvertSidToStringSidW(sid, &mut text) }?;
    // SAFETY: on success `text` is a NUL-terminated UTF-16 string.
    let string = unsafe { text.to_string() };
    // SAFETY: allocated by ConvertSidToStringSidW, freed once.
    unsafe { LocalFree(Some(HLOCAL(text.as_ptr().cast()))) };
    string.map_err(|_| windows::core::Error::from_hresult(HRESULT(0x8007_000D_u32 as i32)))
}

/// The user SID of an open token, as a string.
pub fn token_user(token: HANDLE) -> windows::core::Result<String> {
    // TOKEN_USER plus the SID it points at; a SID is at most 68 bytes (SECURITY_MAX_SID_SIZE).
    let mut buffer = [0u64; 16];
    let mut length = 0u32;
    // SAFETY: the buffer is 128 bytes, 8-byte aligned, and outlives the SID read from it below.
    unsafe {
        GetTokenInformation(
            token,
            TokenUser,
            Some(buffer.as_mut_ptr().cast()),
            std::mem::size_of_val(&buffer) as u32,
            &mut length,
        )
    }?;
    // SAFETY: on success the buffer starts with a TOKEN_USER whose SID lies inside the buffer.
    let user = unsafe { &*buffer.as_ptr().cast::<TOKEN_USER>() };
    sid_string(user.User.Sid)
}

/// This process's user SID, as a string.
pub fn current_user() -> windows::core::Result<String> {
    let mut token = HANDLE::default();
    // SAFETY: the out pointer is a live HANDLE, closed below.
    unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) }?;
    let user = token_user(token);
    // SAFETY: opened above, closed once.
    let _ = unsafe { CloseHandle(token) };
    user
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}
