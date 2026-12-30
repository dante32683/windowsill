//! A lowered copy of this process's token for a child that parses hostile input (Peep's PDF outline reader,
//! `peep-viewer`'s `pdf_outline`): Low integrity, every privilege but SeChangeNotifyPrivilege gone, Administrators
//! deny-only, and UIAccess off. `Job::spawn` starts a child on it (`job::Start::token`).
//!
//! What it stops: a Low-integrity process can't write to the user's files, registry, or Medium and High processes
//! (mandatory integrity's NO_WRITE_UP), can't send input or messages to their windows (UIPI), and with UIAccess off
//! can't drive other windows or take the foreground the way the uiAccess resident can. What it doesn't stop: Low
//! integrity still reads up (Mandatory Integrity Control, Microsoft Learn), so the child can read what the user can,
//! and it can use the network. A child that only needs one file should get it as an open handle (`job::Start::stdin`),
//! which keeps the access the parent opened it with, whatever the child's token.
//!
//! The steps follow Microsoft's "Designing Applications to Run at a Low Integrity Level" with `CreateRestrictedToken`
//! in place of `DuplicateTokenEx`: CreateProcessAsUser needs no SeAssignPrimaryTokenPrivilege for a restricted version
//! of the caller's own token (Restricted Tokens, Microsoft Learn), so an unelevated resident can start it. Clearing
//! UIAccess needs no SeTcbPrivilege (setting it does); `CreateRestrictedToken` keeps the flag, so it is cleared
//! explicitly. Both were measured on the installed `peep-uia.exe`'s token on 2026-11-24 (outline-sandbox job).

use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use windows::Win32::Foundation::HANDLE;
use windows::Win32::Security::{
    CreateRestrictedToken, CreateWellKnownSid, DISABLE_MAX_PRIVILEGE, GetSidSubAuthority,
    GetSidSubAuthorityCount, GetTokenInformation, PSID, SID_AND_ATTRIBUTES, SetTokenInformation,
    TOKEN_ACCESS_MASK, TOKEN_ADJUST_DEFAULT, TOKEN_ASSIGN_PRIMARY, TOKEN_DUPLICATE,
    TOKEN_MANDATORY_LABEL, TOKEN_QUERY, TokenIntegrityLevel, TokenPrivileges, TokenUIAccess,
    WELL_KNOWN_SID_TYPE, WinBuiltinAdministratorsSid, WinLowLabelSid,
};
use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

/// The integrity level's RID for Low (`SECURITY_MANDATORY_LOW_RID`, winnt.h).
pub const LOW_INTEGRITY: u32 = 0x1000;

/// The attribute that marks a SID as the token's integrity label (`SE_GROUP_INTEGRITY`, winnt.h).
const SE_GROUP_INTEGRITY: u32 = 0x20;

/// The largest SID, in bytes (`SECURITY_MAX_SID_SIZE`, winnt.h).
const MAX_SID_BYTES: usize = 68;

/// The exit code of a child whose DLLs failed to start (ntstatus.h): what a child on a `Token` gives when it can't
/// open its window station or desktop at Low integrity (`interactive_window_station`).
pub const STATUS_DLL_INIT_FAILED: u32 = 0xC000_0142;

/// Whether this process's window station is interactive (`WSF_VISIBLE`: `WinSta0`, the signed-in desktop's). A child on
/// a `Token` that loads user32 must open its window station and desktop at Low integrity, and in a non-interactive one
/// (an SSH session's `Service-0x0-…$`) it dies before `main` with `STATUS_DLL_INIT_FAILED` (measured over SSH on
/// a desktop PC, 2026-11-24). For tests that expect that failure; never a reason to start a child on a stronger token,
/// since the flag describes display surfaces and doesn't prove the child can start (outline-sandbox review).
pub fn interactive_window_station() -> bool {
    use windows::Win32::System::StationsAndDesktops::{
        GetProcessWindowStation, GetUserObjectInformationW, UOI_FLAGS, USEROBJECTFLAGS,
    };
    use windows::Win32::UI::WindowsAndMessaging::WSF_VISIBLE;
    let mut flags = USEROBJECTFLAGS::default();
    // SAFETY: the window station handle needs no closing (GetProcessWindowStation docs); the flags go to a local
    // passed with its own size.
    let read = unsafe {
        GetProcessWindowStation().is_ok_and(|station| {
            GetUserObjectInformationW(
                HANDLE(station.0),
                UOI_FLAGS,
                Some((&raw mut flags).cast()),
                size_of::<USEROBJECTFLAGS>() as u32,
                None,
            )
            .is_ok()
        })
    };
    read && flags.dwFlags & WSF_VISIBLE as u32 != 0
}

/// A lowered primary token for a child (module docs). Dropping it closes the handle; children already started on it
/// keep their own copy.
pub struct Token(OwnedHandle);

/// A well-known SID in its own buffer, kept in `u32`s for a SID's alignment.
struct Sid([u32; MAX_SID_BYTES / 4]);

impl Sid {
    fn well_known(kind: WELL_KNOWN_SID_TYPE) -> std::io::Result<Sid> {
        let mut sid = Sid([0; MAX_SID_BYTES / 4]);
        let mut bytes = MAX_SID_BYTES as u32;
        // SAFETY: the buffer holds `bytes` bytes, the most any SID takes.
        unsafe { CreateWellKnownSid(kind, None, Some(sid.psid()), &mut bytes) }
            .map_err(std::io::Error::other)?;
        Ok(sid)
    }

    fn psid(&mut self) -> PSID {
        PSID(self.0.as_mut_ptr().cast())
    }
}

impl Token {
    /// The lowered copy of this process's token.
    pub fn new() -> std::io::Result<Token> {
        let other = std::io::Error::other;
        /// What the copy and the changes on it need; `TOKEN_ASSIGN_PRIMARY` lets CreateProcessAsUser use the copy.
        const ACCESS: TOKEN_ACCESS_MASK = TOKEN_ACCESS_MASK(
            TOKEN_DUPLICATE.0 | TOKEN_QUERY.0 | TOKEN_ASSIGN_PRIMARY.0 | TOKEN_ADJUST_DEFAULT.0,
        );
        let mut own = HANDLE::default();
        // SAFETY: the pseudo-handle needs no closing; the token handle is owned at once.
        let own = unsafe {
            OpenProcessToken(GetCurrentProcess(), ACCESS, &mut own).map_err(other)?;
            OwnedHandle::from_raw_handle(own.0)
        };
        let mut admins = Sid::well_known(WinBuiltinAdministratorsSid)?;
        // A token without the group ignores it.
        let disable = [SID_AND_ATTRIBUTES {
            Sid: admins.psid(),
            Attributes: 0,
        }];
        let mut lowered = HANDLE::default();
        // SAFETY: the source token is live and `disable` outlives the call; the new handle is owned at once.
        let token = unsafe {
            CreateRestrictedToken(
                HANDLE(own.as_raw_handle()),
                DISABLE_MAX_PRIVILEGE,
                Some(&disable),
                None,
                None,
                &mut lowered,
            )
            .map_err(other)?;
            Token(OwnedHandle::from_raw_handle(lowered.0))
        };
        let mut low = Sid::well_known(WinLowLabelSid)?;
        let label = TOKEN_MANDATORY_LABEL {
            Label: SID_AND_ATTRIBUTES {
                Sid: low.psid(),
                Attributes: SE_GROUP_INTEGRITY,
            },
        };
        let no_ui_access: u32 = 0;
        // SAFETY: the token is live; each value is a local passed with its own size (the label's SID outlives it).
        unsafe {
            SetTokenInformation(
                token.handle(),
                TokenIntegrityLevel,
                (&raw const label).cast(),
                size_of::<TOKEN_MANDATORY_LABEL>() as u32,
            )
            .map_err(other)?;
            SetTokenInformation(
                token.handle(),
                TokenUIAccess,
                (&raw const no_ui_access).cast(),
                size_of::<u32>() as u32,
            )
            .map_err(other)?;
        }
        Ok(token)
    }

    pub(crate) fn handle(&self) -> HANDLE {
        HANDLE(self.0.as_raw_handle())
    }

    /// The token's integrity level as its RID (`LOW_INTEGRITY` once `new` succeeded).
    pub fn integrity(&self) -> std::io::Result<u32> {
        let buffer = self.query(TokenIntegrityLevel)?;
        // SAFETY: the buffer holds a TOKEN_MANDATORY_LABEL whose SID points inside it; the SID is valid, so its last
        // sub-authority is the RID.
        unsafe {
            let label = &*buffer.as_ptr().cast::<TOKEN_MANDATORY_LABEL>();
            let count = *GetSidSubAuthorityCount(label.Label.Sid);
            Ok(*GetSidSubAuthority(label.Label.Sid, u32::from(count) - 1))
        }
    }

    /// Whether the token has UIAccess (false once `new` succeeded).
    pub fn ui_access(&self) -> std::io::Result<bool> {
        Ok(self.query(TokenUIAccess)?[0] != 0)
    }

    /// How many privileges the token holds, enabled or not (1 once `new` succeeded: SeChangeNotifyPrivilege).
    pub fn privilege_count(&self) -> std::io::Result<u32> {
        // TOKEN_PRIVILEGES starts with its count.
        Ok(self.query(TokenPrivileges)?[0])
    }

    /// One `GetTokenInformation` class, in `u32`s for the structures' alignment.
    fn query(
        &self,
        class: windows::Win32::Security::TOKEN_INFORMATION_CLASS,
    ) -> std::io::Result<Vec<u32>> {
        let mut bytes = 0u32;
        // SAFETY: a null buffer asks only for the size, which the call fails while reporting (Win32 contract).
        let _ = unsafe { GetTokenInformation(self.handle(), class, None, 0, &mut bytes) };
        let mut buffer = vec![0u32; (bytes as usize).div_ceil(4).max(1)];
        // SAFETY: the buffer holds at least `bytes` bytes.
        unsafe {
            GetTokenInformation(
                self.handle(),
                class,
                Some(buffer.as_mut_ptr().cast()),
                bytes,
                &mut bytes,
            )
        }
        .map_err(std::io::Error::other)?;
        Ok(buffer)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_token_is_low_without_ui_access_or_privileges() {
        let token = Token::new().unwrap();
        assert_eq!(token.integrity().unwrap(), LOW_INTEGRITY);
        assert!(!token.ui_access().unwrap());
        assert!(token.privilege_count().unwrap() <= 1);
    }
}
