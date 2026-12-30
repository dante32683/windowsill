//! MSIX and APPX packages and bundles (`.msix`, `.appx`, `.msixbundle`, `.appxbundle`): identity, publisher,
//! version, architecture, capabilities, and the file list, from the manifest inside the zip.
//!
//! The zip is read like the archive viewer's (central directory only); the manifest is the one member read, under
//! a size cap, and parsed with `roxmltree` without DTDs. A file with no readable manifest is no package: the
//! caller shows it as a plain archive.

use crate::{
    Gfx, Kind,
    archive::{
        self,
        package::{self as zip_package, Package},
    },
    details::{Details, Fact, Report, Row, Section, cut_note},
    facts, gfx,
};
use roxmltree::{Document, Node, ParsingOptions};
use std::{path::Path, time::Duration};
use windows::core::Result;

/// The manifest names, in the order they are looked for: a package's, then a bundle's.
const MANIFESTS: [&str; 2] = ["AppxManifest.xml", "AppxMetadata/AppxBundleManifest.xml"];
/// Elements read from a manifest, a limit well above a real one's (a few hundred).
const MAX_MANIFEST_NODES: u32 = 50_000;
const MAX_CAPABILITIES: usize = 200;
const MAX_ARCHITECTURES: usize = 16;
/// A name in a manifest is cut here by `Details`' own cleaning (`details::clean`); this only bounds the copy.
const MAX_VALUE_CHARS: usize = 512;
/// The namespace of restricted capabilities (`rescap:Capability`), as opposed to general ones.
const RESTRICTED_NAMESPACE: &str = "restrictedcapabilities";
/// Shown when the zip stopped short without saying how many entries it holds.
const CUT_NOTE: &str = "Only part of this package's file list is shown";
/// A `DisplayName` that points into the package's resources (`ms-resource:AppName`) can't be resolved here.
const RESOURCE_REFERENCE: &str = "ms-resource:";

pub(crate) fn open(gfx: &Gfx, path: &Path) -> Result<Details> {
    let report = report(path, archive::READ_TIME).ok_or_else(windows::core::Error::empty)?;
    Details::new(gfx, report)
}

/// The report for `path`, its zip directory read for at most `time`, or None when it isn't a zip with a manifest
/// this can read.
fn report(path: &Path, time: Duration) -> Option<Report> {
    let size = std::fs::metadata(path).ok()?.len();
    let package = zip_package::read(path, &MANIFESTS, time).ok()?;
    let manifest = std::str::from_utf8(package.manifest.as_deref()?).ok()?;
    let manifest = manifest.strip_prefix('\u{FEFF}').unwrap_or(manifest);
    let info = parse_manifest(manifest)?;
    let summary = facts::join([
        Some(join_words([info.name.clone(), info.version.clone()])).filter(|text| !text.is_empty()),
        Some(gfx::bytes(size)),
    ]);
    let facts = vec![
        Fact::or_dash("Display name", info.display_name),
        Fact::or_dash("Identity", info.name),
        Fact::or_dash("Publisher", info.publisher),
        Fact::or_dash("Version", info.version),
        Fact::or_dash("Architecture", info.architecture),
    ];
    Some(Report {
        kind: Kind::Package,
        summary,
        facts,
        sections: vec![capabilities(info.capabilities), files(package)],
        late: None,
    })
}

fn join_words<const N: usize>(words: [Option<String>; N]) -> String {
    words.into_iter().flatten().collect::<Vec<_>>().join(" ")
}

#[derive(Default, Debug, PartialEq)]
struct Manifest {
    display_name: Option<String>,
    name: Option<String>,
    publisher: Option<String>,
    version: Option<String>,
    architecture: Option<String>,
    /// (capability name, kind) in manifest order.
    capabilities: Vec<(String, &'static str)>,
}

fn limited(text: &str) -> String {
    text.chars().take(MAX_VALUE_CHARS).collect()
}

fn attribute(node: Node, name: &str) -> Option<String> {
    node.attribute(name).map(limited).filter(|value| !value.is_empty())
}

fn child<'a, 'input>(node: Node<'a, 'input>, name: &str) -> Option<Node<'a, 'input>> {
    node.children().find(|child| child.is_element() && child.tag_name().name() == name)
}

/// Reads a package manifest (`Package`) or a bundle manifest (`Bundle`). None for any other XML or damage.
fn parse_manifest(text: &str) -> Option<Manifest> {
    let options = ParsingOptions { allow_dtd: false, nodes_limit: MAX_MANIFEST_NODES, ..ParsingOptions::default() };
    let document = Document::parse_with_options(text, options).ok()?;
    let root = document.root_element();
    let identity = child(root, "Identity");
    let mut manifest = Manifest {
        name: identity.and_then(|node| attribute(node, "Name")),
        publisher: identity.and_then(|node| attribute(node, "Publisher")),
        version: identity.and_then(|node| attribute(node, "Version")),
        architecture: identity.and_then(|node| attribute(node, "ProcessorArchitecture")),
        ..Manifest::default()
    };
    match root.tag_name().name() {
        "Package" => {
            manifest.display_name = child(root, "Properties")
                .and_then(|properties| child(properties, "DisplayName"))
                .and_then(|node| node.text())
                .map(|text| limited(text.trim()))
                .filter(|text| !text.is_empty() && !text.starts_with(RESOURCE_REFERENCE));
            if let Some(capabilities) = child(root, "Capabilities") {
                for node in capabilities.children().filter(|node| node.is_element()).take(MAX_CAPABILITIES) {
                    let Some(name) = attribute(node, "Name") else { continue };
                    let kind = match node.tag_name().name() {
                        "DeviceCapability" => "Device",
                        _ if node.tag_name().namespace().is_some_and(|uri| uri.contains(RESTRICTED_NAMESPACE)) => "Restricted",
                        _ => "General",
                    };
                    manifest.capabilities.push((name, kind));
                }
            }
        }
        "Bundle" => manifest.architecture = bundle_architectures(root),
        _ => return None,
    }
    Some(manifest)
}

/// The architectures of a bundle's application packages, each once: `x64, arm64`.
fn bundle_architectures(root: Node) -> Option<String> {
    let packages = child(root, "Packages")?;
    let mut seen: Vec<String> = Vec::new();
    for package in packages.children().filter(|node| node.is_element() && node.tag_name().name() == "Package") {
        // Resource packages (languages, scales) have no architecture of their own worth listing.
        if package.attribute("Type").is_some_and(|kind| !kind.eq_ignore_ascii_case("application")) {
            continue;
        }
        if let Some(architecture) = attribute(package, "Architecture")
            && !seen.contains(&architecture)
            && seen.len() < MAX_ARCHITECTURES
        {
            seen.push(architecture);
        }
    }
    (!seen.is_empty()).then(|| seen.join(", "))
}

fn capabilities(rows: Vec<(String, &'static str)>) -> Section {
    let mut section = Section::new(format!("Capabilities ({})", rows.len()), "No capabilities");
    section.columns = ["", "Kind"];
    section.rows = rows.into_iter().map(|(name, kind)| Row::new(name).cols("", kind)).collect();
    section
}

fn files(package: Package) -> Section {
    let shown = package.files.len();
    let mut section = Section::new(format!("Files ({})", facts::group(shown as u64)), "No files");
    section.columns = ["", "Size"];
    section.rows =
        package.files.into_iter().map(|(path, size)| Row::new(path).cols("", size.map(gfx::bytes).unwrap_or_default())).collect();
    // The zip's own count includes folders, so it is only a lower bound on the files cut: say "more" then.
    section.note = match package.total {
        Some(total) if package.cut && (total as usize) > shown => cut_note(shown, total as usize, "entries"),
        _ if package.cut => Some(CUT_NOTE.to_owned()),
        _ => None,
    };
    section
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::archive::package::test_zip::build;

    const PACKAGE: &str = r#"<?xml version="1.0" encoding="utf-8"?>
<Package xmlns="http://schemas.microsoft.com/appx/manifest/foundation/windows10"
         xmlns:rescap="http://schemas.microsoft.com/appx/manifest/foundation/windows10/restrictedcapabilities">
  <Identity Name="Contoso.Notes" Publisher="CN=Contoso, O=Contoso Ltd" Version="2.4.6.0" ProcessorArchitecture="x64" />
  <Properties><DisplayName>Contoso Notes</DisplayName><PublisherDisplayName>Contoso</PublisherDisplayName></Properties>
  <Capabilities>
    <Capability Name="internetClient" />
    <rescap:Capability Name="runFullTrust" />
    <DeviceCapability Name="microphone" />
  </Capabilities>
</Package>"#;

    const BUNDLE: &str = r#"<Bundle xmlns="http://schemas.microsoft.com/appx/2013/bundle">
  <Identity Name="Contoso.Notes" Publisher="CN=Contoso" Version="2.4.6.0" />
  <Packages>
    <Package Type="application" Version="2.4.6.0" Architecture="x64" FileName="n_x64.msix" Offset="1" Size="2" />
    <Package Type="application" Version="2.4.6.0" Architecture="arm64" FileName="n_arm64.msix" Offset="1" Size="2" />
    <Package Type="application" Version="2.4.6.0" Architecture="x64" FileName="n_x64b.msix" Offset="1" Size="2" />
    <Package Type="resource" Version="2.4.6.0" Architecture="neutral" FileName="n_fr.msix" Offset="1" Size="2" />
  </Packages>
</Bundle>"#;

    #[test]
    fn a_package_manifest_gives_its_identity_and_capabilities() {
        let manifest = parse_manifest(PACKAGE).unwrap();
        assert_eq!(manifest.display_name.as_deref(), Some("Contoso Notes"));
        assert_eq!(manifest.name.as_deref(), Some("Contoso.Notes"));
        assert_eq!(manifest.publisher.as_deref(), Some("CN=Contoso, O=Contoso Ltd"));
        assert_eq!(manifest.version.as_deref(), Some("2.4.6.0"));
        assert_eq!(manifest.architecture.as_deref(), Some("x64"));
        assert_eq!(
            manifest.capabilities,
            [
                ("internetClient".to_owned(), "General"),
                ("runFullTrust".to_owned(), "Restricted"),
                ("microphone".to_owned(), "Device")
            ]
        );
    }

    #[test]
    fn a_bundle_manifest_lists_each_application_architecture_once() {
        let manifest = parse_manifest(BUNDLE).unwrap();
        assert_eq!(manifest.name.as_deref(), Some("Contoso.Notes"));
        assert_eq!(manifest.architecture.as_deref(), Some("x64, arm64"));
        assert_eq!(manifest.display_name, None);
    }

    #[test]
    fn a_resource_reference_is_not_shown_as_a_name() {
        let xml = PACKAGE.replace("Contoso Notes", "ms-resource:AppName");
        assert_eq!(parse_manifest(&xml).unwrap().display_name, None);
    }

    #[test]
    fn xml_that_is_not_a_manifest_is_refused() {
        assert_eq!(parse_manifest("<html/>"), None);
        assert_eq!(parse_manifest(""), None);
        assert_eq!(parse_manifest("<Package"), None);
        // A manifest with nothing in it still parses, with dashes for what is missing.
        assert_eq!(parse_manifest("<Package/>"), Some(Manifest::default()));
    }

    #[test]
    fn dtds_and_huge_documents_are_refused() {
        let bomb = r#"<!DOCTYPE Package [<!ENTITY a "aaaaaaaaaa"><!ENTITY b "&a;&a;&a;&a;&a;&a;&a;&a;&a;&a;">]><Package><Properties><DisplayName>&b;</DisplayName></Properties></Package>"#;
        assert_eq!(parse_manifest(bomb), None);
        let many = format!("<Package><Capabilities>{}</Capabilities></Package>", "<Capability Name=\"x\"/>".repeat(100_000));
        assert_eq!(parse_manifest(&many), None);
        let capped = format!(
            "<Package><Capabilities>{}</Capabilities></Package>",
            "<Capability Name=\"x\"/>".repeat(MAX_CAPABILITIES * 2)
        );
        assert_eq!(parse_manifest(&capped).unwrap().capabilities.len(), MAX_CAPABILITIES);
    }

    #[test]
    fn long_values_are_cut() {
        let xml = format!("<Package><Identity Name=\"{}\"/></Package>", "n".repeat(10_000));
        assert_eq!(parse_manifest(&xml).unwrap().name.unwrap().chars().count(), MAX_VALUE_CHARS);
    }

    fn report_of(bytes: &[u8], name: &str) -> Option<Report> {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(name);
        std::fs::write(&path, bytes).unwrap();
        let report = report(&path, crate::style::UNHURRIED);
        std::fs::remove_file(path).unwrap();
        report
    }

    #[test]
    fn a_built_package_shows_facts_capabilities_and_files() {
        let zip = build(&[
            ("AppxManifest.xml", PACKAGE.as_bytes(), true),
            ("Assets/logo.png", &[1; 2048], false),
            ("app.exe", b"MZ", true),
        ]);
        let report = report_of(&zip, "notes.msix").expect("a package with a manifest");
        let fact = |label: &str| report.facts.iter().find(|f| f.label == label).unwrap().value.clone();
        assert_eq!(fact("Display name"), "Contoso Notes");
        assert_eq!(fact("Identity"), "Contoso.Notes");
        assert_eq!(fact("Version"), "2.4.6.0");
        assert_eq!(fact("Architecture"), "x64");
        assert_eq!(report.sections[0].title, "Capabilities (3)");
        assert_eq!(report.sections[0].rows[1].cols[1], "Restricted");
        assert_eq!(report.sections[1].title, "Files (3)");
        assert_eq!(report.sections[1].rows[1].name, "Assets/logo.png");
        assert!(report.summary.unwrap().starts_with("Contoso.Notes 2.4.6.0 · "));
    }

    #[test]
    fn a_bundle_is_read_from_its_metadata_folder() {
        let zip = build(&[("AppxMetadata/AppxBundleManifest.xml", BUNDLE.as_bytes(), true), ("n_x64.msix", b"zip", false)]);
        let report = report_of(&zip, "notes.msixbundle").expect("a bundle with a manifest");
        assert_eq!(report.facts.iter().find(|f| f.label == "Architecture").unwrap().value, "x64, arm64");
    }

    #[test]
    fn zips_without_a_readable_manifest_are_not_packages() {
        assert!(report_of(&build(&[("readme.txt", b"hi", false)]), "plain.msix").is_none());
        assert!(report_of(&build(&[("AppxManifest.xml", b"<Package", false)]), "broken.msix").is_none());
        assert!(report_of(&build(&[("AppxManifest.xml", &[0xFF, 0xFE, 0x00], false)]), "utf16.msix").is_none());
        assert!(report_of(b"PK", "tiny.msix").is_none());
        assert!(report_of(b"", "empty.msix").is_none());
    }
}
