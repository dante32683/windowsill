//! One HTTPS GET to GitHub's API through WinHTTP, which Windows ships, so the suite takes no HTTP crate. Every
//! stage has a timeout and the reply a size cap, so a stalled or hostile server costs at most about a minute and a
//! megabyte, on the check's own thread.

use std::ffi::c_void;
use windows::{
    Win32::Networking::WinHttp::{
        WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY, WINHTTP_FLAG_SECURE, WINHTTP_OPTION_REDIRECT_POLICY,
        WINHTTP_OPTION_REDIRECT_POLICY_NEVER, WINHTTP_QUERY_FLAG_NUMBER, WINHTTP_QUERY_STATUS_CODE,
        WinHttpCloseHandle, WinHttpConnect, WinHttpOpen, WinHttpOpenRequest, WinHttpQueryHeaders,
        WinHttpReadData, WinHttpReceiveResponse, WinHttpSendRequest, WinHttpSetOption,
        WinHttpSetTimeouts,
    },
    core::{HSTRING, PCWSTR, w},
};

const HOST: PCWSTR = w!("api.github.com");
const HTTPS_PORT: u16 = 443;
/// GitHub's API refuses requests without a User-Agent; this names the client and nothing about the user.
const USER_AGENT: PCWSTR = w!("windowsill-update-check");
/// GitHub's documented headers for a JSON reply from a pinned API version (docs.github.com, REST API, "API
/// versions").
const HEADERS: &str = "Accept: application/vnd.github+json\r\nX-GitHub-Api-Version: 2022-11-28\r\n";
/// Per-stage timeouts in milliseconds: name lookup, connect, send, and each receive.
const RESOLVE_MS: i32 = 10_000;
const CONNECT_MS: i32 = 10_000;
const SEND_MS: i32 = 10_000;
const RECEIVE_MS: i32 = 20_000;
/// Twenty releases with their notes and asset lists come to tens of KiB; anything past this is refused.
const MAX_REPLY_BYTES: usize = 1024 * 1024;
const READ_CHUNK: usize = 16 * 1024;
const HTTP_OK: u32 = 200;

/// A WinHTTP handle, closed when dropped.
struct Handle(*mut c_void);

impl Handle {
    fn new(raw: *mut c_void, what: &str) -> Result<Self, String> {
        if raw.is_null() {
            Err(format!(
                "{what} failed: {}",
                windows::core::Error::from_thread().message()
            ))
        } else {
            Ok(Self(raw))
        }
    }
}

impl Drop for Handle {
    fn drop(&mut self) {
        // SAFETY: a handle WinHTTP returned, closed once.
        unsafe {
            let _ = WinHttpCloseHandle(self.0);
        }
    }
}

/// GETs `path` from api.github.com over HTTPS and returns the body of a 200 reply.
pub(super) fn get_json(path: &str) -> Result<Vec<u8>, String> {
    let failed =
        |what: &str, error: windows::core::Error| format!("{what} failed: {}", error.message());
    // SAFETY: each call gets handles from the calls before it, all kept alive by the Handle guards until the end
    // of this function; buffers outlive the calls that fill them.
    unsafe {
        let session = Handle::new(
            WinHttpOpen(
                USER_AGENT,
                WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY,
                PCWSTR::null(),
                PCWSTR::null(),
                0,
            ),
            "WinHttpOpen",
        )?;
        WinHttpSetTimeouts(session.0, RESOLVE_MS, CONNECT_MS, SEND_MS, RECEIVE_MS)
            .map_err(|e| failed("WinHttpSetTimeouts", e))?;
        let connection = Handle::new(
            WinHttpConnect(session.0, HOST, HTTPS_PORT, 0),
            "WinHttpConnect",
        )?;
        let request = Handle::new(
            WinHttpOpenRequest(
                connection.0,
                w!("GET"),
                &HSTRING::from(path),
                PCWSTR::null(),
                PCWSTR::null(),
                std::ptr::null(),
                WINHTTP_FLAG_SECURE,
            ),
            "WinHttpOpenRequest",
        )?;
        // The API answers 200 directly; a redirect would send this (possibly High-integrity) process to any
        // host, so none is followed and the 3xx fails as an unexpected status (Microsoft Learn, WinHTTP option
        // flags, WINHTTP_OPTION_REDIRECT_POLICY).
        let never = WINHTTP_OPTION_REDIRECT_POLICY_NEVER.to_ne_bytes();
        WinHttpSetOption(
            Some(request.0 as *const c_void),
            WINHTTP_OPTION_REDIRECT_POLICY,
            Some(&never),
        )
        .map_err(|e| failed("refusing redirects", e))?;
        let headers: Vec<u16> = HEADERS.encode_utf16().collect();
        WinHttpSendRequest(request.0, Some(&headers), None, 0, 0, 0)
            .map_err(|e| failed("sending the request", e))?;
        WinHttpReceiveResponse(request.0, std::ptr::null_mut())
            .map_err(|e| failed("receiving the reply", e))?;
        let mut status = 0u32;
        let mut size = size_of::<u32>() as u32;
        WinHttpQueryHeaders(
            request.0,
            WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER,
            PCWSTR::null(),
            Some(&mut status as *mut u32 as *mut c_void),
            &mut size,
            std::ptr::null_mut(),
        )
        .map_err(|e| failed("reading the status", e))?;
        if status != HTTP_OK {
            return Err(format!("GitHub answered {status} for {path}"));
        }
        let mut body = Vec::new();
        let mut chunk = vec![0u8; READ_CHUNK];
        loop {
            let mut read = 0u32;
            WinHttpReadData(
                request.0,
                chunk.as_mut_ptr().cast(),
                chunk.len() as u32,
                &mut read,
            )
            .map_err(|e| failed("reading the reply", e))?;
            if read == 0 {
                break;
            }
            body.extend_from_slice(&chunk[..read as usize]);
            if body.len() > MAX_REPLY_BYTES {
                return Err(format!("the reply passed {MAX_REPLY_BYTES} bytes"));
            }
        }
        Ok(body)
    }
}
