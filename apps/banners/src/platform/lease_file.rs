//! Windows persistence boundary for the recovery journal.
use std::path::Path;
use windows::{
    Win32::Storage::FileSystem::{MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH, MoveFileExW},
    core::HSTRING,
};

pub(crate) fn replace(temp: &Path, target: &Path) -> Result<(), String> {
    // Request write-through at the rename boundary as well as syncing the file.
    // Windows does not support std's directory sync used on Unix.
    unsafe {
        MoveFileExW(
            &HSTRING::from(temp.as_os_str()),
            &HSTRING::from(target.as_os_str()),
            MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
        )
    }
    .map_err(|e| e.to_string())
}
