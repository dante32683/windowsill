//! A pipe client's token and the folder access check made with it (`serve/visible.rs` has the rule).
//!
//! The service never acts as a client. It impersonates the client just long enough to take a copy of its
//! token, then checks folders with `AccessCheck` against each folder's security descriptor, which it reads
//! itself (as SYSTEM, with the backup privilege the index already holds). Microsoft's "Verifying Client
//! Access with ACLs" sample does the same: `ImpersonateNamedPipeClient`, `OpenThreadToken`, `RevertToSelf`,
//! then `AccessCheck`.
//!
//! Scout's client connects with `SECURITY_IDENTIFICATION` (`scout-index-protocol` `os::open`), and the service
//! keeps no `SeImpersonatePrivilege` (`service/src/scm.rs`), so the token is an identification-level token: it
//! can be inspected and passed to `AccessCheck` but never used to open anything. `ImpersonateNamedPipeClient`
//! allows that level without the privilege ("The requested impersonation level of the token is less than
//! SecurityImpersonation, such as SecurityIdentification", ImpersonateNamedPipeClient, Remarks).
use super::{Files, Owned, Volume};
use crate::mft::{self, Skip};
use anyhow::{Context, Result, bail};
use std::sync::atomic::{AtomicU64, Ordering};
use windows::Win32::{
    Foundation::{ERROR_INSUFFICIENT_BUFFER, HANDLE},
    Security::{
        AccessCheck, CLAIM_SECURITY_ATTRIBUTES_INFORMATION, DACL_SECURITY_INFORMATION,
        GENERIC_MAPPING, GROUP_SECURITY_INFORMATION, GetKernelObjectSecurity, GetLengthSid,
        GetTokenInformation, ImpersonateSelf, LABEL_SECURITY_INFORMATION,
        OWNER_SECURITY_INFORMATION, PRIVILEGE_SET, PSECURITY_DESCRIPTOR, PSID, RevertToSelf,
        SID_AND_ATTRIBUTES, SecurityIdentification, TOKEN_APPCONTAINER_INFORMATION, TOKEN_GROUPS,
        TOKEN_INFORMATION_CLASS, TOKEN_LINKED_TOKEN, TOKEN_MANDATORY_LABEL, TOKEN_QUERY,
        TOKEN_STATISTICS, TOKEN_USER, TokenAppContainerSid, TokenDeviceClaimAttributes,
        TokenDeviceGroups, TokenGroups, TokenIntegrityLevel, TokenLinkedToken, TokenRestrictedSids,
        TokenStatistics, TokenUser, TokenUserClaimAttributes,
    },
    Storage::FileSystem::{
        FILE_ALL_ACCESS, FILE_GENERIC_EXECUTE, FILE_GENERIC_READ, FILE_GENERIC_WRITE,
        FILE_LIST_DIRECTORY, READ_CONTROL,
    },
    System::{
        Pipes::ImpersonateNamedPipeClient,
        Threading::{GetCurrentThread, OpenThreadToken},
    },
};

/// Bytes first tried for a folder's security descriptor; most are a few hundred. A larger one is read again
/// at the size the call asks for.
const DESCRIPTOR_BYTES: usize = 1024;
/// Bytes first tried for one token information class (a token's groups are usually under 1 KiB).
const TOKEN_INFO_BYTES: usize = 2048;
/// What an access check reads from the descriptor: the owner (owner rights), the group (`AccessCheck` requires
/// it), the DACL, and the mandatory label (integrity).
const DESCRIPTOR_PARTS: u32 = OWNER_SECURITY_INFORMATION.0
    | GROUP_SECURITY_INFORMATION.0
    | DACL_SECURITY_INFORMATION.0
    | LABEL_SECURITY_INFORMATION.0;
/// The file object type's generic mapping (Microsoft, "File Security and Access Rights").
const FILE_MAPPING: GENERIC_MAPPING = GENERIC_MAPPING {
    GenericRead: FILE_GENERIC_READ.0,
    GenericWrite: FILE_GENERIC_WRITE.0,
    GenericExecute: FILE_GENERIC_EXECUTE.0,
    GenericAll: FILE_ALL_ACCESS.0,
};
/// Room for the privileges `AccessCheck` may report using; a list-directory check uses none, and the call
/// fails rather than overrun when this is short.
const PRIVILEGE_SET_BYTES: usize = 256;

/// A pipe client's token, for access checks only.
pub struct ClientToken(Owned);

// The handle is only read (token queries and AccessCheck), which Windows allows from any thread at once.
unsafe impl Send for ClientToken {}
unsafe impl Sync for ClientToken {}

impl ClientToken {
    /// The token of the client on `pipe`, a connected server end that has already read the client's request
    /// (impersonation takes the security context of the last message read). Impersonates on this thread only
    /// to open the token, and always reverts.
    pub fn of_pipe_client(pipe: HANDLE) -> Result<Self> {
        // SAFETY: `pipe` is a connected server end.
        unsafe { ImpersonateNamedPipeClient(pipe) }.context("impersonating the pipe client")?;
        let mut token = HANDLE::default();
        // Open as the service (`OpenAsSelf`), so the open is checked against SYSTEM, not the client.
        // SAFETY: the out pointer is a live HANDLE; on success it is closed by `Owned`.
        let opened = unsafe { OpenThreadToken(GetCurrentThread(), TOKEN_QUERY, true, &mut token) };
        // SAFETY: undoes the impersonation above on this thread.
        if unsafe { RevertToSelf() }.is_err() {
            // Microsoft: a thread that can't revert keeps running as the client; shut the process down. The
            // service manager restarts it.
            std::process::abort();
        }
        opened.context("opening the pipe client's token")?;
        Ok(Self(Owned(token)))
    }

    /// This thread's own token at identification level, as a pipe client connecting with
    /// `SECURITY_IDENTIFICATION` hands it over: for tests and `examples/visibility.rs`.
    pub fn of_this_thread() -> Result<Self> {
        // SAFETY: impersonates this thread's own token, reverted below.
        unsafe { ImpersonateSelf(SecurityIdentification) }.context("impersonating this thread")?;
        let mut token = HANDLE::default();
        // SAFETY: as in `of_pipe_client`.
        let opened = unsafe { OpenThreadToken(GetCurrentThread(), TOKEN_QUERY, true, &mut token) };
        // SAFETY: undoes `ImpersonateSelf`.
        if unsafe { RevertToSelf() }.is_err() {
            std::process::abort();
        }
        opened.context("opening this thread's token")?;
        Ok(Self(Owned(token)))
    }

    /// The other half of a split (UAC) token: the unelevated token of an elevated one, an identification-level
    /// token for anyone without the TCB privilege. For `examples/visibility.rs`, which measures what a standard
    /// window of the same user sees.
    pub fn linked(&self) -> Result<Self> {
        let mut linked = TOKEN_LINKED_TOKEN::default();
        let mut needed = 0u32;
        // SAFETY: the buffer is one TOKEN_LINKED_TOKEN, the size this class wants.
        unsafe {
            GetTokenInformation(
                self.0.0,
                TokenLinkedToken,
                Some((&mut linked as *mut TOKEN_LINKED_TOKEN).cast()),
                size_of::<TOKEN_LINKED_TOKEN>() as u32,
                &mut needed,
            )
        }
        .context("reading the linked token (is this token split by UAC?)")?;
        Ok(Self(Owned(linked.LinkedToken)))
    }

    /// The token as an access check reads it: its user, groups (with their attributes, so a deny-only group
    /// differs from an enabled one), restricted SIDs, integrity level, app container, and logon session. Two
    /// tokens with the same identity get the same answer from every check.
    pub fn identity(&self) -> Result<Vec<u8>> {
        let mut out = Vec::with_capacity(TOKEN_INFO_BYTES);
        let user = self.info(TokenUser)?;
        // SAFETY: a successful TokenUser query starts with a TOKEN_USER whose SID lies in the buffer.
        let user = unsafe { &*user.as_ptr().cast::<TOKEN_USER>() };
        push_sid_and_attributes(&mut out, &[user.User]);
        for class in [TokenGroups, TokenRestrictedSids] {
            let groups = self.info(class)?;
            // SAFETY: both classes return a TOKEN_GROUPS whose array and SIDs lie in the buffer.
            let groups = unsafe { &*groups.as_ptr().cast::<TOKEN_GROUPS>() };
            // SAFETY: `GroupCount` entries follow, as the query wrote them.
            let entries = unsafe {
                std::slice::from_raw_parts(groups.Groups.as_ptr(), groups.GroupCount as usize)
            };
            out.extend_from_slice(&groups.GroupCount.to_le_bytes());
            push_sid_and_attributes(&mut out, entries);
        }
        let label = self.info(TokenIntegrityLevel)?;
        // SAFETY: a TokenIntegrityLevel query returns a TOKEN_MANDATORY_LABEL whose SID lies in the buffer.
        let label = unsafe { &*label.as_ptr().cast::<TOKEN_MANDATORY_LABEL>() };
        push_sid_and_attributes(&mut out, &[label.Label]);
        let container = self.info(TokenAppContainerSid)?;
        // SAFETY: the query returns a TOKEN_APPCONTAINER_INFORMATION; its SID is null outside an app container.
        let container = unsafe { &*container.as_ptr().cast::<TOKEN_APPCONTAINER_INFORMATION>() };
        push_sid(&mut out, container.TokenAppContainer);
        let statistics = self.info(TokenStatistics)?;
        // SAFETY: a TokenStatistics query returns a TOKEN_STATISTICS.
        let statistics = unsafe { &*statistics.as_ptr().cast::<TOKEN_STATISTICS>() };
        let session = statistics.AuthenticationId;
        out.extend_from_slice(&session.LowPart.to_le_bytes());
        out.extend_from_slice(&session.HighPart.to_le_bytes());
        if !self.shares_answers() {
            // Conditional ACEs can test user and device claims and device groups, which the bytes above leave
            // out: such a token shares nothing with another (Microsoft, MS-DTYP 2.4.4.17, conditional ACEs).
            static UNSHARED: AtomicU64 = AtomicU64::new(0);
            out.extend_from_slice(b"unshared");
            out.extend_from_slice(&UNSHARED.fetch_add(1, Ordering::Relaxed).to_le_bytes());
        }
        Ok(out)
    }

    /// Whether the token's user is an administrator: the Administrators group (S-1-5-32-544) is in its groups,
    /// enabled (elevated) or deny-only (the same account's standard window, which could elevate). False when the
    /// groups can't be read.
    pub fn is_admin_account(&self) -> bool {
        /// S-1-5-32-544 as bytes: revision 1, two sub-authorities, authority 5 (NT), 32 (built-in), 544.
        const ADMINISTRATORS: [u8; 16] = [1, 2, 0, 0, 0, 0, 0, 5, 32, 0, 0, 0, 32, 2, 0, 0];
        let Ok(groups) = self.info(TokenGroups) else {
            return false;
        };
        // SAFETY: a successful TokenGroups query returns a TOKEN_GROUPS whose array and SIDs lie in the buffer.
        let groups = unsafe { &*groups.as_ptr().cast::<TOKEN_GROUPS>() };
        // SAFETY: `GroupCount` entries follow, as the query wrote them.
        let entries = unsafe {
            std::slice::from_raw_parts(groups.Groups.as_ptr(), groups.GroupCount as usize)
        };
        entries.iter().any(|entry| {
            let mut sid = Vec::new();
            push_sid(&mut sid, entry.Sid);
            sid.get(4..) == Some(ADMINISTRATORS.as_slice())
        })
    }

    /// Whether the token carries no user or device claims and no device groups (compound identity), which
    /// local sign-ins never have, so its identity may share cached answers; false too when any of them can't
    /// be read.
    pub fn shares_answers(&self) -> bool {
        let no_claims = |class| {
            self.info(class).is_ok_and(|info| {
                // SAFETY: a successful claims query starts with a CLAIM_SECURITY_ATTRIBUTES_INFORMATION.
                let info = unsafe {
                    &*info
                        .as_ptr()
                        .cast::<CLAIM_SECURITY_ATTRIBUTES_INFORMATION>()
                };
                info.AttributeCount == 0
            })
        };
        let no_device_groups = self.info(TokenDeviceGroups).is_ok_and(|info| {
            // SAFETY: a successful TokenDeviceGroups query returns a TOKEN_GROUPS.
            unsafe { &*info.as_ptr().cast::<TOKEN_GROUPS>() }.GroupCount == 0
        });
        no_claims(TokenUserClaimAttributes)
            && no_claims(TokenDeviceClaimAttributes)
            && no_device_groups
    }

    /// Whether this client may list the folder with file reference `reference` on `files`' volume: Ok(false)
    /// when it may not or the folder no longer exists.
    pub fn may_list(&self, files: &Files, reference: u64) -> Result<bool> {
        let Some(descriptor) = files.security(reference)? else {
            return Ok(false);
        };
        let mut privileges = vec![0u64; PRIVILEGE_SET_BYTES / size_of::<u64>()];
        let mut privileges_length = PRIVILEGE_SET_BYTES as u32;
        let mut granted = 0u32;
        let mut status = windows::core::BOOL::default();
        // SAFETY: the descriptor is a self-relative descriptor in a live buffer; the token is an impersonation
        // (identification) token opened with TOKEN_QUERY; the privilege buffer is `privileges_length` bytes
        // and 8-byte aligned.
        unsafe {
            AccessCheck(
                PSECURITY_DESCRIPTOR(descriptor.as_ptr() as *mut _),
                self.0.0,
                FILE_LIST_DIRECTORY.0,
                &FILE_MAPPING,
                Some(privileges.as_mut_ptr().cast::<PRIVILEGE_SET>()),
                &mut privileges_length,
                &mut granted,
                &mut status,
            )
        }
        .with_context(|| format!("checking access to folder {reference:#x}"))?;
        Ok(status.as_bool() && granted & FILE_LIST_DIRECTORY.0 != 0)
    }

    /// One token information class, in an 8-byte-aligned buffer.
    fn info(&self, class: TOKEN_INFORMATION_CLASS) -> Result<Vec<u64>> {
        let mut buffer = vec![0u64; TOKEN_INFO_BYTES / size_of::<u64>()];
        loop {
            let mut needed = 0u32;
            let bytes = (buffer.len() * size_of::<u64>()) as u32;
            // SAFETY: the buffer is `bytes` long and aligned for every token information structure.
            let read = unsafe {
                GetTokenInformation(
                    self.0.0,
                    class,
                    Some(buffer.as_mut_ptr().cast()),
                    bytes,
                    &mut needed,
                )
            };
            match read {
                Ok(()) => return Ok(buffer),
                Err(e) if e.code() == ERROR_INSUFFICIENT_BUFFER.to_hresult() && needed > bytes => {
                    buffer = vec![0u64; (needed as usize).div_ceil(size_of::<u64>())];
                }
                Err(e) => {
                    return Err(e).with_context(|| format!("reading token class {}", class.0));
                }
            }
        }
    }
}

/// Append each SID's bytes (length first) and attributes.
fn push_sid_and_attributes(out: &mut Vec<u8>, entries: &[SID_AND_ATTRIBUTES]) {
    for entry in entries {
        push_sid(out, entry.Sid);
        out.extend_from_slice(&entry.Attributes.to_le_bytes());
    }
}

/// Append a SID's length and bytes; a null SID as length 0.
fn push_sid(out: &mut Vec<u8>, sid: PSID) {
    if sid.0.is_null() {
        out.extend_from_slice(&0u32.to_le_bytes());
        return;
    }
    // SAFETY: a non-null SID from a successful token query, valid while its buffer lives.
    let length = unsafe { GetLengthSid(sid) };
    out.extend_from_slice(&length.to_le_bytes());
    // SAFETY: `GetLengthSid` gives the SID's size in bytes.
    out.extend_from_slice(unsafe {
        std::slice::from_raw_parts(sid.0.cast::<u8>(), length as usize)
    });
}

/// What the checks need to know about a folder's security before reading its descriptor.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FolderSecurity {
    /// The reference no longer names a file: the record is free or reused.
    Gone,
    /// The descriptor is `$Secure`'s entry with this security ID, shared by every file with the same ID.
    /// `stamp` is the record's `mft::change_stamp`: the same stamp read after a check proves the record, and so
    /// its descriptor, didn't change while the descriptor was read.
    Shared { id: u32, stamp: (u64, Vec<u8>) },
    /// The record carries no security ID (`mft::security_id`); its descriptor is its own.
    Own,
}

/// Reads folders' security IDs (from their file records) and descriptors on one volume. Needs an elevated
/// process: the IDs come through the raw volume handle.
pub struct VolumeSecurity {
    volume: Volume,
    files: Files,
    record_size: usize,
}

impl VolumeSecurity {
    pub fn open(letter: char) -> Result<Self> {
        let volume = Volume::open(letter)?;
        let record_size = volume.ntfs_geometry()?.bytes_per_record;
        Ok(Self {
            volume,
            files: Files::open(letter)?,
            record_size,
        })
    }

    /// For opening folders by reference (`ClientToken::may_list`).
    pub fn files(&self) -> &Files {
        &self.files
    }

    /// The folder's security ID as its file record holds it now (`FSCTL_GET_NTFS_FILE_RECORD`, no file opened).
    pub fn security(&self, reference: u64) -> Result<FolderSecurity> {
        let number = mft::record_number(reference);
        let mut record = Vec::with_capacity(self.record_size);
        if !self
            .volume
            .file_record(number, &mut record, self.record_size)?
        {
            return Ok(FolderSecurity::Gone);
        }
        let parsed = match mft::parse_record(&record) {
            Ok(parsed) => parsed,
            Err(Skip::Unused) => return Ok(FolderSecurity::Gone),
            Err(Skip::Corrupt) => bail!("file record {number} is corrupt"),
        };
        if mft::reference(number, parsed.sequence) != reference {
            return Ok(FolderSecurity::Gone);
        }
        Ok(
            match (mft::security_id(&record), mft::change_stamp(&record)) {
                (Some(id), Some(stamp)) => FolderSecurity::Shared { id, stamp },
                _ => FolderSecurity::Own,
            },
        )
    }
}

impl Files {
    /// The owner, group, DACL, and label of the file or folder with this reference, as a self-relative
    /// descriptor, read without following reparse points; None when it no longer exists.
    pub fn security(&self, reference: u64) -> Result<Option<Vec<u64>>> {
        let Some(handle) = self.open_by_id(reference, READ_CONTROL.0)? else {
            return Ok(None);
        };
        let mut buffer = vec![0u64; DESCRIPTOR_BYTES / size_of::<u64>()];
        loop {
            let bytes = (buffer.len() * size_of::<u64>()) as u32;
            let mut needed = 0u32;
            // SAFETY: the handle is open with READ_CONTROL; the buffer is `bytes` long.
            let read = unsafe {
                GetKernelObjectSecurity(
                    handle.0,
                    DESCRIPTOR_PARTS,
                    Some(PSECURITY_DESCRIPTOR(buffer.as_mut_ptr().cast())),
                    bytes,
                    &mut needed,
                )
            };
            match read {
                Ok(()) => return Ok(Some(buffer)),
                Err(e) if e.code() == ERROR_INSUFFICIENT_BUFFER.to_hresult() && needed > bytes => {
                    buffer = vec![0u64; (needed as usize).div_ceil(size_of::<u64>())];
                }
                Err(e) => {
                    return Err(e)
                        .with_context(|| format!("reading the security of folder {reference:#x}"));
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::os::{Descriptor, wide};
    use std::path::{Path, PathBuf};
    use windows::Win32::{
        Security::{SetFileSecurityW, TOKEN_ELEVATION, TokenElevation},
        Storage::FileSystem::{
            BY_HANDLE_FILE_INFORMATION, CreateFileW, FILE_FLAG_BACKUP_SEMANTICS,
            FILE_READ_ATTRIBUTES, GetFileInformationByHandle, OPEN_EXISTING, SYNCHRONIZE,
        },
    };

    impl ClientToken {
        fn elevated(&self) -> bool {
            // TokenElevation wants a buffer of exactly its size (ERROR_BAD_LENGTH otherwise).
            let mut elevation = TOKEN_ELEVATION::default();
            let mut needed = 0u32;
            // SAFETY: the buffer is one TOKEN_ELEVATION.
            unsafe {
                GetTokenInformation(
                    self.0.0,
                    TokenElevation,
                    Some((&mut elevation as *mut TOKEN_ELEVATION).cast()),
                    size_of::<TOKEN_ELEVATION>() as u32,
                    &mut needed,
                )
            }
            .unwrap();
            elevation.TokenIsElevated != 0
        }
    }

    /// How often the DACL test looks again for its removed folder to be released (`gone`).
    const GONE_POLL: std::time::Duration = std::time::Duration::from_millis(20);

    /// A temporary folder removed on drop, its DACL reset first so the removal is allowed.
    struct Scratch(PathBuf);

    impl Drop for Scratch {
        fn drop(&mut self) {
            for entry in std::fs::read_dir(&self.0).into_iter().flatten().flatten() {
                set_dacl(&entry.path(), &format!("D:(A;OICI;FA;;;{})", me()));
            }
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// What reading a folder's descriptor by reference takes: READ_CONTROL, plus the SYNCHRONIZE and
    /// FILE_READ_ATTRIBUTES that every Win32 open adds. An open by path gets the last one from the parent folder's
    /// list right; an open by ID has no parent to get it from.
    const OPEN_BY_ID: u32 = READ_CONTROL.0 | SYNCHRONIZE.0 | FILE_READ_ATTRIBUTES.0;

    fn me() -> String {
        scout_index_protocol::os::current_user().unwrap()
    }

    fn set_dacl(path: &Path, sddl: &str) {
        let descriptor = Descriptor::from_sddl(sddl).unwrap();
        let path = wide(&path.to_string_lossy());
        // SAFETY: `path` is NUL-terminated; the descriptor lives across the call.
        let set = unsafe {
            SetFileSecurityW(
                windows::core::PCWSTR(path.as_ptr()),
                DACL_SECURITY_INFORMATION,
                descriptor.raw(),
            )
        };
        assert!(set.as_bool(), "{}", windows::core::Error::from_thread());
    }

    fn reference(path: &Path) -> u64 {
        let path = wide(&path.to_string_lossy());
        // SAFETY: `path` is NUL-terminated; the handle is closed by `Owned`.
        let handle = Owned(
            unsafe {
                CreateFileW(
                    windows::core::PCWSTR(path.as_ptr()),
                    FILE_READ_ATTRIBUTES.0,
                    super::super::SHARE_ALL,
                    None,
                    OPEN_EXISTING,
                    FILE_FLAG_BACKUP_SEMANTICS,
                    None,
                )
            }
            .unwrap(),
        );
        let mut info = BY_HANDLE_FILE_INFORMATION::default();
        // SAFETY: the handle is open; `info` is a live struct.
        unsafe { GetFileInformationByHandle(handle.0, &mut info) }.unwrap();
        (info.nFileIndexHigh as u64) << 32 | info.nFileIndexLow as u64
    }

    /// The real check on real folders: one this user may list, one whose DACL denies it listing, one only
    /// Administrators may list (listable exactly when the token is elevated, as the OS decides), and one gone.
    /// Checked for this thread's token and, when UAC splits it, the other half too, so the gate proves both
    /// the elevated and the unelevated answer whichever token it runs with (elevated over SSH, unelevated in
    /// the desktop session).
    ///
    /// The service reads descriptors as SYSTEM with the backup privilege; the test has neither, so every
    /// existing folder grants this user `OPEN_BY_ID`, and the test asserts the descriptor was read. Without
    /// that, an unelevated run can't open "admins" by reference (OpenFileById is denied even to its owner),
    /// `may_list` takes the denial for a gone folder, and "not listable" would pass without `AccessCheck`.
    #[test]
    fn the_check_follows_each_folders_dacl_for_this_token() {
        let root = std::env::temp_dir().join(format!("scout-index-access-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        let scratch = Scratch(root.clone());
        let me = me();
        // The file ID is read before the DACL is set: opening by path for FILE_READ_ATTRIBUTES needs a right
        // "admins" doesn't grant an unelevated token.
        let folder = |name: &str, dacl: Option<String>| {
            let path = root.join(name);
            std::fs::create_dir(&path).unwrap();
            let id = reference(&path);
            if let Some(dacl) = dacl {
                set_dacl(&path, &dacl);
            }
            id
        };
        let open = folder("open", None);
        let denied = folder(
            "denied",
            Some(format!("D:P(D;;0x1;;;{me})(A;OICI;FA;;;{me})")),
        );
        let admins = folder(
            "admins",
            Some(format!(
                "D:P(A;OICI;FA;;;BA)(A;OICI;FA;;;SY)(A;;{OPEN_BY_ID:#x};;;{me})"
            )),
        );
        let gone_path = root.join("gone");
        std::fs::create_dir(&gone_path).unwrap();
        let gone = reference(&gone_path);
        std::fs::remove_dir(&gone_path).unwrap();
        let letter = root.to_string_lossy().chars().next().unwrap();
        let files = Files::open(letter).unwrap();
        for (name, reference) in [("open", open), ("denied", denied), ("admins", admins)] {
            let read = files.security(reference).unwrap();
            assert!(read.is_some(), "{name}'s descriptor must be readable");
        }
        // `remove_dir` can return while the folder still opens by its ID: once in 15 runs at `--test-threads 64`
        // on a laptop (2026-11-27), "gone" was listable. The likeliest holder is another process (Defender, the
        // search indexer) with the fresh folder open, which keeps the file record until it closes its handle; a
        // classic delete-pending open is refused and already reads as gone (`os::is_gone`). The rule under test
        // is that a folder that no longer exists can't be listed, so wait, bounded, until the volume has let go.
        let deadline = std::time::Instant::now() + crate::UNHURRIED;
        while files.security(gone).unwrap().is_some() {
            assert!(
                std::time::Instant::now() < deadline,
                "the removed folder still opens by its ID after {:?}",
                crate::UNHURRIED
            );
            std::thread::sleep(GONE_POLL);
        }
        let token = ClientToken::of_this_thread().unwrap();
        let mut tokens = vec![token];
        match tokens[0].linked() {
            Ok(linked) => {
                assert_ne!(linked.elevated(), tokens[0].elevated());
                tokens.push(linked);
            }
            Err(e) => eprintln!("this token isn't split by UAC ({e:#}); checking it alone"),
        }
        for token in &tokens {
            let elevated = token.elevated();
            assert!(token.may_list(&files, open).unwrap(), "elevated {elevated}");
            assert!(
                !token.may_list(&files, denied).unwrap(),
                "elevated {elevated}"
            );
            assert_eq!(token.may_list(&files, admins).unwrap(), elevated);
            assert!(
                !token.may_list(&files, gone).unwrap(),
                "elevated {elevated}"
            );
        }
        drop(scratch);
    }

    #[test]
    fn identity_is_stable_for_one_token_and_carries_its_groups() {
        let a = ClientToken::of_this_thread().unwrap().identity().unwrap();
        let b = ClientToken::of_this_thread().unwrap().identity().unwrap();
        assert_eq!(a, b);
        // The user SID, at least one group, the integrity label, and the logon session.
        assert!(a.len() > 64, "{}", a.len());
    }

    /// An elevated token has Administrators enabled, so its account is an administrator's.
    #[test]
    fn an_elevated_token_is_an_administrators() {
        let token = ClientToken::of_this_thread().unwrap();
        assert!(!token.elevated() || token.is_admin_account());
    }
}
