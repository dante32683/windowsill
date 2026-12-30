//! A whole file mapped read-only into memory (`CreateFileMappingW`, `MapViewOfFile`), so a loaded index's base
//! is read in place (`base::Column`) instead of copied to the heap: its pages are file-backed, which Windows can
//! drop under memory pressure and read back from the file, rather than private memory it would have to page out
//! (`docs/performance.md`, What the SYSTEM service needs resident). A disk error under a mapped page is an access
//! violation, not an `Err`; the service's restart on failure then loads or rebuilds (accepted there).
use crate::base::Backing;
use std::{fs::File, io, os::windows::io::AsRawHandle};
use windows::{
    Win32::{
        Foundation::{CloseHandle, HANDLE},
        System::Memory::{
            CreateFileMappingW, FILE_MAP_READ, MEMORY_MAPPED_VIEW_ADDRESS, MapViewOfFile,
            PAGE_READONLY, UnmapViewOfFile,
        },
    },
    core::PCWSTR,
};

/// A file's bytes, mapped. The file stays open inside it, and whoever opened it keeps writers out with the share
/// mode, since `Backing` promises bytes that don't change.
pub struct MappedFile {
    view: MEMORY_MAPPED_VIEW_ADDRESS,
    len: usize,
    mapping: HANDLE,
    file: File,
}

// The view is read-only memory owned by this value; the handles are kernel objects usable from any thread.
unsafe impl Send for MappedFile {}
unsafe impl Sync for MappedFile {}

impl MappedFile {
    /// Map all of `file`, which must be open for reading and not empty (Windows can't map an empty file).
    pub fn new(file: File) -> io::Result<Self> {
        let len = usize::try_from(file.metadata()?.len())
            .map_err(|_| io::Error::other("the file is too large to map"))?;
        if len == 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "an empty file can't be mapped",
            ));
        }
        let handle = HANDLE(file.as_raw_handle());
        // Size 0 and 0 maps the whole file as it is now.
        let mapping =
            unsafe { CreateFileMappingW(handle, None, PAGE_READONLY, 0, 0, PCWSTR::null()) }
                .map_err(io::Error::from)?;
        let view = unsafe { MapViewOfFile(mapping, FILE_MAP_READ, 0, 0, 0) };
        if view.Value.is_null() {
            let error = io::Error::last_os_error();
            let _ = unsafe { CloseHandle(mapping) };
            return Err(error);
        }
        Ok(Self {
            view,
            len,
            mapping,
            file,
        })
    }

    /// Put the file's written bytes on disk (`FlushFileBuffers` on the handle it was mapped from). Fails when that
    /// handle was opened for reading only. No handle that could write is ever handed out, so the bytes a view
    /// reads can't change through this value.
    pub fn sync(&self) -> io::Result<()> {
        self.file.sync_all()
    }
}

impl Backing for MappedFile {
    fn bytes(&self) -> &[u8] {
        // SAFETY: the view maps `len` readable bytes and lives until `drop`, which needs `&mut self`.
        unsafe { std::slice::from_raw_parts(self.view.Value.cast::<u8>(), self.len) }
    }
}

impl Drop for MappedFile {
    fn drop(&mut self) {
        let _ = unsafe { UnmapViewOfFile(self.view) };
        let _ = unsafe { CloseHandle(self.mapping) };
    }
}
