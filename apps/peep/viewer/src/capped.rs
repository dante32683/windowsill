//! Reads an untrusted program file for the `object` crate without loading it: only the ranges the parser asks for are
//! read, a single request, the total over the cap, or a read after the time budget is refused, and a refusal reads
//! as damage to the parser, so what it already found is kept. Nothing here depends on a field's claimed size:
//! `object` asks for a table of `count * entry_size` bytes, and a hostile `count` is turned away at the cap instead
//! of allocating. The time budget comes from the caller: the previews pass `style::DETAILS_READ_MS`.

use object::read::{ReadCache, ReadCacheOps, ReadRef};
use std::{
    cell::Cell,
    fs::File,
    io::{self, Read, Seek, SeekFrom},
    ops::Range,
    path::Path,
    time::{Duration, Instant},
};

/// The largest single read. A 1.4 million symbol table (24 bytes each) is about this big.
pub(crate) const MAX_READ_BYTES: u64 = 32 * 1024 * 1024;
/// The most bytes read across a whole preview; the parser's cache keeps all of them until the preview is built.
pub(crate) const MAX_TOTAL_BYTES: u64 = 64 * 1024 * 1024;
/// The longest name searched for: a string table without a terminator would otherwise be read to its claimed end.
/// No real section, symbol, or DLL name comes near this.
pub(crate) const MAX_NAME_BYTES: u64 = 4096;

/// `object`'s `ReadCacheOps` over a std file (its own blanket impl needs the crate's `std` feature).
struct FileOps(File);

impl ReadCacheOps for FileOps {
    fn len(&mut self) -> Result<u64, ()> {
        self.0.seek(SeekFrom::End(0)).map_err(|_| ())
    }

    fn seek(&mut self, pos: u64) -> Result<u64, ()> {
        self.0.seek(SeekFrom::Start(pos)).map_err(|_| ())
    }

    fn read(&mut self, buf: &mut [u8]) -> Result<usize, ()> {
        Read::read(&mut self.0, buf).map_err(|_| ())
    }

    fn read_exact(&mut self, buf: &mut [u8]) -> Result<(), ()> {
        Read::read_exact(&mut self.0, buf).map_err(|_| ())
    }
}

/// An open file and what has been read from it so far.
pub(crate) struct Source {
    cache: ReadCache<FileOps>,
    spent: Cell<u64>,
    /// No read starts after this: a slow disk or share must not hold the card's thread for long.
    deadline: Instant,
    /// Set when a read was refused, for the byte caps or the deadline.
    refused: Cell<bool>,
}

impl Source {
    /// Opens `path`; no read starts once `budget` has passed.
    pub fn open(path: &Path, budget: Duration) -> io::Result<Source> {
        Ok(Source {
            cache: ReadCache::new(FileOps(File::open(path)?)),
            spent: Cell::new(0),
            deadline: Instant::now() + budget,
            refused: Cell::new(false),
        })
    }

    /// Whether a read was refused (a cap or the time budget), so what the parser found may be incomplete.
    pub fn cut_short(&self) -> bool {
        self.refused.get()
    }

    /// The whole file, as the parser sees it.
    pub fn data(&self) -> Capped<'_> {
        let len = (&self.cache).len().unwrap_or(0);
        Capped { source: self, base: 0, len }
    }

    /// Counts a read against the total, refusing it past either cap or the deadline.
    fn charge(&self, size: u64) -> Result<(), ()> {
        let spent = self.spent.get().checked_add(size).ok_or(())?;
        if size > MAX_READ_BYTES || spent > MAX_TOTAL_BYTES || Instant::now() >= self.deadline {
            self.refused.set(true);
            return Err(());
        }
        self.spent.set(spent);
        Ok(())
    }
}

/// A window of the source, which is the file itself or one slice of a Mach-O universal binary.
#[derive(Clone, Copy)]
pub(crate) struct Capped<'a> {
    source: &'a Source,
    base: u64,
    len: u64,
}

impl<'a> Capped<'a> {
    /// The part of this window from `offset`, `size` bytes long (cut at the end of the window).
    pub fn slice(self, offset: u64, size: u64) -> Option<Capped<'a>> {
        let room = self.len.checked_sub(offset)?;
        Some(Capped { source: self.source, base: self.base.checked_add(offset)?, len: size.min(room) })
    }
}

impl<'a> ReadRef<'a> for Capped<'a> {
    fn len(self) -> Result<u64, ()> {
        Ok(self.len)
    }

    fn read_bytes_at(self, offset: u64, size: u64) -> Result<&'a [u8], ()> {
        if size == 0 {
            return Ok(&[]);
        }
        let end = offset.checked_add(size).ok_or(())?;
        if end > self.len {
            return Err(());
        }
        // Charge before the cache allocates `size` bytes.
        self.source.charge(size)?;
        (&self.source.cache).read_bytes_at(self.base.checked_add(offset).ok_or(())?, size)
    }

    fn read_bytes_at_until(self, range: Range<u64>, delimiter: u8) -> Result<&'a [u8], ()> {
        if range.end > self.len {
            return Err(());
        }
        let start = self.base.checked_add(range.start).ok_or(())?;
        // The search is cut short, so the cache never buffers more than `MAX_NAME_BYTES` for one name.
        let searched = range.end.saturating_sub(range.start).min(MAX_NAME_BYTES);
        let found = (&self.source.cache).read_bytes_at_until(start..start.checked_add(searched).ok_or(())?, delimiter);
        // Charge what the cache kept: a name costs its length and terminator (a thousand six-byte names are not
        // four megabytes), and a search that found no end costs the whole stretch it gave up on.
        self.source.charge(found.map_or(searched, |name| name.len() as u64 + 1))?;
        found
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::style::UNHURRIED;

    /// A source for the tests of what reads return, under a budget a loaded machine can't exhaust.
    /// The first value is the file's own folder, which goes when it is dropped, after the source.
    fn source(name: &str, bytes: &[u8]) -> (tempfile::TempDir, Source, std::path::PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(name);
        std::fs::write(&path, bytes).unwrap();
        let source = Source::open(&path, UNHURRIED).unwrap();
        (dir, source, path)
    }

    #[test]
    fn reads_inside_the_file_work_and_outside_it_fail() {
        let (_dir, source, path) = source("small.bin", b"hello world\0rest");
        let data = source.data();
        assert_eq!(data.len(), Ok(16));
        assert_eq!(data.read_bytes_at(6, 5), Ok(&b"world"[..]));
        assert_eq!(data.read_bytes_at(0, 0), Ok(&[][..]));
        assert!(data.read_bytes_at(10, 7).is_err());
        assert!(data.read_bytes_at(u64::MAX, 2).is_err());
        assert_eq!(data.read_bytes_at_until(0..16, 0), Ok(&b"hello world"[..]));
        assert!(data.read_bytes_at_until(0..17, 0).is_err());
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn a_claimed_huge_table_is_refused_before_it_is_allocated() {
        // A sparse file larger than one read, so the range itself is in bounds and only the cap refuses it.
        let (_dir, _empty, path) = source("big.bin", b"");
        let file = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
        file.set_len(MAX_READ_BYTES * 3).unwrap();
        drop(file);
        let source = Source::open(&path, UNHURRIED).unwrap();
        let data = source.data();
        assert!(data.read_bytes_at(0, MAX_READ_BYTES + 1).is_err());
        assert!(data.read_bytes_at(0, MAX_READ_BYTES).is_ok());
        // The total is capped too: a second maximal read fits, a third does not.
        assert!(data.read_bytes_at(MAX_READ_BYTES, MAX_READ_BYTES).is_ok());
        assert!(data.read_bytes_at(MAX_READ_BYTES * 2, MAX_READ_BYTES).is_err());
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn a_name_search_stops_at_the_name_cap_and_is_charged() {
        let bytes = vec![b'A'; (MAX_NAME_BYTES * 2) as usize];
        let (_dir, source, path) = source("noname.bin", &bytes);
        let data = source.data();
        // No terminator within the cap: refused, though the file would allow a longer search.
        assert!(data.read_bytes_at_until(0..bytes.len() as u64, 0).is_err());
        // The search is charged like a read, so repeating it cannot run for free.
        let before = source.spent.get();
        let _ = data.read_bytes_at_until(0..10, 0);
        assert_eq!(source.spent.get(), before + 10);
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn a_name_costs_its_own_length_not_the_search_range() {
        let (_dir, source, path) = source("names.bin", b"abc\0defgh\0");
        let data = source.data();
        assert_eq!(data.read_bytes_at_until(0..10, 0), Ok(&b"abc"[..]));
        assert_eq!(source.spent.get(), 4);
        assert_eq!(data.read_bytes_at_until(4..10, 0), Ok(&b"defgh"[..]));
        assert_eq!(source.spent.get(), 4 + 6);
        assert!(!source.cut_short());
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn a_read_after_the_time_budget_is_refused_and_remembered() {
        let (_dir, _, path) = source("late.bin", b"0123456789");
        let source = Source::open(&path, Duration::ZERO).unwrap();
        assert!(!source.cut_short());
        assert!(source.data().read_bytes_at(0, 4).is_err());
        assert!(source.data().read_bytes_at_until(0..10, 0).is_err());
        assert!(source.cut_short());
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn a_refused_cap_is_remembered() {
        let (_dir, source, path) = source("cap.bin", &[0u8; 64]);
        assert!(!source.cut_short());
        assert!(source.charge(MAX_READ_BYTES + 1).is_err());
        assert!(source.cut_short());
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn a_slice_is_a_window_that_cannot_read_past_its_end() {
        let (_dir, source, path) = source("slice.bin", b"0123456789");
        let slice = source.data().slice(2, 4).unwrap();
        assert_eq!(slice.len(), Ok(4));
        assert_eq!(slice.read_bytes_at(0, 4), Ok(&b"2345"[..]));
        assert!(slice.read_bytes_at(0, 5).is_err());
        // A slice that claims more than the file has is cut to the file.
        assert_eq!(source.data().slice(8, 100).unwrap().len(), Ok(2));
        assert!(source.data().slice(11, 1).is_none());
        std::fs::remove_file(path).unwrap();
    }
}
