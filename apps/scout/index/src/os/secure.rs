//! The security of the index's folders and files: the admin-only settings folder (`%ProgramData%\Scout`) and the
//! service's program folder and binary (`%ProgramFiles%\Scout`). Nothing here repairs an existing object in
//! place: a former owner may still hold a handle with `WRITE_DAC`, and that access survives any reset.
use super::{Owned, SHARE_ALL, wide, wide_path};
use anyhow::{Context, Result, bail};
use std::{os::windows::io::FromRawHandle, path::Path};
use windows::{
    Win32::{
        Foundation::{
            ERROR_FILE_NOT_FOUND, ERROR_PATH_NOT_FOUND, GENERIC_WRITE, HANDLE, HLOCAL, LocalFree,
        },
        Security::{
            Authorization::{
                ConvertSecurityDescriptorToStringSecurityDescriptorW,
                ConvertStringSecurityDescriptorToSecurityDescriptorW, GetNamedSecurityInfoW,
                GetSecurityInfo, SDDL_REVISION_1, SE_FILE_OBJECT,
            },
            DACL_SECURITY_INFORMATION, OWNER_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR,
            SECURITY_ATTRIBUTES,
        },
        Storage::FileSystem::{
            BY_HANDLE_FILE_INFORMATION, CREATE_NEW, CreateDirectoryW, CreateFileW, DELETE,
            FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_NORMAL, FILE_ATTRIBUTE_REPARSE_POINT,
            FILE_DISPOSITION_INFO, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
            FILE_READ_ATTRIBUTES, FILE_RENAME_INFO, FILE_SHARE_NONE, FileDispositionInfo,
            FileRenameInfo, GetFileInformationByHandle, OPEN_EXISTING, READ_CONTROL,
            SetFileInformationByHandle,
        },
        System::SystemInformation::GetSystemTime,
    },
    core::{PCWSTR, PWSTR},
};

/// The two access entries of the settings folder's DACL: full control for SYSTEM and Administrators.
const ADMIN_ONLY_ACES: [&str; 2] = ["A;OICI;FA;;;SY", "A;OICI;FA;;;BA"];
/// The settings folder's DACL: those entries, inherited by what the folder holds, and protected from the
/// parent's entries, so standard users can neither read nor change what is indexed.
const ADMIN_ONLY_DACL: &str = "D:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)";
/// The settings folder's owner: Administrators. An owner can always change a DACL, so anyone else owning the
/// folder (a standard user who created it first) could undo the DACL above.
const ADMIN_ONLY_OWNER: &str = "O:BA";
/// The service's program folder (`%ProgramFiles%\Scout`) and binary: SYSTEM and Administrators may change
/// them, Users may read and run them (0x1200a9 is read, execute, and synchronize), and the DACL is protected,
/// because `%ProgramFiles%`'s inheritable CREATOR OWNER entry hands whoever creates the folder full control.
const PROGRAM_FOLDER_DACL: &str = "D:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)(A;OICI;0x1200a9;;;BU)";
const PROGRAM_FILE_DACL: &str = "D:P(A;;FA;;;SY)(A;;FA;;;BA)(A;;0x1200a9;;;BU)";
/// Owners the settings folder may have, as SDDL prints them: SYSTEM and Administrators by alias and by SID.
const TRUSTED_OWNERS: [&str; 4] = ["SY", "BA", "S-1-5-18", "S-1-5-32-544"];

/// Whether `sddl` is exactly the admin-only settings folder: owned by SYSTEM or Administrators, with a
/// protected DACL holding only full control for SYSTEM and Administrators. `sddl` is what
/// `ConvertSecurityDescriptorToStringSecurityDescriptorW` prints for the owner and DACL.
fn is_admin_only_sddl(sddl: &str) -> bool {
    let Some((owner, dacl)) = sddl.strip_prefix("O:").and_then(|s| s.split_once("D:")) else {
        return false;
    };
    // A group ("G:") may sit between the owner and the DACL; it plays no part in access.
    let owner = owner.split("G:").next().unwrap_or_default();
    let Some((flags, aces)) = dacl.split_once('(') else {
        return false;
    };
    // Protected ("P") keeps the parent's entries out; auto-inherit markers ("AI", "AR") don't matter.
    let flags_ok = flags.contains('P') && flags.chars().all(|c| "PAIR".contains(c));
    let mut aces: Vec<&str> = aces.strip_suffix(')').unwrap_or(aces).split(")(").collect();
    aces.sort_unstable();
    let mut wanted = ADMIN_ONLY_ACES;
    wanted.sort_unstable();
    TRUSTED_OWNERS.contains(&owner) && flags_ok && aces == wanted
}

/// A security descriptor built from SDDL, freed on drop.
pub(crate) struct Descriptor(PSECURITY_DESCRIPTOR);

impl Descriptor {
    pub(crate) fn raw(&self) -> PSECURITY_DESCRIPTOR {
        self.0
    }

    pub(crate) fn from_sddl(sddl: &str) -> Result<Self> {
        let sddl = wide(sddl);
        let mut descriptor = PSECURITY_DESCRIPTOR::default();
        // SAFETY: `sddl` is NUL-terminated; the descriptor is freed by `Drop` with LocalFree, as the call requires.
        unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                PCWSTR(sddl.as_ptr()),
                SDDL_REVISION_1,
                &mut descriptor,
                None,
            )
        }
        .context("building a security descriptor")?;
        Ok(Self(descriptor))
    }
}

impl Drop for Descriptor {
    fn drop(&mut self) {
        // SAFETY: the descriptor was allocated by a call that requires LocalFree, and is freed once.
        unsafe { LocalFree(Some(HLOCAL(self.0.0))) };
    }
}

/// Why an object with this owner and DACL isn't the admin-only settings folder, or None when it is.
fn admin_only_problem(sddl: &str) -> Option<String> {
    (!is_admin_only_sddl(sddl)).then(|| format!("its owner and DACL are {sddl}"))
}

/// Set up the service's program folder (`%ProgramFiles%\Scout`) the way `prepare_admin_only_folder` sets up the
/// settings folder: created with the Administrators owner and the protected program DACL in its descriptor, an
/// existing folder used only when `untrusted(sddl)` (install's check of who may write) finds nobody but trusted
/// writers, a link removed (never its target), and anything else moved aside to `Scout.untrusted-<UTC time>`.
/// Never a reset in place. An elevated process started from Git Bash creates objects owned by the user (the
/// MSYS2 runtime sets its token's default owner to the user, found 2026-11-14), and an owner keeps `WRITE_DAC`:
/// a reset leaves any handle the user's unelevated processes opened before it, so they could reopen the folder
/// later and replace the SYSTEM service's binary. The descriptor given at creation leaves no such moment.
pub fn prepare_program_folder(
    folder: &Path,
    untrusted: &dyn Fn(&str) -> Option<String>,
) -> Result<Prepared> {
    prepare_folder(
        folder,
        &format!("{ADMIN_ONLY_OWNER}{PROGRAM_FOLDER_DACL}"),
        untrusted,
    )
}

/// Write a copy of `source` to `staged`, a new file in a folder `prepare_program_folder` set up, created with
/// the Administrators owner and the protected program-file DACL in its descriptor, so the bytes are never
/// writable by anyone else; the caller then renames it over the binary (`replace_file`), which replaces
/// whatever sits there (a link too) instead of writing through it. Whatever sits at `staged` already (a failed
/// install's copy) is deleted first without following it.
pub fn write_program_file(source: &Path, staged: &Path) -> Result<()> {
    let path = wide_path(staged);
    if let Some(old) = open_object(&path, staged, DELETE.0)? {
        delete_object(&old).with_context(|| format!("removing {}", staged.display()))?;
    }
    let descriptor = Descriptor::from_sddl(&format!("{ADMIN_ONLY_OWNER}{PROGRAM_FILE_DACL}"))?;
    let attributes = SECURITY_ATTRIBUTES {
        nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: descriptor.0.0,
        bInheritHandle: false.into(),
    };
    // SAFETY: `path` is NUL-terminated and the descriptor stays live through the call. `CREATE_NEW` fails when
    // anything is at the name (someone recreated it since the delete), and `FILE_FLAG_OPEN_REPARSE_POINT` keeps
    // the call from following a link there.
    let handle = unsafe {
        CreateFileW(
            PCWSTR(path.as_ptr()),
            GENERIC_WRITE.0,
            FILE_SHARE_NONE,
            Some(&attributes),
            CREATE_NEW,
            FILE_ATTRIBUTE_NORMAL | FILE_FLAG_OPEN_REPARSE_POINT,
            None,
        )
    }
    .with_context(|| format!("creating {}", staged.display()))?;
    // SAFETY: the handle was just opened and nothing else owns it; the `File` closes it.
    let mut file = unsafe { std::fs::File::from_raw_handle(handle.0) };
    let mut from =
        std::fs::File::open(source).with_context(|| format!("reading {}", source.display()))?;
    std::io::copy(&mut from, &mut file).with_context(|| format!("writing {}", staged.display()))?;
    file.sync_all()
        .with_context(|| format!("flushing {}", staged.display()))
}

/// The owner and DACL of `path` as SDDL (`O:BAD:PAI(A;OICI;FA;;;SY)...`), for the service's install check.
pub fn security_sddl(path: &Path) -> Result<String> {
    owner_and_dacl_sddl(&wide_path(path))
}

/// The owner and DACL of the object `handle` names, printed as SDDL.
fn handle_sddl(handle: HANDLE) -> Result<String> {
    let information = OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION;
    let mut descriptor = PSECURITY_DESCRIPTOR::default();
    // SAFETY: the handle is live with READ_CONTROL; the descriptor the call allocates is freed by
    // `Descriptor::drop`.
    unsafe {
        GetSecurityInfo(
            handle,
            SE_FILE_OBJECT,
            information,
            None,
            None,
            None,
            None,
            Some(&mut descriptor),
        )
    }
    .ok()
    .context("reading a folder's owner and ACL")?;
    descriptor_sddl(Descriptor(descriptor))
}

/// The owner and DACL of `path`, printed as SDDL.
fn owner_and_dacl_sddl(path: &[u16]) -> Result<String> {
    let information = OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION;
    let mut descriptor = PSECURITY_DESCRIPTOR::default();
    // SAFETY: `path` is NUL-terminated; the descriptor the call allocates is freed by `Descriptor::drop`.
    unsafe {
        GetNamedSecurityInfoW(
            PCWSTR(path.as_ptr()),
            SE_FILE_OBJECT,
            information,
            None,
            None,
            None,
            None,
            &mut descriptor,
        )
    }
    .ok()
    .context("reading a folder's owner and ACL")?;
    descriptor_sddl(Descriptor(descriptor))
}

/// A descriptor's owner and DACL as SDDL.
fn descriptor_sddl(descriptor: Descriptor) -> Result<String> {
    let information = OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION;
    let mut text = PWSTR::null();
    // SAFETY: the descriptor is live; the string the call allocates is freed below with LocalFree.
    unsafe {
        ConvertSecurityDescriptorToStringSecurityDescriptorW(
            descriptor.0,
            SDDL_REVISION_1,
            information,
            &mut text,
            None,
        )
    }
    .context("printing a folder's owner and ACL")?;
    // SAFETY: on success `text` is a NUL-terminated UTF-16 string.
    let sddl = unsafe { text.to_string() };
    // SAFETY: `text` was allocated by the call above and is freed once.
    unsafe { LocalFree(Some(HLOCAL(text.as_ptr().cast()))) };
    sddl.context("a folder's SDDL isn't valid UTF-16")
}

/// What sits at the settings folder's path, from opening the path itself without following links.
#[derive(Debug, PartialEq, Eq)]
pub enum FolderState {
    /// Nothing there.
    Missing,
    /// A reparse point (junction or symlink): whatever it points at is somebody else's.
    Link,
    /// A folder (or file) whose owner or DACL isn't the admin-only one; the text says what it is.
    Untrusted(String),
    /// A folder owned by SYSTEM or Administrators with the protected admin-only DACL.
    Trusted,
}

/// What the installer does with each `FolderState`. It never repairs an existing object in place: a former
/// owner may still hold a handle with `WRITE_DAC` on it, and that access survives any reset.
#[derive(Debug, PartialEq, Eq)]
enum FolderStep {
    Use,
    Create,
    RemoveLinkThenCreate,
    MoveAsideThenCreate,
}

fn step_for(state: &FolderState) -> FolderStep {
    match state {
        FolderState::Missing => FolderStep::Create,
        FolderState::Link => FolderStep::RemoveLinkThenCreate,
        FolderState::Untrusted(_) => FolderStep::MoveAsideThenCreate,
        FolderState::Trusted => FolderStep::Use,
    }
}

/// What `prepare_admin_only_folder` did.
#[derive(Debug, PartialEq, Eq)]
pub enum Prepared {
    /// A trusted folder was already there.
    Existing,
    Created,
    /// A link was removed (its target untouched) and a fresh folder created.
    ReplacedLink,
    /// An untrusted folder was renamed to this path and a fresh folder created.
    MovedAside(std::path::PathBuf),
}

/// Added to the folder's name, then a UTC time (`Scout.untrusted-20261114-093000`), for an untrusted folder
/// the installer moved out of the way.
const QUARANTINE_MARKER: &str = ".untrusted-";

/// Opens a path as the object itself, so a reparse point is opened rather than followed. Shares everything,
/// so holding it never blocks anyone.
fn open_object(path: &[u16], folder: &Path, access: u32) -> Result<Option<Owned>> {
    // SAFETY: `path` is NUL-terminated and outlives the call.
    let opened = unsafe {
        CreateFileW(
            PCWSTR(path.as_ptr()),
            access,
            SHARE_ALL,
            None,
            OPEN_EXISTING,
            FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT,
            None,
        )
    };
    match opened {
        Ok(handle) => Ok(Some(Owned(handle))),
        Err(e)
            if e.code() == ERROR_FILE_NOT_FOUND.to_hresult()
                || e.code() == ERROR_PATH_NOT_FOUND.to_hresult() =>
        {
            Ok(None)
        }
        Err(e) => Err(e).with_context(|| format!("opening {}", folder.display())),
    }
}

/// The object `handle` names, as a `FolderState` (never `Missing`); `problem(sddl)` says why a folder with that
/// owner and DACL isn't trusted.
fn state_of(
    handle: &Owned,
    folder: &Path,
    problem: &dyn Fn(&str) -> Option<String>,
) -> Result<FolderState> {
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    // SAFETY: the output is a live BY_HANDLE_FILE_INFORMATION.
    unsafe { GetFileInformationByHandle(handle.0, &mut info) }
        .with_context(|| format!("reading the attributes of {}", folder.display()))?;
    if info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0 {
        return Ok(FolderState::Link);
    }
    let sddl = handle_sddl(handle.0)?;
    if info.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY.0 == 0 {
        return Ok(FolderState::Untrusted("not a folder".into()));
    }
    Ok(match problem(&sddl) {
        None => FolderState::Trusted,
        Some(why) => FolderState::Untrusted(why),
    })
}

/// What sits at `folder`, without following links and without changing anything.
pub fn folder_state(folder: &Path) -> Result<FolderState> {
    program_folder_state(folder, &admin_only_problem)
}

/// Inspect an install folder without following links or changing its security. The installer supplies the
/// same trusted-writer check used by `prepare_program_folder` before removing its known files on uninstall.
pub fn program_folder_state(
    folder: &Path,
    untrusted: &dyn Fn(&str) -> Option<String>,
) -> Result<FolderState> {
    let path = wide_path(folder);
    match open_object(&path, folder, (FILE_READ_ATTRIBUTES | READ_CONTROL).0)? {
        None => Ok(FolderState::Missing),
        Some(handle) => state_of(&handle, folder, untrusted),
    }
}

/// What the SYSTEM service does at start and before every save: only look. Anything but a trusted folder
/// is an error, and nothing in it or around it changes.
pub fn check_admin_only_folder(folder: &Path) -> Result<()> {
    match folder_state(folder)? {
        FolderState::Trusted => Ok(()),
        FolderState::Missing => bail!(
            "{} doesn't exist; run `scout-index install` from an elevated shell",
            folder.display()
        ),
        FolderState::Link => bail!(
            "{} is a link; refusing to use it. Run `scout-index install` from an elevated shell",
            folder.display()
        ),
        FolderState::Untrusted(why) => bail!(
            "{} isn't admin-only ({why}); refusing to use it. Run `scout-index install` from an elevated shell",
            folder.display()
        ),
    }
}

/// What the elevated installer does so `folder` is a fresh or trusted admin-only folder (never touching a
/// link's target, never repairing an object in place): see `FolderStep`. Fails, changing nothing further,
/// when the move or the create fails (somebody recreating the folder in between makes the create fail).
pub fn prepare_admin_only_folder(folder: &Path) -> Result<Prepared> {
    prepare_folder(
        folder,
        &format!("{ADMIN_ONLY_OWNER}{ADMIN_ONLY_DACL}"),
        &admin_only_problem,
    )
}

/// `prepare_admin_only_folder` and `prepare_program_folder`: `create_sddl` is the new folder's descriptor, and
/// `problem` says why an existing folder isn't trusted.
fn prepare_folder(
    folder: &Path,
    create_sddl: &str,
    problem: &dyn Fn(&str) -> Option<String>,
) -> Result<Prepared> {
    if let Some(parent) = folder.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("creating {}", parent.display()))?;
    }
    let path = wide_path(folder);
    let access = (FILE_READ_ATTRIBUTES | READ_CONTROL | DELETE).0;
    let (state, held) = match open_object(&path, folder, access)? {
        None => (FolderState::Missing, None),
        Some(handle) => (state_of(&handle, folder, problem)?, Some(handle)),
    };
    let prepared = match (step_for(&state), held) {
        (FolderStep::Use, _) => return Ok(Prepared::Existing),
        (FolderStep::RemoveLinkThenCreate, Some(handle)) => {
            delete_object(&handle)
                .with_context(|| format!("removing the link {}", folder.display()))?;
            Prepared::ReplacedLink
        }
        (FolderStep::MoveAsideThenCreate, Some(handle)) => {
            let aside = quarantine_path(folder)?;
            rename_object(&handle, &aside).with_context(|| {
                format!("moving {} aside to {}", folder.display(), aside.display())
            })?;
            Prepared::MovedAside(aside)
        }
        _ => Prepared::Created,
    };
    // `held` was moved into the match arms and is closed by now (a link's removal completes then), so the
    // path is free.
    create_folder(&path, folder, create_sddl, problem)?;
    Ok(prepared)
}

/// `Scout` beside itself as `Scout.untrusted-<UTC yyyymmdd-hhmmss>`.
fn quarantine_path(folder: &Path) -> Result<std::path::PathBuf> {
    let name = folder
        .file_name()
        .context("the settings folder has no name")?;
    // SAFETY: no arguments to get wrong.
    let now = unsafe { GetSystemTime() };
    let mut aside = name.to_os_string();
    aside.push(format!(
        "{QUARANTINE_MARKER}{:04}{:02}{:02}-{:02}{:02}{:02}",
        now.wYear, now.wMonth, now.wDay, now.wHour, now.wMinute, now.wSecond
    ));
    Ok(folder.with_file_name(aside))
}

/// Delete the object `handle` names (a link's removal leaves its target) when its last handle closes.
fn delete_object(handle: &Owned) -> Result<()> {
    let info = FILE_DISPOSITION_INFO { DeleteFile: true };
    // SAFETY: the handle has DELETE access and the buffer is a live FILE_DISPOSITION_INFO of the size given.
    unsafe {
        SetFileInformationByHandle(
            handle.0,
            FileDispositionInfo,
            (&raw const info).cast(),
            size_of::<FILE_DISPOSITION_INFO>() as u32,
        )
    }
    .context("deleting")
}

/// Rename the object `handle` names to `target` (a full path that must not exist), whoever else holds it.
fn rename_object(handle: &Owned, target: &Path) -> Result<()> {
    use std::os::windows::ffi::OsStrExt;
    let name: Vec<u16> = target.as_os_str().encode_wide().collect();
    let name_bytes = name.len() * size_of::<u16>();
    // FILE_RENAME_INFO ends in a variable-length name; a u64 buffer keeps its 8-byte alignment.
    let words = (size_of::<FILE_RENAME_INFO>() + name_bytes).div_ceil(size_of::<u64>());
    let mut buffer = vec![0u64; words];
    let info = buffer.as_mut_ptr().cast::<FILE_RENAME_INFO>();
    // SAFETY: the buffer is zeroed, aligned, and large enough for the struct plus the name, which is copied to
    // the struct's FileName field; the handle has DELETE access, which a rename needs. ReplaceIfExists stays
    // false (zeroed), so an existing target fails the call.
    unsafe {
        (*info).FileNameLength = name_bytes as u32;
        std::ptr::copy_nonoverlapping(
            name.as_ptr(),
            (&raw mut (*info).FileName).cast::<u16>(),
            name.len(),
        );
        SetFileInformationByHandle(
            handle.0,
            FileRenameInfo,
            info.cast(),
            (words * size_of::<u64>()) as u32,
        )
    }
    .context("renaming")
}

/// Create `folder` with the owner and DACL of `sddl` in its security descriptor, then look at what was made.
/// There is no repair here: if the create fails (the path exists again) or the result isn't trusted, refuse.
fn create_folder(
    path: &[u16],
    folder: &Path,
    sddl: &str,
    problem: &dyn Fn(&str) -> Option<String>,
) -> Result<()> {
    let descriptor = Descriptor::from_sddl(sddl)?;
    let attributes = SECURITY_ATTRIBUTES {
        nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: descriptor.0.0,
        bInheritHandle: false.into(),
    };
    // SAFETY: `path` is NUL-terminated and the descriptor stays live through the call.
    unsafe { CreateDirectoryW(PCWSTR(path.as_ptr()), Some(&attributes)) }.with_context(|| {
        format!(
            "creating {} (something else is there; not reusing or repairing it)",
            folder.display()
        )
    })?;
    let made = match open_object(path, folder, (FILE_READ_ATTRIBUTES | READ_CONTROL).0)? {
        Some(handle) => state_of(&handle, folder, problem)?,
        None => FolderState::Missing,
    };
    match made {
        FolderState::Trusted => Ok(()),
        other => bail!(
            "created {} but it isn't as made ({other:?}); not repairing it in place",
            folder.display()
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const DACL: &str = "D:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)";
    const USER: &str = "S-1-5-21-1520760566-2360374063-1184965562-1001";

    #[test]
    fn only_admin_owned_folders_with_the_protected_admin_dacl_pass() {
        for owner in ["SY", "BA", "S-1-5-18", "S-1-5-32-544"] {
            assert!(is_admin_only_sddl(&format!("O:{owner}{DACL}")), "{owner}");
        }
        // Entry order and auto-inherit markers don't matter, and a group is ignored.
        assert!(is_admin_only_sddl(
            "O:BAG:SYD:PAI(A;OICI;FA;;;BA)(A;OICI;FA;;;SY)"
        ));
        // A standard user's own folder, which they keep the right to re-ACL, however good its DACL.
        assert!(!is_admin_only_sddl(&format!("O:{USER}{DACL}")));
        assert!(!is_admin_only_sddl(&format!("O:{USER}G:{USER}{DACL}")));
        // Right owner, wrong DACL: unprotected, an extra entry, a missing entry, or weaker rights.
        let bad_dacls = [
            "D:(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)",
            "D:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)(A;OICI;FA;;;BU)",
            "D:P(A;OICI;FA;;;SY)",
            "D:P(A;OICI;FR;;;SY)(A;OICI;FA;;;BA)",
            "D:P(A;;FA;;;SY)(A;OICI;FA;;;BA)",
            "D:P",
            "",
        ];
        for dacl in bad_dacls {
            assert!(!is_admin_only_sddl(&format!("O:BA{dacl}")), "{dacl}");
        }
        assert!(!is_admin_only_sddl(DACL));
        assert!(!is_admin_only_sddl(""));
    }

    #[test]
    fn each_folder_state_has_one_step_and_none_repairs_in_place() {
        assert_eq!(step_for(&FolderState::Missing), FolderStep::Create);
        assert_eq!(
            step_for(&FolderState::Link),
            FolderStep::RemoveLinkThenCreate
        );
        assert_eq!(
            step_for(&FolderState::Untrusted("owned by a user".into())),
            FolderStep::MoveAsideThenCreate
        );
        assert_eq!(step_for(&FolderState::Trusted), FolderStep::Use);
    }

    #[test]
    fn the_quarantine_name_is_the_folder_name_and_a_utc_time_beside_it() {
        let folder = Path::new(r"C:\ProgramData\Scout");
        let aside = quarantine_path(folder).unwrap();
        assert_eq!(aside.parent(), folder.parent());
        let name = aside.file_name().unwrap().to_str().unwrap();
        let stamp = name.strip_prefix("Scout.untrusted-").unwrap();
        // yyyymmdd-hhmmss
        assert_eq!(stamp.len(), 15, "{stamp}");
        assert_eq!(stamp.as_bytes()[8], b'-');
        assert!(
            stamp
                .chars()
                .filter(|&c| c != '-')
                .all(|c| c.is_ascii_digit())
        );
    }

    fn scratch(name: &str) -> std::path::PathBuf {
        let root = std::env::temp_dir().join(format!("scout-index-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        root
    }

    fn junction(link: &Path, target: &Path) {
        let made = std::process::Command::new("cmd")
            .args(["/c", "mklink", "/J"])
            .arg(link)
            .arg(target)
            .output()
            .unwrap();
        assert!(made.status.success(), "{made:?}");
    }

    /// A folder as a standard user would have made it: owned by the creating user, the parent's ACL, a file inside.
    fn planted_folder(root: &Path) -> std::path::PathBuf {
        let planted = root.join("Scout");
        std::fs::create_dir_all(&planted).unwrap();
        std::fs::write(planted.join("index.json"), "{}").unwrap();
        planted
    }

    /// Needs an elevated process to set the owner: `cargo test -p scout-index -- --ignored`.
    #[test]
    #[ignore = "needs an elevated process"]
    fn a_folder_someone_else_made_is_moved_aside_and_a_new_one_is_made_right() {
        let root = scratch("aside");
        let planted = planted_folder(&root);
        assert!(matches!(
            folder_state(&planted).unwrap(),
            FolderState::Untrusted(_)
        ));
        // The service's check refuses it and changes nothing.
        assert!(check_admin_only_folder(&planted).is_err());
        assert!(planted.join("index.json").exists());
        assert!(matches!(
            folder_state(&planted).unwrap(),
            FolderState::Untrusted(_)
        ));

        let Prepared::MovedAside(aside) = prepare_admin_only_folder(&planted).unwrap() else {
            panic!("an untrusted folder should be moved aside");
        };
        // The old object, children and all, is at the new name; a fresh trusted folder is at the path.
        assert!(aside.join("index.json").exists());
        assert!(aside.to_str().unwrap().contains("Scout.untrusted-"));
        assert_eq!(folder_state(&planted).unwrap(), FolderState::Trusted);
        assert_eq!(std::fs::read_dir(&planted).unwrap().count(), 0);
        check_admin_only_folder(&planted).unwrap();
        // Trusted stays; a missing folder is created the same way.
        assert_eq!(
            prepare_admin_only_folder(&planted).unwrap(),
            Prepared::Existing
        );
        let fresh = root.join("fresh");
        assert_eq!(folder_state(&fresh).unwrap(), FolderState::Missing);
        assert!(check_admin_only_folder(&fresh).is_err());
        assert_eq!(
            prepare_admin_only_folder(&fresh).unwrap(),
            Prepared::Created
        );
        assert_eq!(folder_state(&fresh).unwrap(), FolderState::Trusted);
        std::fs::remove_dir_all(&root).unwrap();
    }

    /// Needs `mklink` and an elevated process: `cargo test -p scout-index -- --ignored`.
    #[test]
    #[ignore = "makes a junction on a real volume"]
    fn a_junction_where_the_settings_folder_belongs_is_removed_and_its_target_left_alone() {
        let root = scratch("junction");
        let victim = root.join("victim");
        std::fs::create_dir_all(&victim).unwrap();
        std::fs::write(victim.join("kept.txt"), "kept").unwrap();
        let before = owner_and_dacl_sddl(&wide_path(&victim)).unwrap();
        let link = root.join("Scout");
        junction(&link, &victim);
        assert_eq!(folder_state(&link).unwrap(), FolderState::Link);

        // The service's check refuses it and leaves it.
        assert!(check_admin_only_folder(&link).is_err());
        assert_eq!(folder_state(&link).unwrap(), FolderState::Link);

        assert_eq!(
            prepare_admin_only_folder(&link).unwrap(),
            Prepared::ReplacedLink
        );
        assert_eq!(folder_state(&link).unwrap(), FolderState::Trusted);
        assert_eq!(
            std::fs::read_to_string(victim.join("kept.txt")).unwrap(),
            "kept"
        );
        assert_eq!(owner_and_dacl_sddl(&wide_path(&victim)).unwrap(), before);
        std::fs::remove_dir_all(&root).unwrap();
    }

    /// A review's finding: the former owner's handle with `WRITE_DAC` keeps that access across a reset. Moving the
    /// object aside leaves the new folder out of its reach. Needs an elevated process.
    #[test]
    #[ignore = "needs an elevated process"]
    fn a_handle_the_old_owner_kept_cannot_change_the_new_folder() {
        use windows::Win32::{Security::SetKernelObjectSecurity, Storage::FileSystem::WRITE_DAC};
        let root = scratch("held");
        let planted = planted_folder(&root);
        let path = wide_path(&planted);
        let held = open_object(&path, &planted, (READ_CONTROL | WRITE_DAC).0)
            .unwrap()
            .unwrap();

        let Prepared::MovedAside(aside) = prepare_admin_only_folder(&planted).unwrap() else {
            panic!("an untrusted folder should be moved aside");
        };
        // The old owner opens the folder up through the handle it kept.
        let everyone = Descriptor::from_sddl("D:(A;;FA;;;WD)").unwrap();
        // SAFETY: the handle is live with WRITE_DAC and the descriptor is live.
        unsafe { SetKernelObjectSecurity(held.0, DACL_SECURITY_INFORMATION, everyone.0) }.unwrap();
        assert!(
            owner_and_dacl_sddl(&wide_path(&aside))
                .unwrap()
                .contains("WD"),
            "the handle changed the object that was moved aside"
        );
        assert_eq!(folder_state(&planted).unwrap(), FolderState::Trusted);
        drop(held);
        std::fs::remove_dir_all(&root).unwrap();
    }
}
