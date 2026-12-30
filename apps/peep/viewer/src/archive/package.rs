//! The file list and one small manifest of an MSIX or APPX package (a zip), for the package viewer. Like the
//! archive listing, it reads only the zip's central directory, plus the manifest's bytes, which are inflated
//! under a size cap.

use super::listing::{Listing, zip_with_directory};
use flate2::read::DeflateDecoder;
use std::{
    fs::File,
    io::{self, Read, Seek, SeekFrom},
    path::Path,
    time::Duration,
};

/// The most manifest bytes read, packed or unpacked. Real manifests are a few KB; a big one is hostile.
pub(crate) const MAX_MANIFEST_BYTES: u64 = 1024 * 1024;
const LOCAL_HEADER_BYTES: usize = 30;
const LOCAL_HEADER_SIGNATURE: &[u8; 4] = b"PK\x03\x04";
const LOCAL_METHOD_AT: usize = 8;
const LOCAL_NAME_LENGTH_AT: usize = 26;
const LOCAL_EXTRA_LENGTH_AT: usize = 28;
const METHOD_STORED: u16 = 0;
const METHOD_DEFLATED: u16 = 8;

pub(crate) struct Package {
    /// Files only, in the zip's own order, as far as the archive reader's limits allow.
    pub files: Vec<(String, Option<u64>)>,
    /// The entry count the zip claims, when it says.
    pub total: Option<u64>,
    /// The listing stopped short (a limit, or damage after the files shown).
    pub cut: bool,
    /// The bytes of the first member whose name matches one of `manifests` (ignoring case), if it could be read.
    pub manifest: Option<Vec<u8>>,
}

/// The package at `path`, its central directory read for at most `time` (the previews pass `archive::READ_TIME`).
pub(crate) fn read(path: &Path, manifests: &[&str], time: Duration) -> io::Result<Package> {
    let mut file = File::open(path)?;
    let (listing, directory) = zip_with_directory(&mut file, time)?;
    let manifest = (0..directory.len()).find_map(|index| {
        let entry = directory.by_index_data(index).ok()?;
        let name = entry.name().ok()?.replace('\\', "/");
        manifests.iter().any(|wanted| name.eq_ignore_ascii_case(wanted)).then_some(())?;
        let claimed = (entry.header_start(), entry.compressed_size(), entry.size());
        Some(manifest_bytes(&mut file, claimed))
    });
    let cut = listing.partial();
    let total = listing.total_entries;
    Ok(Package { files: files_of(listing), total, cut, manifest: manifest.flatten() })
}

fn files_of(listing: Listing) -> Vec<(String, Option<u64>)> {
    listing.entries.into_iter().filter(|entry| !entry.directory).map(|entry| (entry.path, entry.size)).collect()
}

/// A member's bytes from its local header, given the central directory's `(header offset, packed size, unpacked
/// size)`. None for a member over the size cap, a method other than stored or deflate, or damage. The zip crate
/// is built without deflate, so the method is read from the local header and inflated here.
fn manifest_bytes(file: &mut File, (header_start, packed, unpacked): (u64, u64, u64)) -> Option<Vec<u8>> {
    if packed > MAX_MANIFEST_BYTES || unpacked > MAX_MANIFEST_BYTES {
        return None;
    }
    file.seek(SeekFrom::Start(header_start)).ok()?;
    let mut header = [0u8; LOCAL_HEADER_BYTES];
    file.read_exact(&mut header).ok()?;
    if &header[..4] != LOCAL_HEADER_SIGNATURE {
        return None;
    }
    let word = |at: usize| u16::from_le_bytes([header[at], header[at + 1]]);
    let method = word(LOCAL_METHOD_AT);
    let skip = i64::from(word(LOCAL_NAME_LENGTH_AT)) + i64::from(word(LOCAL_EXTRA_LENGTH_AT));
    file.seek(SeekFrom::Current(skip)).ok()?;
    let data = file.take(packed);
    // One byte more than the cap tells a member that inflates past it from one that fills it exactly.
    let mut out = Vec::new();
    let read = match method {
        METHOD_STORED => data.take(MAX_MANIFEST_BYTES + 1).read_to_end(&mut out),
        METHOD_DEFLATED => DeflateDecoder::new(data).take(MAX_MANIFEST_BYTES + 1).read_to_end(&mut out),
        _ => return None,
    };
    (read.ok()? as u64 <= MAX_MANIFEST_BYTES).then_some(out)
}

/// Zip files built by hand for the tests of this module and of the package viewer.
#[cfg(test)]
pub(crate) mod test_zip {
    use flate2::{Compression, write::DeflateEncoder};
    use std::io::Write;

    /// A zip holding `(name, contents, deflate)` members. CRCs are left zero: nothing here checks them.
    pub fn build(members: &[(&str, &[u8], bool)]) -> Vec<u8> {
        let mut zip = Vec::new();
        let mut central = Vec::new();
        for (name, contents, deflate) in members {
            let packed = if *deflate {
                let mut encoder = DeflateEncoder::new(Vec::new(), Compression::default());
                encoder.write_all(contents).unwrap();
                encoder.finish().unwrap()
            } else {
                contents.to_vec()
            };
            let method: u16 = if *deflate { 8 } else { 0 };
            let offset = zip.len() as u32;
            let common = |out: &mut Vec<u8>| {
                out.extend(method.to_le_bytes());
                out.extend([0u8; 4]);
                out.extend([0u8; 4]);
                out.extend((packed.len() as u32).to_le_bytes());
                out.extend((contents.len() as u32).to_le_bytes());
                out.extend((name.len() as u16).to_le_bytes());
            };
            zip.extend(b"PK\x03\x04");
            zip.extend(20u16.to_le_bytes());
            zip.extend(0u16.to_le_bytes());
            common(&mut zip);
            zip.extend(0u16.to_le_bytes());
            zip.extend(name.as_bytes());
            zip.extend(&packed);
            central.extend(b"PK\x01\x02");
            central.extend(20u16.to_le_bytes());
            central.extend(20u16.to_le_bytes());
            central.extend(0u16.to_le_bytes());
            common(&mut central);
            central.extend([0u8; 2 + 2 + 2 + 2 + 4]);
            central.extend(offset.to_le_bytes());
            central.extend(name.as_bytes());
        }
        let central_at = zip.len() as u32;
        zip.extend(&central);
        zip.extend(b"PK\x05\x06");
        zip.extend([0u8; 4]);
        zip.extend((members.len() as u16).to_le_bytes());
        zip.extend((members.len() as u16).to_le_bytes());
        zip.extend((central.len() as u32).to_le_bytes());
        zip.extend(central_at.to_le_bytes());
        zip.extend(0u16.to_le_bytes());
        zip
    }
}

#[cfg(test)]
mod tests {
    use super::test_zip::build;
    use super::*;

    fn read_bytes(bytes: &[u8], name: &str) -> io::Result<Package> {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(name);
        std::fs::write(&path, bytes).unwrap();
        let package = read(&path, &["AppxManifest.xml"], crate::style::UNHURRIED);
        std::fs::remove_file(path).unwrap();
        package
    }

    #[test]
    fn a_deflated_manifest_and_the_file_list_are_read() {
        let manifest = b"<Package>hello</Package>".repeat(50);
        let zip = build(&[("AppxManifest.xml", &manifest, true), ("Assets/logo.png", b"png", false)]);
        let package = read_bytes(&zip, "deflated.msix").unwrap();
        assert_eq!(package.manifest.as_deref(), Some(&manifest[..]));
        assert_eq!(
            package.files,
            [("AppxManifest.xml".to_owned(), Some(manifest.len() as u64)), ("Assets/logo.png".to_owned(), Some(3))]
        );
        assert!(!package.cut);
    }

    #[test]
    fn a_stored_manifest_is_read_and_names_match_ignoring_case() {
        let zip = build(&[("appxmanifest.XML", b"<Package/>", false)]);
        assert_eq!(read_bytes(&zip, "stored.msix").unwrap().manifest.as_deref(), Some(&b"<Package/>"[..]));
    }

    #[test]
    fn a_zip_without_the_manifest_has_none() {
        let zip = build(&[("readme.txt", b"hi", true)]);
        let package = read_bytes(&zip, "plain.zip").unwrap();
        assert!(package.manifest.is_none());
        assert_eq!(package.files.len(), 1);
    }

    #[test]
    fn a_manifest_over_the_cap_is_not_read() {
        let big = vec![b'a'; MAX_MANIFEST_BYTES as usize + 1];
        let zip = build(&[("AppxManifest.xml", &big, false)]);
        assert!(read_bytes(&zip, "big.msix").unwrap().manifest.is_none());
    }

    #[test]
    fn a_manifest_that_inflates_past_its_claimed_size_is_cut_at_the_cap() {
        // A deflate bomb: 8 MiB of zeros in a few KB, with a central directory that claims 100 bytes.
        let bomb = vec![0u8; 8 * 1024 * 1024];
        let mut zip = build(&[("AppxManifest.xml", &bomb, true)]);
        // The unpacked size field in the central record (offset 24 in the record) and the local header (22).
        let central = zip.windows(4).position(|w| w == b"PK\x01\x02").unwrap();
        zip[central + 24..central + 28].copy_from_slice(&100u32.to_le_bytes());
        assert!(read_bytes(&zip, "bomb.msix").unwrap().manifest.is_none());
    }

    #[test]
    fn damaged_zips_never_panic() {
        let manifest = b"<Package/>".repeat(20);
        let zip = build(&[("AppxManifest.xml", &manifest, true), ("a.txt", b"a", false)]);
        for cut in (0..zip.len()).step_by(3) {
            let _ = read_bytes(&zip[..cut], "cut.msix");
        }
        for at in 0..zip.len() {
            let mut damaged = zip.clone();
            damaged[at] ^= 0xFF;
            let _ = read_bytes(&damaged, "damaged.msix");
        }
        assert!(read_bytes(b"not a zip at all", "text.msix").is_err());
        assert!(read_bytes(b"", "empty.msix").is_err());
    }

    #[test]
    fn a_local_header_that_points_off_the_file_gives_no_manifest() {
        let zip = build(&[("AppxManifest.xml", b"<Package/>", false)]);
        let mut damaged = zip.clone();
        let central = damaged.windows(4).position(|w| w == b"PK\x01\x02").unwrap();
        // The local header offset claims a place past the end of the file.
        damaged[central + 42..central + 46].copy_from_slice(&u32::MAX.to_le_bytes());
        let package = read_bytes(&damaged, "offset.msix");
        assert!(package.map(|p| p.manifest.is_none()).unwrap_or(true));
    }
}
