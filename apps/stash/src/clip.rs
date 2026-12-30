//! Reading what was just copied, and writing an entry back for a paste.

use std::{
    ffi::OsString,
    os::windows::ffi::{OsStrExt, OsStringExt},
    path::PathBuf,
    thread::sleep,
    time::{Duration, Instant},
};
use windows::{
    Win32::{
        Foundation::{CloseHandle, GlobalFree, HANDLE, HGLOBAL, HWND, POINT},
        System::{
            DataExchange::{
                CloseClipboard, EmptyClipboard, GetClipboardData, GetClipboardOwner, IsClipboardFormatAvailable, OpenClipboard,
                RegisterClipboardFormatW, SetClipboardData,
            },
            Memory::{GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock},
            Ole::{CF_DIB, CF_HDROP, CF_UNICODETEXT, DROPEFFECT_COPY},
            Threading::{OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW},
        },
        UI::{
            Shell::{DROPFILES, DragQueryFileW, HDROP},
            WindowsAndMessaging::{GetForegroundWindow, GetWindowThreadProcessId},
        },
    },
    core::{PCWSTR, PWSTR, Result, w},
};

/// Stash's text cap is measured in UTF-16 code units; the byte budget also allows the final NUL.
const MAX_TEXT_UNITS: usize = 4 * 1024 * 1024;
const MAX_TEXT_BYTES: usize = (MAX_TEXT_UNITS + 1) * 2;
/// Rich formats and compressed images each have a 16 MiB budget.
const MAX_FORMAT_BYTES: usize = 16 * 1024 * 1024;
/// Allow the decoded pixel budget plus room for a DIB header and masks.
const MAX_DIB_BYTES: usize = crate::image::MAX_DECODED_BYTES as usize + 1024 * 1024;
/// Stash's file-list cap keeps path enumeration bounded even for malicious clipboard data.
const MAX_FILE_COUNT: u32 = 4096;
/// Win32's extended path limit, including the terminating NUL.
const MAX_PATH_UNITS: usize = 32_768;
/// A read retries for about 200 ms when another process briefly holds the clipboard open.
const READ_OPEN_RETRIES: usize = 25;
/// A paste's write retries for about a second: Stash's own reader thread may hold the clipboard open while the copying
/// app renders HTML (100 ms already counts as slow, `SLOW_RICH_READ`), and a paste that can't write fails visibly.
const WRITE_OPEN_RETRIES: usize = 125;
const OPEN_RETRY_DELAY: Duration = Duration::from_millis(8);
/// Typical executable paths fit in this stack buffer; longer paths return no source path.
const SOURCE_PATH_UNITS: usize = 1024;
/// Office renders "Rich Text Format" on request, synchronously, and freezes the app for seconds to tens of
/// seconds when a monitor asks on every copy (Ditto #181, #130, #15). Word renders RTF the same lazy way. These
/// sources are lowercase file names; their copies keep HTML and plain text.
const SLOW_RTF_SOURCES: [&str; 4] = ["excel.exe", "winword.exe", "powerpnt.exe", "onenote.exe"];
/// A rich-format read slower than this is logged with its format and source, so other slow renderers show up.
const SLOW_RICH_READ: Duration = Duration::from_millis(100);

fn allocation_allowed(size: usize, max_bytes: usize) -> bool {
    size > 0 && size <= max_bytes
}

/// `local_only`: the copying app set `CanUploadToCloudClipboard` to zero. Windows keeps such a copy in its own local
/// history and only skips the cloud ("This does not affect the local device's clipboard history", Microsoft's
/// Clipboard Formats page), so Stash keeps it too and never shares it with an extension (`extension::Shared`).
/// Glimpse marks every screenshot so.
pub enum Copied {
    Text { text: String, html: Option<String>, rtf: Option<String>, secret: bool, local_only: bool },
    Files(Vec<PathBuf>),
    Png { bytes: Vec<u8>, local_only: bool },
    Dib { bytes: Vec<u8>, local_only: bool },
}

fn format(name: PCWSTR) -> u32 {
    unsafe { RegisterClipboardFormatW(name) }
}

fn available(format: u32) -> bool {
    unsafe { IsClipboardFormatAvailable(format).is_ok() }
}

/// Another program may hold the clipboard for a moment, so retry `retries` times, `OPEN_RETRY_DELAY` apart.
fn open(owner: HWND, retries: usize) -> Result<()> {
    unsafe {
        let mut opened = OpenClipboard(Some(owner));
        for _ in 0..retries {
            if opened.is_ok() {
                break;
            }
            sleep(OPEN_RETRY_DELAY);
            opened = OpenClipboard(Some(owner));
        }
        opened
    }
}

/// One clipboard format's bytes. `Ok(None)` means the format is over its memory limit and is
/// skipped on purpose (logged); `Err` means Windows couldn't hand the data over.
fn read_bytes(format: u32, max_bytes: usize) -> Result<Option<Vec<u8>>> {
    // SAFETY: the caller holds the open clipboard. GlobalSize bounds the slice, GlobalLock
    // keeps its allocation stable until the bytes have been copied, and ownership stays with Windows.
    unsafe {
        let handle = GetClipboardData(format)?;
        let global = HGLOBAL(handle.0);
        let size = GlobalSize(global);
        if !allocation_allowed(size, max_bytes) {
            crate::app::log("Clipboard format exceeds its memory limit; skipped.");
            return Ok(None);
        }
        let ptr = GlobalLock(global) as *const u8;
        if ptr.is_null() {
            return Err(windows::core::Error::from_thread());
        }
        let bytes = std::slice::from_raw_parts(ptr, size).to_vec();
        // Win32 returns false when the last lock is released; that is the expected result here.
        let _ = GlobalUnlock(global);
        Ok(Some(bytes))
    }
}

/// Optional formats (rich text, images) are skipped on any failure, so a fallback format can be tried.
fn bytes_of(format: u32, max_bytes: usize) -> Option<Vec<u8>> {
    read_bytes(format, max_bytes).ok().flatten()
}

/// Bytes up to the first NUL, as text. `strict` returns None for invalid UTF-8 instead of replacing bad bytes,
/// which would change the byte length and break CF_HTML's offsets. RTF is 7-bit ASCII, so it can stay lossy.
fn narrow_text(bytes: &[u8], strict: bool) -> Option<String> {
    let end = bytes.iter().position(|b| *b == 0).unwrap_or(bytes.len());
    if strict { String::from_utf8(bytes[..end].to_vec()).ok() } else { Some(String::from_utf8_lossy(&bytes[..end]).into_owned()) }
}

/// One rich format (HTML or RTF) from the open clipboard, logging it when the owner took long to render it.
fn rich_text(name: &str, format: u32, strict: bool, source: &str) -> Option<String> {
    let started = Instant::now();
    let bytes = bytes_of(format, MAX_FORMAT_BYTES);
    let took = started.elapsed();
    if took > SLOW_RICH_READ {
        crate::app::log(&format!("slow clipboard read: {name} from {source} took {} ms", took.as_millis()));
    }
    narrow_text(&bytes?, strict)
}

/// The lowercase file name of an executable path (`excel.exe`), or empty.
pub fn exe_file_name(exe: &str) -> String {
    std::path::Path::new(exe).file_name().map(|f| f.to_string_lossy().to_lowercase()).unwrap_or_default()
}

/// The clipboard's text: `Ok(None)` when it is over the size limit, `Err` when it couldn't be read.
fn wide_text() -> Result<Option<String>> {
    let Some(bytes) = read_bytes(u32::from(CF_UNICODETEXT.0), MAX_TEXT_BYTES)? else { return Ok(None) };
    let units: Vec<u16> =
        bytes.as_chunks::<2>().0.iter().map(|c| u16::from_le_bytes([c[0], c[1]])).take_while(|u| *u != 0).collect();
    if units.len() > MAX_TEXT_UNITS {
        crate::app::log("Clipboard text exceeds its memory limit; skipped.");
        return Ok(None);
    }
    Ok(Some(String::from_utf16_lossy(&units)))
}

fn dropped_files() -> Option<Vec<PathBuf>> {
    unsafe {
        let handle = GetClipboardData(u32::from(CF_HDROP.0)).ok()?;
        let drop = HDROP(handle.0);
        let count = DragQueryFileW(drop, u32::MAX, None);
        if count > MAX_FILE_COUNT {
            return None;
        }
        let mut total_units = 0usize;
        let mut paths = Vec::new();
        for i in 0..count {
            let len = DragQueryFileW(drop, i, None) as usize;
            total_units = total_units.checked_add(len.checked_add(1)?)?;
            if len >= MAX_PATH_UNITS || total_units > MAX_TEXT_UNITS {
                return None;
            }
            let mut buf = vec![0u16; len + 1];
            let got = DragQueryFileW(drop, i, Some(&mut buf)) as usize;
            paths.push(PathBuf::from(OsString::from_wide(&buf[..got])));
        }
        (!paths.is_empty()).then_some(paths)
    }
}

/// True when the format holds a serialized DWORD of zero, which for `CanIncludeInClipboardHistory` and
/// `CanUploadToCloudClipboard` means "no" (Microsoft's Clipboard Formats page, cloud clipboard and clipboard
/// history formats); a nonzero value allows it. Reads only the first four bytes: HGLOBAL allocations may include
/// padding or other trailing bytes.
fn zero_dword_marker(format: u32) -> bool {
    unsafe {
        let Ok(handle) = GetClipboardData(format) else { return false };
        let global = HGLOBAL(handle.0);
        if GlobalSize(global) < size_of::<u32>() {
            return false;
        }
        let ptr = GlobalLock(global) as *const u8;
        if ptr.is_null() {
            return false;
        }
        let excluded = zero_marker(std::slice::from_raw_parts(ptr, size_of::<u32>()));
        // False means this last lock was released, not that unlocking failed.
        let _ = GlobalUnlock(global);
        excluded
    }
}

fn zero_marker(bytes: &[u8]) -> bool {
    bytes.get(..size_of::<u32>()) == Some(&0u32.to_le_bytes())
}

/// Whether a copy is private, from its three markers: either presence marker, or a zero-DWORD "can't include in
/// history" marker. A zero "can't upload to the cloud" marker alone isn't private (see `Copied`).
fn private_from(exclude: bool, viewer_ignore: bool, history_zero: bool) -> bool {
    exclude || viewer_ignore || history_zero
}

fn zero_dword(name: PCWSTR) -> bool {
    let marker = format(name);
    available(marker) && zero_dword_marker(marker)
}

/// Password managers mark their copies so clipboard tools skip or protect them, and private browser windows mark
/// theirs as not for history (Chromium's off-the-record copies set both history and cloud markers to zero). Stash
/// treats all of them as keys, and also a copy from a browser's own password pages, which carries no marker.
fn marked_private() -> bool {
    private_from(
        available(format(w!("ExcludeClipboardContentFromMonitorProcessing"))),
        available(format(w!("Clipboard Viewer Ignore"))),
        zero_dword(w!("CanIncludeInClipboardHistory")),
    ) || source_url().is_some_and(|url| from_password_page(&url))
}

/// Whether the clipboard carries any private marker, without opening it. The history marker's value needs an open
/// clipboard, so its presence counts; a normal read (`marked_private`) decides by the value.
pub fn may_be_private() -> bool {
    private_from(
        available(format(w!("ExcludeClipboardContentFromMonitorProcessing"))),
        available(format(w!("Clipboard Viewer Ignore"))),
        available(format(w!("CanIncludeInClipboardHistory"))),
    )
}

/// Browser pages whose copy buttons put saved passwords on the clipboard without any privacy marker. Edge's
/// toolbar key popup marks its copies, but the copy button on its Passwords settings page doesn't (a
/// clipboard log, 2026-11-15: only the "Chromium internal source URL" format, with
/// `edge://settings/autofill/passwords/details?domain=...`). The Chrome entries are its password manager pages.
const PASSWORD_PAGES: &[&str] = &[
    "edge://settings/autofill/passwords",
    "edge://settings/passwords",
    "edge://wallet/passwords",
    "chrome://password-manager",
    "chrome://settings/passwords",
];

/// Whether `url` (a Chromium copy's source page) is one of `PASSWORD_PAGES` or below it.
fn from_password_page(url: &str) -> bool {
    let url = url.trim().to_ascii_lowercase();
    PASSWORD_PAGES
        .iter()
        .any(|page| url.strip_prefix(page).is_some_and(|rest| rest.is_empty() || rest.starts_with(['/', '?', '#'])))
}

/// Longest source URL read; a longer value is cut there, which still keeps any `PASSWORD_PAGES` prefix.
const MAX_SOURCE_URL_BYTES: usize = 4096;

/// The page a Chromium browser copied from: its "Chromium internal source URL" format, a NUL-terminated
/// single-byte string. None when the copy has no such format.
fn source_url() -> Option<String> {
    let format = format(w!("Chromium internal source URL"));
    if !available(format) {
        return None;
    }
    unsafe {
        let handle = GetClipboardData(format).ok()?;
        let global = HGLOBAL(handle.0);
        let len = GlobalSize(global).min(MAX_SOURCE_URL_BYTES);
        let ptr = GlobalLock(global) as *const u8;
        if ptr.is_null() {
            return None;
        }
        let bytes = std::slice::from_raw_parts(ptr, len);
        let end = bytes.iter().position(|&b| b == 0).unwrap_or(len);
        let url = String::from_utf8_lossy(&bytes[..end]).into_owned();
        // False means this last lock was released, not that unlocking failed.
        let _ = GlobalUnlock(global);
        Some(url)
    }
}

/// Reads the clipboard. None when there's nothing Stash keeps (an empty clipboard, or a private copy that isn't text).
/// `source_file` is the copying app's lowercase file name (`exe_file_name`), or empty when unknown. `known_private`
/// marks a copy that was private before its app closed, since the marker may be gone by now (`copy_source`).
///
/// A clipboard whose owner is `stash_host` is Stash's own paste write, already in the history, so it reads as None.
/// The owner is checked inside the open clipboard, since a queued read can run after a paste replaced the contents.
pub fn read(owner: HWND, stash_host: HWND, source_file: &str, known_private: bool) -> Result<Option<Copied>> {
    with_open_clipboard(owner, || -> Result<Option<Copied>> {
        if self::owner() == Some(stash_host) {
            return Ok(None);
        }
        let private = known_private || marked_private();
        let local_only = zero_dword(w!("CanUploadToCloudClipboard"));
        // An unreadable or oversized file list falls back to the copy's text or image formats.
        if !private
            && available(u32::from(CF_HDROP.0))
            && let Some(files) = dropped_files()
        {
            return Ok(Some(Copied::Files(files)));
        }
        if available(u32::from(CF_UNICODETEXT.0)) {
            let Some(text) = wide_text()? else { return Ok(None) };
            if text.trim().is_empty() {
                return Ok(None);
            }
            if private {
                return Ok(Some(Copied::Text { text, html: None, rtf: None, secret: true, local_only }));
            }
            let html = format(w!("HTML Format"));
            let rtf = format(w!("Rich Text Format"));
            let skip_rtf = SLOW_RTF_SOURCES.contains(&source_file);
            return Ok(Some(Copied::Text {
                text,
                html: available(html).then(|| rich_text("HTML Format", html, true, source_file)).flatten(),
                rtf: (available(rtf) && !skip_rtf).then(|| rich_text("Rich Text Format", rtf, false, source_file)).flatten(),
                secret: false,
                local_only,
            }));
        }
        if private {
            return Ok(None);
        }
        let png = format(w!("PNG"));
        // A PNG that can't be read falls back to the DIB most image copies also carry.
        if available(png)
            && let Some(bytes) = bytes_of(png, MAX_FORMAT_BYTES)
        {
            return Ok(Some(Copied::Png { bytes, local_only }));
        }
        if available(u32::from(CF_DIB.0)) {
            return read_bytes(u32::from(CF_DIB.0), MAX_DIB_BYTES)
                .map(|bytes| bytes.map(|bytes| Copied::Dib { bytes, local_only }));
        }
        Ok(None)
    })
}

/// Only the plain text, for a caller that doesn't keep the copy (Ctrl+V into the search box). It skips the HTML and RTF
/// reads, which can make the clipboard's owner render them and block the caller.
pub fn read_text(owner: HWND) -> Result<Option<String>> {
    with_open_clipboard(owner, || if available(u32::from(CF_UNICODETEXT.0)) { wide_text() } else { Ok(None) })
}

/// Runs `read` with the clipboard open, closing it even when `read` fails; errors stay distinct from
/// unsupported or nontext data.
fn with_open_clipboard<T>(owner: HWND, read: impl FnOnce() -> Result<T>) -> Result<T> {
    open(owner, READ_OPEN_RETRIES)?;
    let result = read();
    // SAFETY: open(owner) succeeded above, and `read` only borrows clipboard handles.
    // A failed close can't undo a completed read, so the copy is kept.
    if let Err(error) = unsafe { CloseClipboard() } {
        crate::app::log(&format!("Could not close the clipboard after reading: {error}"));
    }
    result
}

/// The window that owns the clipboard now, or None.
pub fn owner() -> Option<HWND> {
    unsafe { GetClipboardOwner().ok().filter(|h| !h.is_invalid()) }
}

pub fn exe_of_window(hwnd: HWND) -> String {
    unsafe {
        let mut pid = 0;
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
        if pid == 0 {
            return String::new();
        }
        let Ok(process) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) else { return String::new() };
        let exe = exe_of_process(process);
        // The process is no longer used; a cleanup error cannot improve this optional source label.
        let _ = CloseHandle(process);
        exe
    }
}

/// The program's path, or empty when Windows won't say. `process` needs `PROCESS_QUERY_LIMITED_INFORMATION`.
pub fn exe_of_process(process: HANDLE) -> String {
    let mut buf = [0u16; SOURCE_PATH_UNITS];
    let mut len = buf.len() as u32;
    match unsafe { QueryFullProcessImageNameW(process, PROCESS_NAME_WIN32, PWSTR(buf.as_mut_ptr()), &mut len) } {
        Ok(()) => String::from_utf16_lossy(&buf[..len as usize]),
        Err(_) => String::new(),
    }
}

/// The app in front, which is who copied when the clipboard has no owner.
pub fn front_app() -> String {
    exe_of_window(unsafe { GetForegroundWindow() })
}

fn global_copy(bytes: &[u8]) -> Result<HGLOBAL> {
    unsafe {
        let handle = GlobalAlloc(GMEM_MOVEABLE, bytes.len().max(1))?;
        let target = GlobalLock(handle);
        if target.is_null() {
            let error = windows::core::Error::from_thread();
            // Allocation never transferred to Windows; preserve the lock failure while releasing it.
            let _ = GlobalFree(Some(handle));
            return Err(error);
        }
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), target as *mut u8, bytes.len());
        // False means this last lock was released, not that unlocking failed.
        let _ = GlobalUnlock(handle);
        Ok(handle)
    }
}

fn put(format: u32, bytes: &[u8]) -> Result<()> {
    let handle = global_copy(bytes)?;
    unsafe {
        if let Err(e) = SetClipboardData(format, Some(HANDLE(handle.0))) {
            // Failed SetClipboardData leaves ownership here; preserve its error after freeing the handle.
            let _ = GlobalFree(Some(handle));
            return Err(e);
        }
    }
    Ok(())
}

fn nul_terminated(text: &str) -> Vec<u8> {
    text.bytes().chain([0]).collect()
}

fn wide(text: &str) -> Vec<u8> {
    text.encode_utf16().chain([0]).flat_map(u16::to_le_bytes).collect()
}

/// CF_HDROP uses native UTF-16 paths, including unpaired surrogates, and a double-NUL terminator.
fn dropfiles_bytes(paths: &[PathBuf]) -> Vec<u8> {
    let header = DROPFILES { pFiles: size_of::<DROPFILES>() as u32, pt: POINT::default(), fNC: false.into(), fWide: true.into() };
    // SAFETY: DROPFILES has only initialized integer/POINT/BOOL fields and no padding on Windows.
    let mut bytes = unsafe { std::slice::from_raw_parts(&raw const header as *const u8, size_of::<DROPFILES>()) }.to_vec();
    for path in paths {
        bytes.extend(path.as_os_str().encode_wide().chain([0]).flat_map(u16::to_le_bytes));
    }
    if paths.is_empty() {
        bytes.extend_from_slice(&[0, 0]);
    }
    bytes.extend_from_slice(&[0, 0]);
    bytes
}

/// What a paste puts on the clipboard.
pub enum Payload<'a> {
    Text { text: &'a str, html: Option<&'a str>, rtf: Option<&'a str>, secret: bool },
    Image { dib: Vec<u8>, png: Vec<u8> },
    Files(&'a [PathBuf]),
}

/// Keep the write's own result while clearing a partial payload and always releasing the clipboard. A failed
/// close is only logged, since the data is already set.
fn finish_write(result: Result<()>, clear: impl FnOnce() -> Result<()>, close: impl FnOnce() -> Result<()>) -> Result<()> {
    if result.is_err()
        && let Err(error) = clear()
    {
        crate::app::log(&format!("Could not clear a failed clipboard write: {error}"));
    }
    if let Err(error) = close() {
        crate::app::log(&format!("Could not close the clipboard after writing: {error}"));
    }
    result
}

pub fn write(owner: HWND, payload: &Payload) -> Result<()> {
    open(owner, WRITE_OPEN_RETRIES)?;
    let result = unsafe { EmptyClipboard() }.and_then(|()| match payload {
        Payload::Text { text, html, rtf, secret } => {
            put(u32::from(CF_UNICODETEXT.0), &wide(text))?;
            if let Some(h) = html {
                put(format(w!("HTML Format")), &nul_terminated(h))?;
            }
            if let Some(r) = rtf {
                put(format(w!("Rich Text Format")), &nul_terminated(r))?;
            }
            if *secret {
                // Keeps the key out of Windows' history, the cloud clipboard, and other clipboard tools.
                put(format(w!("ExcludeClipboardContentFromMonitorProcessing")), &[0])?;
                put(format(w!("CanIncludeInClipboardHistory")), &0u32.to_le_bytes())?;
                put(format(w!("CanUploadToCloudClipboard")), &0u32.to_le_bytes())?;
            }
            Ok(())
        }
        Payload::Image { dib, png } => {
            put(u32::from(CF_DIB.0), dib)?;
            put(format(w!("PNG")), png)
        }
        Payload::Files(paths) => {
            put(u32::from(CF_HDROP.0), &dropfiles_bytes(paths))?;
            put(format(w!("Preferred DropEffect")), &DROPEFFECT_COPY.0.to_le_bytes())
        }
    });
    // SAFETY: open(owner) succeeded, and finish_write always closes after any required rollback.
    finish_write(result, || unsafe { EmptyClipboard() }, || unsafe { CloseClipboard() })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_partial_write_is_cleared_before_close_and_a_close_failure_keeps_the_write_result() {
        use std::cell::RefCell;
        use windows::Win32::Foundation::{E_ACCESSDENIED, E_FAIL};
        let calls = RefCell::new(Vec::new());
        let result = finish_write(
            Err(windows::core::Error::from_hresult(E_FAIL)),
            || {
                calls.borrow_mut().push("clear");
                Ok(())
            },
            || {
                calls.borrow_mut().push("close");
                Err(windows::core::Error::from_hresult(E_ACCESSDENIED))
            },
        );
        assert_eq!(result.unwrap_err().code(), E_FAIL);
        assert_eq!(*calls.borrow(), ["clear", "close"]);
        let result = finish_write(
            Ok(()),
            || panic!("successful payload must stay"),
            || Err(windows::core::Error::from_hresult(E_ACCESSDENIED)),
        );
        assert!(result.is_ok());
    }

    #[test]
    fn dropped_paths_preserve_native_utf16_and_double_nul_termination() {
        let native: Vec<u16> = "C:\\😀".encode_utf16().chain([0xD800]).collect();
        let bytes = dropfiles_bytes(&[PathBuf::from(OsString::from_wide(&native))]);
        let header: DROPFILES = unsafe { std::ptr::read_unaligned(bytes.as_ptr().cast()) };
        assert_eq!(header.pFiles as usize, size_of::<DROPFILES>());
        assert!(header.fWide.as_bool());
        let units: Vec<u16> =
            bytes[header.pFiles as usize..].as_chunks::<2>().0.iter().map(|unit| u16::from_le_bytes(*unit)).collect();
        assert_eq!(units, native.into_iter().chain([0, 0]).collect::<Vec<_>>());
        assert_eq!(&dropfiles_bytes(&[])[size_of::<DROPFILES>()..], &[0; 4]);
    }

    #[test]
    fn privacy_markers_accept_padded_allocations_without_copying_the_padding() {
        assert!(zero_marker(&[0; 4]));
        assert!(zero_marker(&[0, 0, 0, 0, 42, 42, 42, 42]));
        assert!(!zero_marker(&[1, 0, 0, 0]));
        assert!(!zero_marker(&[0; 3]));
    }

    #[test]
    fn html_with_invalid_utf8_is_dropped_but_rtf_stays_lossy() {
        let html = b"Version:0.9\r\nStartHTML:0000000105\r\n<html>caf\xE9</html>\0trailing";
        assert_eq!(narrow_text(html, true), None);
        let valid = "Version:0.9\r\n<html>café</html>".as_bytes();
        assert_eq!(narrow_text(valid, true).as_deref(), Some("Version:0.9\r\n<html>café</html>"));
        assert_eq!(narrow_text(b"{\\rtf1 caf\xE9}\0", false).as_deref(), Some("{\\rtf1 caf\u{FFFD}}"));
    }

    #[test]
    fn password_pages_match_by_prefix_only() {
        assert!(from_password_page("edge://settings/autofill/passwords/details?domain=act.org"));
        assert!(from_password_page("EDGE://settings/passwords"));
        assert!(from_password_page("chrome://password-manager/passwords/act.org"));
        assert!(!from_password_page("edge://settings/autofill/passwordsx"));
        assert!(!from_password_page("edge://settings/appearance"));
        assert!(!from_password_page("https://example.com/?edge://settings/passwords"));
        assert!(!from_password_page(""));
    }

    #[test]
    fn each_marker_alone_makes_a_copy_private() {
        assert!(!private_from(false, false, false));
        assert!(private_from(true, false, false));
        assert!(private_from(false, true, false));
        assert!(private_from(false, false, true));
    }

    #[test]
    fn exe_file_names_are_lowercase_file_names() {
        assert_eq!(exe_file_name(r"C:\Program Files\Microsoft Office\root\Office16\EXCEL.EXE"), "excel.exe");
        assert_eq!(exe_file_name(""), "");
        assert!(SLOW_RTF_SOURCES.contains(&exe_file_name(r"C:\x\WINWORD.EXE").as_str()));
    }

    #[test]
    fn clipboard_sizes_are_bounded_before_copying() {
        for limit in [MAX_TEXT_BYTES, MAX_FORMAT_BYTES, MAX_DIB_BYTES] {
            assert!(!allocation_allowed(0, limit));
            assert!(allocation_allowed(limit, limit));
            assert!(!allocation_allowed(limit + 1, limit));
            assert!(!allocation_allowed(usize::MAX, limit));
        }
    }
}
