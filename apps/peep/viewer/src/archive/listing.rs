//! Metadata-only archive reads. No member is extracted or written to disk. Each read takes its time budget from the
//! caller: the previews pass `READ_TIME`.

use flate2::bufread::GzDecoder;
use std::{
    cell::Cell,
    collections::{BTreeMap, HashMap},
    fs::File,
    io::{self, BufReader, Cursor, Read, Seek, SeekFrom},
    path::Path,
    rc::Rc,
    time::{Duration, Instant},
};

// Preview budgets, including synthesized parent folders. ZIP payloads are never read.
pub(super) const MAX_ENTRIES: usize = 20_000;
const MAX_METADATA: usize = 8 * 1024 * 1024;
const MAX_PATH: usize = 4096;
const MAX_DEPTH: usize = 64;
const MAX_EXTENSION: u64 = 64 * 1024;
const MAX_INFLATED: u64 = 64 * 1024 * 1024;
/// How long a preview reads an archive's listing before it shows what it has (the same budget as
/// `style::DETAILS_READ_MS`), and how long the card waits for tar.exe before it fills in later.
pub(crate) const READ_TIME: Duration = Duration::from_millis(250);
// PKWARE APPNOTE: fixed central header, end record, and maximum ZIP comment.
const ZIP_CENTRAL: usize = 46;
const ZIP_END: usize = 22;
const ZIP_TAIL: usize = ZIP_END + u16::MAX as usize;
pub(super) const DAMAGED: &str = "Couldn't read the rest of this archive.";
pub(super) const LIMITED: &str = "Only part of this archive is shown.";
const GZIP_SIZE: &str = "Gzip can't store sizes over 4 GB, so a larger file shows a smaller size.";

#[derive(Clone, Debug)]
pub(super) struct Entry {
    pub path: String,
    pub directory: bool,
    pub size: Option<u64>,
    pub date: String,
    pub depth: usize,
    member: bool,
}

#[derive(Default, Debug)]
pub(super) struct Listing {
    pub entries: Vec<Entry>,
    pub notice: Option<&'static str>,
    pub files: usize,
    pub unpacked: u64,
    pub total_entries: Option<u64>,
    shown_entries: usize,
    metadata: usize,
}

impl Listing {
    /// No entries and the damaged notice: the viewer's "No entries could be read" state.
    pub(super) fn unreadable() -> Self {
        Self { notice: Some(DAMAGED), ..Self::default() }
    }

    pub(super) fn push(&mut self, path: String, directory: bool, size: Option<u64>, date: String) -> bool {
        if self.entries.len() >= MAX_ENTRIES || path.len() > MAX_PATH || path.split('/').count() > MAX_DEPTH {
            self.notice = Some(LIMITED);
            return false;
        }
        if self.metadata.saturating_add(path.len()) > MAX_METADATA {
            self.notice = Some(LIMITED);
            return false;
        }
        self.metadata += path.len();
        if !directory {
            self.files += 1;
            self.unpacked = self.unpacked.saturating_add(size.unwrap_or(0));
        }
        self.entries.push(Entry { path, directory, size, date, depth: 0, member: true });
        true
    }

    pub fn partial(&self) -> bool {
        self.notice.is_some_and(|n| n != GZIP_SIZE)
    }

    pub fn note(&self) -> Option<String> {
        self.notice.map(|note| {
            if note == LIMITED {
                match self.total_entries {
                    Some(total) => {
                        format!("Only the first {} of {total} files are shown.", self.shown_entries)
                    }
                    None => format!("Only the first {} files are shown.", self.shown_entries),
                }
            } else {
                note.to_owned()
            }
        })
    }

    pub(super) fn tree(&mut self) {
        let mut nodes = BTreeMap::<String, Entry>::new();
        let mut metadata = 0;
        for entry in std::mem::take(&mut self.entries) {
            let parts: Vec<_> = entry.path.split('/').filter(|s| !s.is_empty() && *s != ".").collect();
            let mut path = String::new();
            for (depth, part) in parts.iter().enumerate() {
                if !path.is_empty() {
                    path.push('/');
                }
                path.push_str(part);
                if !nodes.contains_key(&path) {
                    if nodes.len() == MAX_ENTRIES || metadata + path.len() > MAX_METADATA {
                        self.notice = Some(LIMITED);
                        break;
                    }
                    metadata += path.len();
                }
                let leaf = depth + 1 == parts.len();
                let item = nodes.entry(path.clone()).or_insert_with(|| Entry {
                    path: path.clone(),
                    directory: !leaf || entry.directory,
                    size: None,
                    date: String::new(),
                    depth,
                    member: false,
                });
                if leaf {
                    item.directory |= entry.directory;
                    item.size = entry.size;
                    item.date.clone_from(&entry.date);
                    item.member = true;
                } else {
                    item.directory = true;
                }
            }
        }
        let mut children: HashMap<String, Vec<Entry>> = HashMap::new();
        for (_, entry) in nodes {
            let parent = entry.path.rsplit_once('/').map_or("", |(p, _)| p).to_owned();
            children.entry(parent).or_default().push(entry);
        }
        for siblings in children.values_mut() {
            siblings.sort_by_cached_key(|e| (!e.directory, e.path.to_lowercase(), e.path.clone()));
        }
        let mut stack = children.remove("").unwrap_or_default();
        stack.reverse();
        while let Some(entry) = stack.pop() {
            if let Some(mut nested) = children.remove(&entry.path) {
                nested.reverse();
                stack.extend(nested);
            }
            self.entries.push(entry);
        }
        self.shown_entries = self.entries.iter().filter(|e| e.member).count();
        self.files = self.entries.iter().filter(|e| !e.directory).count();
        self.unpacked = self.entries.iter().filter(|e| !e.directory).map(|e| e.size.unwrap_or(0)).fold(0, u64::saturating_add);
    }
}

/// The listing of the archive at `path`, read for at most `time`.
pub(super) fn read(path: &Path, time: Duration) -> io::Result<Listing> {
    let file = File::open(path)?;
    let packed = file.metadata()?.len();
    let name = path.file_name().unwrap_or_default().to_string_lossy().to_lowercase();
    let mut listing = if name.ends_with(".tar.gz") || name.ends_with(".tgz") {
        let decoder = GzDecoder::new(BufReader::new(file));
        let reader = Budget::new(decoder, MAX_INFLATED, time);
        let limited = reader.limited.clone();
        let mut archive = tar::Archive::new(reader);
        let mut listing = tar_entries(archive.entries()?.raw(true), None, time);
        if limited.get() {
            listing.notice = Some(LIMITED);
        }
        listing
    } else if name.ends_with(".tar") {
        let reader = Budget::new(file, MAX_METADATA as u64, time);
        let limited = reader.limited.clone();
        let mut archive = tar::Archive::new(reader);
        let mut listing = tar_entries(archive.entries_with_seek()?.raw(true), Some(packed), time);
        if limited.get() {
            listing.notice = Some(LIMITED);
        }
        listing
    } else if name.ends_with(".gz") {
        gzip(file, path, time)?
    } else {
        zip(file, time)?
    };
    listing.tree();
    Ok(listing)
}

fn invalid() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "Invalid archive metadata")
}

fn u16le(data: &[u8], at: usize) -> u16 {
    u16::from_le_bytes(data[at..at + 2].try_into().unwrap())
}
fn u32le(data: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(data[at..at + 4].try_into().unwrap())
}
fn u64le(data: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(data[at..at + 8].try_into().unwrap())
}

fn zip(file: impl Read + Seek, time: Duration) -> io::Result<Listing> {
    zip_with_directory(file, time).map(|(listing, _)| listing)
}

/// The zip listing and the bounded central directory it was made from, for a caller that also wants members
/// (`package.rs` reads a manifest through it). Central records stop being read once `time` has passed.
pub(super) fn zip_with_directory(
    mut file: impl Read + Seek,
    time: Duration,
) -> io::Result<(Listing, zip::ZipArchive<Cursor<Vec<u8>>>)> {
    let started = Instant::now();
    let length = file.seek(SeekFrom::End(0))?;
    let tail_len = length.min(ZIP_TAIL as u64) as usize;
    if tail_len < ZIP_END {
        return Err(invalid());
    }
    file.seek(SeekFrom::End(-(tail_len as i64)))?;
    let mut tail = vec![0; tail_len];
    file.read_exact(&mut tail)?;
    let end = (0..=tail.len().saturating_sub(ZIP_END))
        .rev()
        .find(|&at| tail.get(at..at + 4) == Some(b"PK\x05\x06") && at + ZIP_END + u16le(&tail, at + 20) as usize == tail.len())
        .ok_or_else(invalid)?;
    let footer = &tail[end..];
    if u16le(footer, 4) != 0 || u16le(footer, 6) != 0 {
        return Err(invalid());
    }
    let end_at = length - tail_len as u64 + end as u64;
    let mut count = u16le(footer, 10) as u64;
    let mut size = u32le(footer, 12) as u64;
    let mut start = u32le(footer, 16) as u64;
    if count == u16::MAX as u64 || size == u32::MAX as u64 || start == u32::MAX as u64 {
        // ZIP64 locator immediately precedes the ordinary end record.
        file.seek(SeekFrom::Start(end_at.checked_sub(20).ok_or_else(invalid)?))?;
        let mut locator = [0; 20];
        file.read_exact(&mut locator)?;
        if &locator[..4] != b"PK\x06\x07" || u32le(&locator, 4) != 0 || u32le(&locator, 16) != 1 {
            return Err(invalid());
        }
        file.seek(SeekFrom::Start(u64le(&locator, 8)))?;
        let mut record = [0; 56];
        file.read_exact(&mut record)?;
        if &record[..4] != b"PK\x06\x06" || u32le(&record, 16) != 0 || u32le(&record, 20) != 0 {
            return Err(invalid());
        }
        count = u64le(&record, 32);
        size = u64le(&record, 40);
        start = u64le(&record, 48);
    }
    let directory_end = start.checked_add(size).filter(|&n| n <= end_at).ok_or_else(invalid)?;
    file.seek(SeekFrom::Start(start))?;
    let mut directory = Vec::new();
    let mut retained = 0usize;
    let mut listing = Listing { total_entries: Some(count), ..Listing::default() };
    let mut ends = Vec::new();
    while (retained as u64) < count {
        if retained == MAX_ENTRIES || directory.len() >= MAX_METADATA || started.elapsed() >= time {
            listing.notice = Some(LIMITED);
            break;
        }
        let mut header = [0; ZIP_CENTRAL];
        if file.read_exact(&mut header).is_err() || &header[..4] != b"PK\x01\x02" {
            listing.notice = Some(DAMAGED);
            break;
        }
        let variable = u16le(&header, 28) as usize + u16le(&header, 30) as usize + u16le(&header, 32) as usize;
        let record_len = ZIP_CENTRAL + variable;
        if directory.len() + record_len > MAX_METADATA {
            listing.notice = Some(LIMITED);
            break;
        }
        if start + directory.len() as u64 + record_len as u64 > directory_end {
            listing.notice = Some(DAMAGED);
            break;
        }
        let previous = directory.len();
        directory.extend_from_slice(&header);
        directory.resize(previous + record_len, 0);
        if file.read_exact(&mut directory[previous + ZIP_CENTRAL..]).is_err() {
            directory.truncate(previous);
            listing.notice = Some(DAMAGED);
            break;
        }
        retained += 1;
        ends.push(directory.len());
    }
    // Hand only bounded central records to zip. Its metadata accessor never opens local
    // headers or decoders, so encrypted files and enormous declared payloads are harmless.
    let mut parsed = parse_zip_directory(directory.clone(), retained);
    if parsed.is_err() {
        // A malformed extra field must not discard the valid records before it. Prefix
        // validation is needed only on damage; the ordinary path parses metadata once.
        let mut low = 0;
        let mut high = retained;
        while low < high {
            let mid = low + (high - low).div_ceil(2);
            let length = ends[mid - 1];
            if parse_zip_directory(directory[..length].to_vec(), mid).is_ok() {
                low = mid;
            } else {
                high = mid - 1;
            }
        }
        let length = low.checked_sub(1).map_or(0, |i| ends[i]);
        directory.truncate(length);
        parsed = parse_zip_directory(directory, low);
        listing.notice = Some(DAMAGED);
    }
    let archive = parsed?;
    for index in 0..archive.len() {
        let entry = archive.by_index_data(index).map_err(|_| invalid())?;
        let name = match entry.name() {
            Ok(name) => name.replace('\\', "/"),
            Err(_) => {
                listing.notice = Some(DAMAGED);
                break;
            }
        };
        let date = entry.last_modified().map(|d| format!("{:04}-{:02}-{:02}", d.year(), d.month(), d.day())).unwrap_or_default();
        if !listing.push(name, entry.is_dir(), Some(entry.size()), date) {
            break;
        }
    }
    Ok((listing, archive))
}

fn parse_zip_directory(mut directory: Vec<u8>, retained: usize) -> io::Result<zip::ZipArchive<Cursor<Vec<u8>>>> {
    let central_size = directory.len() as u32;
    let mut footer = [0; ZIP_END];
    footer[..4].copy_from_slice(b"PK\x05\x06");
    footer[8..10].copy_from_slice(&(retained as u16).to_le_bytes());
    footer[10..12].copy_from_slice(&(retained as u16).to_le_bytes());
    footer[12..16].copy_from_slice(&central_size.to_le_bytes());
    directory.extend_from_slice(&footer);
    zip::ZipArchive::with_config(zip::read::Config { archive_offset: zip::read::ArchiveOffset::Known(0) }, Cursor::new(directory))
        .map_err(|_| invalid())
}

fn tar_entries<R: Read>(entries: tar::Entries<'_, R>, file_length: Option<u64>, time: Duration) -> Listing {
    let mut listing = Listing::default();
    let mut long_name = None;
    let started = Instant::now();
    for next in entries {
        if listing.entries.len() == MAX_ENTRIES || started.elapsed() >= time {
            listing.notice = Some(LIMITED);
            break;
        }
        let Ok(mut entry) = next else {
            listing.notice = Some(DAMAGED);
            break;
        };
        let kind = entry.header().entry_type();
        if kind.is_gnu_longname() || kind.is_pax_local_extensions() || kind.is_pax_global_extensions() {
            if entry.size() > MAX_EXTENSION {
                listing.notice = Some(LIMITED);
                break;
            }
            let mut bytes = Vec::new();
            if entry.read_to_end(&mut bytes).is_err() {
                listing.notice = Some(DAMAGED);
                break;
            }
            if kind.is_gnu_longname() {
                long_name = Some(String::from_utf8_lossy(&bytes).trim_end_matches('\0').to_owned());
            } else if !kind.is_pax_global_extensions() {
                for field in tar::PaxExtensions::new(&bytes) {
                    let Ok(field) = field else {
                        listing.notice = Some(DAMAGED);
                        break;
                    };
                    if field.key().ok() == Some("path") {
                        long_name = field.value().ok().map(str::to_owned);
                    }
                }
            }
            continue;
        }
        if kind.is_gnu_longlink() {
            continue;
        }
        let path =
            long_name.take().unwrap_or_else(|| String::from_utf8_lossy(&entry.path_bytes()).into_owned()).replace('\\', "/");
        let size = entry.size();
        // A zero mtime means "not recorded" (reproducible tars), not 1970.
        let date = entry.header().mtime().ok().filter(|&seconds| seconds != 0).map(date).unwrap_or_default();
        if !listing.push(path, kind.is_dir(), Some(size), date) {
            break;
        }
        if file_length.is_some_and(|length| entry.raw_file_position().saturating_add(size) > length) {
            listing.notice = Some(DAMAGED);
            break;
        }
    }
    listing
}

fn gzip(mut file: impl Read + Seek, path: &Path, time: Duration) -> io::Result<Listing> {
    let length = file.seek(SeekFrom::End(0))?;
    if length < 18 {
        return Err(invalid());
    }
    let mut head = [0; 10];
    file.seek(SeekFrom::Start(0))?;
    file.read_exact(&mut head)?;
    if head[..3] != [0x1f, 0x8b, 8] || head[3] & 0xe0 != 0 {
        return Err(invalid());
    }
    // Parse only the bounded RFC 1952 header and trailer, without inflating the member.
    file.seek(SeekFrom::Start(0))?;
    let decoder = GzDecoder::new(BufReader::new(Budget::new(file, MAX_EXTENSION, time)));
    let header = decoder.header().ok_or_else(invalid)?;
    let name = header
        .filename()
        .map(|b| String::from_utf8_lossy(b).into_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| path.file_stem().unwrap_or_default().to_string_lossy().into_owned());
    let modified = header.mtime();
    let mut file = decoder.into_inner().into_inner().reader;
    file.seek(SeekFrom::End(-4))?;
    let mut trailer = [0; 4];
    file.read_exact(&mut trailer)?;
    let mut listing = Listing { notice: Some(GZIP_SIZE), total_entries: Some(1), ..Listing::default() };
    listing.push(
        name,
        false,
        Some(u32::from_le_bytes(trailer) as u64),
        if modified == 0 { String::new() } else { date(modified as u64) },
    );
    Ok(listing)
}

/// A reader that refuses reads past `remaining` bytes or once `time` has passed since it was made, and says so in
/// `limited`.
struct Budget<R> {
    reader: R,
    remaining: u64,
    started: Instant,
    time: Duration,
    limited: Rc<Cell<bool>>,
}
impl<R> Budget<R> {
    fn new(reader: R, remaining: u64, time: Duration) -> Self {
        Self { reader, remaining, started: Instant::now(), time, limited: Rc::new(Cell::new(false)) }
    }
}
impl<R: Read> Read for Budget<R> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        if buffer.is_empty() {
            return Ok(0);
        }
        if self.remaining == 0 || self.started.elapsed() >= self.time {
            self.limited.set(true);
            return Err(io::Error::new(io::ErrorKind::FileTooLarge, "Archive preview limit"));
        }
        let available = buffer.len().min(self.remaining as usize);
        let read = self.reader.read(&mut buffer[..available])?;
        self.remaining -= read as u64;
        Ok(read)
    }
}
impl<R: Seek> Seek for Budget<R> {
    fn seek(&mut self, position: SeekFrom) -> io::Result<u64> {
        self.reader.seek(position)
    }
}

// Howard Hinnant's civil_from_days: Gregorian date from Unix days, without a time-zone dependency.
pub(super) fn date(seconds: u64) -> String {
    const SECONDS_PER_DAY: u64 = 86_400;
    let days = (seconds / SECONDS_PER_DAY).min(i32::MAX as u64) as i64 + 719_468;
    let era = days / 146_097;
    let doe = days - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let year = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let month = (5 * doy + 2) / 153;
    let day = doy - (153 * month + 2) / 5 + 1;
    let month = month + if month < 10 { 3 } else { -9 };
    let year = year + i64::from(month <= 2);
    format!("{year:04}-{month:02}-{day:02}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::style::UNHURRIED;
    use std::io::Write;

    fn central(name: &str, size: u32, encrypted: bool) -> Vec<u8> {
        let mut header = [0; ZIP_CENTRAL];
        header[..4].copy_from_slice(b"PK\x01\x02");
        header[4..6].copy_from_slice(&20u16.to_le_bytes());
        header[6..8].copy_from_slice(&20u16.to_le_bytes());
        header[8..10].copy_from_slice(&u16::from(encrypted).to_le_bytes());
        header[20..24].copy_from_slice(&size.to_le_bytes());
        header[24..28].copy_from_slice(&size.to_le_bytes());
        header[28..30].copy_from_slice(&(name.len() as u16).to_le_bytes());
        let mut result = header.to_vec();
        result.extend_from_slice(name.as_bytes());
        result
    }

    fn zip_bytes(directory: Vec<u8>, count: usize) -> Vec<u8> {
        parse_zip_directory(directory, count).unwrap().into_inner().into_inner()
    }

    #[test]
    fn zip_metadata_lists_encrypted_and_bomb_members_without_local_headers() {
        // No local header or member bytes exist: an attempt to read a member would fail.
        let directory = central("folder/huge.bin", u32::MAX - 1, true);
        let data = zip_bytes(directory, 1);
        let mut listing = zip(Cursor::new(data), UNHURRIED).unwrap();
        listing.tree();
        assert_eq!(listing.files, 1);
        assert_eq!(listing.unpacked, u32::MAX as u64 - 1);
        assert_eq!(listing.entries[0].path, "folder");
        assert_eq!(listing.entries[1].path, "folder/huge.bin");
        assert_eq!(listing.entries[1].depth, 1);
        assert!(listing.notice.is_none());
    }

    #[test]
    fn empty_and_short_zip_do_not_panic() {
        let listing = zip(Cursor::new(zip_bytes(Vec::new(), 0)), UNHURRIED).unwrap();
        assert!(listing.entries.is_empty());
        assert!(listing.notice.is_none());
        for length in 0..ZIP_END {
            assert!(zip(Cursor::new(vec![0; length]), UNHURRIED).is_err());
        }
        assert!(zip(Cursor::new(b"PK\x05\x06"), UNHURRIED).is_err());
    }

    #[test]
    fn damaged_zip_keeps_the_valid_prefix() {
        let valid = central("first.txt", 12, false);
        let mut bytes = zip_bytes(valid, 1);
        let end = bytes.len() - ZIP_END;
        // Advertise another central entry, then supply only part of its header.
        bytes.splice(end..end, b"PK\x01\x02broken".iter().copied());
        let end = bytes.len() - ZIP_END;
        bytes[end + 8..end + 10].copy_from_slice(&2u16.to_le_bytes());
        bytes[end + 10..end + 12].copy_from_slice(&2u16.to_le_bytes());
        bytes[end + 12..end + 16].copy_from_slice(&(end as u32).to_le_bytes());
        let listing = zip(Cursor::new(bytes), UNHURRIED).unwrap();
        assert_eq!(listing.entries.len(), 1);
        assert_eq!(listing.entries[0].path, "first.txt");
        assert_eq!(listing.notice, Some(DAMAGED));
    }

    #[test]
    fn invalid_zip_extra_field_keeps_prior_members() {
        let mut bad = central("broken.bin", 2, false);
        // Require the ZIP64 uncompressed size. zip intentionally ignores malformed
        // ZIP64 values when ordinary fields already contain usable sizes.
        bad[24..28].copy_from_slice(&u32::MAX.to_le_bytes());
        // The required ZIP64 value says 8 bytes follow but supplies just one.
        bad[30..32].copy_from_slice(&5u16.to_le_bytes());
        bad.extend_from_slice(&[1, 0, 8, 0, 0]);
        let mut bytes = zip_bytes(central("first.txt", 1, false), 1);
        let end = bytes.len() - ZIP_END;
        bytes.splice(end..end, bad);
        let end = bytes.len() - ZIP_END;
        bytes[end + 8..end + 10].copy_from_slice(&2u16.to_le_bytes());
        bytes[end + 10..end + 12].copy_from_slice(&2u16.to_le_bytes());
        bytes[end + 12..end + 16].copy_from_slice(&(end as u32).to_le_bytes());
        let listing = zip(Cursor::new(bytes), UNHURRIED).unwrap();
        assert_eq!(listing.entries.len(), 1);
        assert_eq!(listing.notice, Some(DAMAGED));
    }

    #[test]
    fn zip_entry_limit_keeps_total_and_reports_partial_truthfully() {
        let mut directory = Vec::new();
        for n in 0..=MAX_ENTRIES {
            directory.extend(central(&format!("{n}.txt"), 0, false));
        }
        let mut listing = zip(Cursor::new(zip_bytes(directory, MAX_ENTRIES + 1)), UNHURRIED).unwrap();
        listing.tree();
        assert!(listing.entries.len() <= MAX_ENTRIES);
        assert_eq!(listing.total_entries, Some(MAX_ENTRIES as u64 + 1));
        assert_eq!(listing.notice, Some(LIMITED));
        assert!(listing.note().unwrap().contains("of 20001"));
    }

    /// The other tests read unhurried; these prove the time budget itself stops each kind of read.
    #[test]
    fn a_spent_time_budget_stops_zip_tar_and_stream_reads() {
        let data = zip_bytes(central("first.txt", 1, false), 1);
        let zip_listing = zip(Cursor::new(data), Duration::ZERO).unwrap();
        assert!(zip_listing.entries.is_empty());
        assert_eq!(zip_listing.notice, Some(LIMITED));
        let data = tar_bytes();
        let mut archive = tar::Archive::new(Cursor::new(&data));
        let tar_listing = tar_entries(archive.entries_with_seek().unwrap().raw(true), Some(data.len() as u64), Duration::ZERO);
        assert!(tar_listing.entries.is_empty());
        assert_eq!(tar_listing.notice, Some(LIMITED));
        let mut reader = Budget::new(Cursor::new(data), u64::MAX, Duration::ZERO);
        let limited = reader.limited.clone();
        assert!(reader.read(&mut [0; 16]).is_err());
        assert!(limited.get());
    }

    #[test]
    fn tree_is_folder_first_sorted_and_keeps_empty_directories() {
        let mut listing = Listing::default();
        listing.push("z.txt".into(), false, Some(1), String::new());
        listing.push("B/child.txt".into(), false, Some(2), String::new());
        listing.push("empty/".into(), true, None, String::new());
        listing.push("a.txt".into(), false, Some(3), String::new());
        listing.tree();
        assert_eq!(
            listing.entries.iter().map(|e| e.path.as_str()).collect::<Vec<_>>(),
            ["B", "B/child.txt", "empty", "a.txt", "z.txt"]
        );
        assert_eq!(listing.files, 3);
        assert_eq!(listing.unpacked, 6);
    }

    fn tar_bytes() -> Vec<u8> {
        let mut builder = tar::Builder::new(Vec::new());
        let mut header = tar::Header::new_ustar();
        header.set_size(3);
        header.set_mode(0o644);
        header.set_mtime(1_704_067_200);
        header.set_cksum();
        builder.append_data(&mut header, "folder/file.txt", &b"abc"[..]).unwrap();
        builder.into_inner().unwrap()
    }

    #[test]
    fn tar_entry_with_a_zero_mtime_has_no_date() {
        let mut builder = tar::Builder::new(Vec::new());
        let mut header = tar::Header::new_ustar();
        header.set_size(0);
        header.set_mtime(0);
        header.set_cksum();
        builder.append_data(&mut header, "reproducible.txt", &b""[..]).unwrap();
        let data = builder.into_inner().unwrap();
        let mut archive = tar::Archive::new(Cursor::new(&data));
        let listing = tar_entries(archive.entries_with_seek().unwrap().raw(true), Some(data.len() as u64), UNHURRIED);
        assert_eq!(listing.entries[0].date, "");
    }

    #[test]
    fn tar_headers_list_and_truncated_payload_is_marked() {
        let data = tar_bytes();
        let mut archive = tar::Archive::new(Cursor::new(&data));
        let listing = tar_entries(archive.entries_with_seek().unwrap().raw(true), Some(data.len() as u64), UNHURRIED);
        assert_eq!(listing.entries[0].path, "folder/file.txt");
        assert_eq!(listing.entries[0].date, "2024-01-01");
        assert!(listing.notice.is_none());
        let truncated = &data[..513];
        let mut archive = tar::Archive::new(Cursor::new(truncated));
        let listing = tar_entries(archive.entries_with_seek().unwrap().raw(true), Some(truncated.len() as u64), UNHURRIED);
        assert_eq!(listing.entries.len(), 1);
        assert_eq!(listing.notice, Some(DAMAGED));
    }

    #[test]
    fn corrupt_tar_checksum_keeps_the_valid_prefix() {
        let mut data = tar_bytes();
        let first_header = data[..512].to_vec();
        data[1024..1536].copy_from_slice(&first_header);
        // Alter a name byte without updating the stored header checksum.
        data[1024] ^= 1;
        let mut archive = tar::Archive::new(Cursor::new(&data));
        let listing = tar_entries(archive.entries_with_seek().unwrap().raw(true), Some(data.len() as u64), UNHURRIED);
        assert_eq!(listing.entries.len(), 1);
        assert_eq!(listing.entries[0].path, "folder/file.txt");
        assert_eq!(listing.notice, Some(DAMAGED));
    }

    #[test]
    fn compressed_tar_stream_stops_at_its_inflation_budget() {
        let data = tar_bytes();
        let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        encoder.write_all(&data).unwrap();
        let compressed = encoder.finish().unwrap();
        let decoder = GzDecoder::new(Cursor::new(compressed));
        // Enough for the first header and one byte of its payload, but not the next header.
        let reader = Budget::new(decoder, 513, UNHURRIED);
        let limited = reader.limited.clone();
        let mut archive = tar::Archive::new(reader);
        let listing = tar_entries(archive.entries().unwrap().raw(true), None, UNHURRIED);
        assert_eq!(listing.entries.len(), 1);
        assert!(limited.get());
    }

    #[test]
    fn gzip_lists_header_name_and_size_without_inflating() {
        let mut encoder =
            flate2::GzBuilder::new().filename("original.txt").mtime(1_704_067_200).write(Vec::new(), flate2::Compression::fast());
        encoder.write_all(b"contents").unwrap();
        let mut compressed = encoder.finish().unwrap();
        // Damage the compressed payload: metadata listing still must not decode it.
        let last = compressed.len() - 9;
        compressed[last] ^= 0xff;
        let listing = gzip(Cursor::new(compressed), Path::new("outer.gz"), UNHURRIED).unwrap();
        assert_eq!(listing.entries[0].path, "original.txt");
        assert_eq!(listing.entries[0].size, Some(8));
        assert_eq!(listing.entries[0].date, "2024-01-01");
        assert!(!listing.partial());
        assert!(gzip(Cursor::new(b"broken"), Path::new("broken.gz"), UNHURRIED).is_err());
    }

    #[test]
    fn nesting_and_metadata_limits_do_not_expand_without_bound() {
        let mut listing = Listing::default();
        assert!(!listing.push("a/".repeat(MAX_DEPTH + 1), false, None, String::new()));
        assert!(listing.partial());
        let mut listing = Listing::default();
        for n in 0..MAX_ENTRIES {
            if !listing.push(format!("{n}/{}", "a".repeat(MAX_PATH - 20)), false, None, String::new()) {
                break;
            }
        }
        listing.tree();
        assert!(listing.entries.len() <= MAX_ENTRIES);
        assert!(listing.entries.iter().map(|e| e.path.len()).sum::<usize>() <= MAX_METADATA);
        assert!(listing.partial());
    }

    /// Health peep-3: a ZIP, TAR, and TAR.GZ of 20,000 members (the entry cap) in a source-tree layout, read from a
    /// file and built into the tree the card draws, as `Archive::open` does on the card's thread.
    /// `cargo test -p peep-viewer --release health_bench_archive_listing -- --ignored --nocapture`
    #[test]
    #[ignore = "timing probe on the temp folder's disk; run with --release --nocapture"]
    fn health_bench_archive_listing() {
        const MEMBERS: usize = 20_000;
        let name = |n: usize| format!("project/src/module{:03}/part{}/file{n:05}.rs", n / 50, n % 7);
        let dir = tempfile::tempdir().unwrap();
        let mut directory = Vec::new();
        for n in 0..MEMBERS {
            directory.extend(central(&name(n), 1234, false));
        }
        std::fs::write(dir.path().join("big.zip"), zip_bytes(directory, MEMBERS)).unwrap();
        let mut builder = tar::Builder::new(Vec::new());
        for n in 0..MEMBERS {
            let mut header = tar::Header::new_ustar();
            header.set_size(16);
            header.set_mode(0o644);
            header.set_mtime(1_704_067_200);
            header.set_cksum();
            builder.append_data(&mut header, name(n), &[b'x'; 16][..]).unwrap();
        }
        let tar = builder.into_inner().unwrap();
        let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        gz.write_all(&tar).unwrap();
        std::fs::write(dir.path().join("big.tar.gz"), gz.finish().unwrap()).unwrap();
        std::fs::write(dir.path().join("big.tar"), tar).unwrap();
        for file in ["big.zip", "big.tar", "big.tar.gz"] {
            for round in 1..=3 {
                let started = Instant::now();
                let listing = read(&dir.path().join(file), READ_TIME).unwrap();
                let read_ms = started.elapsed().as_secs_f64() * 1000.0;
                println!(
                    "peep-3 {file} round={round} entries={} notice={:?} read_and_tree_ms={read_ms:.1}",
                    listing.entries.len(),
                    listing.notice
                );
            }
        }
        let mut flat = Listing::default();
        for n in 0..MEMBERS {
            flat.push(name(n), false, Some(1234), String::new());
        }
        let started = Instant::now();
        flat.tree();
        println!("peep-3 tree alone: entries={} tree_ms={:.1}", flat.entries.len(), started.elapsed().as_secs_f64() * 1000.0);
    }

    #[test]
    fn dates_handle_epoch_and_leap_day() {
        assert_eq!(date(0), "1970-01-01");
        assert_eq!(date(951_782_400), "2000-02-29");
    }
}
