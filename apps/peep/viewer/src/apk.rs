//! Android packages (`.apk`): package name, version, SDK levels, label, permissions, and activities from the
//! binary `AndroidManifest.xml` (`axml.rs`), the zip's entry count, and which signing schemes are present: v1
//! from `META-INF/*.RSA|DSA|EC` among the entries, v2 and later from the APK Signing Block that sits just before the
//! zip's central directory. No icon (that needs the resource table), and no `.aab`: its manifest is protobuf.
//!
//! The zip is read like the archive viewer's (central directory only) and only the manifest is inflated, under
//! `archive::package`'s size cap. A file without a readable manifest opens as a plain archive listing.

use crate::{
    Gfx, Kind,
    archive::{
        self,
        package::{self as zip_package, Package},
    },
    axml::{self, Element},
    details::{Details, Fact, Report, Row, Section, cut_note},
    facts, gfx,
};
use std::{
    fs::File,
    io::{Read, Seek, SeekFrom},
    path::Path,
    time::Duration,
};
use windows::core::Result;

const MANIFEST: &str = "AndroidManifest.xml";
/// Permissions and activities listed; a real app declares tens, and a few hundred is already unusual.
const MAX_LISTED: usize = 500;

// Attribute resource ids in the framework (`android.R.attr`), which is how a manifest names them even when
// the names themselves are stripped.
const ATTR_LABEL: (u32, &str) = (0x0101_0001, "label");
const ATTR_NAME: (u32, &str) = (0x0101_0003, "name");
const ATTR_MIN_SDK: (u32, &str) = (0x0101_020C, "minSdkVersion");
const ATTR_VERSION_CODE: (u32, &str) = (0x0101_021B, "versionCode");
const ATTR_VERSION_NAME: (u32, &str) = (0x0101_021C, "versionName");
const ATTR_TARGET_SDK: (u32, &str) = (0x0101_0270, "targetSdkVersion");
/// `package` isn't an `android:` attribute, so it has no id and is found by name.
const ATTR_PACKAGE: &str = "package";

// The APK Signing Block (source.android.com, "APK Signature Scheme v2"): the 8-byte size, the ID-value pairs, the
// size again, then the 16-byte magic, all ending where the zip's central directory starts.
const SIGNING_BLOCK_MAGIC: &[u8; 16] = b"APK Sig Block 42";
const SIGNING_BLOCK_TAIL_BYTES: u64 = 8 + 16;
const PAIR_HEADER_BYTES: u64 = 8 + 4;
/// Pairs read from the block; a real one has two or three (a scheme, maybe padding).
const MAX_SIGNING_PAIRS: usize = 64;
/// Block pair IDs of the schemes (v2, v3, v3.1).
const SCHEMES: [(u32, &str); 3] = [(0x7109_871A, "v2"), (0xF053_68C0, "v3"), (0x1B93_AD61, "v3.1")];

// The zip's end of central directory record (APPNOTE 4.3.16).
const EOCD_SIGNATURE: &[u8; 4] = b"PK\x05\x06";
const EOCD_BYTES: u64 = 22;
const EOCD_DIRECTORY_OFFSET_AT: usize = 16;
const MAX_ZIP_COMMENT: u64 = u16::MAX as u64;
/// The directory offset field's value when the real one is in the zip64 record (not read here).
const ZIP64_OFFSET: u32 = u32::MAX;
const V1_EXTENSIONS: [&str; 3] = [".rsa", ".dsa", ".ec"];
const V1_FOLDER: &str = "meta-inf/";

pub(crate) fn open(gfx: &Gfx, path: &Path) -> Result<Details> {
    let report = report(path, archive::READ_TIME).ok_or_else(windows::core::Error::empty)?;
    Details::new(gfx, report)
}

/// The report for `path`, its zip directory read for at most `time`, or None when it isn't a zip with a manifest
/// this can read.
fn report(path: &Path, time: Duration) -> Option<Report> {
    let size = std::fs::metadata(path).ok()?.len();
    let package = zip_package::read(path, &[MANIFEST], time).ok()?;
    let elements = axml::parse(package.manifest.as_deref()?)?;
    let manifest = Manifest::from_elements(&elements)?;
    let signing_block = File::open(path).ok().and_then(|mut file| signing_block_ids(&mut file));
    Some(build(manifest, &package, signing_block.as_deref(), size))
}

#[derive(Debug, Default, PartialEq, Eq)]
struct Manifest {
    package: Option<String>,
    version_name: Option<String>,
    version_code: Option<String>,
    min_sdk: Option<String>,
    target_sdk: Option<String>,
    label: Option<String>,
    permissions: Vec<String>,
    permissions_total: usize,
    activities: Vec<String>,
    activities_total: usize,
}

/// The value of the attribute the framework id or the plain name points to.
fn attribute(element: &Element, (id, name): (u32, &str)) -> Option<String> {
    element
        .attributes
        .iter()
        .find(|attribute| attribute.resource_id == Some(id) || (attribute.resource_id.is_none() && attribute.name == name))
        .map(|attribute| attribute.value.clone())
        .filter(|value| !value.is_empty())
}

impl Manifest {
    /// None unless the file's first element is `manifest`.
    fn from_elements(elements: &[Element]) -> Option<Manifest> {
        let root = elements.first().filter(|element| element.name == "manifest")?;
        let package = root.attributes.iter().find(|a| a.name == ATTR_PACKAGE).map(|a| a.value.clone()).filter(|v| !v.is_empty());
        let mut manifest = Manifest {
            version_name: attribute(root, ATTR_VERSION_NAME),
            version_code: attribute(root, ATTR_VERSION_CODE),
            package,
            ..Manifest::default()
        };
        for element in &elements[1..] {
            match element.name.as_str() {
                "uses-sdk" => {
                    manifest.min_sdk = manifest.min_sdk.take().or_else(|| attribute(element, ATTR_MIN_SDK));
                    manifest.target_sdk = manifest.target_sdk.take().or_else(|| attribute(element, ATTR_TARGET_SDK));
                }
                "application" => manifest.label = manifest.label.take().or_else(|| attribute(element, ATTR_LABEL)),
                "uses-permission" | "uses-permission-sdk-23" => {
                    if let Some(name) = attribute(element, ATTR_NAME) {
                        manifest.permissions_total += 1;
                        if manifest.permissions.len() < MAX_LISTED {
                            manifest.permissions.push(name);
                        }
                    }
                }
                "activity" => {
                    if let Some(name) = attribute(element, ATTR_NAME) {
                        manifest.activities_total += 1;
                        if manifest.activities.len() < MAX_LISTED {
                            let full = full_class_name(manifest.package.as_deref(), &name);
                            manifest.activities.push(full);
                        }
                    }
                }
                _ => {}
            }
        }
        Some(manifest)
    }
}

/// A manifest may write a class as `.Main` or `Main` (relative to the package) or give it whole.
fn full_class_name(package: Option<&str>, name: &str) -> String {
    match package {
        Some(package) if name.starts_with('.') => format!("{package}{name}"),
        Some(package) if !name.contains('.') => format!("{package}.{name}"),
        _ => name.to_owned(),
    }
}

fn is_v1_signature(path: &str) -> bool {
    let lower = path.to_ascii_lowercase();
    lower.strip_prefix(V1_FOLDER).is_some_and(|file| !file.contains('/') && V1_EXTENSIONS.iter().any(|ext| file.ends_with(ext)))
}

/// `v1, v2, v3`, or `None found`; with a long file list the v1 entry may simply not have been listed.
fn signing_text(package: &Package, signing_block: Option<&[u32]>) -> String {
    let v1 = package.files.iter().any(|(path, _)| is_v1_signature(path));
    let mut schemes: Vec<&str> = Vec::new();
    if v1 {
        schemes.push("v1");
    }
    let ids = signing_block.unwrap_or_default();
    schemes.extend(SCHEMES.iter().filter(|(id, _)| ids.contains(id)).map(|&(_, name)| name));
    let mut text = if !schemes.is_empty() {
        schemes.join(", ")
    } else if signing_block.is_some() {
        "Signing block (unknown scheme)".to_owned()
    } else {
        "None found".to_owned()
    };
    if package.cut && !v1 {
        text.push_str(" (v1 unchecked: long file list)");
    }
    text
}

fn build(manifest: Manifest, package: &Package, signing_block: Option<&[u32]>, size: u64) -> Report {
    let entries = match (package.total, package.cut) {
        (Some(total), _) => facts::group(total),
        (None, true) => format!("{}+", facts::group(package.files.len() as u64)),
        (None, false) => facts::group(package.files.len() as u64),
    };
    let summary = facts::join([
        Some([manifest.package.clone(), manifest.version_name.clone()].into_iter().flatten().collect::<Vec<_>>().join(" "))
            .filter(|text| !text.is_empty()),
        Some(gfx::bytes(size)),
    ]);
    let facts = vec![
        Fact::or_dash("Package", manifest.package),
        Fact::or_dash("App label", manifest.label),
        Fact::or_dash("Version", manifest.version_name),
        Fact::or_dash("Version code", manifest.version_code),
        Fact::or_dash("Min SDK", manifest.min_sdk),
        Fact::or_dash("Target SDK", manifest.target_sdk),
        Fact::new("Signing", signing_text(package, signing_block)),
        Fact::new("Entries", entries),
    ];
    Report {
        kind: Kind::Apk,
        summary,
        facts,
        sections: vec![
            list("Permissions", "No permissions", manifest.permissions, manifest.permissions_total),
            list("Activities", "No activities", manifest.activities, manifest.activities_total),
        ],
        late: None,
    }
}

fn list(title: &str, empty: &'static str, names: Vec<String>, total: usize) -> Section {
    let mut section = Section::new(format!("{title} ({})", facts::group(total as u64)), empty);
    section.note = cut_note(names.len(), total, &title.to_lowercase());
    section.rows = names.into_iter().map(Row::new).collect();
    section
}

// ---- the APK Signing Block ----

fn read_at<R: Read + Seek>(reader: &mut R, at: u64, buffer: &mut [u8]) -> Option<()> {
    reader.seek(SeekFrom::Start(at)).ok()?;
    reader.read_exact(buffer).ok()
}

fn read_u64<R: Read + Seek>(reader: &mut R, at: u64) -> Option<u64> {
    let mut bytes = [0u8; 8];
    read_at(reader, at, &mut bytes)?;
    Some(u64::from_le_bytes(bytes))
}

/// Where the zip's central directory starts, from its end record in the file's last bytes. None for a zip64 file or
/// when no end record is found.
fn central_directory_offset<R: Read + Seek>(reader: &mut R) -> Option<u64> {
    let length = reader.seek(SeekFrom::End(0)).ok()?;
    let tail_length = length.min(EOCD_BYTES + MAX_ZIP_COMMENT);
    let mut tail = vec![0u8; tail_length as usize];
    read_at(reader, length - tail_length, &mut tail)?;
    let last_start = tail.len().checked_sub(EOCD_BYTES as usize)?;
    let record = (0..=last_start).rev().find(|&at| &tail[at..at + EOCD_SIGNATURE.len()] == EOCD_SIGNATURE)?;
    let field = &tail[record + EOCD_DIRECTORY_OFFSET_AT..record + EOCD_DIRECTORY_OFFSET_AT + 4];
    let offset = u32::from_le_bytes([field[0], field[1], field[2], field[3]]);
    (offset != ZIP64_OFFSET).then_some(u64::from(offset))
}

/// The IDs of the pairs in the APK Signing Block, or None when the file has no such block (or a damaged one).
fn signing_block_ids<R: Read + Seek>(reader: &mut R) -> Option<Vec<u32>> {
    let directory = central_directory_offset(reader)?;
    let tail_at = directory.checked_sub(SIGNING_BLOCK_TAIL_BYTES)?;
    let mut magic = [0u8; 16];
    read_at(reader, tail_at + 8, &mut magic)?;
    if &magic != SIGNING_BLOCK_MAGIC {
        return None;
    }
    // The size counts everything after the first size field; it is written at both ends.
    let size = read_u64(reader, tail_at)?;
    let start = directory.checked_sub(size.checked_add(8)?)?;
    if size < SIGNING_BLOCK_TAIL_BYTES || read_u64(reader, start)? != size {
        return None;
    }
    let (mut at, end) = (start + 8, tail_at);
    let mut ids = Vec::new();
    while at + PAIR_HEADER_BYTES <= end && ids.len() < MAX_SIGNING_PAIRS {
        // A pair is its length (id and value), then the four-byte id, then the value.
        let length = read_u64(reader, at)?;
        let mut id = [0u8; 4];
        read_at(reader, at + 8, &mut id)?;
        // What is left of the block after this pair's length field; the loop condition keeps it at least four.
        let room = end - at - 8;
        if length < 4 || length > room {
            break;
        }
        ids.push(u32::from_le_bytes(id));
        at += 8 + length;
    }
    Some(ids)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        archive::package::test_zip::build as build_zip,
        axml::test_builder::{DECIMAL, REFERENCE, STRING, build as build_axml},
    };
    use std::io::Cursor;

    // Resource ids as the manifest's resource map holds them, in the order of `STRINGS` below.
    const STRINGS: [&str; 17] = [
        "manifest",
        "package",
        "com.example.app",
        "versionCode",
        "versionName",
        "1.2.3",
        "uses-sdk",
        "minSdkVersion",
        "targetSdkVersion",
        "application",
        "label",
        "Example",
        "uses-permission",
        "name",
        "android.permission.INTERNET",
        "activity",
        ".MainActivity",
    ];

    /// A manifest like aapt2's: attribute names are strings 1 to 16, and the resource map gives the `android:` ones
    /// their ids.
    fn manifest_bytes(label: (u8, u32)) -> Vec<u8> {
        let mut ids = vec![0u32; STRINGS.len()];
        ids[3] = ATTR_VERSION_CODE.0;
        ids[4] = ATTR_VERSION_NAME.0;
        ids[7] = ATTR_MIN_SDK.0;
        ids[8] = ATTR_TARGET_SDK.0;
        ids[10] = ATTR_LABEL.0;
        ids[13] = ATTR_NAME.0;
        build_axml(
            &STRINGS,
            &ids,
            &[
                (0, vec![(1, STRING, 2), (3, DECIMAL, 123), (4, STRING, 5)]),
                (6, vec![(7, DECIMAL, 24), (8, DECIMAL, 34)]),
                (9, vec![(10, label.0, label.1)]),
                (12, vec![(13, STRING, 14)]),
                (15, vec![(13, STRING, 16)]),
            ],
            false,
        )
    }

    fn zip_with(manifest: &[u8], extra: &[(&str, &[u8], bool)]) -> Vec<u8> {
        let mut members: Vec<(&str, &[u8], bool)> = vec![(MANIFEST, manifest, true)];
        members.extend_from_slice(extra);
        build_zip(&members)
    }

    fn report_of(bytes: &[u8]) -> Option<Report> {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("app.apk");
        std::fs::write(&path, bytes).unwrap();
        report(&path, crate::style::UNHURRIED)
    }

    fn fact(report: &Report, label: &str) -> String {
        report.facts.iter().find(|f| f.label == label).unwrap().value.clone()
    }

    /// The signing block: size, one pair per `(id, value length)`, size, magic.
    fn signing_block(pairs: &[(u32, usize)]) -> Vec<u8> {
        let mut body = Vec::new();
        for &(id, value) in pairs {
            body.extend((4 + value as u64).to_le_bytes());
            body.extend(id.to_le_bytes());
            body.extend(vec![0xAB; value]);
        }
        let size = body.len() as u64 + SIGNING_BLOCK_TAIL_BYTES;
        let mut block = size.to_le_bytes().to_vec();
        block.extend(body);
        block.extend(size.to_le_bytes());
        block.extend(SIGNING_BLOCK_MAGIC);
        block
    }

    /// The zip with `block` inserted before its central directory, and the end record's offset moved to match.
    fn with_block(zip: &[u8], block: &[u8]) -> Vec<u8> {
        let record = zip.windows(4).rposition(|w| w == EOCD_SIGNATURE).unwrap();
        let at = record + EOCD_DIRECTORY_OFFSET_AT;
        let directory = u32::from_le_bytes(zip[at..at + 4].try_into().unwrap()) as usize;
        let mut out = zip[..directory].to_vec();
        out.extend(block);
        out.extend(&zip[directory..]);
        let shifted = (directory + block.len()) as u32;
        let at = record + block.len() + EOCD_DIRECTORY_OFFSET_AT;
        out[at..at + 4].copy_from_slice(&shifted.to_le_bytes());
        out
    }

    #[test]
    fn a_manifest_gives_package_version_sdk_label_permissions_and_activities() {
        let zip = zip_with(&manifest_bytes((STRING, 11)), &[("META-INF/CERT.RSA", b"x", false), ("classes.dex", b"dex", true)]);
        let report = report_of(&zip).expect("an apk");
        assert_eq!(fact(&report, "Package"), "com.example.app");
        assert_eq!(fact(&report, "Version"), "1.2.3");
        assert_eq!(fact(&report, "Version code"), "123");
        assert_eq!(fact(&report, "Min SDK"), "24");
        assert_eq!(fact(&report, "Target SDK"), "34");
        assert_eq!(fact(&report, "App label"), "Example");
        assert_eq!(fact(&report, "Entries"), "3");
        assert_eq!(fact(&report, "Signing"), "v1");
        assert_eq!(report.sections[0].title, "Permissions (1)");
        assert_eq!(report.sections[0].rows[0].name, "android.permission.INTERNET");
        assert_eq!(report.sections[1].rows[0].name, "com.example.app.MainActivity");
        assert!(report.summary.unwrap().starts_with("com.example.app 1.2.3 · "));
    }

    #[test]
    fn a_label_that_is_a_resource_shows_as_the_reference() {
        let zip = zip_with(&manifest_bytes((REFERENCE, 0x7F0B_0001)), &[]);
        assert_eq!(fact(&report_of(&zip).unwrap(), "App label"), "@0x7F0B0001");
        assert_eq!(fact(&report_of(&zip).unwrap(), "Signing"), "None found");
    }

    #[test]
    fn signing_schemes_come_from_the_entries_and_the_signing_block() {
        let unsigned = zip_with(&manifest_bytes((STRING, 11)), &[]);
        let signed = with_block(&unsigned, &signing_block(&[(SCHEMES[0].0, 100), (SCHEMES[1].0, 40), (0x4272_6577, 200)]));
        assert_eq!(fact(&report_of(&signed).unwrap(), "Signing"), "v2, v3");
        let both = zip_with(&manifest_bytes((STRING, 11)), &[("META-INF/ANDROIDD.EC", b"x", false)]);
        let both = with_block(&both, &signing_block(&[(SCHEMES[2].0, 8)]));
        assert_eq!(fact(&report_of(&both).unwrap(), "Signing"), "v1, v3.1");
        let unknown = with_block(&unsigned, &signing_block(&[(0x1234_5678, 8)]));
        assert_eq!(fact(&report_of(&unknown).unwrap(), "Signing"), "Signing block (unknown scheme)");
        // Entries in a folder under META-INF, or other files there, aren't signatures.
        for name in ["META-INF/MANIFEST.MF", "META-INF/services/x.RSA", "assets/CERT.RSA", "META-INF/CERT.RSAX"] {
            assert!(!is_v1_signature(name), "{name}");
        }
        assert!(is_v1_signature("META-INF/cert.dsa"));
    }

    #[test]
    fn a_damaged_signing_block_is_not_a_signature_and_not_a_crash() {
        let zip = zip_with(&manifest_bytes((STRING, 11)), &[]);
        let block = signing_block(&[(SCHEMES[0].0, 16)]);
        let cases: Vec<(&str, Vec<u8>)> = vec![
            ("no block", zip.clone()),
            ("block", with_block(&zip, &block)),
            ("wrong magic", with_block(&zip, &[&block[..block.len() - 1], b"X".as_slice()].concat())),
            ("size mismatch", {
                let mut damaged = block.clone();
                damaged[0] ^= 0x01;
                with_block(&zip, &damaged)
            }),
            ("huge size", {
                let mut damaged = block.clone();
                let at = block.len() - 24;
                damaged[at..at + 8].copy_from_slice(&u64::MAX.to_le_bytes());
                with_block(&zip, &damaged)
            }),
            ("huge pair length", {
                let mut damaged = block.clone();
                damaged[8..16].copy_from_slice(&u64::MAX.to_le_bytes());
                with_block(&zip, &damaged)
            }),
            ("short pair", {
                let mut damaged = block.clone();
                damaged[8..16].copy_from_slice(&1u64.to_le_bytes());
                with_block(&zip, &damaged)
            }),
        ];
        for (name, bytes) in &cases {
            let ids = signing_block_ids(&mut Cursor::new(bytes));
            match *name {
                "block" => assert_eq!(ids, Some(vec![SCHEMES[0].0]), "{name}"),
                "no block" | "wrong magic" | "size mismatch" | "huge size" => assert_eq!(ids, None, "{name}"),
                _ => assert!(ids.is_none_or(|ids| ids.is_empty()), "{name}"),
            }
            // And the whole report still works on each.
            assert!(report_of(bytes).is_some(), "{name}");
        }
        // Truncations of the tail never panic.
        let signed = with_block(&zip, &block);
        for length in 0..signed.len() {
            let _ = signing_block_ids(&mut Cursor::new(&signed[..length]));
        }
    }

    #[test]
    fn many_pairs_are_read_to_the_cap() {
        let pairs = vec![(0x1111_1111u32, 0usize); MAX_SIGNING_PAIRS + 20];
        let zip = with_block(&zip_with(&manifest_bytes((STRING, 11)), &[]), &signing_block(&pairs));
        assert_eq!(signing_block_ids(&mut Cursor::new(zip)).unwrap().len(), MAX_SIGNING_PAIRS);
    }

    #[test]
    fn files_that_are_not_apks_are_refused() {
        let manifest = manifest_bytes((STRING, 11));
        assert!(report_of(b"").is_none());
        assert!(report_of(b"PK").is_none());
        assert!(report_of(&build_zip(&[("readme.txt", b"hi", false)])).is_none());
        // A manifest in text XML (not binary) and one cut short.
        assert!(report_of(&zip_with(b"<manifest/>", &[])).is_none());
        assert!(report_of(&zip_with(&manifest[..manifest.len() / 2], &[])).is_none());
        // Binary XML whose root isn't a manifest.
        let other = build_axml(&["other"], &[], &[(0, Vec::new())], true);
        assert!(report_of(&zip_with(&other, &[])).is_none());
    }

    #[test]
    fn long_lists_are_capped_and_counted() {
        let strings = ["manifest", "uses-permission", "name", "p"];
        let ids = [0, 0, ATTR_NAME.0, 0];
        let mut elements = vec![(0, Vec::new())];
        elements.extend((0..MAX_LISTED + 7).map(|_| (1, vec![(2, STRING, 3)])));
        let zip = zip_with(&build_axml(&strings, &ids, &elements, true), &[]);
        let report = report_of(&zip).unwrap();
        assert_eq!(report.sections[0].rows.len(), MAX_LISTED);
        assert_eq!(report.sections[0].note.as_deref(), Some("First 500 of 507 permissions"));
        assert_eq!(report.sections[0].title, "Permissions (507)");
    }

    #[test]
    fn class_names_are_completed_from_the_package() {
        assert_eq!(full_class_name(Some("a.b"), ".Main"), "a.b.Main");
        assert_eq!(full_class_name(Some("a.b"), "Main"), "a.b.Main");
        assert_eq!(full_class_name(Some("a.b"), "c.d.Main"), "c.d.Main");
        assert_eq!(full_class_name(None, ".Main"), ".Main");
    }

    #[test]
    fn an_obfuscated_manifest_is_still_read_through_its_resource_ids() {
        // Attribute names blanked: only the ids say which is which.
        let mut strings = STRINGS;
        for index in [3, 4, 7, 8, 10, 13] {
            strings[index] = "";
        }
        let mut ids = vec![0u32; STRINGS.len()];
        ids[3] = ATTR_VERSION_CODE.0;
        ids[13] = ATTR_NAME.0;
        let file = build_axml(&strings, &ids, &[(0, vec![(1, STRING, 2), (3, DECIMAL, 9)]), (12, vec![(13, STRING, 14)])], true);
        let manifest = Manifest::from_elements(&axml::parse(&file).unwrap()).unwrap();
        assert_eq!(manifest.version_code.as_deref(), Some("9"));
        assert_eq!(manifest.permissions, ["android.permission.INTERNET"]);
    }
}
