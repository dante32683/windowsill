//! Certificate files: `.cer`, `.crt`, `.der`, and `.pem` (one certificate or a bundle), `.p7b` and `.p7s` (a list
//! in PKCS #7), and `.pfx` and `.p12` (PKCS #12, readable only when it has no password). A certificate shows its
//! subject, issuer, validity (with "Expired" or "Not yet valid" said outright), serial number, key, signature
//! algorithm, and thumbprints; a file with several lists each one as a row under the first one's facts.
//!
//! The format is found from the bytes, not the extension, since all of them are used for all of it. Nothing is
//! imported into a certificate store and nothing can prompt (`cert_api.rs`). The input is hostile: the file is
//! read to 4 MB, at most 500 certificates are described, and the whole parse runs on a worker (`bounded.rs`). A file
//! that holds no certificate opens as text, or as hex when it isn't text.

use crate::{
    Gfx, Kind, bounded,
    cert_api::{Cert, CertInfo, Store, base64_decode, hex},
    details::{Details, Fact, Report, Row, Section, cut_note},
    facts, gfx, pe,
};
use std::{fs::File, io::Read, path::Path, time::Duration};
use windows::{Win32::System::SystemInformation::GetSystemTimeAsFileTime, core::Result};

pub(crate) const MAX_FILE_BYTES: u64 = 4 * 1024 * 1024;
const MAX_CERTS: usize = 500;
/// BEGIN lines examined, including unfinished blocks: a bundle of the world's roots is about 150.
const MAX_PEM_BLOCKS: usize = 5_000;
/// The worker's time, for a PKCS #12 file especially: opening one runs a key derivation whose cost the file chooses.
const WORKER_BUDGET: Duration = Duration::from_millis(1000);

const PEM_BEGIN: &str = "-----BEGIN ";
const PEM_RULE: &str = "-----";
const PEM_END: &str = "-----END ";
/// Armor labels whose block is one certificate (a `TRUSTED CERTIFICATE` has OpenSSL's trust settings after it).
const CERTIFICATE_LABELS: [&str; 3] = ["CERTIFICATE", "X509 CERTIFICATE", "TRUSTED CERTIFICATE"];
const PKCS7_LABELS: [&str; 2] = ["PKCS7", "CMS"];

/// Seconds from 1601-01-01 (the `FILETIME` epoch) to 1970-01-01.
const SECONDS_1601_TO_1970: i64 = 11_644_473_600;
/// `FILETIME` ticks are 100 ns.
const TICKS_PER_SECOND: u64 = 10_000_000;
/// The length of `2024-03-05` in `2024-03-05 14:22 UTC`.
const DATE_CHARS: usize = 10;

// DER (ITU-T X.690): a SEQUENCE's tag, and how its length is written.
const DER_SEQUENCE: u8 = 0x30;
const DER_LONG_FORM: u8 = 0x80;
/// A length written in more bytes than this isn't a certificate's.
const DER_MAX_LENGTH_BYTES: usize = 4;

// Public key algorithm identifiers (RFC 3279, RFC 4055, RFC 8410).
const KEY_NAMES: [(&str, &str); 7] = [
    ("1.2.840.113549.1.1.1", "RSA"),
    ("1.2.840.113549.1.1.10", "RSA-PSS"),
    ("1.2.840.10045.2.1", "ECC"),
    ("1.2.840.10040.4.1", "DSA"),
    ("1.3.101.112", "Ed25519"),
    ("1.3.101.113", "Ed448"),
    ("1.3.101.110", "X25519"),
];
/// The DER of a named curve's object identifier, as an EC key's algorithm parameters hold it (RFC 5480).
const CURVES: [(&[u8], &str); 3] = [
    (&[0x06, 0x08, 0x2A, 0x86, 0x48, 0xCE, 0x3D, 0x03, 0x01, 0x07], "P-256"),
    (&[0x06, 0x05, 0x2B, 0x81, 0x04, 0x00, 0x22], "P-384"),
    (&[0x06, 0x05, 0x2B, 0x81, 0x04, 0x00, 0x23], "P-521"),
];
/// Signature algorithm identifiers (RFC 3279, RFC 4055, RFC 5758, RFC 8410).
const SIGNATURE_NAMES: [(&str, &str); 15] = [
    ("1.2.840.113549.1.1.4", "MD5 with RSA"),
    ("1.2.840.113549.1.1.5", "SHA-1 with RSA"),
    ("1.2.840.113549.1.1.11", "SHA-256 with RSA"),
    ("1.2.840.113549.1.1.12", "SHA-384 with RSA"),
    ("1.2.840.113549.1.1.13", "SHA-512 with RSA"),
    ("1.2.840.113549.1.1.14", "SHA-224 with RSA"),
    ("1.2.840.113549.1.1.10", "RSA-PSS"),
    ("1.2.840.10045.4.1", "SHA-1 with ECDSA"),
    ("1.2.840.10045.4.3.1", "SHA-224 with ECDSA"),
    ("1.2.840.10045.4.3.2", "SHA-256 with ECDSA"),
    ("1.2.840.10045.4.3.3", "SHA-384 with ECDSA"),
    ("1.2.840.10045.4.3.4", "SHA-512 with ECDSA"),
    ("1.2.840.10040.4.3", "SHA-1 with DSA"),
    ("1.3.101.112", "Ed25519"),
    ("1.3.101.113", "Ed448"),
];

const PASSWORD_PROTECTED: &str = "Password-protected";

pub(crate) fn open(gfx: &Gfx, path: &Path) -> Result<Details> {
    let report = report(path).ok_or_else(windows::core::Error::empty)?;
    Details::new(gfx, report)
}

/// The report for `path`, or None when it holds no certificate this can read.
fn report(path: &Path) -> Option<Report> {
    let size = std::fs::metadata(path).ok()?.len();
    let mut bytes = Vec::new();
    File::open(path).ok()?.take(MAX_FILE_BYTES + 1).read_to_end(&mut bytes).ok()?;
    if bytes.len() as u64 > MAX_FILE_BYTES {
        return None;
    }
    bounded::run(WORKER_BUDGET, move || parse(&bytes).map(|parsed| build(parsed, size, now_ticks()))).flatten()
}

/// What a file held.
#[derive(Debug)]
enum Parsed {
    Certs(Found),
    /// A PKCS #12 file that needs its password.
    Protected,
}

#[derive(Debug, Default)]
struct Found {
    /// The first `MAX_CERTS` certificates, in file order.
    certs: Vec<CertInfo>,
    /// Certificates counted past the cap.
    more: usize,
    /// There were more than were counted: the total isn't known.
    more_uncounted: bool,
}

impl Found {
    fn add(&mut self, cert: &Cert) {
        if self.certs.len() < MAX_CERTS {
            self.certs.push(cert.info());
        } else {
            self.more += 1;
        }
    }

    fn add_store(&mut self, store: &Store) {
        let (certs, more) = store.certs(MAX_CERTS - self.certs.len());
        for cert in &certs {
            self.add(cert);
        }
        self.more_uncounted |= more;
    }

    fn total(&self) -> Option<usize> {
        (!self.more_uncounted).then_some(self.certs.len() + self.more)
    }
}

/// What the bytes are, found from the bytes: None for anything that holds no certificate.
fn parse(bytes: &[u8]) -> Option<Parsed> {
    let mut found = Found::default();
    if contains(bytes, PEM_BEGIN.as_bytes()) {
        for block in pem_blocks(&String::from_utf8_lossy(bytes)) {
            if found.certs.len() >= MAX_CERTS && !CERTIFICATE_LABELS.contains(&block.label.as_str()) {
                continue;
            }
            add_block(&mut found, &block);
        }
    } else if Store::is_pfx(bytes) {
        return Some(match Store::from_pfx_without_password(bytes) {
            Some(store) => {
                found.add_store(&store);
                Parsed::Certs(found)
            }
            None => Parsed::Protected,
        });
    } else if let Some(cert) = der_total_length(bytes).and_then(|length| Cert::from_der(&bytes[..length])) {
        found.add(&cert);
    } else if let Some(store) = Store::from_pkcs7(bytes) {
        found.add_store(&store);
    }
    (!found.certs.is_empty()).then_some(Parsed::Certs(found))
}

fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    haystack.windows(needle.len()).any(|window| window == needle)
}

/// Adds what one armored block holds: a certificate, or the certificates of a PKCS #7 message.
fn add_block(found: &mut Found, block: &PemBlock) {
    let Some(der) = base64_decode(block.body.as_bytes()) else { return };
    if CERTIFICATE_LABELS.contains(&block.label.as_str()) {
        let trimmed = der_total_length(&der).map_or(&der[..], |length| &der[..length]);
        if let Some(cert) = Cert::from_der(trimmed) {
            found.add(&cert);
        }
    } else if PKCS7_LABELS.contains(&block.label.as_str())
        && let Some(store) = Store::from_pkcs7(&der)
    {
        found.add_store(&store);
    }
}

/// One `-----BEGIN label-----` block: its label and its base64 lines joined (header lines such as `Proc-Type:` left
/// out).
#[derive(Debug, PartialEq, Eq)]
struct PemBlock {
    label: String,
    body: String,
}

/// Scan each line once, including malformed input. A new BEGIN replaces an unfinished block, so missing END
/// lines cannot cause repeated suffix searches. The attempt cap counts unfinished blocks as well.
fn pem_blocks(text: &str) -> Vec<PemBlock> {
    let mut blocks = Vec::new();
    let mut pending: Option<PemBlock> = None;
    let mut attempts = 0;
    for line in text.lines() {
        let line = line.trim();
        if let Some(after_begin) = line.strip_prefix(PEM_BEGIN) {
            if attempts == MAX_PEM_BLOCKS {
                break;
            }
            attempts += 1;
            pending = after_begin.strip_suffix(PEM_RULE).map(|label| PemBlock { label: label.to_owned(), body: String::new() });
            continue;
        }
        let Some(block) = pending.as_mut() else { continue };
        if let Some(label) = line.strip_prefix(PEM_END).and_then(|label| label.strip_suffix(PEM_RULE)) {
            if label == block.label
                && let Some(completed) = pending.take()
            {
                blocks.push(completed);
            }
        } else if !line.contains(':') {
            block.body.push_str(line);
        }
    }
    blocks
}

/// The length of the DER SEQUENCE at the start of `bytes`, header included, when `bytes` holds all of it. A
/// certificate is one SEQUENCE, and a file can carry extra bytes after it.
fn der_total_length(bytes: &[u8]) -> Option<usize> {
    if *bytes.first()? != DER_SEQUENCE {
        return None;
    }
    let first = *bytes.get(1)?;
    let (header, length) = if first < DER_LONG_FORM {
        (2, usize::from(first))
    } else {
        let count = usize::from(first & !DER_LONG_FORM);
        if count == 0 || count > DER_MAX_LENGTH_BYTES {
            return None;
        }
        let digits = bytes.get(2..2 + count)?;
        (2 + count, digits.iter().fold(0usize, |length, &digit| (length << 8) | usize::from(digit)))
    };
    let total = header.checked_add(length)?;
    (total <= bytes.len()).then_some(total)
}

// ---- what is said about a certificate ----

#[derive(Debug, PartialEq, Eq, Clone, Copy)]
enum Validity {
    Valid,
    Expired,
    NotYetValid,
}

impl Validity {
    fn at(now: u64, info: &CertInfo) -> Validity {
        if now < info.not_before {
            Validity::NotYetValid
        } else if now > info.not_after {
            Validity::Expired
        } else {
            Validity::Valid
        }
    }

    fn word(self) -> &'static str {
        match self {
            Validity::Valid => "Valid",
            Validity::Expired => "Expired",
            Validity::NotYetValid => "Not yet valid",
        }
    }
}

fn now_ticks() -> u64 {
    // SAFETY: no arguments; reads the clock.
    let now = unsafe { GetSystemTimeAsFileTime() };
    (u64::from(now.dwHighDateTime) << 32) | u64::from(now.dwLowDateTime)
}

/// `2024-03-05 14:22 UTC` for `FILETIME` ticks.
fn date_time(ticks: u64) -> String {
    pe::utc_minute_at((ticks / TICKS_PER_SECOND) as i64 - SECONDS_1601_TO_1970)
}

fn date(ticks: u64) -> String {
    date_time(ticks).chars().take(DATE_CHARS).collect()
}

fn key_text(oid: &str, parameters: &[u8], bits: u32) -> String {
    let name = KEY_NAMES.iter().find(|(known, _)| *known == oid).map_or(oid, |&(_, name)| name);
    let curve = CURVES.iter().find(|(der, _)| *der == parameters).map(|(_, name)| *name);
    let mut text = curve.map_or_else(|| name.to_owned(), |curve| format!("{name} {curve}"));
    if bits > 0 {
        text.push_str(&format!(", {bits} bits"));
    }
    text
}

fn signature_text(oid: &str) -> String {
    SIGNATURE_NAMES.iter().find(|(known, _)| *known == oid).map_or(oid, |&(_, name)| name).to_owned()
}

/// The certificate's facts: names, validity, serial, key, signature, and thumbprints.
fn certificate_facts(info: &CertInfo, now: u64) -> Vec<Fact> {
    let validity = Validity::at(now, info);
    let from = match validity {
        Validity::NotYetValid => format!("{} \u{00B7} {}", date_time(info.not_before), validity.word()),
        _ => date_time(info.not_before),
    };
    let to = match validity {
        Validity::Expired => format!("{} \u{00B7} {}", date_time(info.not_after), validity.word()),
        _ => date_time(info.not_after),
    };
    vec![
        Fact::or_dash("Subject", Some(info.subject.clone())),
        Fact::or_dash("Issuer", Some(info.issuer.clone())),
        Fact::new("Valid from", from),
        Fact::new("Valid to", to),
        Fact::or_dash("Serial number", Some(hex(&info.serial))),
        Fact::new("Public key", key_text(&info.key_oid, &info.key_parameters, info.key_bits)),
        Fact::new("Signature", signature_text(&info.signature_oid)),
        Fact::or_dash("SHA-1", info.sha1.clone()),
        Fact::or_dash("SHA-256", info.sha256.clone()),
    ]
}

/// A row of the certificate list: the subject's name, who issued it when that isn't itself, expiry, and status.
fn certificate_row(info: &CertInfo, now: u64) -> Row {
    let name = if info.subject_name.is_empty() { info.subject.clone() } else { info.subject_name.clone() };
    let name = if !info.issuer_name.is_empty() && info.issuer_name != info.subject_name {
        format!("{name} (issued by {})", info.issuer_name)
    } else {
        name
    };
    Row::new(name).cols(date(info.not_after), Validity::at(now, info).word())
}

fn build(parsed: Parsed, size: u64, now: u64) -> Report {
    let found = match parsed {
        Parsed::Certs(found) => found,
        Parsed::Protected => {
            return Report {
                kind: Kind::Certificate,
                summary: facts::join([Some(PASSWORD_PROTECTED.to_owned()), Some(gfx::bytes(size))]),
                facts: vec![
                    Fact::new("Protection", PASSWORD_PROTECTED),
                    Fact::new("Certificates", "Can't be listed without the password"),
                ],
                sections: Vec::new(),
                late: None,
            };
        }
    };
    let first = &found.certs[0];
    let total = found.total();
    let many = found.certs.len() > 1 || found.more > 0 || found.more_uncounted;
    let mut details = certificate_facts(first, now);
    let mut sections = Vec::new();
    if many {
        let count = total.map_or_else(|| format!("{}+", found.certs.len()), |total| facts::group(total as u64));
        details.insert(0, Fact::new("Certificates", format!("{count} (the first one is described)")));
        let mut list = Section::new(format!("Certificates ({count})"), "No certificates");
        list.columns = ["Expires", "Status"];
        list.rows = found.certs.iter().map(|info| certificate_row(info, now)).collect();
        list.note = match total {
            Some(total) => cut_note(found.certs.len(), total, "certificates"),
            None => Some(format!("First {} certificates", facts::group(found.certs.len() as u64))),
        };
        sections.push(list);
    }
    let name = if first.subject_name.is_empty() { None } else { Some(first.subject_name.clone()) };
    let status = Validity::at(now, first);
    let summary = if many {
        let count = total.map_or_else(|| format!("{}+", found.certs.len()), |total| facts::group(total as u64));
        facts::join([Some(format!("{count} certificates")), Some(gfx::bytes(size))])
    } else {
        facts::join([name, (status != Validity::Valid).then(|| status.word().to_owned()), Some(gfx::bytes(size))])
    };
    Report { kind: Kind::Certificate, summary, facts: details, sections, late: None }
}

#[cfg(test)]
mod tests {
    use super::*;

    const EC_PEM: &[u8] = include_bytes!("../testdata/certs/ec-expired.pem");
    const EC_DER: &[u8] = include_bytes!("../testdata/certs/ec-expired.der");
    const RSA_PEM: &[u8] = include_bytes!("../testdata/certs/rsa-future.pem");
    const BUNDLE_PEM: &[u8] = include_bytes!("../testdata/certs/bundle.pem");
    const P7B_DER: &[u8] = include_bytes!("../testdata/certs/chain.p7b");
    const P7B_PEM: &[u8] = include_bytes!("../testdata/certs/chain.p7b.pem");
    const EMPTY_PFX: &[u8] = include_bytes!("../testdata/certs/empty.pfx");
    const PROTECTED_PFX: &[u8] = include_bytes!("../testdata/certs/protected.pfx");

    /// 2026-11-13 00:00 UTC as `FILETIME` ticks, so validity doesn't depend on the clock of the machine.
    const NOW: u64 = (1_794_528_000 + SECONDS_1601_TO_1970 as u64) * TICKS_PER_SECOND;

    fn certs(bytes: &[u8]) -> Found {
        match parse(bytes) {
            Some(Parsed::Certs(found)) => found,
            other => panic!("expected certificates, got {other:?}"),
        }
    }

    #[test]
    fn a_pem_der_and_pkcs7_certificate_each_read_the_same() {
        for (name, bytes) in [("pem", EC_PEM), ("der", EC_DER)] {
            let found = certs(bytes);
            assert_eq!(found.certs.len(), 1, "{name}");
            let info = &found.certs[0];
            assert_eq!(info.subject_name, "Peep Test EC", "{name}");
            assert_eq!(info.subject, "CN=Peep Test EC, O=Peep Test, C=US", "{name}");
            assert_eq!(info.issuer, info.subject, "{name}");
            assert_eq!(hex(&info.serial), "0767A480F82DB934E6C74B92D359DEAD61ACCCE1", "{name}");
            assert_eq!(info.sha1.as_deref(), Some("0CB9D499CD263CB46733076573B2304DE34F12FB"), "{name}");
            assert_eq!(
                info.sha256.as_deref(),
                Some("A877EAE1C2344E0DC2D12FDFBFE424747D4C3A5AC8D124398D12E32513DFE76A"),
                "{name}"
            );
            assert_eq!(signature_text(&info.signature_oid), "SHA-256 with ECDSA", "{name}");
            assert!(key_text(&info.key_oid, &info.key_parameters, info.key_bits).starts_with("ECC P-256"), "{name}");
        }
    }

    #[test]
    fn validity_is_called_out_both_ways() {
        let expired = &certs(EC_PEM).certs[0];
        assert_eq!(Validity::at(NOW, expired), Validity::Expired);
        let facts = certificate_facts(expired, NOW);
        let value = |label: &str| facts.iter().find(|f| f.label == label).unwrap().value.clone();
        assert_eq!(value("Valid from"), "2020-01-01 00:00 UTC");
        assert_eq!(value("Valid to"), "2020-12-31 23:59 UTC \u{00B7} Expired");
        let future = &certs(RSA_PEM).certs[0];
        assert_eq!(Validity::at(NOW, future), Validity::NotYetValid);
        let facts = certificate_facts(future, NOW);
        let value = |label: &str| facts.iter().find(|f| f.label == label).unwrap().value.clone();
        assert_eq!(value("Valid from"), "2090-01-01 00:00 UTC \u{00B7} Not yet valid");
        assert_eq!(value("Valid to"), "2099-12-31 23:59 UTC");
        assert_eq!(value("Public key"), "RSA, 2048 bits");
        assert_eq!(value("Signature"), "SHA-384 with RSA");
        let mut now = future.clone();
        now.not_before = NOW - 1;
        now.not_after = NOW + 1;
        assert_eq!(Validity::at(NOW, &now), Validity::Valid);
        // The boundaries themselves are inside the validity period.
        now.not_before = NOW;
        now.not_after = NOW;
        assert_eq!(Validity::at(NOW, &now), Validity::Valid);
    }

    #[test]
    fn a_bundle_and_a_pkcs7_list_give_one_row_per_certificate() {
        for (name, bytes) in [("bundle", BUNDLE_PEM), ("p7b", P7B_DER), ("p7b pem", P7B_PEM)] {
            let found = certs(bytes);
            assert_eq!(found.certs.len(), 2, "{name}");
            assert_eq!(found.total(), Some(2), "{name}");
            let mut names: Vec<_> = found.certs.iter().map(|c| c.subject_name.clone()).collect();
            names.sort();
            assert_eq!(names, ["Peep Test EC", "Peep Test RSA"], "{name}");
        }
        let report = build(Parsed::Certs(certs(BUNDLE_PEM)), 1928, NOW);
        assert_eq!(report.facts[0].label, "Certificates");
        assert!(report.facts[0].value.starts_with("2 "));
        assert_eq!(report.sections[0].title, "Certificates (2)");
        assert_eq!(report.sections[0].rows[0].cols, ["2020-12-31", "Expired"]);
        assert_eq!(report.sections[0].rows[1].cols, ["2099-12-31", "Not yet valid"]);
        assert!(report.summary.unwrap().starts_with("2 certificates · "));
        // A single certificate has facts and no list.
        let single = build(Parsed::Certs(certs(EC_PEM)), 688, NOW);
        assert!(single.sections.is_empty());
        assert_eq!(single.summary, Some(format!("Peep Test EC · Expired · {}", gfx::bytes(688))));
    }

    #[test]
    fn a_pfx_without_a_password_lists_its_certificate_and_one_with_a_password_says_so() {
        match parse(EMPTY_PFX) {
            Some(Parsed::Certs(found)) => assert_eq!(found.certs[0].subject_name, "Peep Test EC"),
            other => panic!("expected the certificate, got {other:?}"),
        }
        assert!(matches!(parse(PROTECTED_PFX), Some(Parsed::Protected)));
        let report = build(Parsed::Protected, 974, NOW);
        assert_eq!(report.facts[0].value, PASSWORD_PROTECTED);
        assert!(report.sections.is_empty());
    }

    #[test]
    fn more_than_the_cap_is_counted_but_not_described() {
        let many = EC_PEM.repeat(MAX_CERTS + 20);
        let found = certs(&many);
        assert_eq!(found.certs.len(), MAX_CERTS);
        assert_eq!(found.total(), Some(MAX_CERTS + 20));
        let report = build(Parsed::Certs(found), many.len() as u64, NOW);
        assert_eq!(report.sections[0].note.as_deref(), Some("First 500 of 520 certificates"));
    }

    #[test]
    fn broken_input_gives_nothing_and_never_panics() {
        let truncated_pem = &EC_PEM[..EC_PEM.len() / 2];
        let mut flipped = EC_DER.to_vec();
        for byte in &mut flipped[40..60] {
            *byte ^= 0xFF;
        }
        let bad_base64 = String::from_utf8_lossy(EC_PEM).replace("MII", "M!!");
        let long_length = [DER_SEQUENCE, 0x84, 0xFF, 0xFF, 0xFF, 0xFF, 1, 2, 3];
        let inputs: Vec<(&str, Vec<u8>)> = vec![
            ("empty", Vec::new()),
            ("one byte", vec![0x30]),
            ("truncated der", EC_DER[..100].to_vec()),
            ("truncated pem", truncated_pem.to_vec()),
            ("bit flips in der", flipped),
            ("bad base64", bad_base64.into_bytes()),
            ("absurd der length", long_length.to_vec()),
            ("indefinite length", vec![DER_SEQUENCE, 0x80, 0, 0]),
            ("key only", b"-----BEGIN PRIVATE KEY-----\nMC4CAQAwBQYDK2VuBCIEIA==\n-----END PRIVATE KEY-----\n".to_vec()),
            ("begin without end", b"-----BEGIN CERTIFICATE-----\nAAAA\n".to_vec()),
            ("begin only", b"-----BEGIN ".to_vec()),
            ("zeros", vec![0; 4096]),
            ("truncated pfx", EMPTY_PFX[..EMPTY_PFX.len() / 2].to_vec()),
            ("truncated p7b", P7B_DER[..P7B_DER.len() / 3].to_vec()),
            ("text", b"hello world".to_vec()),
        ];
        for (name, bytes) in inputs {
            assert!(parse(&bytes).is_none(), "{name}");
        }
    }

    #[test]
    fn der_lengths_are_read_in_both_forms_and_checked_against_the_data() {
        assert_eq!(der_total_length(&[0x30, 0x02, 0xAA, 0xBB]), Some(4));
        assert_eq!(der_total_length(&[0x30, 0x02, 0xAA, 0xBB, 0xCC]), Some(4));
        assert_eq!(der_total_length(&[0x30, 0x02, 0xAA]), None);
        let mut long = vec![0x30, 0x82, 0x01, 0x00];
        long.extend([0u8; 256]);
        assert_eq!(der_total_length(&long), Some(260));
        assert_eq!(der_total_length(&long[..259]), None);
        assert_eq!(der_total_length(&[0x31, 0x00]), None);
        assert_eq!(der_total_length(&[0x30, 0x80]), None);
        assert_eq!(der_total_length(&[0x30, 0x85, 0, 0, 0, 0, 1]), None);
        assert_eq!(der_total_length(&[0x30, 0x84, 0xFF, 0xFF, 0xFF, 0xFF]), None);
        assert_eq!(der_total_length(&[]), None);
        // The whole of a real certificate, with junk after it.
        let mut with_junk = EC_DER.to_vec();
        with_junk.extend([1, 2, 3]);
        assert_eq!(der_total_length(&with_junk), Some(EC_DER.len()));
    }

    #[test]
    fn pem_blocks_are_found_between_other_text() {
        let text = "intro\n-----BEGIN CERTIFICATE-----\nAAAA\nBBBB\n-----END CERTIFICATE-----\nnotes\n\
                    -----BEGIN PRIVATE KEY-----\nProc-Type: 4,ENCRYPTED\nCCCC\n-----END PRIVATE KEY-----\n\
                    -----BEGIN CERTIFICATE-----\nDDDD\n";
        let blocks = pem_blocks(text);
        assert_eq!(
            blocks,
            [
                PemBlock { label: "CERTIFICATE".into(), body: "AAAABBBB".into() },
                PemBlock { label: "PRIVATE KEY".into(), body: "CCCC".into() },
            ]
        );
        assert!(pem_blocks("").is_empty());
        assert!(pem_blocks("-----BEGIN").is_empty());
    }

    #[test]
    fn unfinished_pem_blocks_do_not_rescan_the_remaining_file() {
        // Each BEGIN line is 18 bytes: 230,000 lines fit the four-MiB reader cap.
        // The review used 240,000, which is just past that cap; the same quadratic hole exists below it.
        let hostile = "-----BEGIN A-----\n".repeat(230_000);
        assert!(hostile.len() < MAX_FILE_BYTES as usize);
        assert!(pem_blocks(&hostile).is_empty());
        // An unfinished block is replaced, allowing a later valid certificate to survive.
        let recovered = format!("-----BEGIN BROKEN-----\nAAAA\n{}", String::from_utf8_lossy(EC_PEM));
        assert_eq!(certs(recovered.as_bytes()).certs.len(), 1);
    }

    #[test]
    fn every_begin_attempt_counts_toward_the_pem_limit() {
        let valid = "-----BEGIN CERTIFICATE-----\nAAAA\n-----END CERTIFICATE-----\n";
        let at_limit = format!("{}{valid}", "-----BEGIN A-----\n".repeat(MAX_PEM_BLOCKS - 1));
        assert_eq!(pem_blocks(&at_limit).len(), 1);
        let past_limit = format!("{}{valid}", "-----BEGIN missing rule\n".repeat(MAX_PEM_BLOCKS));
        assert!(pem_blocks(&past_limit).is_empty());
    }

    #[test]
    fn key_and_signature_names_fall_back_to_the_identifier() {
        assert_eq!(key_text("1.2.840.113549.1.1.1", &[], 4096), "RSA, 4096 bits");
        assert_eq!(key_text("1.2.840.10045.2.1", CURVES[1].0, 384), "ECC P-384, 384 bits");
        assert_eq!(key_text("1.2.840.10045.2.1", CURVES[2].0, 0), "ECC P-521");
        assert_eq!(key_text("1.3.101.112", &[], 0), "Ed25519");
        assert_eq!(key_text("1.2.3.4", &[], 0), "1.2.3.4");
        assert_eq!(signature_text("1.2.3.4"), "1.2.3.4");
    }

    #[test]
    fn dates_run_past_2038_and_before_1970() {
        assert_eq!(date(NOW), "2026-11-13");
        assert_eq!(date(0), "1601-01-01");
        // 9999-12-31 23:59:59, the latest a certificate date can be.
        let end = (253_402_300_799 + SECONDS_1601_TO_1970 as u64) * TICKS_PER_SECOND;
        assert_eq!(date_time(end), "9999-12-31 23:59 UTC");
    }

    #[test]
    fn a_missing_issuer_name_or_subject_name_still_gives_a_row() {
        let info = CertInfo { subject: "CN=x".into(), ..CertInfo::default() };
        assert_eq!(certificate_row(&info, NOW).name, "CN=x");
        let issued = CertInfo { subject_name: "leaf".into(), issuer_name: "root".into(), ..CertInfo::default() };
        assert_eq!(certificate_row(&issued, NOW).name, "leaf (issued by root)");
    }
}
