//! Which PDFs open with their Contents pinned (`pdf/contents.rs`; `apps/peep/docs/design.md`, PDF contents): a PDF
//! pinned once opens pinned next time, and every other PDF opens unpinned. Only Peep remembers: it names the file at
//! startup (`enable`), and a host that doesn't (Scout, Stash, which show no Contents) remembers nothing.
//!
//! The file is plain text, one full path per line, newest last, at most `MAX_PINNED` of them: the oldest drop off.
//! It is read once, on the first PDF's load worker (`pdf::open`), so the first page never waits on it, and kept in
//! memory for the process (at most `MAX_PINNED` paths). A change is written on a short-lived thread, which reads the
//! file again and applies this process's changes to it in order before writing it whole through
//! `sill::file::write_atomic`: the resident and a one-shot `peep view` both remember pins without either undoing the
//! other's, unless both write in the same instant (nothing locks across processes, and the last write would drop the
//! other's one change). A crash leaves the old list or the new one, never half of one. Paths match without regard to
//! case, as Windows' file names do. A renamed or moved PDF is another path, so it opens unpinned; its old line ages
//! out.
use std::{
    io::Read,
    path::{Path, PathBuf},
    sync::{Mutex, MutexGuard, OnceLock},
};

/// The most PDFs remembered as pinned. Far more than the textbooks open in a term, and a few tens of KB at most.
pub const MAX_PINNED: usize = 256;
/// The most of the file read: `MAX_PINNED` long paths with room to spare. A bigger file is someone else's, and is
/// read as empty (the next pin rewrites it).
const MAX_FILE_BYTES: u64 = 1024 * 1024;
/// The file's first line, for whoever opens it. Lines starting with `#` are skipped (a full path never does).
const HEADER: &str = "# Peep: PDFs that open with Contents pinned, newest last";

static FILE: OnceLock<PathBuf> = OnceLock::new();
/// The remembered paths, newest last, once read: the file as last read or written, with this process's changes since.
static PINS: Mutex<Option<Vec<String>>> = Mutex::new(None);
/// This process's changes not yet written, oldest first (path, pinned). Taken after `PINS` when both are held.
static PENDING: Mutex<Vec<(String, bool)>> = Mutex::new(Vec::new());
/// Held by the thread writing the file, so writes go one at a time and in order.
static WRITING: Mutex<()> = Mutex::new(());

/// Remembers pins in `file` for this process.
pub fn enable(file: PathBuf) {
    let _ = FILE.set(file);
}

/// Locks `mutex`. A panic elsewhere while it was held leaves its value whole: each change to it is one call.
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Whether the PDF at `path` was pinned when last shown. The first call reads the file (the load worker's, off the UI
/// thread). False in a host that remembers nothing.
pub(crate) fn is_pinned(path: &Path) -> bool {
    let (Some(file), Some(key)) = (FILE.get(), path.to_str()) else { return false };
    if let Some(list) = lock(&PINS).as_ref() {
        return list.iter().any(|kept| same(kept, key));
    }
    // Read without the lock, so a slow disk never holds up a pin on the UI thread; a list another thread stored
    // meanwhile wins.
    let loaded = load(file);
    let mut pins = lock(&PINS);
    let list = pins.get_or_insert_with(|| with_pending(loaded));
    list.iter().any(|kept| same(kept, key))
}

/// Remembers the PDF at `path` as pinned or not, and writes the file on a thread of its own.
pub(crate) fn set_pinned(path: &Path, pinned: bool) {
    let Some(key) = path.to_str() else { return };
    if FILE.get().is_none() {
        return;
    }
    {
        let mut pins = lock(&PINS);
        if let Some(list) = pins.as_mut() {
            remember(list, key, pinned);
        }
        lock(&PENDING).push((key.to_owned(), pinned));
    }
    let spawned = std::thread::Builder::new().name("peep-pdf-pins".into()).spawn(write_pending);
    if let Err(error) = spawned {
        crate::pdf_outline::log(&format!("pdf contents: couldn't remember the pin ({error})"));
    }
}

/// `list` with the changes not yet written applied, oldest first. Called with `PINS` held.
fn with_pending(mut list: Vec<String>) -> Vec<String> {
    apply(&mut list, &lock(&PENDING));
    list
}

/// Applies `changes` (path, pinned) to `list`, oldest first.
fn apply(list: &mut Vec<String>, changes: &[(String, bool)]) {
    for (key, pinned) in changes {
        remember(list, key, *pinned);
    }
}

/// Writes the changes not yet written: reads the file as it is now (another Peep process may have changed it),
/// applies them in order, and writes it whole. The memory list becomes the result, so this process also learns the
/// other's pins. A failed write keeps the changes for the next one.
fn write_pending() {
    let Some(file) = FILE.get() else { return };
    let _writing = lock(&WRITING);
    let changes = std::mem::take(&mut *lock(&PENDING));
    if changes.is_empty() {
        return; // An earlier thread wrote them.
    }
    let mut list = load(file);
    apply(&mut list, &changes);
    if let Some(folder) = file.parent() {
        let _ = std::fs::create_dir_all(folder);
    }
    match sill::file::write_bytes_atomic(file, render(&list).as_bytes()) {
        Ok(()) => {
            let mut pins = lock(&PINS);
            *pins = Some(with_pending(list));
        }
        Err(error) => {
            crate::pdf_outline::log(&format!("pdf contents: couldn't remember the pin ({error})"));
            lock(&PENDING).splice(0..0, changes);
        }
    }
}

/// The paths in the file at `file`; none when it is missing, too big, or not text.
fn load(file: &Path) -> Vec<String> {
    let mut text = String::new();
    let read = std::fs::File::open(file).and_then(|f| f.take(MAX_FILE_BYTES + 1).read_to_string(&mut text));
    match read {
        Ok(n) if (n as u64) <= MAX_FILE_BYTES => parse(&text),
        _ => Vec::new(),
    }
}

/// The paths in `text`, newest last: blank and `#` lines skipped, a repeat kept at its newest place, and only the
/// newest `MAX_PINNED`.
fn parse(text: &str) -> Vec<String> {
    let mut list = Vec::new();
    for line in text.lines().map(str::trim).filter(|line| !line.is_empty() && !line.starts_with('#')) {
        remember(&mut list, line, true);
    }
    list
}

/// Puts `key` at the newest end of `list` (dropping the oldest past `MAX_PINNED`), or takes it out.
fn remember(list: &mut Vec<String>, key: &str, pinned: bool) {
    list.retain(|kept| !same(kept, key));
    if pinned {
        list.push(key.to_owned());
        let over = list.len().saturating_sub(MAX_PINNED);
        list.drain(..over);
    }
}

fn render(list: &[String]) -> String {
    let mut text = String::from(HEADER);
    text.push('\n');
    for path in list {
        text.push_str(path);
        text.push('\n');
    }
    text
}

/// Windows' file names match without regard to case. Paths compare as given: an 8.3 name, a `\\?\` prefix, or a
/// mapped drive and its UNC path count as other files. The ASCII check alone answers most paths without allocating;
/// `to_lowercase` catches the rest (accented and other non-ASCII names).
fn same(a: &str, b: &str) -> bool {
    a.eq_ignore_ascii_case(b) || a.to_lowercase() == b.to_lowercase()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_pin_goes_newest_and_an_unpin_comes_out() {
        let mut list = Vec::new();
        remember(&mut list, r"C:\a.pdf", true);
        remember(&mut list, r"C:\b.pdf", true);
        remember(&mut list, r"c:\A.PDF", true);
        assert_eq!(list, [r"C:\b.pdf", r"c:\A.PDF"], "a repeat moves to the newest end, whatever its case");
        remember(&mut list, r"C:\B.pdf", false);
        assert_eq!(list, [r"c:\A.PDF"]);
        remember(&mut list, r"C:\never.pdf", false);
        assert_eq!(list, [r"c:\A.PDF"], "unpinning a file never pinned changes nothing");
    }

    #[test]
    fn only_the_newest_are_kept() {
        let mut list = Vec::new();
        for i in 0..MAX_PINNED + 10 {
            remember(&mut list, &format!(r"C:\{i}.pdf"), true);
        }
        assert_eq!(list.len(), MAX_PINNED);
        assert_eq!(list[0], r"C:\10.pdf", "the oldest ten dropped");
        assert_eq!(list.last().unwrap(), &format!(r"C:\{}.pdf", MAX_PINNED + 9));
    }

    #[test]
    fn the_file_round_trips_and_skips_what_isnt_a_path() {
        let list = vec![r"C:\Users\me\Calculus.pdf".to_owned(), r"\\server\share\Physics.pdf".to_owned()];
        let text = render(&list);
        assert!(text.starts_with('#'));
        assert_eq!(parse(&text), list);
        assert_eq!(parse("\r\n# note\r\nC:\\a.pdf\r\n\r\nC:\\b.pdf\r\nC:\\A.pdf\r\n"), [r"C:\b.pdf", r"C:\A.pdf"]);
    }

    #[test]
    fn a_write_keeps_what_another_process_wrote_since_the_read() {
        // This process read A; another (a one-shot `peep view`) then pinned B. This one pins C and unpins A: the
        // write applies those two to the file as it is now, so B stays.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pinned-contents.txt");
        std::fs::write(&path, render(&[r"C:\a.pdf".to_owned(), r"C:\b.pdf".to_owned()])).unwrap();
        let mut list = load(&path);
        apply(&mut list, &[(r"C:\c.pdf".to_owned(), true), (r"C:\A.pdf".to_owned(), false)]);
        assert_eq!(list, [r"C:\b.pdf", r"C:\c.pdf"]);
        // In order: a pin then an unpin of one file leaves it unpinned.
        apply(&mut list, &[(r"C:\d.pdf".to_owned(), true), (r"C:\d.pdf".to_owned(), false)]);
        assert_eq!(list, [r"C:\b.pdf", r"C:\c.pdf"]);
    }

    #[test]
    fn a_missing_huge_or_garbled_file_means_none() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pinned-contents.txt");
        assert!(load(&path).is_empty());
        std::fs::write(&path, [0xFF, 0xFE, 0x00]).unwrap();
        assert!(load(&path).is_empty());
        std::fs::write(&path, vec![b'a'; MAX_FILE_BYTES as usize + 1]).unwrap();
        assert!(load(&path).is_empty());
        sill::file::write_bytes_atomic(&path, render(&[r"C:\a.pdf".to_owned()]).as_bytes()).unwrap();
        assert_eq!(load(&path), [r"C:\a.pdf"]);
    }
}
