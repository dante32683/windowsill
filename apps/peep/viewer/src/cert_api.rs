//! The CryptoAPI calls the certificate viewer needs, in small wrappers so the viewer reads as plain code. Nothing
//! here touches a certificate store of the system: certificates come from the file's own bytes into memory, a
//! PKCS #7 or PKCS #12 file becomes an in-memory store that is closed when dropped, no key is kept
//! (`PKCS12_NO_PERSIST_KEY`), and no call can ask the user for anything.

use std::{
    ffi::{CStr, c_void},
    ptr, slice,
};
use windows::{
    Win32::{
        Foundation::FILETIME,
        Security::Cryptography::{
            CERT_CONTEXT, CERT_NAME_ISSUER_FLAG, CERT_NAME_RDN_TYPE, CERT_NAME_SIMPLE_DISPLAY_TYPE, CERT_NAME_STR_REVERSE_FLAG,
            CERT_QUERY_CONTENT_FLAG_PKCS7_SIGNED, CERT_QUERY_CONTENT_FLAG_PKCS7_SIGNED_EMBED, CERT_QUERY_CONTENT_TYPE_FLAGS,
            CERT_QUERY_FORMAT_FLAG_BINARY, CERT_QUERY_OBJECT_BLOB, CERT_SHA1_HASH_PROP_ID, CERT_SHA256_HASH_PROP_ID,
            CERT_X500_NAME_STR, CRYPT_INTEGER_BLOB, CRYPT_STRING_BASE64, CertCloseStore, CertCreateCertificateContext,
            CertDuplicateCertificateContext, CertEnumCertificatesInStore, CertFreeCertificateContext,
            CertGetCertificateContextProperty, CertGetNameStringW, CertGetPublicKeyLength, CryptMsgClose, CryptQueryObject,
            CryptStringToBinaryA, HCERTSTORE, PFXImportCertStore, PFXIsPFXBlob, PFXVerifyPassword, PKCS12_NO_PERSIST_KEY,
            X509_ASN_ENCODING,
        },
    },
    core::{PCWSTR, w},
};

/// The longest name read, in UTF-16 units (a distinguished name with every common field is a few hundred).
const MAX_NAME_UNITS: usize = 1024;
/// Longest serial number kept: RFC 5280 allows 20 bytes.
const MAX_SERIAL_BYTES: usize = 32;
const MAX_KEY_PARAMETER_BYTES: usize = 64;
const MAX_OID_BYTES: usize = 128;
/// A hash property is a SHA-1 (20 bytes) or SHA-256 (32 bytes); this holds either.
const HASH_BUFFER_BYTES: usize = 64;
const SHA1_BYTES: usize = 20;
const SHA256_BYTES: usize = 32;
/// 100-nanosecond ticks in a `FILETIME`.
const FILETIME_SHIFT: u32 = 32;

/// What the viewer shows about one certificate, copied out of the system's structures.
#[derive(Debug, Clone, Default)]
pub(crate) struct CertInfo {
    /// Full distinguished names, most specific first (`CN=…, O=…, C=…`).
    pub subject: String,
    pub issuer: String,
    /// The name Windows shows for the certificate (usually the common name).
    pub subject_name: String,
    pub issuer_name: String,
    /// `FILETIME` ticks (100 ns since 1601).
    pub not_before: u64,
    pub not_after: u64,
    /// Big-endian, as certificates are written.
    pub serial: Vec<u8>,
    pub key_oid: String,
    /// The key algorithm's parameters, DER-encoded (a curve's OID for an EC key).
    pub key_parameters: Vec<u8>,
    /// Zero when Windows can't say.
    pub key_bits: u32,
    pub signature_oid: String,
    pub sha1: Option<String>,
    pub sha256: Option<String>,
}

/// One certificate context, owned: freed on drop.
pub(crate) struct Cert(*const CERT_CONTEXT);

impl Cert {
    /// A certificate from its DER bytes (exactly one certificate, no trailing data), or None for anything else.
    pub fn from_der(der: &[u8]) -> Option<Cert> {
        // SAFETY: the slice is valid for the call; the context it returns is copied from it.
        let context = unsafe { CertCreateCertificateContext(X509_ASN_ENCODING, der) };
        (!context.is_null()).then_some(Cert(context))
    }

    pub fn info(&self) -> CertInfo {
        // SAFETY: the context is live while `self` is, and its `pCertInfo` points into it.
        let info = unsafe { &*(*self.0).pCertInfo };
        let name = |kind: u32, flags: u32, parameter: Option<*const c_void>| self.name(kind, flags, parameter);
        let full_name = CERT_X500_NAME_STR.0 | CERT_NAME_STR_REVERSE_FLAG;
        let full: Option<*const c_void> = Some(ptr::from_ref(&full_name).cast());
        let mut serial = blob_bytes(&info.SerialNumber, MAX_SERIAL_BYTES);
        // CryptoAPI keeps the serial number least significant byte first.
        serial.reverse();
        CertInfo {
            subject: name(CERT_NAME_RDN_TYPE, 0, full),
            issuer: name(CERT_NAME_RDN_TYPE, CERT_NAME_ISSUER_FLAG, full),
            subject_name: name(CERT_NAME_SIMPLE_DISPLAY_TYPE, 0, None),
            issuer_name: name(CERT_NAME_SIMPLE_DISPLAY_TYPE, CERT_NAME_ISSUER_FLAG, None),
            not_before: ticks(info.NotBefore),
            not_after: ticks(info.NotAfter),
            serial,
            key_oid: oid(info.SubjectPublicKeyInfo.Algorithm.pszObjId.0),
            key_parameters: blob_bytes(&info.SubjectPublicKeyInfo.Algorithm.Parameters, MAX_KEY_PARAMETER_BYTES),
            // SAFETY: the key info belongs to the live context.
            key_bits: unsafe { CertGetPublicKeyLength(X509_ASN_ENCODING, &info.SubjectPublicKeyInfo) },
            signature_oid: oid(info.SignatureAlgorithm.pszObjId.0),
            sha1: self.hash(CERT_SHA1_HASH_PROP_ID, SHA1_BYTES),
            sha256: self.hash(CERT_SHA256_HASH_PROP_ID, SHA256_BYTES),
        }
    }

    /// A name of the subject (or the issuer, with `CERT_NAME_ISSUER_FLAG`) in the form `kind` asks for.
    fn name(&self, kind: u32, flags: u32, parameter: Option<*const c_void>) -> String {
        // SAFETY: a live context; the first call, with no buffer, returns the length with its terminator.
        let wanted = unsafe { CertGetNameStringW(self.0, kind, flags, parameter, None) } as usize;
        let units = wanted.min(MAX_NAME_UNITS);
        if units <= 1 {
            return String::new();
        }
        let mut buffer = vec![0u16; units];
        // SAFETY: as above, with a buffer of the length asked for; a name too long for it is cut and terminated.
        let written = unsafe { CertGetNameStringW(self.0, kind, flags, parameter, Some(&mut buffer)) } as usize;
        String::from_utf16_lossy(&buffer[..written.saturating_sub(1).min(units - 1)])
    }

    /// A SHA-1 or SHA-256 thumbprint as uppercase hex, or None when this Windows doesn't compute it.
    fn hash(&self, property: u32, expected: usize) -> Option<String> {
        let mut buffer = [0u8; HASH_BUFFER_BYTES];
        let mut size = buffer.len() as u32;
        // SAFETY: a live context and a buffer of the size given.
        unsafe { CertGetCertificateContextProperty(self.0, property, Some(buffer.as_mut_ptr().cast()), &mut size) }.ok()?;
        (size as usize == expected).then(|| hex(&buffer[..expected]))
    }
}

impl Drop for Cert {
    fn drop(&mut self) {
        // SAFETY: freeing a context this wrapper owns one reference to.
        let _ = unsafe { CertFreeCertificateContext(Some(self.0)) };
    }
}

/// An in-memory certificate store made from a file's bytes, closed on drop.
pub(crate) struct Store(HCERTSTORE);

impl Store {
    /// The certificates of a PKCS #7 message (`.p7b`, `.p7s`) given as DER; None when it isn't one.
    pub fn from_pkcs7(der: &[u8]) -> Option<Store> {
        let blob = blob_of(der)?;
        let mut store = HCERTSTORE(ptr::null_mut());
        let mut message: *mut c_void = ptr::null_mut();
        let content =
            CERT_QUERY_CONTENT_TYPE_FLAGS(CERT_QUERY_CONTENT_FLAG_PKCS7_SIGNED.0 | CERT_QUERY_CONTENT_FLAG_PKCS7_SIGNED_EMBED.0);
        // SAFETY: the blob outlives the call; the store and message out pointers are valid. A file object isn't
        // used, so the file system isn't touched, and the store is private to this call.
        let queried = unsafe {
            CryptQueryObject(
                CERT_QUERY_OBJECT_BLOB,
                ptr::from_ref(&blob).cast(),
                content,
                CERT_QUERY_FORMAT_FLAG_BINARY,
                0,
                None,
                None,
                None,
                Some(&mut store),
                Some(&mut message),
                None,
            )
        };
        if !message.is_null() {
            // SAFETY: the handle came from `CryptQueryObject`, which hands its caller the message to close.
            unsafe { drop(CryptMsgClose(Some(message))) };
        }
        (queried.is_ok() && !store.is_invalid()).then_some(Store(store))
    }

    /// Whether these bytes are a PKCS #12 (`.pfx`, `.p12`) file.
    pub fn is_pfx(bytes: &[u8]) -> bool {
        // SAFETY: the blob outlives the call.
        blob_of(bytes).is_some_and(|blob| unsafe { PFXIsPFXBlob(&blob) }.as_bool())
    }

    /// The certificates of a PKCS #12 file that has no password (none, or an empty one). None when it has a
    /// password, or can't be opened with the empty ones. Keys are not kept anywhere.
    pub fn from_pfx_without_password(bytes: &[u8]) -> Option<Store> {
        let blob = blob_of(bytes)?;
        // A file made with no password and one made with an empty password are different to Windows.
        [PCWSTR::null(), w!("")].into_iter().find_map(|password| {
            // SAFETY: the blob outlives the calls; the passwords are null or a NUL-terminated empty string.
            let verified = unsafe { PFXVerifyPassword(&blob, password, 0) }.as_bool();
            if !verified {
                return None;
            }
            // SAFETY: as above.
            unsafe { PFXImportCertStore(&blob, password, PKCS12_NO_PERSIST_KEY) }.ok().map(Store)
        })
    }

    /// Up to `max` certificates, and whether there are more.
    pub fn certs(&self, max: usize) -> (Vec<Cert>, bool) {
        let mut found = Vec::new();
        let mut previous: *const CERT_CONTEXT = ptr::null();
        loop {
            // SAFETY: a live store; the previous context is passed back so the call frees it.
            let current = unsafe { CertEnumCertificatesInStore(self.0, (!previous.is_null()).then_some(previous)) };
            if current.is_null() {
                return (found, false);
            }
            if found.len() == max {
                // SAFETY: the enumeration handed over this context; nothing else will free it.
                let _ = unsafe { CertFreeCertificateContext(Some(current)) };
                return (found, true);
            }
            // SAFETY: duplicating a live context; the copy is freed by `Cert::drop`.
            found.push(Cert(unsafe { CertDuplicateCertificateContext(Some(current)) }));
            previous = current;
        }
    }
}

impl Drop for Store {
    fn drop(&mut self) {
        // SAFETY: closing a store this wrapper owns. Contexts duplicated out of it stay valid.
        unsafe { drop(CertCloseStore(Some(self.0), 0)) };
    }
}

/// The bytes of a base64 body (no header lines), or None for text that isn't base64.
pub(crate) fn base64_decode(text: &[u8]) -> Option<Vec<u8>> {
    let mut size = 0u32;
    // SAFETY: the first call only asks for the size; the text is valid for both calls.
    unsafe { CryptStringToBinaryA(text, CRYPT_STRING_BASE64, None, &mut size, None, None) }.ok()?;
    let mut out = vec![0u8; size as usize];
    // SAFETY: a buffer of the size asked for.
    unsafe { CryptStringToBinaryA(text, CRYPT_STRING_BASE64, Some(out.as_mut_ptr()), &mut size, None, None) }.ok()?;
    out.truncate(size as usize);
    Some(out)
}

fn blob_of(bytes: &[u8]) -> Option<CRYPT_INTEGER_BLOB> {
    // The API takes a mutable pointer for what it only reads.
    Some(CRYPT_INTEGER_BLOB { cbData: u32::try_from(bytes.len()).ok()?, pbData: bytes.as_ptr().cast_mut() })
}

/// At most `max` bytes of a blob a certificate holds.
fn blob_bytes(blob: &CRYPT_INTEGER_BLOB, max: usize) -> Vec<u8> {
    if blob.pbData.is_null() {
        return Vec::new();
    }
    // SAFETY: the blob belongs to a live certificate context and says how long it is.
    unsafe { slice::from_raw_parts(blob.pbData, (blob.cbData as usize).min(max)) }.to_vec()
}

/// An object identifier string such as `1.2.840.113549.1.1.1`.
fn oid(text: *mut u8) -> String {
    if text.is_null() {
        return String::new();
    }
    // SAFETY: CryptoAPI object identifiers are NUL-terminated strings that live in the context.
    let text = unsafe { CStr::from_ptr(text.cast()) }.to_string_lossy();
    text.chars().take(MAX_OID_BYTES).collect()
}

fn ticks(time: FILETIME) -> u64 {
    (u64::from(time.dwHighDateTime) << FILETIME_SHIFT) | u64::from(time.dwLowDateTime)
}

pub(crate) fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02X}")).collect()
}
