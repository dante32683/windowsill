use super::*;
use std::os::windows::{
    ffi::{OsStrExt, OsStringExt},
    io::AsRawHandle,
};
use windows::{
    Win32::{
        Foundation::{CloseHandle, GENERIC_READ, HANDLE, HLOCAL, LocalFree},
        Security::{
            ACL,
            Authorization::{
                ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW,
                GetNamedSecurityInfoW, SDDL_REVISION_1, SE_FILE_OBJECT, SetNamedSecurityInfoW,
            },
            DACL_SECURITY_INFORMATION, GetKernelObjectSecurity, GetSecurityDescriptorControl,
            GetSecurityDescriptorDacl, GetTokenInformation, OWNER_SECURITY_INFORMATION,
            PROTECTED_DACL_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, PSID, SE_DACL_PROTECTED,
            SECURITY_ATTRIBUTES, SetKernelObjectSecurity, TOKEN_QUERY, TOKEN_USER, TokenUser,
            UNPROTECTED_DACL_SECURITY_INFORMATION,
        },
        Storage::FileSystem::{
            BY_HANDLE_FILE_INFORMATION, CreateDirectoryW, DELETE, FILE_ATTRIBUTE_HIDDEN,
            FILE_ATTRIBUTE_REPARSE_POINT, FILE_ID_INFO, FILE_RENAME_INFO, FILE_SHARE_READ,
            FileIdInfo, FileRenameInfo, GetDriveTypeW, GetFileInformationByHandle,
            GetFileInformationByHandleEx, GetLogicalDrives, GetVolumePathNameW, SetFileAttributesW,
            SetFileInformationByHandle, WRITE_DAC,
        },
        System::Threading::{GetCurrentProcess, OpenProcessToken},
    },
    core::{PCWSTR, PWSTR},
};

// CreateFile access rights: read data, rename/delete, and restore the saved DACL.
const PROTECTED_FILE_ACCESS: u32 = GENERIC_READ.0 | DELETE.0 | WRITE_DAC.0;
const PROTECTED_FILE_SHARING: u32 = FILE_SHARE_READ.0;
// Windows extended paths allow 32,767 UTF-16 code units; reserve one more for NUL.
const VOLUME_PATH_BUFFER_CHARS: usize = 32_768;

fn wide(path: &Path) -> Vec<u16> {
    path.as_os_str().encode_wide().chain(Some(0)).collect()
}
pub fn protected(path: &Path) -> Result<File> {
    use std::os::windows::fs::OpenOptionsExt;
    Ok(OpenOptions::new()
        .read(true)
        .access_mode(PROTECTED_FILE_ACCESS)
        .share_mode(PROTECTED_FILE_SHARING)
        .open(path)?)
}
pub fn security(file: &File) -> Result<Vec<u8>> {
    unsafe {
        let mut size = 0;
        // The first call is a size probe; ERROR_INSUFFICIENT_BUFFER is expected.
        let _ = GetKernelObjectSecurity(
            HANDLE(file.as_raw_handle()),
            DACL_SECURITY_INFORMATION.0,
            None,
            0,
            &mut size,
        );
        ensure!(size > 0, "could not read file permissions");
        let mut storage = vec![0usize; (size as usize).div_ceil(std::mem::size_of::<usize>())];
        GetKernelObjectSecurity(
            HANDLE(file.as_raw_handle()),
            DACL_SECURITY_INFORMATION.0,
            Some(PSECURITY_DESCRIPTOR(storage.as_mut_ptr().cast())),
            size,
            &mut size,
        )?;
        Ok(std::slice::from_raw_parts(storage.as_ptr().cast::<u8>(), size as usize).to_vec())
    }
}
pub fn apply_security(file: &File, data: &[u8]) -> Result<()> {
    let mut storage = vec![0usize; data.len().div_ceil(std::mem::size_of::<usize>())];
    unsafe {
        std::ptr::copy_nonoverlapping(data.as_ptr(), storage.as_mut_ptr().cast::<u8>(), data.len());
        let descriptor = PSECURITY_DESCRIPTOR(storage.as_mut_ptr().cast());
        let mut control = 0u16;
        let mut revision = 0u32;
        GetSecurityDescriptorControl(descriptor, &mut control, &mut revision)?;
        let inheritance = if control & SE_DACL_PROTECTED.0 != 0 {
            PROTECTED_DACL_SECURITY_INFORMATION
        } else {
            UNPROTECTED_DACL_SECURITY_INFORMATION
        };
        SetKernelObjectSecurity(
            HANDLE(file.as_raw_handle()),
            DACL_SECURITY_INFORMATION | inheritance,
            descriptor,
        )?;
    }
    Ok(())
}
pub fn make_private(file: &File) -> Result<()> {
    let sid = sid()?;
    let sddl: Vec<u16> = format!("D:P(A;;FA;;;{sid})(A;;FA;;;SY)")
        .encode_utf16()
        .chain(Some(0))
        .collect();
    unsafe {
        let mut sd = PSECURITY_DESCRIPTOR::default();
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            PCWSTR(sddl.as_ptr()),
            SDDL_REVISION_1,
            &mut sd,
            None,
        )?;
        let result = SetKernelObjectSecurity(
            HANDLE(file.as_raw_handle()),
            DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
            sd,
        );
        LocalFree(Some(HLOCAL(sd.0)));
        result?;
    }
    Ok(())
}
pub fn created(file: &File) -> Result<u64> {
    use std::os::windows::fs::MetadataExt;
    Ok(file.metadata()?.creation_time())
}
pub fn changed(file: &File) -> Result<i64> {
    use windows::Win32::Storage::FileSystem::{FILE_BASIC_INFO, FileBasicInfo};
    let mut info = FILE_BASIC_INFO::default();
    unsafe {
        GetFileInformationByHandleEx(
            HANDLE(file.as_raw_handle()),
            FileBasicInfo,
            (&mut info as *mut FILE_BASIC_INFO).cast(),
            std::mem::size_of_val(&info) as u32,
        )?;
    }
    Ok(info.ChangeTime)
}
pub fn rename(file: &File, from: &Path, to: &Path) -> Result<()> {
    let name: Vec<u16> = to.as_os_str().encode_wide().collect();
    let offset = std::mem::offset_of!(FILE_RENAME_INFO, FileName);
    // The Win32 wrapper resolves a DOS path before issuing the native call;
    // give it a terminator as well as the byte length used by the kernel.
    let size = offset + (name.len() + 1) * 2;
    let mut storage = vec![0usize; size.div_ceil(std::mem::size_of::<usize>())];
    unsafe {
        let info = storage.as_mut_ptr().cast::<FILE_RENAME_INFO>();
        (*info).FileNameLength = (name.len() * 2).try_into()?;
        std::ptr::copy_nonoverlapping(
            name.as_ptr(),
            std::ptr::addr_of_mut!((*info).FileName).cast::<u16>(),
            name.len(),
        );
        SetFileInformationByHandle(
            HANDLE(file.as_raw_handle()),
            FileRenameInfo,
            info.cast(),
            size.try_into()?,
        )
        .with_context(|| format!("renaming {} to {}", from.display(), to.display()))?;
    }
    Ok(())
}
pub fn identity(file: &File) -> Result<Identity> {
    let mut info = FILE_ID_INFO::default();
    unsafe {
        GetFileInformationByHandleEx(
            HANDLE(file.as_raw_handle()),
            FileIdInfo,
            (&mut info as *mut FILE_ID_INFO).cast(),
            std::mem::size_of_val(&info) as u32,
        )?;
    }
    Ok(Identity(format!(
        "{:016x}-{}",
        info.VolumeSerialNumber,
        info.FileId
            .Identifier
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect::<String>()
    )))
}
pub fn check_regular(path: &Path, file: &File) -> Result<()> {
    use std::os::windows::fs::MetadataExt;
    ensure!(
        fs::symlink_metadata(path)?.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT.0 == 0,
        "reparse points are not converted"
    );
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    unsafe {
        GetFileInformationByHandle(HANDLE(file.as_raw_handle()), &mut info)?;
    }
    ensure!(
        info.nNumberOfLinks == 1,
        "hard-linked files are not converted"
    );
    Ok(())
}
pub fn volume(path: &Path) -> Result<PathBuf> {
    let mut buf = vec![0u16; VOLUME_PATH_BUFFER_CHARS];
    let path = wide(path);
    unsafe {
        GetVolumePathNameW(PCWSTR(path.as_ptr()), &mut buf)?;
    }
    let n = buf
        .iter()
        .position(|x| *x == 0)
        .context("invalid volume path")?;
    Ok(fs::canonicalize(PathBuf::from(
        std::ffi::OsString::from_wide(&buf[..n]),
    ))?)
}
/// The roots of the drives that can hold an undo store: fixed and removable drives, by letter. Network and optical
/// drives are skipped so looking for stores never waits on a share or a disc.
pub fn volumes() -> Vec<PathBuf> {
    // `GetDriveTypeW` results (`DRIVE_REMOVABLE`, `DRIVE_FIXED`) from the Windows SDK's winbase.h.
    const DRIVE_REMOVABLE: u32 = 2;
    const DRIVE_FIXED: u32 = 3;
    const LETTERS: u32 = 26;
    // SAFETY: no arguments; the result is a bit mask, bit 0 for A:.
    let mask = unsafe { GetLogicalDrives() };
    (0..LETTERS)
        .filter(|bit| mask & (1 << bit) != 0)
        .map(|bit| PathBuf::from(format!("{}:\\", (b'A' + bit as u8) as char)))
        .filter(|root| {
            let wide = wide(root);
            // SAFETY: `wide` is a NUL-terminated UTF-16 path that outlives the call.
            let kind = unsafe { GetDriveTypeW(PCWSTR(wide.as_ptr())) };
            kind == DRIVE_FIXED || kind == DRIVE_REMOVABLE
        })
        .collect()
}
pub fn sid() -> Result<String> {
    unsafe {
        let mut token = HANDLE::default();
        OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token)?;
        let result = (|| -> Result<String> {
            let mut len = 0;
            // A zero-length query obtains the required TOKEN_USER buffer size.
            let _ = GetTokenInformation(token, TokenUser, None, 0, &mut len);
            let mut buf = vec![0usize; (len as usize).div_ceil(std::mem::size_of::<usize>())];
            GetTokenInformation(
                token,
                TokenUser,
                Some(buf.as_mut_ptr().cast()),
                len,
                &mut len,
            )?;
            let user = &*buf.as_ptr().cast::<TOKEN_USER>();
            let mut sid = PWSTR::null();
            ConvertSidToStringSidW(user.User.Sid, &mut sid)?;
            let value = sid.to_string();
            LocalFree(Some(HLOCAL(sid.0.cast())));
            Ok(value?)
        })();
        CloseHandle(token)?;
        result
    }
}
struct LocalDescriptor(PSECURITY_DESCRIPTOR);
impl Drop for LocalDescriptor {
    fn drop(&mut self) {
        unsafe {
            LocalFree(Some(HLOCAL(self.0.0)));
        }
    }
}
pub fn private_dir(path: &Path) -> Result<()> {
    use std::os::windows::fs::MetadataExt;
    let sid = sid()?;
    let sddl: Vec<u16> = format!("O:{sid}D:P(A;OICI;FA;;;{sid})(A;OICI;FA;;;SY)")
        .encode_utf16()
        .chain(Some(0))
        .collect();
    unsafe {
        let mut descriptor = PSECURITY_DESCRIPTOR::default();
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            PCWSTR(sddl.as_ptr()),
            SDDL_REVISION_1,
            &mut descriptor,
            None,
        )?;
        let guard = LocalDescriptor(descriptor);
        let attrs = SECURITY_ATTRIBUTES {
            nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: guard.0.0,
            bInheritHandle: false.into(),
        };
        let p = wide(path);
        let created = CreateDirectoryW(PCWSTR(p.as_ptr()), Some(&attrs));
        if let Err(error) = created
            && !path.is_dir()
        {
            return Err(error.into());
        }
        ensure!(
            fs::symlink_metadata(path)?.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT.0 == 0,
            "undo store must not be a reparse point"
        );
        // Existing stores must be ours before we reuse or tighten their ACL.
        let secured = (|| -> Result<()> {
            let mut owner = PSID::default();
            let mut existing = PSECURITY_DESCRIPTOR::default();
            GetNamedSecurityInfoW(
                PCWSTR(p.as_ptr()),
                SE_FILE_OBJECT,
                OWNER_SECURITY_INFORMATION,
                Some(&mut owner),
                None,
                None,
                None,
                &mut existing,
            )
            .ok()?;
            let mut owner_text = PWSTR::null();
            let owner_result = ConvertSidToStringSidW(owner, &mut owner_text);
            let owner_sid: Result<String> = owner_result
                .map_err(anyhow::Error::from)
                .and_then(|_| Ok(owner_text.to_string()?));
            LocalFree(Some(HLOCAL(owner_text.0.cast())));
            LocalFree(Some(HLOCAL(existing.0)));
            ensure!(
                owner_sid? == sid,
                "undo directory is not owned by the current user"
            );
            let mut present = windows::core::BOOL::default();
            let mut defaulted = windows::core::BOOL::default();
            let mut acl: *mut ACL = std::ptr::null_mut();
            GetSecurityDescriptorDacl(guard.0, &mut present, &mut acl, &mut defaulted)?;
            SetNamedSecurityInfoW(
                PCWSTR(p.as_ptr()),
                SE_FILE_OBJECT,
                DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
                None,
                None,
                Some(acl),
                None,
            )
            .ok()?;
            Ok(())
        })();
        secured?;
        SetFileAttributesW(PCWSTR(p.as_ptr()), FILE_ATTRIBUTE_HIDDEN)?;
    }
    Ok(())
}

pub fn delete_owned(file: &File, _path: &Path) -> Result<()> {
    use std::os::windows::io::AsRawHandle;
    use windows::Win32::{
        Foundation::HANDLE,
        Storage::FileSystem::{
            FILE_DISPOSITION_INFO, FileDispositionInfo, SetFileInformationByHandle,
        },
    };
    // Delete the protected identity through its handle, so a path replacement cannot delete a user file.
    // DELETE access is required (provided by protected), per Microsoft's API contract:
    // https://learn.microsoft.com/en-us/windows/win32/api/fileapi/nf-fileapi-setfileinformationbyhandle
    let disposition = FILE_DISPOSITION_INFO { DeleteFile: true };
    unsafe {
        SetFileInformationByHandle(
            HANDLE(file.as_raw_handle()),
            FileDispositionInfo,
            (&disposition as *const FILE_DISPOSITION_INFO).cast(),
            std::mem::size_of_val(&disposition) as u32,
        )?;
    }
    Ok(())
}
