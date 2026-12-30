//! Native file-copy clipboard ownership; called on a worker, never the input thread.
use std::{os::windows::ffi::OsStrExt, path::Path};
use windows::{
    Win32::{
        Foundation::{E_INVALIDARG, GlobalFree, HANDLE, HGLOBAL, HWND},
        System::{
            DataExchange::{CloseClipboard, EmptyClipboard, OpenClipboard, RegisterClipboardFormatW, SetClipboardData},
            Memory::{GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalUnlock},
            Ole::CF_HDROP,
        },
        UI::Shell::DROPFILES,
    },
    core::{Result, w},
};
// Existing retry policy: ten attempts spanning at most 180 ms of contention.
const COPY_ATTEMPTS: usize = 10;
const COPY_RETRY_MS: u64 = 20;
/// Frees a `GlobalAlloc` block on drop unless `release` handed it to the clipboard.
struct PendingGlobal(HGLOBAL);

impl PendingGlobal {
    fn release(mut self) -> HGLOBAL {
        std::mem::take(&mut self.0)
    }
}

impl Drop for PendingGlobal {
    fn drop(&mut self) {
        if !self.0.0.is_null() {
            unsafe {
                // GlobalFree returns NULL on success, which this Windows binding exposes as an error; cleanup is best-effort.
                let _ = GlobalFree(Some(self.0));
            }
        }
    }
}

/// Puts the file on the clipboard the way Explorer's Copy does, so Paste in a folder copies it.
pub fn copy_file(host: HWND, path: &Path) -> Result<()> {
    let memory = file_drop(path)?;
    let effect = copy_effect()?;
    let session = ClipboardSession::open(host)?;
    unsafe {
        EmptyClipboard()?;
    }
    transfer(u32::from(CF_HDROP.0), memory)?;
    let format = unsafe { RegisterClipboardFormatW(w!("Preferred DropEffect")) };
    if format != 0
        && let Err(error) = transfer(format, effect)
    {
        // CF_HDROP is already on the clipboard and remains usable without this optional copy hint.
        crate::app::log(&format!("copy: couldn't set Preferred DropEffect: {error}"));
    }
    drop(session);
    Ok(())
}

/// Build the native DROPFILES header and double-NUL-terminated UTF-16 payload.
fn file_drop(path: &Path) -> Result<PendingGlobal> {
    let mut wide: Vec<u16> = path.as_os_str().encode_wide().collect();
    if wide.is_empty() || wide.contains(&0) {
        return Err(windows::core::Error::from(E_INVALIDARG));
    }
    wide.extend([0, 0]);
    let header = size_of::<DROPFILES>();
    unsafe {
        let memory = PendingGlobal(GlobalAlloc(GMEM_MOVEABLE, header + wide.len() * size_of::<u16>())?);
        let base = GlobalLock(memory.0) as *mut u8;
        if base.is_null() {
            return Err(windows::core::Error::from_thread());
        }
        let files = DROPFILES { pFiles: header as u32, fWide: true.into(), ..Default::default() };
        std::ptr::write_unaligned(base.cast::<DROPFILES>(), files);
        std::ptr::copy_nonoverlapping(wide.as_ptr().cast::<u8>(), base.add(header), wide.len() * size_of::<u16>());
        // Win32 reports FALSE when the last lock is successfully released; the wrapper cannot distinguish it here.
        let _ = GlobalUnlock(memory.0);
        Ok(memory)
    }
}

fn copy_effect() -> Result<PendingGlobal> {
    unsafe {
        let memory = PendingGlobal(GlobalAlloc(GMEM_MOVEABLE, size_of::<u32>())?);
        let value = GlobalLock(memory.0).cast::<u32>();
        if value.is_null() {
            return Err(windows::core::Error::from_thread());
        }
        *value = windows::Win32::System::Ole::DROPEFFECT_COPY.0;
        // Win32 reports FALSE when the last lock is successfully released; the wrapper cannot distinguish it here.
        let _ = GlobalUnlock(memory.0);
        Ok(memory)
    }
}

/// Windows owns the allocation only after SetClipboardData succeeds.
fn transfer(format: u32, memory: PendingGlobal) -> Result<()> {
    unsafe {
        SetClipboardData(format, Some(HANDLE(memory.0.0)))?;
    }
    memory.release();
    Ok(())
}

// CloseClipboard must run even when EmptyClipboard or SetClipboardData fails.
struct ClipboardSession;
impl ClipboardSession {
    fn open(host: HWND) -> Result<Self> {
        for attempt in 0..COPY_ATTEMPTS {
            match unsafe { OpenClipboard(Some(host)) } {
                Ok(()) => return Ok(Self),
                Err(error) if attempt + 1 == COPY_ATTEMPTS => return Err(error),
                Err(_) => std::thread::sleep(std::time::Duration::from_millis(COPY_RETRY_MS)),
            }
        }
        unreachable!("COPY_ATTEMPTS is nonzero")
    }
}
impl Drop for ClipboardSession {
    fn drop(&mut self) {
        if let Err(error) = unsafe { CloseClipboard() } {
            crate::app::log(&format!("copy: couldn't close clipboard: {error}"));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{DROPFILES, E_INVALIDARG, file_drop};
    use std::os::windows::ffi::OsStrExt;
    use std::{mem::size_of, path::Path, slice};
    use windows::Win32::System::Memory::{GlobalLock, GlobalUnlock};

    #[test]
    fn file_drop_encodes_an_absolute_unicode_path_for_explorer() {
        let path = Path::new(r"C:\files\café.txt");
        let memory = file_drop(path).unwrap();
        let base = unsafe { GlobalLock(memory.0) }.cast::<u8>();
        assert!(!base.is_null());

        let header = unsafe { std::ptr::read_unaligned(base.cast::<DROPFILES>()) };
        let expected: Vec<u16> = path.as_os_str().encode_wide().chain([0, 0]).collect();
        let payload = unsafe { slice::from_raw_parts(base.add(header.pFiles as usize).cast::<u16>(), expected.len()) };

        assert_eq!(header.pFiles as usize, size_of::<DROPFILES>());
        assert!(header.fWide.as_bool());
        assert!(path.is_absolute());
        assert_eq!(payload, expected);
        assert_eq!(&payload[payload.len() - 2..], &[0, 0]);

        // Win32 reports FALSE when the last lock is successfully released; the wrapper cannot distinguish it here.
        let _ = unsafe { GlobalUnlock(memory.0) };
    }

    #[test]
    fn file_drop_rejects_empty_paths_and_embedded_nuls() {
        for path in [Path::new(""), Path::new("C:\\bad\0path")] {
            assert_eq!(file_drop(path).err().unwrap().code(), E_INVALIDARG);
        }
    }
}
