//! Blocking directory notifications; no metadata polling while idle. Used for Banners' settings and themes, and
//! for Windows' toast store (`listener.rs`).
use std::{
    os::windows::io::AsRawHandle,
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant},
};
use windows::{
    Win32::{
        Foundation::{CloseHandle, E_FAIL, HANDLE, HWND, LPARAM, WPARAM},
        Storage::FileSystem::*,
        System::IO::CancelSynchronousIo,
        UI::WindowsAndMessaging::PostMessageW,
    },
    core::{HSTRING, Result},
};
// Chosen bound, not measured; repeat cancellation if it precedes the next directory read.
const STOP_POLL: Duration = Duration::from_millis(1);
// Chosen bound, not measured; cap the time Quit waits for the watcher.
const STOP_TIMEOUT: Duration = Duration::from_secs(1);
// FILE_NOTIFY_INFORMATION (winnt.h): NextEntryOffset, Action, and FileNameLength are
// three DWORDs before the UTF-16 FileName; the length field starts at byte 8.
const NOTIFY_HEADER_BYTES: usize = 12;
const NOTIFY_NAME_LENGTH_OFFSET: usize = 8;
// Chosen size, not measured: one read holds hundreds of short-name records, and a
// settings, theme, or toast-store write changes only a few files.
const NOTIFY_BUFFER_BYTES: usize = 32 * 1024;

pub struct Watcher {
    thread: Option<thread::JoinHandle<()>>,
    stopping: Arc<AtomicBool>,
}
impl Watcher {
    /// Watches Banners' data or presets folder and posts `WATCH` to the controller when settings or a theme change.
    pub fn settings(path: &Path, hwnd: HWND) -> Result<Self> {
        let target = hwnd.0 as isize;
        let theme_directory = path
            .file_name()
            .is_some_and(|n| n.eq_ignore_ascii_case("themes"));
        Self::new(
            path,
            true,
            move |name| {
                name == "settings.json"
                    || (name.ends_with(".json")
                        && (theme_directory || name.starts_with("themes\\")))
            },
            move || unsafe {
                // Fails only when the controller is gone (shutdown) or its queue
                // is full; a later change posts again.
                let _ = PostMessageW(
                    Some(HWND(target as *mut _)),
                    super::messages::controller::WATCH,
                    WPARAM(0),
                    LPARAM(0),
                );
            },
        )
    }
    /// Watches `path` (and its subfolders when `subtree`) on a thread of its own and calls `changed` after each
    /// batch of notifications that names a file `wanted` accepts (given the lowercased path relative to `path`).
    pub fn new(
        path: &Path,
        subtree: bool,
        wanted: impl Fn(&str) -> bool + Send + 'static,
        changed: impl Fn() + Send + 'static,
    ) -> Result<Self> {
        let file = unsafe {
            CreateFileW(
                &HSTRING::from(path.as_os_str()),
                FILE_LIST_DIRECTORY.0,
                FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                None,
                OPEN_EXISTING,
                FILE_FLAG_BACKUP_SEMANTICS,
                None,
            )?
        };
        let handle = file.0 as isize;
        let stopping = Arc::new(AtomicBool::new(false));
        let stop = stopping.clone();
        let thread = thread::Builder::new()
            .name("Banners watcher".into())
            .spawn(move || unsafe {
                let handle = HANDLE(handle as *mut _);
                let mut buffer = [0u8; NOTIFY_BUFFER_BYTES];
                loop {
                    if stop.load(Ordering::Relaxed) {
                        break;
                    }
                    let mut bytes = 0;
                    if ReadDirectoryChangesW(
                        handle,
                        buffer.as_mut_ptr().cast(),
                        buffer.len() as u32,
                        subtree,
                        FILE_NOTIFY_CHANGE_LAST_WRITE
                            | FILE_NOTIFY_CHANGE_FILE_NAME
                            | FILE_NOTIFY_CHANGE_SIZE,
                        Some(&mut bytes),
                        None,
                        None,
                    )
                    .is_err()
                    {
                        break;
                    }
                    let mut offset = 0usize;
                    let mut relevant = false;
                    let dword = |at: usize| {
                        u32::from_le_bytes([
                            buffer[at],
                            buffer[at + 1],
                            buffer[at + 2],
                            buffer[at + 3],
                        ]) as usize
                    };
                    while offset + NOTIFY_HEADER_BYTES <= bytes as usize {
                        let next = dword(offset);
                        let length = dword(offset + NOTIFY_NAME_LENGTH_OFFSET);
                        let name_start = offset + NOTIFY_HEADER_BYTES;
                        if name_start + length > bytes as usize {
                            break;
                        }
                        let name = buffer[name_start..name_start + length]
                            .as_chunks::<2>()
                            .0
                            .iter()
                            .map(|s| u16::from_le_bytes([s[0], s[1]]))
                            .collect::<Vec<_>>();
                        let name = String::from_utf16_lossy(&name).to_lowercase();
                        relevant |= wanted(&name);
                        if next == 0 {
                            break;
                        }
                        offset += next;
                    }
                    if relevant {
                        changed();
                    }
                }
                // Thread exit: nothing else uses the handle, and the error has no reader.
                let _ = CloseHandle(handle);
            });
        let thread = match thread {
            Ok(thread) => thread,
            Err(e) => {
                unsafe {
                    // Cleanup on an error path; the spawn error is the one worth reporting.
                    let _ = CloseHandle(file);
                }
                return Err(windows::core::Error::new(E_FAIL, e.to_string()));
            }
        };
        Ok(Self {
            thread: Some(thread),
            stopping,
        })
    }
}
impl Drop for Watcher {
    fn drop(&mut self) {
        self.stopping.store(true, Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            let handle = HANDLE(thread.as_raw_handle());
            let started = Instant::now();
            loop {
                if thread.is_finished() {
                    // The worker already ended; join only reports a panic, and Quit has
                    // nothing to do about one.
                    let _ = thread.join();
                    return;
                }
                if started.elapsed() >= STOP_TIMEOUT {
                    super::paths::log("theme watcher didn't stop; leaving it to process exit");
                    return;
                }
                unsafe {
                    // Fails with ERROR_NOT_FOUND while the worker is between reads; the
                    // loop retries until it finishes or STOP_TIMEOUT passes.
                    let _ = CancelSynchronousIo(handle);
                }
                thread::sleep(STOP_POLL);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dropping_a_watcher_on_a_quiet_directory_finishes_promptly() {
        // Chosen bound, not measured; let the worker enter its blocking directory read.
        const READ_SETTLE: Duration = Duration::from_millis(50);
        // clock: a drop that gives up returns only after STOP_TIMEOUT, so anything under it means the worker
        // stopped; a shutdown that waits for directory activity lands at or past it.
        const DROP_LIMIT: Duration = STOP_TIMEOUT;
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir =
            std::env::temp_dir().join(format!("banners-watcher-{}-{unique}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        let watcher = Watcher::settings(&dir, HWND::default()).unwrap();
        thread::sleep(READ_SETTLE);
        let started = Instant::now();
        drop(watcher);
        let elapsed = started.elapsed();
        std::fs::remove_dir(&dir).unwrap();
        assert!(elapsed < DROP_LIMIT, "watcher shutdown took {elapsed:?}");
    }

    #[test]
    fn a_write_to_a_wanted_file_calls_back_and_others_do_not() {
        // Chosen bound, not measured: let the worker enter its read.
        const READ_SETTLE: Duration = Duration::from_millis(50);
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "banners-watch-store-{}-{unique}",
            std::process::id()
        ));
        std::fs::create_dir(&dir).unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let watcher = Watcher::new(
            &dir,
            false,
            |name| name == "wanted.db",
            move || {
                let _ = tx.send(());
            },
        )
        .unwrap();
        thread::sleep(READ_SETTLE);
        std::fs::write(dir.join("other.txt"), b"x").unwrap();
        std::fs::write(dir.join("Wanted.db"), b"x").unwrap();
        let called = rx.recv_timeout(crate::UNHURRIED).is_ok();
        drop(watcher);
        std::fs::remove_dir_all(&dir).unwrap();
        assert!(called, "no callback for a wanted file");
    }

    #[test]
    fn an_unwanted_file_alone_does_not_call_back() {
        const READ_SETTLE: Duration = Duration::from_millis(50);
        const QUIET_WAIT: Duration = Duration::from_millis(300);
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "banners-watch-other-{}-{unique}",
            std::process::id()
        ));
        std::fs::create_dir(&dir).unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let watcher = Watcher::new(
            &dir,
            false,
            |name| name == "wanted.db",
            move || {
                let _ = tx.send(());
            },
        )
        .unwrap();
        thread::sleep(READ_SETTLE);
        std::fs::write(dir.join("other.txt"), b"x").unwrap();
        let called = rx.recv_timeout(QUIET_WAIT).is_ok();
        drop(watcher);
        std::fs::remove_dir_all(&dir).unwrap();
        assert!(!called, "a file the filter rejects called back");
    }
}
