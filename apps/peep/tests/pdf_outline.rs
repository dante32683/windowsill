//! Peep's exe as the PDF outline reader (`peep read-pdf-outline`, `peep_viewer::pdf_outline`): a real outline comes
//! back, and files that would have crashed or swamped Peep when the read ran in its own process now fail in the
//! child, with no Contents and a reason for the log.

use peep_viewer::pdf_outline::{Entry, check_presence, read_in_child};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// Peep's exe, which Cargo builds for this test.
const PEEP: &str = env!("CARGO_BIN_EXE_peep");
/// Every positive wait in a test takes this bound: it exists only to end a hang, so it is long enough for a loaded
/// gate machine (`docs/testing.md`, intro). The same name and value as `peep_viewer::style::UNHURRIED`, which this
/// integration crate can't see (it is `cfg(test)`). A read here ends by the reader's 5 s deadline well before it.
const UNHURRIED: Duration = Duration::from_secs(60);

/// A PDF of `objects` (object 1 is the catalog), with a correct cross-reference table.
fn pdf(objects: &[String]) -> Vec<u8> {
    let mut out = b"%PDF-1.7\n".to_vec();
    let mut offsets = Vec::new();
    for (i, body) in objects.iter().enumerate() {
        offsets.push(out.len());
        out.extend_from_slice(format!("{} 0 obj\n{body}\nendobj\n", i + 1).as_bytes());
    }
    let xref = out.len();
    out.extend_from_slice(format!("xref\n0 {}\n0000000000 65535 f \n", objects.len() + 1).as_bytes());
    for offset in offsets {
        out.extend_from_slice(format!("{offset:010} 00000 n \n").as_bytes());
    }
    let trailer = format!("trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n", objects.len() + 1);
    out.extend_from_slice(trailer.as_bytes());
    out
}

/// Two pages and a two-chapter outline, plus `extra` objects from number 8 on.
fn outlined(extra: &[String]) -> Vec<u8> {
    let mut objects: Vec<String> = [
        "<< /Type /Catalog /Pages 2 0 R /Outlines 4 0 R >>",
        "<< /Type /Pages /Kids [3 0 R 5 0 R] /Count 2 >>",
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] >>",
        "<< /Type /Outlines /First 6 0 R /Last 7 0 R /Count 2 >>",
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] >>",
        "<< /Title (Chapter 1) /Parent 4 0 R /Next 7 0 R /Dest [3 0 R /Fit] >>",
        "<< /Title (Chapter 2) /Parent 4 0 R /Prev 6 0 R /Dest [5 0 R /Fit] >>",
    ]
    .map(String::from)
    .to_vec();
    objects.extend_from_slice(extra);
    pdf(&objects)
}

fn write(dir: &Path, name: &str, bytes: &[u8]) -> PathBuf {
    let path = dir.join(name);
    std::fs::write(&path, bytes).unwrap();
    path
}

/// A fresh folder for this test's files, removed when it drops.
struct Folder(PathBuf);

impl Folder {
    fn new(test: &str) -> Folder {
        let dir = std::env::temp_dir().join(format!("peep-outline-{test}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        Folder(dir)
    }
}

impl Drop for Folder {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn read(path: &Path) -> (Vec<Entry>, String, Duration) {
    let started = Instant::now();
    let (entries, note) = read_in_child(Path::new(PEEP), path, 2);
    (entries, note, started.elapsed())
}

/// Whether a child on the lowered token can start here. Off the interactive window station (the gate's SSH session)
/// it can't, and every read must then say so and give no Contents, never fall back to Peep's own token: true when
/// that held for `note` and `entries`, so the caller has nothing more to check.
fn unavailable_here(entries: &[Entry], note: &str) -> bool {
    if sill::low_rights::interactive_window_station() {
        return false;
    }
    assert!(entries.is_empty(), "{note}");
    assert!(note.contains("couldn't start on its lowered token"), "{note}");
    true
}

#[test]
fn the_child_reads_a_real_outline() {
    let folder = Folder::new("real");
    let path = write(&folder.0, "outlined.pdf", &outlined(&[]));
    let (entries, note, _) = read(&path);
    if unavailable_here(&entries, &note) {
        return;
    }
    let titles: Vec<(&str, u8, u32)> = entries.iter().map(|e| (e.title.as_str(), e.depth, e.page)).collect();
    assert_eq!(titles, [("Chapter 1", 0, 0), ("Chapter 2", 0, 1)], "{note}");
    assert!(note.starts_with("pdf contents: 2 entries (read in "), "{note}");
}

#[test]
fn a_file_that_isnt_a_pdf_gives_a_reason() {
    let folder = Folder::new("junk");
    let path = write(&folder.0, "junk.pdf", b"%PDF-1.7\nnot a pdf at all");
    let (entries, note, _) = read(&path);
    if unavailable_here(&entries, &note) {
        return;
    }
    assert!(entries.is_empty());
    assert!(note.contains("couldn't read the PDF"), "{note}");
}

/// One 24 MB array of zeros: `lopdf` builds every element as an object before any filter sees it, several GiB in all,
/// which used to happen inside Peep. The lazy reader never reads an object the outline doesn't name, so the outline
/// still reads. A file it can't follow as written (here its `startxref` is wrong) goes to `lopdf`'s whole-file load,
/// and there the child's memory limit ends the read instead, and the outline is simply missing.
#[test]
fn a_huge_array_fails_in_the_child_not_in_peep() {
    let folder = Folder::new("array");
    let zeros = format!("[{}]", "0 ".repeat(12 << 20));
    let bytes = outlined(&[zeros]);
    let path = write(&folder.0, "array.pdf", &bytes);
    let (entries, note, _) = read(&path);
    if unavailable_here(&entries, &note) {
        return;
    }
    assert_eq!(entries.len(), 2, "{note}");
    assert!(note.contains("objects read on demand"), "{note}");
    let mark = bytes.windows(10).rposition(|w| w == b"startxref\n").unwrap() + 10;
    let mut broken = bytes[..mark].to_vec();
    broken.extend_from_slice(b"9\n%%EOF\n");
    let path = write(&folder.0, "broken-array.pdf", &broken);
    let (entries, note, took) = read(&path);
    assert!(entries.is_empty(), "{note}");
    assert!(note.contains("ended without an answer") || note.contains("took over"), "{note}");
    assert!(took < UNHURRIED, "{took:?}");
}

/// Reads the outline of each PDF named in `PEEP_OUTLINE_MEASURE` (separated by `;`) and prints the log line, which
/// holds the time from the request to the answer and the child's peak memory (the numbers in `docs/performance.md`),
/// with the outline's depth and its first top-level entries to check against the book.
#[test]
#[ignore = "a measurement: set PEEP_OUTLINE_MEASURE and run with --ignored --nocapture"]
fn measure() {
    let paths = std::env::var("PEEP_OUTLINE_MEASURE").expect("PEEP_OUTLINE_MEASURE names the PDFs");
    for path in paths.split(';').filter(|p| !p.is_empty()) {
        let size = std::fs::metadata(path).map_or(0, |m| m.len());
        // A page count past any real document, so no entry is dropped for it.
        let (entries, note) = read_in_child(Path::new(PEEP), Path::new(path), u32::MAX as usize);
        // Twice: the first may find the file cold.
        println!("{path}: presence {}; again {}", check_presence(Path::new(path)), check_presence(Path::new(path)));
        let depth = entries.iter().map(|e| e.depth + 1).max().unwrap_or(0);
        println!("{path} ({:.1} MiB): {} entries, {depth} levels; {note}", size as f64 / f64::from(1 << 20), entries.len());
        for entry in entries.iter().filter(|e| e.depth == 0).take(6) {
            println!("    page {}: {}", entry.page + 1, entry.title);
        }
    }
}
