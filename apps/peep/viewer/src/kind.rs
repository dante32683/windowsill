//! Which viewer a file opens in: extension lists first, then a look at the first bytes for files the extension
//! doesn't settle.
use super::*;

pub(crate) const IMAGE: &[&str] = &[
    "png", "jpg", "jpeg", "jpe", "jfif", "gif", "bmp", "dib", "ico", "tif", "tiff", "webp", "heic", "heif", "avif", "jxr", "wdp",
    "dng", "cr2", "cr3", "nef", "arw", "orf", "rw2", "raf",
];
pub(crate) const MEDIA: &[&str] = &[
    "mp4", "m4v", "mov", "mkv", "webm", "avi", "wmv", "mpg", "mpeg", "ts", "m2ts", "mts", "3gp", "mp3", "m4a", "aac", "wav",
    "flac", "ogg", "oga", "opus", "wma", "aif", "aiff", "amr",
];
pub(crate) const AUDIO: &[&str] = &["mp3", "m4a", "aac", "wav", "flac", "ogg", "oga", "opus", "wma", "aif", "aiff", "amr"];
pub(crate) const MARKDOWN: &[&str] = &["md", "markdown", "mdown", "mkd", "mdx"];
/// 7z and RAR are listed by the system's tar.exe (see `archive/external.rs`); the rest are read in-process.
pub(crate) const ARCHIVE: &[&str] = &["zip", "jar", "nupkg", "vsix", "tar", "tgz", "gz", "7z", "rar"];
pub(crate) const TABLE: &[&str] = &["csv", "tsv", "tab"];
/// WOFF2 is left out: DirectWrite can unpack it but offers no output size cap (see `font.rs`).
pub(crate) const FONT: &[&str] = &["ttf", "otf", "ttc", "woff"];
/// Formats that are never text, so sniffing can skip reading them. They open in the hex view.
pub(crate) const BINARY: &[&str] =
    &["msi", "iso", "img", "bin", "pdb", "obj", "lib", "a", "class", "db", "sqlite", "psd", "blend", "stl", "3mf"];
/// Windows programs and libraries (`.mui` is a resource-only DLL).
pub(crate) const PROGRAM: &[&str] = &["exe", "dll", "sys", "efi", "ocx", "scr", "cpl", "drv", "mui"];
/// ELF and Mach-O files by extension; others are found by their first bytes (`native::has_native_magic`).
pub(crate) const NATIVE: &[&str] = &["elf", "so", "o", "axf", "ko", "dylib", "bundle"];
/// MSIX and APPX packages and bundles: zips that open as a package, or as a plain archive without a manifest.
pub(crate) const PACKAGE: &[&str] = &["msix", "appx", "msixbundle", "appxbundle"];
/// Intel HEX (firmware images). Files that aren't valid Intel HEX open as text.
pub(crate) const INTEL_HEX: &[&str] = &["hex", "ihex", "ihx"];
/// SQLite databases, when the file starts with the SQLite header; any other file with one of these names (a
/// Thumbs.db, a text file named `.sqlite3`) follows its content as before.
pub(crate) const SQLITE: &[&str] = &["sqlite", "sqlite3", "db"];
/// Certificates and certificate lists. A file with none in it (a PEM key, say) opens as text, or as hex.
pub(crate) const CERTIFICATE: &[&str] = &["cer", "crt", "der", "pem", "p7b", "p7s", "pfx", "p12"];
/// Android packages: zips that open with their manifest, or as a plain archive without a readable one.
pub(crate) const APK: &[&str] = &["apk"];
/// Left on the icon card on purpose: Office and OpenDocument files and the like (their previewers cost 50 to 150 MB
/// each) and WOFF2 (see `FONT`). A hex dump of any of them tells nobody anything. Every other binary file with no
/// viewer opens in the hex view.
pub(crate) const ICON_CARD: &[&str] = &[
    // Word, Excel, PowerPoint, Visio, Publisher, OneNote, Outlook, and Access, with their macro and template forms.
    "docx", "docm", "dotx", "dotm", "doc", "xlsx", "xlsm", "xlsb", "xltx", "xltm", "xls", "xlt", "pptx", "pptm", "ppsx", "potx",
    "potm", "ppt", "pps", "vsdx", "vsd", "one", "accdb", "mdb",
    // OpenDocument text, spreadsheets, presentations, drawings, and formulas, with their templates.
    "odt", "ods", "odp", "odg", "odf", "ott", "ots", "otp", "otg", //
    "woff2",
];
/// Extensions of Office files that other programs also use for text (`.dot` is Graphviz, `.pot` gettext, `.pub` an
/// SSH key, `.msg` a plain message): the icon card only when the file isn't text.
pub(crate) const ICON_CARD_IF_BINARY: &[&str] = &["dot", "pot", "pub", "msg"];

pub(crate) fn extension(path: &Path) -> String {
    path.extension().map(|e| e.to_string_lossy().to_lowercase()).unwrap_or_default()
}

pub fn is_audio(path: &Path) -> bool {
    AUDIO.contains(&extension(path).as_str())
}

// Existing text-classification budget: sample at most 8 KiB rather than reading the full file.
pub(crate) const TEXT_SNIFF_BYTES: usize = 8 * 1024;
// Unicode UTF-8 encodes a scalar in at most four bytes.
pub(crate) const UTF8_MAX_BYTES: usize = 4;
// Unicode byte-order marks identify UTF-16 (and UTF-32, in `text`) before its NUL bytes reach binary sniffing.
pub(crate) const UTF16_LE_BOM: &[u8] = &[0xFF, 0xFE];
pub(crate) const UTF16_BE_BOM: &[u8] = &[0xFE, 0xFF];
// Existing Windows-1252 heuristic tolerates fewer than 1% non-whitespace C0 controls.
pub(crate) const LATIN1_CONTROL_RATIO: usize = 100;
// ISO/IEC 13818-1 transport packets; M2TS adds a four-byte arrival timestamp.
pub(crate) const TS_PACKET_BYTES: usize = 188;
pub(crate) const M2TS_PREFIX_BYTES: usize = 4;
// The policy chosen on 2026-11-12 requires three sync bytes before treating .ts/.mts as video.
pub(crate) const TS_SNIFF_PACKETS: usize = 3;
pub(crate) const TS_SYNC_BYTE: u8 = 0x47;
pub(crate) const TS_SNIFF_BYTES: usize = (TS_PACKET_BYTES + M2TS_PREFIX_BYTES) * TS_SNIFF_PACKETS;

pub(crate) fn transport_stream(head: &[u8]) -> bool {
    [0, M2TS_PREFIX_BYTES].into_iter().any(|prefix| {
        let packet = TS_PACKET_BYTES + prefix;
        (0..TS_SNIFF_PACKETS).all(|i| head.get(prefix + i * packet) == Some(&TS_SYNC_BYTE))
    })
}

pub(crate) fn file_is_transport_stream(path: &Path) -> bool {
    use std::io::Read;
    let mut head = Vec::with_capacity(TS_SNIFF_BYTES);
    let Ok(file) = std::fs::File::open(path) else { return false };
    if file.take(TS_SNIFF_BYTES as u64).read_to_end(&mut head).is_err() {
        return false;
    }
    transport_stream(&head)
}

/// Text is anything whose first 8 KB has no NUL byte and decodes as UTF-8, or is UTF-16 (a mark, or the
/// zero-byte pattern of mostly ASCII text).
pub fn looks_like_text(head: &[u8]) -> bool {
    if head.starts_with(&text::UTF32_BE_BOM) {
        return true;
    }
    if head.starts_with(UTF16_LE_BOM) || head.starts_with(UTF16_BE_BOM) || text::utf16_without_bom(head).is_some() {
        return true;
    }
    if head.contains(&0) {
        return false;
    }
    match std::str::from_utf8(head) {
        Ok(_) => true,
        // A multi-byte character cut off at the end of the sample is still text.
        Err(e) => e.error_len().is_none() || head.len() - e.valid_up_to() > UTF8_MAX_BYTES && latin1_text(head),
    }
}

/// Older text files are often Windows-1252: mostly printable ASCII with a few high bytes.
pub(crate) fn latin1_text(head: &[u8]) -> bool {
    let odd = head.iter().filter(|&&b| b < b'\t' || (b'\r' + 1..b' ').contains(&b)).count();
    odd * LATIN1_CONTROL_RATIO < head.len().max(1)
}

pub fn kind_of(path: &Path) -> Kind {
    if path.is_dir() {
        return Kind::Folder;
    }
    let ext = extension(path);
    let ext = ext.as_str();
    if IMAGE.contains(&ext) {
        Kind::Image
    } else if ext == "svg" || ext == "svgz" {
        Kind::Svg
    } else if ext == "pdf" {
        Kind::Pdf
    } else if matches!(ext, "ts" | "mts") {
        if file_is_transport_stream(path) { Kind::Media } else { Kind::Text }
    } else if MEDIA.contains(&ext) {
        Kind::Media
    } else if MARKDOWN.contains(&ext) {
        Kind::Markdown
    } else if ARCHIVE.contains(&ext) {
        Kind::Archive
    } else if TABLE.contains(&ext) {
        Kind::Table
    } else if FONT.contains(&ext) {
        Kind::Font
    } else if PROGRAM.contains(&ext) {
        Kind::Program
    } else if NATIVE.contains(&ext) {
        Kind::Object
    } else if PACKAGE.contains(&ext) {
        Kind::Package
    } else if INTEL_HEX.contains(&ext) {
        Kind::IntelHex
    } else if APK.contains(&ext) {
        Kind::Apk
    } else if CERTIFICATE.contains(&ext) {
        Kind::Certificate
    } else if SQLITE.contains(&ext) && has_sqlite_header(path) {
        Kind::Sqlite
    } else if ICON_CARD.contains(&ext) {
        Kind::Other
    } else if ICON_CARD_IF_BINARY.contains(&ext) {
        if sniff(path) == Kind::Text { Kind::Text } else { Kind::Other }
    } else if BINARY.contains(&ext) {
        Kind::Hex
    } else {
        sniff(path)
    }
}

/// The kind of a file with no recognized extension, from its first bytes: text, an ELF or Mach-O file (a library
/// named `libc.so.6` or a program with no extension), or else the hex view.
pub(crate) fn sniff(path: &Path) -> Kind {
    let mut head = [0u8; TEXT_SNIFF_BYTES];
    let Ok(n) = std::fs::File::open(path).and_then(|mut f| std::io::Read::read(&mut f, &mut head)) else {
        return Kind::Hex;
    };
    let head = &head[..n];
    if looks_like_text(head) {
        Kind::Text
    } else if native::has_native_magic(head) {
        Kind::Object
    } else {
        Kind::Hex
    }
}

/// Whether the file starts with SQLite's 16-byte header string.
pub(crate) fn has_sqlite_header(path: &Path) -> bool {
    use std::io::Read;
    let mut head = [0u8; sqlite::MAGIC.len()];
    std::fs::File::open(path).and_then(|mut file| file.read_exact(&mut head)).is_ok() && head == *sqlite::MAGIC
}

/// What a file opens as when its format's viewer refused it: text when it is text (a hex dump pasted into a `.hex`
/// file, a PEM key in a `.pem`), and otherwise its bytes (a firmware blob named `.hex`).
pub(crate) fn after_refusal(path: &Path) -> Kind {
    if sniff(path) == Kind::Text { Kind::Text } else { Kind::Hex }
}
