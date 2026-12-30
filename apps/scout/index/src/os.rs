//! Small wrappers over the Win32 calls the index needs, so the rest of the crate stays safe code.
use crate::{journal::JournalInfo, names};
use anyhow::{Context, Result, bail, ensure};
use std::{os::windows::io::AsRawHandle, path::Path};
use windows::{
    Wdk::{
        Foundation::OBJECT_ATTRIBUTES,
        Storage::FileSystem::{
            FILE_OPEN, FILE_OPEN_FOR_BACKUP_INTENT, FILE_OPEN_REPARSE_POINT, NtCreateFile,
        },
    },
    Win32::Foundation::{OBJ_CASE_INSENSITIVE, UNICODE_STRING},
};
use windows::{
    Win32::{
        Foundation::{
            CloseHandle, ERROR_ACCESS_DENIED, ERROR_FILE_NOT_FOUND, ERROR_INVALID_PARAMETER,
            ERROR_JOURNAL_DELETE_IN_PROGRESS, ERROR_JOURNAL_ENTRY_DELETED,
            ERROR_JOURNAL_NOT_ACTIVE, ERROR_NO_MORE_FILES, ERROR_OPERATION_ABORTED,
            ERROR_PATH_NOT_FOUND, GENERIC_READ, GENERIC_WRITE, HANDLE, LUID,
        },
        Security::{
            AdjustTokenPrivileges, LUID_AND_ATTRIBUTES, LookupPrivilegeValueW, SE_BACKUP_NAME,
            SE_PRIVILEGE_ENABLED, TOKEN_ADJUST_PRIVILEGES, TOKEN_PRIVILEGES, TOKEN_QUERY,
        },
        Storage::FileSystem::{
            BY_HANDLE_FILE_INFORMATION, CreateFileW, FILE_BASIC_INFO, FILE_BEGIN,
            FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_NO_BUFFERING, FILE_FLAG_OPEN_REPARSE_POINT,
            FILE_FLAG_SEQUENTIAL_SCAN, FILE_FLAGS_AND_ATTRIBUTES, FILE_ID_BOTH_DIR_INFO,
            FILE_ID_DESCRIPTOR, FILE_ID_DESCRIPTOR_0, FILE_LIST_DIRECTORY, FILE_READ_ATTRIBUTES,
            FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, FILE_STANDARD_INFO,
            FileBasicInfo, FileIdBothDirectoryInfo, FileIdBothDirectoryRestartInfo, FileIdType,
            FileStandardInfo, FlushFileBuffers, GetFileInformationByHandle,
            GetFileInformationByHandleEx, GetVolumeNameForVolumeMountPointW,
            MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH, MoveFileExW, OPEN_EXISTING,
            OpenFileById, ReadFile, SetFilePointerEx,
        },
        System::{
            IO::{CancelSynchronousIo, DeviceIoControl, IO_STATUS_BLOCK},
            Ioctl::{
                FSCTL_GET_NTFS_FILE_RECORD, FSCTL_GET_NTFS_VOLUME_DATA, FSCTL_QUERY_USN_JOURNAL,
                FSCTL_READ_USN_JOURNAL, NTFS_FILE_RECORD_INPUT_BUFFER, NTFS_VOLUME_DATA_BUFFER,
                READ_USN_JOURNAL_DATA_V0, USN_JOURNAL_DATA_V0,
            },
            Memory::{
                GetProcessHeaps, HEAP_SUMMARY, HeapOptimizeResources, HeapSetInformation,
                HeapSummary,
            },
            ProcessStatus::{
                K32EmptyWorkingSet, K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS,
                PROCESS_MEMORY_COUNTERS_EX,
            },
            Threading::{
                GetCurrentProcess, GetCurrentThread, OpenProcessToken, SetThreadPriority,
                THREAD_PRIORITY_BELOW_NORMAL,
            },
        },
    },
    core::{PCWSTR, PWSTR},
};

mod access;
mod secure;
pub use access::{ClientToken, FolderSecurity, VolumeSecurity};
pub(crate) use secure::Descriptor;
pub use secure::{
    FolderState, Prepared, check_admin_only_folder, folder_state, prepare_admin_only_folder,
    prepare_program_folder, program_folder_state, security_sddl, write_program_file,
};

/// `NTFS_FILE_RECORD_OUTPUT_BUFFER`: the file reference (8 bytes) and the record length (4) come before the
/// record bytes (winioctl.h).
const FILE_RECORD_HEADER: usize = 12;
/// UTF-16 units `GetVolumeNameForVolumeMountPointW` may write: `\\?\Volume{GUID}\` is 49 characters plus the NUL,
/// and the function's documentation asks for 50.
const VOLUME_GUID_PATH_UNITS: usize = 50;
/// Bytes per directory listing call; a folder with more children takes several calls.
const DIRECTORY_BUFFER: usize = 64 << 10;
/// Every share mode: the index only looks, and must never get in a program's way.
const SHARE_ALL: windows::Win32::Storage::FileSystem::FILE_SHARE_MODE =
    windows::Win32::Storage::FileSystem::FILE_SHARE_MODE(
        FILE_SHARE_READ.0 | FILE_SHARE_WRITE.0 | FILE_SHARE_DELETE.0,
    );

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(Some(0)).collect()
}

/// A path as the NUL-terminated UTF-16 the wide Win32 calls take.
fn wide_path(path: &Path) -> Vec<u16> {
    use std::os::windows::ffi::OsStrExt;
    path.as_os_str().encode_wide().chain(Some(0)).collect()
}

/// An open handle, closed on drop.
pub(crate) struct Owned(pub(crate) HANDLE);

impl Drop for Owned {
    fn drop(&mut self) {
        // SAFETY: the handle came from a successful open and is closed once. A failed close leaves nothing to undo.
        let _ = unsafe { CloseHandle(self.0) };
    }
}

/// An open NTFS volume, read as raw bytes. Opening one needs administrator rights.
pub struct Volume(HANDLE);

// The handle is used only through &self methods that issue whole synchronous calls, which Windows serializes on
// a synchronous handle.
unsafe impl Send for Volume {}
unsafe impl Sync for Volume {}

/// The volume geometry `FSCTL_GET_NTFS_VOLUME_DATA` reports.
#[derive(Debug, Clone, Copy)]
pub struct NtfsGeometry {
    pub bytes_per_cluster: u64,
    pub bytes_per_record: usize,
    pub mft_start_lcn: u64,
    /// Bytes of `$MFT` that hold initialized records.
    pub mft_valid_bytes: u64,
    /// `VolumeSerialNumber`, set when the volume is formatted. With the volume's GUID path it tells a saved
    /// index whether it belongs to this volume (`persist::Identity`).
    pub serial: u64,
}

/// Why a change journal read failed. The follower re-checks the journal after any of them.
#[derive(Debug)]
pub enum JournalError {
    /// Records from the start position were overwritten (`ERROR_JOURNAL_ENTRY_DELETED`).
    EntryDeleted,
    /// No journal, or one being deleted (`ERROR_JOURNAL_NOT_ACTIVE`, `ERROR_JOURNAL_DELETE_IN_PROGRESS`).
    NotActive,
    /// The journal ID or position doesn't match this journal (`ERROR_INVALID_PARAMETER`).
    Mismatch,
    /// `cancel_blocking_io` stopped the read (`ERROR_OPERATION_ABORTED`).
    Cancelled,
    Other(windows::core::Error),
}

impl std::fmt::Display for JournalError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::EntryDeleted => f.write_str("journal entries deleted"),
            Self::NotActive => f.write_str("journal not active"),
            Self::Mismatch => f.write_str("journal ID or position mismatch"),
            Self::Cancelled => f.write_str("journal read cancelled"),
            Self::Other(e) => write!(f, "journal read failed: {e}"),
        }
    }
}

impl Volume {
    /// Open drive `letter` (`'C'`) as `\\.\C:`.
    pub fn open(letter: char) -> Result<Self> {
        Self::open_with(letter, FILE_FLAG_SEQUENTIAL_SCAN)
    }

    /// Open drive `letter` for reads that bypass the file cache (`FILE_FLAG_NO_BUFFERING`): every read's
    /// offset, length, and buffer address must then be multiples of the sector size. A prototype for the
    /// `$MFT` read (`docs/performance.md`, "The slow rebuild").
    pub fn open_unbuffered(letter: char) -> Result<Self> {
        Self::open_with(letter, FILE_FLAG_NO_BUFFERING)
    }

    fn open_with(letter: char, flags: FILE_FLAGS_AND_ATTRIBUTES) -> Result<Self> {
        let path = wide(&format!(r"\\.\{letter}:"));
        // SAFETY: `path` is NUL-terminated and outlives the call.
        let handle = unsafe {
            CreateFileW(
                PCWSTR(path.as_ptr()),
                GENERIC_READ.0,
                SHARE_ALL,
                None,
                OPEN_EXISTING,
                flags,
                None,
            )
        }
        .with_context(|| format!("opening volume {letter}: (needs an elevated process)"))?;
        Ok(Self(handle))
    }

    pub fn ntfs_geometry(&self) -> Result<NtfsGeometry> {
        let mut data = NTFS_VOLUME_DATA_BUFFER::default();
        let mut returned = 0u32;
        // SAFETY: the output buffer is a live NTFS_VOLUME_DATA_BUFFER of the size passed.
        unsafe {
            DeviceIoControl(
                self.0,
                FSCTL_GET_NTFS_VOLUME_DATA,
                None,
                0,
                Some((&raw mut data).cast()),
                size_of::<NTFS_VOLUME_DATA_BUFFER>() as u32,
                Some(&mut returned),
                None,
            )
        }
        .context("FSCTL_GET_NTFS_VOLUME_DATA (is the volume NTFS?)")?;
        ensure!(
            data.BytesPerCluster > 0 && data.BytesPerFileRecordSegment > 0 && data.MftStartLcn >= 0,
            "the volume reported an invalid NTFS geometry"
        );
        Ok(NtfsGeometry {
            bytes_per_cluster: data.BytesPerCluster as u64,
            bytes_per_record: data.BytesPerFileRecordSegment as usize,
            mft_start_lcn: data.MftStartLcn as u64,
            mft_valid_bytes: data.MftValidDataLength.max(0) as u64,
            serial: data.VolumeSerialNumber as u64,
        })
    }

    /// Fill `buffer` from byte `offset`. Both must be multiples of the sector size (cluster multiples are).
    pub fn read_at(&self, offset: u64, buffer: &mut [u8]) -> Result<()> {
        let distance = i64::try_from(offset).context("volume offset overflows")?;
        let mut read = 0u32;
        // SAFETY: the handle is open; ReadFile writes at most buffer.len() bytes into the live slice.
        unsafe {
            SetFilePointerEx(self.0, distance, None, FILE_BEGIN)?;
            ReadFile(self.0, Some(buffer), Some(&mut read), None)?;
        }
        if read as usize != buffer.len() {
            bail!(
                "short volume read at {offset}: {read} of {} bytes",
                buffer.len()
            );
        }
        Ok(())
    }

    /// The change journal's ID and range, or None when the volume has no active journal.
    pub fn query_journal(&self) -> Result<Option<JournalInfo>> {
        let mut data = USN_JOURNAL_DATA_V0::default();
        let mut returned = 0u32;
        // SAFETY: the output buffer is a live USN_JOURNAL_DATA_V0 of the size passed.
        let result = unsafe {
            DeviceIoControl(
                self.0,
                FSCTL_QUERY_USN_JOURNAL,
                None,
                0,
                Some((&raw mut data).cast()),
                size_of::<USN_JOURNAL_DATA_V0>() as u32,
                Some(&mut returned),
                None,
            )
        };
        match result {
            Ok(()) => Ok(Some(JournalInfo {
                id: data.UsnJournalID,
                first_usn: data.FirstUsn,
                next_usn: data.NextUsn,
                lowest_valid_usn: data.LowestValidUsn,
                maximum_size: data.MaximumSize,
            })),
            Err(e)
                if e.code() == ERROR_JOURNAL_NOT_ACTIVE.to_hresult()
                    || e.code() == ERROR_JOURNAL_DELETE_IN_PROGRESS.to_hresult() =>
            {
                Ok(None)
            }
            Err(e) => Err(e).context("FSCTL_QUERY_USN_JOURNAL"),
        }
    }

    /// Read journal records from `start` into `buffer` and return the bytes filled: the next USN (8 bytes),
    /// then `USN_RECORD_V2`s. With `wait`, blocks until at least one record exists; `cancel_blocking_io` from
    /// another thread ends the wait.
    pub fn read_journal(
        &self,
        start: i64,
        journal_id: u64,
        wait: bool,
        buffer: &mut [u8],
    ) -> std::result::Result<usize, JournalError> {
        let input = READ_USN_JOURNAL_DATA_V0 {
            StartUsn: start,
            // Every reason; journal::group drops the ones that can't change a name or a date.
            ReasonMask: u32::MAX,
            ReturnOnlyOnClose: 0,
            // No timeout: with BytesToWaitFor set, the read waits until a record arrives.
            Timeout: 0,
            BytesToWaitFor: u64::from(wait),
            UsnJournalID: journal_id,
        };
        let mut returned = 0u32;
        // SAFETY: input and output point at live buffers of the sizes passed.
        let result = unsafe {
            DeviceIoControl(
                self.0,
                FSCTL_READ_USN_JOURNAL,
                Some((&raw const input).cast()),
                size_of::<READ_USN_JOURNAL_DATA_V0>() as u32,
                Some(buffer.as_mut_ptr().cast()),
                buffer.len() as u32,
                Some(&mut returned),
                None,
            )
        };
        match result {
            Ok(()) => Ok(returned as usize),
            Err(e) => Err(match e.code() {
                c if c == ERROR_JOURNAL_ENTRY_DELETED.to_hresult() => JournalError::EntryDeleted,
                c if c == ERROR_JOURNAL_NOT_ACTIVE.to_hresult()
                    || c == ERROR_JOURNAL_DELETE_IN_PROGRESS.to_hresult() =>
                {
                    JournalError::NotActive
                }
                c if c == ERROR_INVALID_PARAMETER.to_hresult() => JournalError::Mismatch,
                c if c == ERROR_OPERATION_ABORTED.to_hresult() => JournalError::Cancelled,
                _ => JournalError::Other(e),
            }),
        }
    }

    /// Copy file record `number` into `buffer` (one record's bytes, as `FSCTL_GET_NTFS_FILE_RECORD` returns
    /// them). Returns false when the record isn't in use: the call then answers with the nearest lower record
    /// that is, which this treats as absent.
    pub fn file_record(
        &self,
        number: u64,
        buffer: &mut Vec<u8>,
        record_size: usize,
    ) -> Result<bool> {
        let input = NTFS_FILE_RECORD_INPUT_BUFFER {
            FileReferenceNumber: number as i64,
        };
        // u64 storage keeps the output struct's 8-byte alignment.
        let mut output = vec![0u64; (FILE_RECORD_HEADER + record_size).div_ceil(8)];
        let bytes = output.len() * 8;
        let mut returned = 0u32;
        // SAFETY: input and output point at live buffers of the sizes passed.
        unsafe {
            DeviceIoControl(
                self.0,
                FSCTL_GET_NTFS_FILE_RECORD,
                Some((&raw const input).cast()),
                size_of::<NTFS_FILE_RECORD_INPUT_BUFFER>() as u32,
                Some(output.as_mut_ptr().cast()),
                bytes as u32,
                Some(&mut returned),
                None,
            )
        }
        .with_context(|| format!("FSCTL_GET_NTFS_FILE_RECORD {number}"))?;
        // SAFETY: the vector holds `bytes` initialized bytes; viewing them as u8 is always valid.
        let raw = unsafe { std::slice::from_raw_parts(output.as_ptr().cast::<u8>(), bytes) };
        let got = u64::from_le_bytes(raw[..8].try_into().unwrap_or_default());
        let length = u32::from_le_bytes(raw[8..12].try_into().unwrap_or_default()) as usize;
        if crate::mft::record_number(got) != number {
            return Ok(false);
        }
        ensure!(
            length <= bytes - FILE_RECORD_HEADER
                && FILE_RECORD_HEADER + length <= returned as usize,
            "FSCTL_GET_NTFS_FILE_RECORD {number} returned {length} bytes in a {returned}-byte reply"
        );
        buffer.clear();
        buffer.extend_from_slice(&raw[FILE_RECORD_HEADER..FILE_RECORD_HEADER + length]);
        Ok(true)
    }
}

/// The `\\?\Volume{GUID}\` name of the volume mounted at drive `letter`, which stays with the volume when its
/// letter changes.
pub fn volume_guid_path(letter: char) -> Result<String> {
    let mount = wide(&format!(r"{letter}:\"));
    let mut name = [0u16; VOLUME_GUID_PATH_UNITS];
    // SAFETY: `mount` is NUL-terminated and `name` is a live buffer of the length the slice gives.
    unsafe { GetVolumeNameForVolumeMountPointW(PCWSTR(mount.as_ptr()), &mut name) }
        .with_context(|| format!("reading the volume name of {letter}:"))?;
    let len = name.iter().position(|&u| u == 0).unwrap_or(name.len());
    Ok(String::from_utf16_lossy(&name[..len]))
}

/// Rename `from` over `to`, replacing it, and return only once the rename is on disk
/// (`MOVEFILE_WRITE_THROUGH`), so a crash leaves either the old file or the new one.
pub fn replace_file(from: &Path, to: &Path) -> Result<()> {
    let (source, target) = (wide_path(from), wide_path(to));
    // SAFETY: both paths are NUL-terminated and outlive the call.
    unsafe {
        MoveFileExW(
            PCWSTR(source.as_ptr()),
            PCWSTR(target.as_ptr()),
            MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
        )
    }
    .with_context(|| format!("replacing {} with {}", to.display(), from.display()))
}

/// Make NTFS write the volume's cached metadata back, so a raw read of it matches what `FSCTL_GET_NTFS_FILE_RECORD`
/// reports. The record call answers from NTFS's cache; a non-resident `$ATTRIBUTE_LIST` read through the raw
/// volume handle comes from disk and can trail it by more than 10 s (stage 1 report). Flushing needs a
/// handle with write access, which `Volume` doesn't hold, so this opens one for the call; it writes nothing
/// itself. Needs administrator rights.
pub fn flush_volume(letter: char) -> Result<()> {
    let path = wide(&format!(r"\\.\{letter}:"));
    // SAFETY: `path` is NUL-terminated and outlives the call.
    let handle = unsafe {
        CreateFileW(
            PCWSTR(path.as_ptr()),
            GENERIC_WRITE.0,
            SHARE_ALL,
            None,
            OPEN_EXISTING,
            FILE_FLAGS_AND_ATTRIBUTES(0),
            None,
        )
    }
    .with_context(|| format!("opening volume {letter}: for writing (needs an elevated process)"))?;
    let handle = Owned(handle);
    // SAFETY: the handle is open with write access.
    unsafe { FlushFileBuffers(handle.0) }.with_context(|| format!("flushing volume {letter}:"))
}

impl Drop for Volume {
    fn drop(&mut self) {
        // SAFETY: the handle came from CreateFileW and is closed once. A failed close leaves nothing to undo.
        let _ = unsafe { CloseHandle(self.0) };
    }
}

/// Opens files on one volume by file reference, to list folders and read live dates. Needs the backup
/// privilege (`enable_backup_privilege`) to see past ACLs, as the `$MFT` read does.
pub struct Files {
    /// Any open handle on the volume; OpenFileById only uses it to pick the volume.
    hint: Owned,
}

// The handle is only a hint passed to OpenFileById, which any number of threads may do at once.
unsafe impl Send for Files {}
unsafe impl Sync for Files {}

impl Files {
    pub fn open(letter: char) -> Result<Self> {
        let root = wide(&format!(r"{letter}:\"));
        // SAFETY: `root` is NUL-terminated and outlives the call.
        let handle = unsafe {
            CreateFileW(
                PCWSTR(root.as_ptr()),
                FILE_READ_ATTRIBUTES.0,
                SHARE_ALL,
                None,
                OPEN_EXISTING,
                FILE_FLAG_BACKUP_SEMANTICS,
                None,
            )
        }
        .with_context(|| format!("opening {letter}:\\"))?;
        Ok(Self {
            hint: Owned(handle),
        })
    }

    /// Open a file or folder by reference without following reparse points. None when it no longer exists.
    fn open_by_id(&self, reference: u64, access: u32) -> Result<Option<Owned>> {
        let id = FILE_ID_DESCRIPTOR {
            dwSize: size_of::<FILE_ID_DESCRIPTOR>() as u32,
            Type: FileIdType,
            Anonymous: FILE_ID_DESCRIPTOR_0 {
                FileId: reference as i64,
            },
        };
        // SAFETY: `id` is a live descriptor; the hint handle is open.
        let result = unsafe {
            OpenFileById(
                self.hint.0,
                &id,
                access,
                SHARE_ALL,
                None,
                FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT,
            )
        };
        match result {
            Ok(handle) => Ok(Some(Owned(handle))),
            Err(e) if is_gone(&e) => Ok(None),
            Err(e) => Err(e).with_context(|| format!("opening file {reference:#x}")),
        }
    }

    /// File references of a folder's children on disk; empty when the folder no longer exists.
    pub fn children(&self, folder: u64) -> Result<Vec<u64>> {
        let Some(handle) = self.open_by_id(folder, FILE_LIST_DIRECTORY.0)? else {
            return Ok(Vec::new());
        };
        // u64 storage keeps FILE_ID_BOTH_DIR_INFO's 8-byte alignment.
        let mut buffer = vec![0u64; DIRECTORY_BUFFER / 8];
        let mut children = Vec::new();
        let mut class = FileIdBothDirectoryRestartInfo;
        loop {
            // SAFETY: the buffer is live and as large as the size passed.
            let result = unsafe {
                GetFileInformationByHandleEx(
                    handle.0,
                    class,
                    buffer.as_mut_ptr().cast(),
                    DIRECTORY_BUFFER as u32,
                )
            };
            match result {
                Ok(()) => {}
                Err(e) if e.code() == ERROR_NO_MORE_FILES.to_hresult() => break,
                Err(e) if is_gone(&e) => break,
                Err(e) => return Err(e).with_context(|| format!("listing folder {folder:#x}")),
            }
            class = FileIdBothDirectoryInfo;
            // SAFETY: the vector holds DIRECTORY_BUFFER initialized bytes.
            let bytes = unsafe {
                std::slice::from_raw_parts(buffer.as_ptr().cast::<u8>(), DIRECTORY_BUFFER)
            };
            children.extend(directory_entries(bytes));
        }
        Ok(children)
    }

    /// A file or folder's last write time now (FILETIME ticks), from the file system rather than its record.
    pub fn modified(&self, reference: u64) -> Result<Option<u64>> {
        let Some(handle) = self.open_by_id(reference, FILE_READ_ATTRIBUTES.0)? else {
            return Ok(None);
        };
        Self::last_write(&handle, reference).map(Some)
    }

    /// A file's last write time and size now (its unnamed stream's end of file), from the file system: NTFS
    /// writes both back to the record lazily, so the record trails an open file's.
    pub fn stat(&self, reference: u64) -> Result<Option<(u64, u64)>> {
        let Some(handle) = self.open_by_id(reference, FILE_READ_ATTRIBUTES.0)? else {
            return Ok(None);
        };
        let modified = Self::last_write(&handle, reference)?;
        let mut info = FILE_STANDARD_INFO::default();
        // SAFETY: the output is a live FILE_STANDARD_INFO of the size passed.
        unsafe {
            GetFileInformationByHandleEx(
                handle.0,
                FileStandardInfo,
                (&raw mut info).cast(),
                size_of::<FILE_STANDARD_INFO>() as u32,
            )
        }
        .with_context(|| format!("reading the size of {reference:#x}"))?;
        Ok(Some((modified, info.EndOfFile.max(0) as u64)))
    }

    fn last_write(handle: &Owned, reference: u64) -> Result<u64> {
        let mut info = FILE_BASIC_INFO::default();
        // SAFETY: the output is a live FILE_BASIC_INFO of the size passed.
        unsafe {
            GetFileInformationByHandleEx(
                handle.0,
                FileBasicInfo,
                (&raw mut info).cast(),
                size_of::<FILE_BASIC_INFO>() as u32,
            )
        }
        .with_context(|| format!("reading the dates of {reference:#x}"))?;
        Ok(info.LastWriteTime as u64)
    }

    /// The file reference of whatever holds `name` in the folder `parent` now (the folder is named by its
    /// reference). None when nothing does, or when anything fails: the caller then treats the name as free.
    ///
    /// The folder opens by ID and the name opens relative to that handle (`NtCreateFile` with
    /// `RootDirectory`), neither following a reparse point. Opening a reconstructed path instead would walk
    /// the ancestors as they are now, and a user who swaps one for a symlink or junction (to a UNC share, say)
    /// would send this SYSTEM process there while it holds the store's write lock.
    pub fn holder(&self, parent: u64, name: &str) -> Option<u64> {
        // An NTFS name has no `\`; one in a name could only reach outside the folder.
        if name.is_empty() || name.contains('\\') {
            return None;
        }
        let folder = self
            .open_by_id(parent, FILE_LIST_DIRECTORY.0)
            .ok()
            .flatten()?;
        let mut name = names::to_utf16(name);
        let name_bytes = u16::try_from(name.len() * size_of::<u16>()).ok()?;
        let object_name = UNICODE_STRING {
            Length: name_bytes,
            MaximumLength: name_bytes,
            Buffer: PWSTR(name.as_mut_ptr()),
        };
        let attributes = OBJECT_ATTRIBUTES {
            Length: size_of::<OBJECT_ATTRIBUTES>() as u32,
            RootDirectory: folder.0,
            ObjectName: &object_name,
            Attributes: OBJ_CASE_INSENSITIVE,
            ..Default::default()
        };
        let mut handle = HANDLE::default();
        let mut status_block = IO_STATUS_BLOCK::default();
        // SAFETY: `attributes` and `object_name` are live for the call and `name` backs the name's buffer; the
        // folder handle is open; the out pointers are live locals. A success hands back a handle `Owned` closes.
        let status = unsafe {
            NtCreateFile(
                &mut handle,
                FILE_READ_ATTRIBUTES,
                &attributes,
                &mut status_block,
                None,
                FILE_FLAGS_AND_ATTRIBUTES(0),
                SHARE_ALL,
                FILE_OPEN,
                FILE_OPEN_REPARSE_POINT | FILE_OPEN_FOR_BACKUP_INTENT,
                None,
                0,
            )
        };
        if status.is_err() {
            return None;
        }
        let handle = Owned(handle);
        let mut info = BY_HANDLE_FILE_INFORMATION::default();
        // SAFETY: the output is a live BY_HANDLE_FILE_INFORMATION.
        unsafe { GetFileInformationByHandle(handle.0, &mut info) }.ok()?;
        Some((info.nFileIndexHigh as u64) << 32 | info.nFileIndexLow as u64)
    }
}

/// The file references in one `FILE_ID_BOTH_DIR_INFO` listing, without `.` and `..`.
fn directory_entries(bytes: &[u8]) -> Vec<u64> {
    let id_at = std::mem::offset_of!(FILE_ID_BOTH_DIR_INFO, FileId);
    let name_at = std::mem::offset_of!(FILE_ID_BOTH_DIR_INFO, FileName);
    let length_at = std::mem::offset_of!(FILE_ID_BOTH_DIR_INFO, FileNameLength);
    let u32_at = |at: usize| {
        bytes
            .get(at..at + 4)
            .map(|b| u32::from_le_bytes(b.try_into().unwrap_or_default()))
    };
    let mut out = Vec::new();
    let mut at = 0usize;
    while let (Some(next), Some(name_len)) = (u32_at(at), u32_at(at + length_at)) {
        let name = bytes
            .get(at + name_at..at + name_at + name_len as usize)
            .unwrap_or_default();
        let dots = name == [b'.', 0] || name == [b'.', 0, b'.', 0];
        if let Some(id) = bytes.get(at + id_at..at + id_at + 8)
            && !dots
        {
            out.push(u64::from_le_bytes(id.try_into().unwrap_or_default()));
        }
        if next == 0 {
            break;
        }
        at += next as usize;
    }
    out
}

fn is_gone(e: &windows::core::Error) -> bool {
    e.code() == ERROR_FILE_NOT_FOUND.to_hresult()
        || e.code() == ERROR_PATH_NOT_FOUND.to_hresult()
        || e.code() == ERROR_INVALID_PARAMETER.to_hresult()
        // A file whose delete is pending refuses new opens.
        || e.code() == ERROR_ACCESS_DENIED.to_hresult()
}

/// Enable SeBackupPrivilege in this process's token, so folders open by reference whatever their ACLs. An
/// elevated administrator token holds it, disabled.
pub fn enable_backup_privilege() -> Result<()> {
    let mut token = HANDLE::default();
    // SAFETY: the out pointer is a live HANDLE.
    unsafe {
        OpenProcessToken(
            GetCurrentProcess(),
            TOKEN_ADJUST_PRIVILEGES | TOKEN_QUERY,
            &mut token,
        )
    }
    .context("opening the process token")?;
    let token = Owned(token);
    let mut luid = LUID::default();
    // SAFETY: the out pointer is a live LUID; SE_BACKUP_NAME is a static wide string.
    unsafe { LookupPrivilegeValueW(PCWSTR::null(), SE_BACKUP_NAME, &mut luid) }
        .context("looking up SeBackupPrivilege")?;
    let privileges = TOKEN_PRIVILEGES {
        PrivilegeCount: 1,
        Privileges: [LUID_AND_ATTRIBUTES {
            Luid: luid,
            Attributes: SE_PRIVILEGE_ENABLED,
        }],
    };
    // SAFETY: `privileges` is a live TOKEN_PRIVILEGES with one entry.
    unsafe { AdjustTokenPrivileges(token.0, false, Some(&privileges), 0, None, None) }
        .context("enabling SeBackupPrivilege")?;
    // AdjustTokenPrivileges succeeds without granting when the token lacks the privilege; it says so only here.
    let last = windows::core::Error::from_thread();
    ensure!(
        last.code() != windows::Win32::Foundation::ERROR_NOT_ALL_ASSIGNED.to_hresult(),
        "this process has no SeBackupPrivilege (run it elevated)"
    );
    Ok(())
}

/// End a blocking call (a waiting journal read) on `thread`. Harmless when the thread isn't blocked.
pub fn cancel_blocking_io<T>(thread: &std::thread::JoinHandle<T>) {
    // SAFETY: the join handle keeps the thread handle open for the duration of the call.
    let _ = unsafe { CancelSynchronousIo(HANDLE(thread.as_raw_handle())) };
}

/// Run the calling thread below normal priority (the rebuild's pool), so queries and the follower go first.
pub fn lower_thread_priority() {
    // SAFETY: the pseudo-handle names the calling thread. Failing leaves it at normal priority, which only
    // costs query latency during a rebuild.
    let _ = unsafe { SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_BELOW_NORMAL) };
}

/// This process's memory, from `GetProcessMemoryInfo`.
#[derive(Debug, Clone, Copy)]
pub struct ProcessMemory {
    pub private_bytes: u64,
    /// The most private bytes the process has held since it started (`PeakPagefileUsage`, its peak commit).
    pub peak_private_bytes: u64,
    pub working_set: u64,
    pub peak_working_set: u64,
}

pub fn process_memory() -> Result<ProcessMemory> {
    let mut counters = PROCESS_MEMORY_COUNTERS_EX {
        cb: size_of::<PROCESS_MEMORY_COUNTERS_EX>() as u32,
        ..Default::default()
    };
    // SAFETY: the EX struct starts with PROCESS_MEMORY_COUNTERS, and cb tells the call its real size.
    let ok = unsafe {
        K32GetProcessMemoryInfo(
            GetCurrentProcess(),
            (&raw mut counters).cast::<PROCESS_MEMORY_COUNTERS>(),
            counters.cb,
        )
    };
    ensure!(ok.as_bool(), "GetProcessMemoryInfo failed");
    Ok(ProcessMemory {
        private_bytes: counters.PrivateUsage as u64,
        peak_private_bytes: counters.PeakPagefileUsage as u64,
        working_set: counters.WorkingSetSize as u64,
        peak_working_set: counters.PeakWorkingSetSize as u64,
    })
}

/// The most heaps `heap_totals` sums. A Rust process has the process heap and a few the system DLLs make; more
/// than this is far past anything seen, and the rest are left out (the count says so).
const MAX_HEAPS: usize = 64;

/// What this process's heaps hold, from `HeapSummary` over every heap `GetProcessHeaps` lists. Rust's
/// allocator on Windows is the process heap (`HeapAlloc`), so `allocated` is every live Rust allocation plus the
/// system DLLs' own, and `committed - allocated` is what the heaps keep free for later allocations.
#[derive(Debug, Clone, Copy, Default)]
pub struct HeapTotals {
    pub heaps: usize,
    pub allocated: u64,
    pub committed: u64,
}

pub fn heap_totals() -> HeapTotals {
    let mut handles = [HANDLE::default(); MAX_HEAPS];
    // SAFETY: the call writes at most `handles.len()` handles into the live array.
    let count = unsafe { GetProcessHeaps(&mut handles) } as usize;
    let mut totals = HeapTotals {
        heaps: count,
        ..Default::default()
    };
    for &heap in &handles[..count.min(MAX_HEAPS)] {
        let mut summary = HEAP_SUMMARY {
            cb: size_of::<HEAP_SUMMARY>() as u32,
            ..Default::default()
        };
        // SAFETY: `heap` came from GetProcessHeaps and `summary` is a live HEAP_SUMMARY whose `cb` says its size.
        // A heap that fails (one destroyed since the list was taken) is left out.
        if unsafe { HeapSummary(heap, 0, &mut summary) }.as_bool() {
            totals.allocated += summary.cbAllocated as u64;
            totals.committed += summary.cbCommitted as u64;
        }
    }
    totals
}

/// Asks every heap to give back the free pages it keeps (`HeapOptimizeResources`). A rebuild, merge, or
/// checkpoint frees hundreds of MB of transient buffers (a build peaks near 600 MB on a desktop PC), and the heaps
/// otherwise keep part of that committed for good: the installed service held 9.6 MiB of free heap after 39
/// rebuilds (2026-11-17, `heap_committed - heap_allocated`). Touches no page in use and takes milliseconds, so
/// the follower calls it after each of those, off the store's locks. The same call as `sill::memory`'s, which
/// this crate doesn't depend on.
pub fn release_free_heap() {
    /// winnt.h's HEAP_OPTIMIZE_RESOURCES_INFORMATION.
    #[repr(C)]
    struct HeapOptimizeResourcesInformation {
        version: u32,
        flags: u32,
    }
    /// winnt.h: HEAP_OPTIMIZE_RESOURCES_CURRENT_VERSION.
    const CURRENT_VERSION: u32 = 1;
    let info = HeapOptimizeResourcesInformation {
        version: CURRENT_VERSION,
        flags: 0,
    };
    // SAFETY: a null heap handle with HeapOptimizeResources means every heap in the process, and `info` is a live
    // structure of the size passed. Best effort: a failure leaves the free pages where they were.
    let _ = unsafe {
        HeapSetInformation(
            None,
            HeapOptimizeResources,
            Some((&raw const info).cast()),
            size_of::<HeapOptimizeResourcesInformation>(),
        )
    };
}

/// Drop every page from this process's working set (`EmptyWorkingSet`), as Windows does to an idle process
/// when memory is short. For the `layout` example, to time the first query afterwards.
pub fn trim_working_set() -> Result<()> {
    // SAFETY: the pseudo-handle of the current process is always valid.
    let ok = unsafe { K32EmptyWorkingSet(GetCurrentProcess()) };
    ensure!(ok.as_bool(), "EmptyWorkingSet failed");
    Ok(())
}

/// The file reference of a path, opened without following a reparse point. For the live tests.
#[cfg(test)]
pub(crate) fn reference_of(path: &Path) -> u64 {
    let path = wide_path(path);
    // SAFETY: `path` is NUL-terminated and outlives the call.
    let handle = unsafe {
        CreateFileW(
            PCWSTR(path.as_ptr()),
            FILE_READ_ATTRIBUTES.0,
            SHARE_ALL,
            None,
            OPEN_EXISTING,
            FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT,
            None,
        )
    }
    .unwrap();
    let handle = Owned(handle);
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    // SAFETY: the output is a live BY_HANDLE_FILE_INFORMATION.
    unsafe { GetFileInformationByHandle(handle.0, &mut info) }.unwrap();
    (info.nFileIndexHigh as u64) << 32 | info.nFileIndexLow as u64
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Needs a real volume and `mklink`: `cargo test -p scout-index -- --ignored`.
    #[test]
    #[ignore = "makes a junction on a real volume"]
    fn holder_looks_in_one_folder_and_never_follows_a_junction() {
        let root =
            std::env::temp_dir().join(format!("scout-index-holder-test-{}", std::process::id()));
        let real = root.join("real");
        std::fs::create_dir_all(&real).unwrap();
        std::fs::write(real.join("Target.txt"), "x").unwrap();
        // `link` is a junction to `real`, standing in for an ancestor swapped for a link.
        let link = root.join("link");
        let made = std::process::Command::new("cmd")
            .args(["/c", "mklink", "/J"])
            .arg(&link)
            .arg(&real)
            .output()
            .unwrap();
        assert!(made.status.success(), "{made:?}");

        let letter = root.to_string_lossy().chars().next().unwrap();
        let files = Files::open(letter).unwrap();
        let file = reference_of(&real.join("Target.txt"));
        // The name is found without case, in the folder given.
        assert_eq!(files.holder(reference_of(&real), "target.TXT"), Some(file));
        assert_eq!(files.holder(reference_of(&real), "missing.txt"), None);
        assert_eq!(
            files.holder(reference_of(&real), r"..\real\Target.txt"),
            None
        );
        // The junction is the junction, not what it points to, and nothing is found through it.
        assert_eq!(
            files.holder(reference_of(&root), "link"),
            Some(reference_of(&link))
        );
        assert_ne!(files.holder(reference_of(&link), "Target.txt"), Some(file));
        std::fs::remove_dir(&link).unwrap();
        std::fs::remove_dir_all(&root).unwrap();
    }
}
