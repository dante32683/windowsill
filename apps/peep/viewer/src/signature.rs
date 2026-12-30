//! A program's Authenticode signature, checked with `WinVerifyTrust`: no user interface, no revocation check, and no
//! network (`WTD_CACHE_ONLY_URL_RETRIEVAL`), so it answers from the machine alone. A file with no signature of its own
//! is looked up in the system's signed catalogs, since most of Windows itself is signed that way.
//!
//! The check can take a few hundred milliseconds the first time, and a catalog lookup reads the whole file, so it
//! runs on one worker thread, started by [`request`], and the details card shows "Checking…" until it answers.
//!
//! The worker is shared and works on the latest request only (`latest.rs`): arrowing through a folder of programs
//! leaves at most one check waiting, and a check whose card is gone stops before its slow steps. The file is held
//! open with full sharing (the handle goes to `WinVerifyTrust`), so a build that rewrites the file while it is
//! previewed isn't blocked.

use crate::{
    details::CHECK_FAILED,
    latest::{self, Latest},
};
use std::{
    ffi::c_void,
    fs::{File, OpenOptions},
    io::{self, Seek, SeekFrom},
    os::windows::{fs::OpenOptionsExt, io::AsRawHandle},
    path::{Path, PathBuf},
    sync::Mutex,
};
use windows::{
    Win32::{
        Foundation::{
            HANDLE, HWND, INVALID_HANDLE_VALUE, TRUST_E_NOSIGNATURE, TRUST_E_PROVIDER_UNKNOWN, TRUST_E_SUBJECT_FORM_UNKNOWN,
        },
        Security::{
            Cryptography::{
                CERT_NAME_SIMPLE_DISPLAY_TYPE,
                Catalog::{
                    CATALOG_INFO, CryptCATAdminAcquireContext2, CryptCATAdminCalcHashFromFileHandle2,
                    CryptCATAdminEnumCatalogFromHash, CryptCATAdminReleaseCatalogContext, CryptCATAdminReleaseContext,
                    CryptCATCatalogInfoFromContext,
                },
                CertGetNameStringW,
            },
            WinTrust::{
                WINTRUST_ACTION_GENERIC_VERIFY_V2, WINTRUST_CATALOG_INFO, WINTRUST_DATA, WINTRUST_DATA_0, WINTRUST_FILE_INFO,
                WTD_CACHE_ONLY_URL_RETRIEVAL, WTD_CHOICE_CATALOG, WTD_CHOICE_FILE, WTD_REVOCATION_CHECK_NONE, WTD_REVOKE_NONE,
                WTD_STATEACTION_CLOSE, WTD_STATEACTION_VERIFY, WTD_UI_NONE, WTHelperGetProvCertFromChain,
                WTHelperGetProvSignerFromChain, WTHelperProvDataFromStateData, WinVerifyTrust,
            },
        },
        Storage::FileSystem::{FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE},
    },
    core::{HSTRING, PCWSTR, w},
};

/// Hash algorithms a catalog may list a file under: SHA-256 for current files, SHA-1 for older ones.
const CATALOG_HASHES: [PCWSTR; 2] = [w!("SHA256"), w!("SHA1")];
/// Longest subject we read, in UTF-16 units (an X.500 simple name is far shorter).
const MAX_SUBJECT_UNITS: usize = 256;
/// What `WinVerifyTrust` returns for a file that passes. The other values are `HRESULT`s.
const TRUST_OK: i32 = 0;
/// Every kind of sharing, so the check never blocks another program from writing, renaming, or deleting the file.
const SHARE_ALL: u32 = FILE_SHARE_READ.0 | FILE_SHARE_WRITE.0 | FILE_SHARE_DELETE.0;
/// Catalog-signed files are Windows' own, and none is large. Above this size the catalog lookup is skipped: it hashes
/// the whole file (twice when no catalog lists it), and for a big installer the answer could only be "Not signed".
const CATALOG_MAX_BYTES: u64 = 128 * 1024 * 1024;

/// The answer for a file with no signature at all.
const NOT_SIGNED: &str = "Not signed";
const NOT_VALID: &str = "Signature not valid";

/// What the trust check said about a file: its status and the signing certificate's subject, if it got that far.
struct Verdict {
    status: i32,
    signer: Option<String>,
}

/// The line the details card shows for a verdict.
fn describe(verdict: &Verdict) -> String {
    match (verdict.status, verdict.signer.as_deref()) {
        (TRUST_OK, Some(signer)) => format!("Signed by {signer}"),
        (TRUST_OK, None) => "Signed".to_owned(),
        (status, _) if is_unsigned(status) => NOT_SIGNED.to_owned(),
        (_, Some(signer)) => format!("{NOT_VALID} \u{00B7} {signer}"),
        (_, None) => NOT_VALID.to_owned(),
    }
}

/// Statuses that mean the file carries no signature the check could read, rather than a bad one.
fn is_unsigned(status: i32) -> bool {
    [TRUST_E_NOSIGNATURE, TRUST_E_PROVIDER_UNKNOWN, TRUST_E_SUBJECT_FORM_UNKNOWN].iter().any(|code| code.0 == status)
}

/// What a card holds while it wants a program's signature line; dropping it tells the worker nobody waits.
pub(crate) type Ticket = latest::Ticket<String>;

static QUEUE: Mutex<Latest<PathBuf, String>> = Mutex::new(Latest::new());

/// Asks the worker for `path`'s signature line, starting the worker if it is idle. A request that is replaced, or
/// whose check panics, closes its channel, and the card says "Couldn't check".
pub(crate) fn request(path: &Path) -> Ticket {
    latest::request(&QUEUE, "peep-signature", path.to_owned(), |path, interest| check(path, &|| interest.wanted()))
}

/// Opens `path` for reading and shares it fully (std's default share mode is the same, but the check depends on it,
/// so it is said here and tested).
fn open_shared(path: &Path) -> io::Result<File> {
    OpenOptions::new().read(true).share_mode(SHARE_ALL).open(path)
}

/// Whether the catalog lookup is worth its reads: somebody still wants the answer and the file is small enough to
/// be one of Windows' own.
fn catalog_step_wanted(size: Option<u64>, wanted: &dyn Fn() -> bool) -> bool {
    size.is_some_and(|size| size <= CATALOG_MAX_BYTES) && wanted()
}

/// Checks `path` and says what it found. Blocking: it runs on the worker. `wanted` says whether anybody still waits
/// for the answer; the slow catalog step is skipped once it turns false.
fn check(path: &Path, wanted: &dyn Fn() -> bool) -> String {
    let Ok(file) = open_shared(path) else { return CHECK_FAILED.to_owned() };
    let mut verdict = verify_file(path, &file);
    if is_unsigned(verdict.status)
        && catalog_step_wanted(file.metadata().ok().map(|meta| meta.len()), wanted)
        && let Some(by_catalog) = verify_by_catalog(path, &file, wanted)
    {
        verdict = by_catalog;
    }
    describe(&verdict)
}

/// What a trust check is asked about.
enum Subject<'a> {
    File(&'a mut WINTRUST_FILE_INFO),
    Catalog(&'a mut WINTRUST_CATALOG_INFO),
}

/// Runs `WinVerifyTrust` on `subject`, reads the signer, and releases the provider's state.
fn verify(subject: Subject) -> Verdict {
    let mut data = WINTRUST_DATA {
        cbStruct: size_of::<WINTRUST_DATA>() as u32,
        dwUIChoice: WTD_UI_NONE,
        fdwRevocationChecks: WTD_REVOKE_NONE,
        dwStateAction: WTD_STATEACTION_VERIFY,
        dwProvFlags: WTD_REVOCATION_CHECK_NONE | WTD_CACHE_ONLY_URL_RETRIEVAL,
        ..Default::default()
    };
    match subject {
        Subject::File(info) => {
            data.dwUnionChoice = WTD_CHOICE_FILE;
            data.Anonymous = WINTRUST_DATA_0 { pFile: info };
        }
        Subject::Catalog(info) => {
            data.dwUnionChoice = WTD_CHOICE_CATALOG;
            data.Anonymous = WINTRUST_DATA_0 { pCatalog: info };
        }
    }
    let mut action = WINTRUST_ACTION_GENERIC_VERIFY_V2;
    // SAFETY: `data` and what its union points to outlive both calls; the state handle in `data` is only read between
    // them and released by the close call. INVALID_HANDLE_VALUE asks for no user interface.
    unsafe {
        let status = WinVerifyTrust(HWND(INVALID_HANDLE_VALUE.0), &mut action, (&raw mut data).cast::<c_void>());
        let signer = signer_subject(&data);
        data.dwStateAction = WTD_STATEACTION_CLOSE;
        WinVerifyTrust(HWND(INVALID_HANDLE_VALUE.0), &mut action, (&raw mut data).cast::<c_void>());
        Verdict { status, signer }
    }
}

/// The first signer's certificate subject (its simple display name), from a verified `data`.
///
/// # Safety
/// `data.hWVTStateData` must be the state of a `WinVerifyTrust` verify call that has not been closed.
unsafe fn signer_subject(data: &WINTRUST_DATA) -> Option<String> {
    // SAFETY: the helpers return null for missing data and pointers into the provider's state otherwise.
    unsafe {
        let provider = WTHelperProvDataFromStateData(data.hWVTStateData);
        if provider.is_null() {
            return None;
        }
        let signer = WTHelperGetProvSignerFromChain(provider, 0, false, 0);
        if signer.is_null() {
            return None;
        }
        let cert = WTHelperGetProvCertFromChain(signer, 0);
        if cert.is_null() || (*cert).pCert.is_null() {
            return None;
        }
        let mut name = [0u16; MAX_SUBJECT_UNITS];
        let written = CertGetNameStringW((*cert).pCert, CERT_NAME_SIMPLE_DISPLAY_TYPE, 0, None, Some(&mut name)) as usize;
        // The count includes the terminating NUL; one means an empty name.
        let name = String::from_utf16_lossy(&name[..written.saturating_sub(1).min(MAX_SUBJECT_UNITS)]);
        (!name.is_empty()).then_some(name)
    }
}

/// Verifies the file's own signature, reading it through the already open `file`. The path is only its name.
fn verify_file(path: &Path, file: &File) -> Verdict {
    let wide = HSTRING::from(path.as_os_str());
    let mut info = WINTRUST_FILE_INFO {
        cbStruct: size_of::<WINTRUST_FILE_INFO>() as u32,
        pcwszFilePath: PCWSTR(wide.as_ptr()),
        hFile: HANDLE(file.as_raw_handle()),
        ..Default::default()
    };
    verify(Subject::File(&mut info))
}

/// Moves `file` back to its start: what reads it through a shared handle leaves the position wherever it stopped.
fn rewind(mut file: &File) -> Option<()> {
    file.seek(SeekFrom::Start(0)).ok().map(|_| ())
}

/// A catalog admin context, released on drop.
struct CatalogAdmin(isize);

impl CatalogAdmin {
    fn new(hash_algorithm: PCWSTR) -> Option<CatalogAdmin> {
        let mut admin = 0isize;
        // SAFETY: `admin` is valid storage for the handle, and the algorithm name is a static wide string.
        unsafe { CryptCATAdminAcquireContext2(&mut admin, None, hash_algorithm, None, None).ok()? };
        Some(CatalogAdmin(admin))
    }

    /// The file's hash under this context's algorithm.
    fn hash(&self, file: &File) -> Option<Vec<u8>> {
        rewind(file)?;
        let handle = HANDLE(file.as_raw_handle());
        let mut length = 0u32;
        // SAFETY: the first call only asks for the hash length; the second fills a buffer of exactly that length.
        unsafe {
            CryptCATAdminCalcHashFromFileHandle2(self.0, handle, &mut length, None, None).ok()?;
            let mut hash = vec![0u8; length as usize];
            CryptCATAdminCalcHashFromFileHandle2(self.0, handle, &mut length, Some(hash.as_mut_ptr()), None).ok()?;
            hash.truncate(length as usize);
            Some(hash)
        }
    }
}

impl Drop for CatalogAdmin {
    fn drop(&mut self) {
        // SAFETY: the handle came from a successful acquire and is released once.
        unsafe {
            let _ = CryptCATAdminReleaseContext(self.0, 0);
        }
    }
}

/// Checks `file` (at `path`) against the system's signed catalogs. None when no catalog lists it, or nobody is
/// waiting any more.
fn verify_by_catalog(path: &Path, file: &File, wanted: &dyn Fn() -> bool) -> Option<Verdict> {
    let wide = HSTRING::from(path.as_os_str());
    for algorithm in CATALOG_HASHES {
        if !wanted() {
            return None;
        }
        let Some(admin) = CatalogAdmin::new(algorithm) else { continue };
        let Some(mut hash) = admin.hash(file) else { continue };
        // SAFETY: the catalog context is released before the admin context; the catalog file name and member tag
        // outlive the trust call.
        unsafe {
            let catalog = CryptCATAdminEnumCatalogFromHash(admin.0, &hash, None, None);
            if catalog == 0 {
                continue;
            }
            let mut catalog_info = CATALOG_INFO { cbStruct: size_of::<CATALOG_INFO>() as u32, ..Default::default() };
            let verdict = CryptCATCatalogInfoFromContext(catalog, &mut catalog_info, 0).ok().map(|()| {
                let tag = HSTRING::from(member_tag(&hash));
                // The trust check may read the member through the handle; the hash left it at the end.
                let _ = rewind(file);
                let mut info = WINTRUST_CATALOG_INFO {
                    cbStruct: size_of::<WINTRUST_CATALOG_INFO>() as u32,
                    pcwszCatalogFilePath: PCWSTR(catalog_info.wszCatalogFile.as_ptr()),
                    pcwszMemberTag: PCWSTR(tag.as_ptr()),
                    pcwszMemberFilePath: PCWSTR(wide.as_ptr()),
                    hMemberFile: HANDLE(file.as_raw_handle()),
                    pbCalculatedFileHash: hash.as_mut_ptr(),
                    cbCalculatedFileHash: hash.len() as u32,
                    hCatAdmin: admin.0,
                    ..Default::default()
                };
                verify(Subject::Catalog(&mut info))
            });
            let _ = CryptCATAdminReleaseCatalogContext(admin.0, catalog, 0);
            if verdict.is_some() {
                return verdict;
            }
        }
    }
    None
}

/// The catalog's member tag for a file: its hash in uppercase hex.
fn member_tag(hash: &[u8]) -> String {
    hash.iter().map(|byte| format!("{byte:02X}")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_verdict_reads_as_signed_unsigned_or_not_valid() {
        let said = |status: i32, signer: Option<&str>| describe(&Verdict { status, signer: signer.map(str::to_owned) });
        assert_eq!(said(TRUST_OK, Some("Microsoft Corporation")), "Signed by Microsoft Corporation");
        assert_eq!(said(TRUST_OK, None), "Signed");
        assert_eq!(said(TRUST_E_NOSIGNATURE.0, None), "Not signed");
        assert_eq!(said(TRUST_E_PROVIDER_UNKNOWN.0, None), "Not signed");
        assert_eq!(said(TRUST_E_SUBJECT_FORM_UNKNOWN.0, None), "Not signed");
        // A bad digest or an untrusted root is a signature that is there but doesn't hold.
        assert_eq!(said(0x8009_6010_u32 as i32, None), "Signature not valid");
        assert_eq!(said(0x800B_0109_u32 as i32, Some("Contoso")), "Signature not valid \u{00B7} Contoso");
    }

    #[test]
    fn member_tags_are_uppercase_hex() {
        assert_eq!(member_tag(&[0x0A, 0xFF, 0x00]), "0AFF00");
        assert_eq!(member_tag(&[]), "");
    }

    #[test]
    fn a_text_file_is_not_signed_and_a_missing_file_is_not_valid_or_unsigned() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("plain.exe");
        std::fs::write(&path, b"MZ not a program").unwrap();
        assert_eq!(check(&path, &|| true), NOT_SIGNED);
        // A path that isn't there can't be checked.
        assert_eq!(check(&dir.path().join("missing.exe"), &|| true), CHECK_FAILED);
        std::fs::remove_file(path).unwrap();
    }

    /// A file of Windows' own that is signed through a catalog only: the trust check on the file by itself says it
    /// has no signature. (Some, like kernel32.dll, pass the file check on some builds, so they can't be named.)
    fn catalog_signed_system_dll() -> PathBuf {
        let system = std::env::var_os("SystemRoot").map(PathBuf::from).unwrap_or_default();
        std::fs::read_dir(system.join("System32"))
            .unwrap()
            .flatten()
            .map(|entry| entry.path())
            .filter(|path| path.extension().is_some_and(|ext| ext.eq_ignore_ascii_case("dll")))
            .find(|path| open_shared(path).is_ok_and(|file| is_unsigned(verify_file(path, &file).status)))
            .expect("System32 holds catalog-signed DLLs")
    }

    #[test]
    fn a_system_dll_is_signed_by_microsoft() {
        let signed = check(&catalog_signed_system_dll(), &|| true);
        assert!(signed.starts_with("Signed by Microsoft"), "{signed}");
    }

    #[test]
    fn the_catalog_step_is_skipped_once_nobody_waits() {
        // The same file, but its card is gone: only the file's own (absent) signature was looked at.
        assert_eq!(check(&catalog_signed_system_dll(), &|| false), NOT_SIGNED);
    }

    #[test]
    fn the_catalog_step_needs_a_wanted_small_file() {
        let wanted = || true;
        assert!(catalog_step_wanted(Some(0), &wanted));
        assert!(catalog_step_wanted(Some(CATALOG_MAX_BYTES), &wanted));
        assert!(!catalog_step_wanted(Some(CATALOG_MAX_BYTES + 1), &wanted));
        assert!(!catalog_step_wanted(None, &wanted));
        assert!(!catalog_step_wanted(Some(1), &|| false));
    }

    /// The point of opening the file here: while a check holds it, another program can still write, rename, and
    /// delete it (a linker rewriting the program that is being previewed).
    #[test]
    fn the_file_stays_writable_renamable_and_deletable_while_open_for_checking() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("busy.exe");
        std::fs::write(&path, b"MZ one").unwrap();
        let held = open_shared(&path).unwrap();
        std::fs::write(&path, b"MZ two").unwrap();
        let renamed = dir.path().join("renamed.exe");
        std::fs::rename(&path, &renamed).unwrap();
        std::fs::remove_file(&renamed).unwrap();
        drop(held);
    }

    #[test]
    fn the_worker_answers_and_keeps_answering_after_a_ticket_is_dropped() {
        // Dropped at once: whether it ran or was skipped, the next request is still served.
        drop(request(&catalog_signed_system_dll()));
        // Other tests share the worker, and a newer request replaces one still waiting, so ask again if replaced.
        let line = (0..5)
            .find_map(|_| request(&catalog_signed_system_dll()).answer.recv_timeout(crate::style::UNHURRIED).ok())
            .expect("an answer");
        assert!(line.starts_with("Signed by Microsoft"), "{line}");
    }
}
