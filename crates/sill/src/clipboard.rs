//! Putting text on the clipboard, plainly or marked private.
//!
//! A private copy (a one-time code) carries the three formats Windows documents for keeping a copy out of its
//! clipboard history and off the user's other devices (Microsoft Learn, "Clipboard Formats", Cloud Clipboard and
//! Clipboard History Formats, <https://learn.microsoft.com/en-us/windows/win32/dataxchg/clipboard-formats>).
//! `ExcludeClipboardContentFromMonitorProcessing` alone covers both; the two zero markers are what some clipboard
//! tools look for instead. A password manager marks its copies the same way, and Stash masks them.

use windows::{
    Win32::{
        Foundation::{E_INVALIDARG, GlobalFree, HANDLE, HGLOBAL, HWND},
        System::{
            DataExchange::{
                CloseClipboard, EmptyClipboard, OpenClipboard, RegisterClipboardFormatW,
                SetClipboardData,
            },
            Memory::{GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalUnlock},
            Ole::CF_UNICODETEXT,
        },
    },
    core::{Error, PCWSTR, Result, w},
};

/// How many times to try opening the clipboard, and the wait between tries, while another program holds it.
const OPEN_ATTEMPTS: usize = 10;
const OPEN_RETRY: std::time::Duration = std::time::Duration::from_millis(20);

/// A serialized DWORD of zero, "no" in the two `Can…` formats; the `Exclude…` format takes any data.
const NO: [u8; 4] = 0u32.to_le_bytes();
const PRIVATE_MARKERS: [PCWSTR; 3] = [
    w!("ExcludeClipboardContentFromMonitorProcessing"),
    w!("CanIncludeInClipboardHistory"),
    w!("CanUploadToCloudClipboard"),
];

/// Puts `text` on the clipboard as `CF_UNICODETEXT`, replacing what is there. `owner` is a window of the caller's:
/// the clipboard needs an owner for `SetClipboardData` to work after `EmptyClipboard`.
pub fn copy_text(owner: HWND, text: &str) -> Result<()> {
    write(owner, vec![text_item(text)?])
}

/// [`copy_text`] for a secret: the copy stays out of Windows' clipboard history and cloud sync. It never falls back
/// to an unmarked copy; if a marker can't be set, the copy fails.
pub fn copy_private_text(owner: HWND, text: &str) -> Result<()> {
    let mut items = vec![];
    for marker in PRIVATE_MARKERS {
        // SAFETY: the name is a static NUL-terminated string.
        let format = unsafe { RegisterClipboardFormatW(marker) };
        if format == 0 {
            return Err(Error::from_thread());
        }
        items.push((format, Block::new(&NO)?));
    }
    items.push(text_item(text)?);
    write(owner, items)
}

fn text_item(text: &str) -> Result<(u32, Block)> {
    if text.contains('\0') {
        return Err(Error::from(E_INVALIDARG));
    }
    let bytes: Vec<u8> = text
        .encode_utf16()
        .chain([0])
        .flat_map(u16::to_le_bytes)
        .collect();
    Ok((u32::from(CF_UNICODETEXT.0), Block::new(&bytes)?))
}

/// Replaces the clipboard's contents with `items`, all or nothing: a failure partway leaves it empty.
fn write(owner: HWND, items: Vec<(u32, Block)>) -> Result<()> {
    open(owner)?;
    // SAFETY: `open` succeeded, so this thread holds the clipboard until the close below, on every path.
    unsafe {
        let result = EmptyClipboard().and_then(|()| {
            items
                .into_iter()
                .try_for_each(|(format, block)| block.give(format))
        });
        if result.is_err() {
            // Best effort: the write's own error is the one worth reporting.
            let _ = EmptyClipboard();
        }
        // The data is already set or the write failed; either way the clipboard must be released.
        let _ = CloseClipboard();
        result
    }
}

fn open(owner: HWND) -> Result<()> {
    for attempt in 0..OPEN_ATTEMPTS {
        // SAFETY: `owner` is a live window of the caller's.
        match unsafe { OpenClipboard(Some(owner)) } {
            Err(error) if attempt + 1 == OPEN_ATTEMPTS => return Err(error),
            Err(_) => std::thread::sleep(OPEN_RETRY),
            Ok(()) => return Ok(()),
        }
    }
    unreachable!("OPEN_ATTEMPTS is nonzero")
}

/// A global memory block holding one format's bytes, freed on drop unless the clipboard took it.
struct Block(HGLOBAL);
impl Block {
    fn new(bytes: &[u8]) -> Result<Self> {
        // SAFETY: the block is sized for `bytes` and written only while locked.
        unsafe {
            let block = Self(GlobalAlloc(GMEM_MOVEABLE, bytes.len())?);
            let target = GlobalLock(block.0);
            if target.is_null() {
                return Err(Error::from_thread());
            }
            std::ptr::copy_nonoverlapping(bytes.as_ptr(), target.cast(), bytes.len());
            // False means the last lock was released, not that unlocking failed.
            let _ = GlobalUnlock(block.0);
            Ok(block)
        }
    }
    /// Hands the block to the open clipboard, which owns it only after `SetClipboardData` succeeds.
    fn give(self, format: u32) -> Result<()> {
        // SAFETY: the caller holds the open clipboard, and the block is a `GMEM_MOVEABLE` allocation.
        unsafe { SetClipboardData(format, Some(HANDLE(self.0.0)))? };
        std::mem::forget(self);
        Ok(())
    }
}
impl Drop for Block {
    fn drop(&mut self) {
        // SAFETY: `give` forgets the block once Windows owns it, so this one is still ours.
        unsafe {
            // GlobalFree returns NULL on success, which this binding reports as an error; cleanup is best effort.
            let _ = GlobalFree(Some(self.0));
        }
    }
}
