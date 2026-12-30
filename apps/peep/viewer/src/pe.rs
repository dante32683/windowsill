//! Windows programs (`.exe`, `.dll`, `.sys`, `.efi`, and kin): machine, subsystem, link time, the version resource,
//! the signature, and the imported and exported functions.
//!
//! The headers and section table come from the `object` crate over a capped reader (`capped.rs`). The import,
//! export, and resource tables are walked here with small reads at addresses the section table maps, because the
//! crate's own helpers read a whole section at a time, and an installer's resource section can be 100 MB. Every
//! count is capped before it drives a loop or an allocation, and a table that can't be read leaves its place
//! blank instead of failing the preview.

use crate::{
    Gfx, Kind,
    capped::{Capped, Source},
    details::{CHECK_FAILED, Details, Fact, Late, Report, Row, Section, cut_note},
    facts, gfx, signature, style,
};
use object::{
    FileKind, LittleEndian as LE,
    read::{
        ReadRef,
        pe::{ImageNtHeaders, ImageOptionalHeader, PeFile, PeFile32, PeFile64, SectionTable},
    },
};
use std::{
    cell::Cell,
    path::Path,
    sync::mpsc::RecvTimeoutError,
    time::{Duration, Instant},
};
use windows::core::Result;

// Data directory indexes (PE format, "Optional Header Data Directories").
const DIRECTORY_EXPORT: usize = 0;
const DIRECTORY_IMPORT: usize = 1;
const DIRECTORY_RESOURCE: usize = 2;
const DIRECTORY_DEBUG: usize = 6;

/// `IMAGE_FILE_DLL` in the file header's characteristics.
const FILE_IS_DLL: u16 = 0x2000;
/// `IMAGE_SUBSYSTEM_NATIVE`: drivers and boot-time programs.
const SUBSYSTEM_NATIVE: u16 = 1;
/// `IMAGE_DEBUG_TYPE_REPRO`: the link time is a hash, not a date (deterministic builds).
const DEBUG_TYPE_REPRO: u32 = 16;
const DEBUG_ENTRY_BYTES: usize = 28;
const DEBUG_TYPE_OFFSET: usize = 12;
const MAX_DEBUG_ENTRIES: usize = 16;

/// Import descriptors scanned (20 bytes each) before the table is called unterminated.
const MAX_DESCRIPTORS: usize = 4096;
const DESCRIPTOR_BYTES: u32 = 20;
/// DLL rows and function rows shown. Counts still cover everything scanned.
const MAX_DLL_ROWS: usize = 512;
const MAX_FUNCTION_ROWS: usize = 4000;
/// Thunks read per DLL, to count or to name; and thunks read at once.
const MAX_THUNKS_PER_DLL: usize = 65_536;
const THUNK_CHUNK: usize = 512;
const MAX_EXPORT_ROWS: usize = 4000;
/// Names (DLL, function, export) are cut here, well past any real one.
const MAX_NAME_BYTES: u32 = 256;
/// The version resource is read to this size (real ones are a few KB).
const MAX_VERSION_BYTES: u32 = 64 * 1024;
/// Resource directory entries read per level.
const MAX_RESOURCE_ENTRIES: usize = 256;

/// `RT_VERSION`, the resource type of the version block.
const RESOURCE_TYPE_VERSION: u32 = 16;
/// Set in a resource entry's offset when it points to another directory rather than data.
const RESOURCE_SUBDIRECTORY: u32 = 0x8000_0000;
/// Directory levels between the root and a version block's data entry: type, name or ID, language.
const RESOURCE_LEVELS: usize = 3;
/// Set in a 64-bit and 32-bit import thunk when it is an ordinal rather than a name's address.
const ORDINAL_FLAG_64: u64 = 1 << 63;
const ORDINAL_FLAG_32: u64 = 1 << 31;

/// Address lookups allowed in one preview. Every lookup scans the section table, so this bounds the time a hostile
/// file can take whatever its tables claim, as the byte caps in `capped.rs` bound the reading. A real program needs
/// a few thousand: a descriptor, a thunk run, and a name each.
const MAX_LOOKUPS: u32 = 100_000;
/// The Windows loader refuses an image with more sections than this, so a file claiming more is not a program, and
/// scanning its table for every address would be slow.
const MAX_SECTIONS: usize = 96;

/// A mapped PE image: what addresses (RVAs) can be read from.
struct Image<'d> {
    data: Capped<'d>,
    sections: SectionTable<'d>,
    lookups: Cell<u32>,
}

impl<'d> Image<'d> {
    fn new(data: Capped<'d>, sections: SectionTable<'d>) -> Image<'d> {
        Image { data, sections, lookups: Cell::new(0) }
    }

    /// The file offset of address `rva` and the room left in its section, or None when no section maps it or the
    /// lookup budget is spent. Every address goes through here.
    fn locate(&self, rva: u32) -> Option<(u32, u32)> {
        let used = self.lookups.get();
        if used >= MAX_LOOKUPS {
            return None;
        }
        self.lookups.set(used + 1);
        self.sections.pe_file_range_at(rva)
    }

    /// `len` bytes at address `rva`, if one section holds them all and the file does.
    fn at(&self, rva: u32, len: usize) -> Option<&'d [u8]> {
        let (offset, room) = self.locate(rva)?;
        if len as u64 > u64::from(room) {
            return None;
        }
        self.data.read_bytes_at(u64::from(offset), len as u64).ok()
    }

    /// Up to `count` whole entries of `size` bytes at `rva`: as many as the section and the file hold, so a table
    /// that runs off its end still gives its readable part. One lookup however many entries.
    fn entries(&self, rva: u32, count: usize, size: usize) -> Option<&'d [u8]> {
        let (offset, room) = self.locate(rva)?;
        let in_file = self.data.len().ok()?.saturating_sub(u64::from(offset));
        let fit = u64::from(room).min(in_file) / size as u64;
        let wanted = count.min(usize::try_from(fit).unwrap_or(usize::MAX));
        if wanted == 0 {
            return None;
        }
        self.data.read_bytes_at(u64::from(offset), (wanted * size) as u64).ok()
    }

    fn u32(&self, rva: u32) -> Option<u32> {
        Some(u32::from_le_bytes(self.at(rva, 4)?.try_into().ok()?))
    }

    /// The NUL-terminated string at `rva`, up to `max` bytes. None when it runs past the section or has no end.
    fn cstring(&self, rva: u32, max: u32) -> Option<String> {
        let (offset, room) = self.locate(rva)?;
        let end = u64::from(offset) + u64::from(room.min(max));
        let bytes = self.data.read_bytes_at_until(u64::from(offset)..end, 0).ok()?;
        Some(String::from_utf8_lossy(bytes).into_owned())
    }

    /// Thunk values from `rva` up to the zero that ends the array, at most `limit`.
    fn thunks(&self, rva: u32, wide: bool, limit: usize) -> Vec<u64> {
        let size = if wide { 8 } else { 4 };
        let mut values = Vec::new();
        while values.len() < limit {
            let want = THUNK_CHUNK.min(limit - values.len());
            let at = rva.saturating_add((values.len() * size) as u32);
            // The last chunk of a section may be short: take what is there.
            let Some(bytes) = self.entries(at, want, size) else { break };
            for chunk in bytes.chunks_exact(size) {
                let value = if wide {
                    u64::from_le_bytes(chunk.try_into().unwrap_or_default())
                } else {
                    u64::from(u32::from_le_bytes(chunk.try_into().unwrap_or_default()))
                };
                if value == 0 {
                    return values;
                }
                values.push(value);
            }
        }
        values
    }
}

pub(crate) fn open(gfx: &Gfx, path: &Path) -> Result<Details> {
    let report = report(path, true, Duration::from_millis(style::DETAILS_READ_MS)).ok_or_else(windows::core::Error::empty)?;
    Details::new(gfx, report)
}

/// The report for `path`, read for at most `budget`, or None when it isn't a PE image the parser can read. Most tests
/// leave `check_signature` (the Signature fact, waited for up to `DETAILS_READ_MS`) off: the check is slow.
fn report(path: &Path, check_signature: bool, budget: Duration) -> Option<Report> {
    let started = Instant::now();
    let source = Source::open(path, budget).ok()?;
    let data = source.data();
    let size = data.len().ok()?;
    let sign = check_signature.then_some(path);
    let mut report = match FileKind::parse(data).ok()? {
        FileKind::Pe32 => describe(&PeFile32::parse(data).ok()?, data, size, sign, started)?,
        FileKind::Pe64 => describe(&PeFile64::parse(data).ok()?, data, size, sign, started)?,
        _ => return None,
    };
    if source.cut_short() {
        report.note_cut_short();
    }
    Some(report)
}

/// `sign` is the file to check the signature of, if any, and when the preview started: the first frame waits for the
/// signature only until the preview's read budget is spent. None when the file isn't a program Peep can describe.
fn describe<'d, Pe: ImageNtHeaders>(
    file: &PeFile<'d, Pe, Capped<'d>>,
    data: Capped<'d>,
    size: u64,
    sign: Option<&Path>,
    started: Instant,
) -> Option<Report> {
    if file.section_table().iter().count() > MAX_SECTIONS {
        return None;
    }
    let header = file.nt_headers().file_header();
    let optional = file.nt_headers().optional_header();
    let machine = header.machine.get(LE).0;
    let subsystem = optional.subsystem().0;
    let is_dll = header.characteristics.get(LE).0 & FILE_IS_DLL != 0;
    let image = Image::new(data, file.section_table());
    let directory = |index: usize| {
        let entry = file.data_directory(index)?;
        let (rva, size) = (entry.virtual_address.get(LE), entry.size.get(LE));
        (rva != 0).then_some((rva, size))
    };
    // Asked for before the tables are walked, so the check runs while they are read.
    let ticket = sign.map(signature::request);
    let linked = link_time(header.time_date_stamp.get(LE), directory(DIRECTORY_DEBUG).is_some_and(|d| has_repro(&image, d)));
    let version = directory(DIRECTORY_RESOURCE).map(|d| version_info(&image, d.0)).unwrap_or_default();
    let mut facts = vec![
        Fact::new("Type", kind_name(is_dll, subsystem)),
        Fact::new("Machine", machine_name(machine)),
        Fact::new("Subsystem", subsystem_name(subsystem)),
        Fact::new("Linked", linked),
        Fact::or_dash("Product", version.product),
        Fact::or_dash("File version", version.file_version),
        Fact::or_dash("Company", version.company),
        Fact::or_dash("Description", version.description),
        Fact::new("Signature", ""),
    ];
    let signature_fact = facts.len() - 1;
    let imports = imports(&image, file.nt_headers().is_type_64(), directory(DIRECTORY_IMPORT));
    let exports = exports(&image, directory(DIRECTORY_EXPORT));
    // A check that answers within the budget needs no "Checking…" (design rule 1: nothing flashes for fast work).
    let late = ticket.and_then(|ticket| {
        let wait = Duration::from_millis(style::DETAILS_READ_MS).saturating_sub(started.elapsed());
        match ticket.answer.recv_timeout(wait) {
            Ok(answer) => {
                facts[signature_fact].value = answer;
                None
            }
            Err(RecvTimeoutError::Timeout) => Some(Late { fact: signature_fact, ticket }),
            Err(RecvTimeoutError::Disconnected) => {
                facts[signature_fact].value = CHECK_FAILED.to_owned();
                None
            }
        }
    });
    Some(Report {
        kind: Kind::Program,
        summary: facts::join([Some(machine_name(machine)), Some(gfx::bytes(size))]),
        facts,
        sections: vec![imports, exports],
        late,
    })
}

fn kind_name(is_dll: bool, subsystem: u16) -> &'static str {
    match (is_dll, subsystem) {
        (true, _) => "Library",
        (false, SUBSYSTEM_NATIVE) => "Driver",
        (false, _) => "Application",
    }
}

/// The CPU a program runs on, by the file header's machine field (PE format, "Machine Types").
fn machine_name(machine: u16) -> String {
    match machine {
        0x014C => "x86".into(),
        0x8664 => "x64".into(),
        0xAA64 => "ARM64".into(),
        0xA641 => "ARM64EC".into(),
        0x01C0 | 0x01C4 => "ARM".into(),
        0x0200 => "Itanium".into(),
        0x0EBC => "EFI byte code".into(),
        0x5032 => "RISC-V 32".into(),
        0x5064 => "RISC-V 64".into(),
        0x6232 => "LoongArch 32".into(),
        0x6264 => "LoongArch 64".into(),
        other => format!("Unknown (0x{other:04X})"),
    }
}

/// The subsystem the program asks for (PE format, "Windows Subsystem").
fn subsystem_name(subsystem: u16) -> String {
    match subsystem {
        1 => "Native".into(),
        2 => "Windows GUI".into(),
        3 => "Windows console".into(),
        5 => "OS/2 console".into(),
        7 => "POSIX console".into(),
        8 => "Windows 9x native".into(),
        9 => "Windows CE".into(),
        10 => "EFI application".into(),
        11 => "EFI boot service driver".into(),
        12 => "EFI runtime driver".into(),
        13 => "EFI ROM".into(),
        14 => "Xbox".into(),
        16 => "Windows boot application".into(),
        other => format!("Unknown ({other})"),
    }
}

/// Whether the debug directory has a "reproducible build" entry, which makes the link time a hash.
fn has_repro(image: &Image, (rva, size): (u32, u32)) -> bool {
    let len = (size as usize).min(DEBUG_ENTRY_BYTES * MAX_DEBUG_ENTRIES);
    let Some(bytes) = image.at(rva, len - len % DEBUG_ENTRY_BYTES) else { return false };
    bytes.as_chunks::<DEBUG_ENTRY_BYTES>().0.iter().any(|entry| {
        let kind = u32::from_le_bytes([
            entry[DEBUG_TYPE_OFFSET],
            entry[DEBUG_TYPE_OFFSET + 1],
            entry[DEBUG_TYPE_OFFSET + 2],
            entry[DEBUG_TYPE_OFFSET + 3],
        ]);
        kind == DEBUG_TYPE_REPRO
    })
}

/// Seconds from 1970 to 1990-01-01. No Windows program is older, so an earlier stamp is a hash or junk, not a date
/// (a reproducible build whose debug directory couldn't be read, say).
const EARLIEST_LINK_TIME: u32 = 631_152_000;

/// The link time line: a UTC date, a dash when it is zero or too early to be one, and a note when the field is
/// known not to be a date.
fn link_time(stamp: u32, reproducible: bool) -> String {
    if reproducible {
        "Reproducible build (no date)".to_owned()
    } else if stamp < EARLIEST_LINK_TIME {
        crate::style::UNKNOWN_VALUE.to_owned()
    } else {
        utc_minute(stamp)
    }
}

const SECONDS_PER_DAY: i64 = 86_400;
const SECONDS_PER_HOUR: i64 = 3_600;
const SECONDS_PER_MINUTE: i64 = 60;

/// `2024-03-05 14:22 UTC` for seconds since 1970.
fn utc_minute(seconds: u32) -> String {
    utc_minute_at(i64::from(seconds))
}

/// `utc_minute` for any second count, before 1970 or after 2106 too (certificates run to the year 9999).
pub(crate) fn utc_minute_at(seconds: i64) -> String {
    let (year, month, day) = civil_from_days(seconds.div_euclid(SECONDS_PER_DAY));
    let of_day = seconds.rem_euclid(SECONDS_PER_DAY);
    let (hour, minute) = (of_day / SECONDS_PER_HOUR, of_day % SECONDS_PER_HOUR / SECONDS_PER_MINUTE);
    format!("{year:04}-{month:02}-{day:02} {hour:02}:{minute:02} UTC")
}

/// The calendar date of a day count since 1970-01-01 (Howard Hinnant's `civil_from_days`, public domain).
fn civil_from_days(days: i64) -> (i64, i64, i64) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let day_of_era = z.rem_euclid(146_097);
    let year_of_era = (day_of_era - day_of_era / 1460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let shifted_month = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * shifted_month + 2) / 5 + 1;
    let month = if shifted_month < 10 { shifted_month + 3 } else { shifted_month - 9 };
    (year_of_era + era * 400 + i64::from(month <= 2), month, day)
}

// ---- imports ----

/// The DLLs a program imports and, under each, the functions it asks for.
fn imports(image: &Image, wide: bool, directory: Option<(u32, u32)>) -> Section {
    let mut section = Section::new("Imports", "No imports");
    section.columns = ["", "Functions"];
    let Some((table, _)) = directory else { return section };
    let ordinal_flag = if wide { ORDINAL_FLAG_64 } else { ORDINAL_FLAG_32 };
    let (mut dlls, mut functions) = (0usize, 0usize);
    let mut function_rows = 0usize;
    for index in 0..MAX_DESCRIPTORS {
        let at = table.saturating_add(index as u32 * DESCRIPTOR_BYTES);
        let Some(descriptor) = image.at(at, DESCRIPTOR_BYTES as usize) else { break };
        if descriptor.iter().all(|&byte| byte == 0) {
            break;
        }
        let word = |offset: usize| u32::from_le_bytes(descriptor[offset..offset + 4].try_into().unwrap_or_default());
        let (lookup, name, address) = (word(0), word(12), word(16));
        let thunks = image.thunks(if lookup != 0 { lookup } else { address }, wide, MAX_THUNKS_PER_DLL);
        dlls += 1;
        functions += thunks.len();
        if dlls > MAX_DLL_ROWS {
            continue;
        }
        let dll = image.cstring(name, MAX_NAME_BYTES).unwrap_or_else(|| crate::style::UNKNOWN_VALUE.to_owned());
        section.rows.push(Row::new(dll).cols("", facts::group(thunks.len() as u64)));
        for &thunk in &thunks {
            if function_rows == MAX_FUNCTION_ROWS {
                break;
            }
            function_rows += 1;
            let label = if thunk & ordinal_flag != 0 {
                format!("Ordinal {}", thunk & 0xFFFF)
            } else {
                // The name follows a two-byte hint.
                let name =
                    u32::try_from(thunk & 0x7FFF_FFFF).ok().and_then(|rva| image.cstring(rva.saturating_add(2), MAX_NAME_BYTES));
                name.unwrap_or_else(|| crate::style::UNKNOWN_VALUE.to_owned())
            };
            section.rows.push(Row::new(label).nested(1));
        }
    }
    let notes = [cut_note(dlls.min(MAX_DLL_ROWS), dlls, "DLLs"), cut_note(function_rows, functions, "imported functions")];
    section.note = join_notes(notes);
    section.title =
        format!("Imports ({} {})", facts::group(functions as u64), if functions == 1 { "function" } else { "functions" });
    section
}

fn join_notes(notes: impl IntoIterator<Item = Option<String>>) -> Option<String> {
    let notes: Vec<String> = notes.into_iter().flatten().collect();
    (!notes.is_empty()).then(|| notes.join(" \u{00B7} "))
}

// ---- exports ----

const EXPORT_DIRECTORY_BYTES: usize = 40;

/// The functions a library exports by name, with their addresses and ordinals.
fn exports(image: &Image, directory: Option<(u32, u32)>) -> Section {
    let mut section = Section::new("Exports", "No exports");
    section.columns = ["Address", "Ordinal"];
    let Some((rva, size)) = directory else { return section };
    let Some(table) = image.at(rva, EXPORT_DIRECTORY_BYTES) else { return section };
    let word = |offset: usize| u32::from_le_bytes(table[offset..offset + 4].try_into().unwrap_or_default());
    let (base, functions, names) = (word(16), word(20), word(24));
    let (functions_rva, names_rva, ordinals_rva) = (word(28), word(32), word(36));
    // A library that exports by ordinal only has no names table (its address is 0, which no section maps), and a
    // damaged table gives the entries that can be read.
    let wanted = (names as usize).min(MAX_EXPORT_ROWS);
    let name_rvas = image.entries(names_rva, wanted, 4).unwrap_or_default();
    let ordinals = image.entries(ordinals_rva, wanted, 2).unwrap_or_default();
    for (name_rva, ordinal) in name_rvas.as_chunks::<4>().0.iter().zip(ordinals.as_chunks::<2>().0) {
        let name_rva = u32::from_le_bytes(*name_rva);
        let index = u32::from(u16::from_le_bytes(*ordinal));
        let name = image.cstring(name_rva, MAX_NAME_BYTES).unwrap_or_else(|| crate::style::UNKNOWN_VALUE.to_owned());
        let target = image.u32(functions_rva.saturating_add(index.saturating_mul(4)));
        // An address inside the export table itself is a forwarder: another DLL's function by name.
        let address = match target {
            Some(target) if (rva..rva.saturating_add(size)).contains(&target) => "Forwarded".to_owned(),
            Some(target) => format!("{target:#X}"),
            None => crate::style::UNKNOWN_VALUE.to_owned(),
        };
        section.rows.push(Row::new(name).cols(address, (base.saturating_add(index)).to_string()));
    }
    let unnamed = functions.saturating_sub(names);
    let by_ordinal = (unnamed > 0).then(|| format!("{} more exported by ordinal only", facts::group(u64::from(unnamed))));
    section.note = join_notes([cut_note(section.rows.len(), names as usize, "named exports"), by_ordinal]);
    section.title = format!("Exports ({})", facts::group(u64::from(functions)));
    section
}

// ---- version resource ----

#[derive(Default, Debug, PartialEq)]
struct VersionInfo {
    product: Option<String>,
    file_version: Option<String>,
    company: Option<String>,
    description: Option<String>,
}

const RESOURCE_HEADER_BYTES: usize = 16;
const RESOURCE_ENTRY_BYTES: usize = 8;
const DATA_ENTRY_BYTES: usize = 16;

/// The first entries of the resource directory at `root + offset`: (name or ID, offset) pairs.
fn resource_entries(image: &Image, root: u32, offset: u32) -> Option<Vec<(u32, u32)>> {
    let at = root.checked_add(offset)?;
    let header = image.at(at, RESOURCE_HEADER_BYTES)?;
    let count =
        usize::from(u16::from_le_bytes([header[12], header[13]])) + usize::from(u16::from_le_bytes([header[14], header[15]]));
    let count = count.min(MAX_RESOURCE_ENTRIES);
    let bytes = image.at(at.checked_add(RESOURCE_HEADER_BYTES as u32)?, count * RESOURCE_ENTRY_BYTES)?;
    Some(
        bytes
            .as_chunks::<RESOURCE_ENTRY_BYTES>()
            .0
            .iter()
            .map(|entry| {
                let word = |at: usize| u32::from_le_bytes(entry[at..at + 4].try_into().unwrap_or_default());
                (word(0), word(4))
            })
            .collect(),
    )
}

/// The address and size of the first version block in the resource tree rooted at `root`.
fn version_block(image: &Image, root: u32) -> Option<(u32, u32)> {
    let mut offset = resource_entries(image, root, 0)?
        .into_iter()
        .find(|&(id, to)| id == RESOURCE_TYPE_VERSION && to & RESOURCE_SUBDIRECTORY != 0)?
        .1
        & !RESOURCE_SUBDIRECTORY;
    // Name or ID, then language: the first of each.
    for _ in 1..RESOURCE_LEVELS {
        let (_, to) = *resource_entries(image, root, offset)?.first()?;
        if to & RESOURCE_SUBDIRECTORY == 0 {
            offset = to;
            break;
        }
        offset = to & !RESOURCE_SUBDIRECTORY;
    }
    let entry = image.at(root.checked_add(offset)?, DATA_ENTRY_BYTES)?;
    let word = |at: usize| u32::from_le_bytes(entry[at..at + 4].try_into().unwrap_or_default());
    Some((word(0), word(4).min(MAX_VERSION_BYTES)))
}

fn version_info(image: &Image, root: u32) -> VersionInfo {
    let Some((rva, size)) = version_block(image, root) else { return VersionInfo::default() };
    image.at(rva, size as usize).map(parse_version).unwrap_or_default()
}

/// Most `VS_VERSIONINFO` blocks read at one level; real ones hold a dozen strings.
const MAX_VERSION_BLOCKS: usize = 64;
const VERSION_HEADER_BYTES: usize = 6;
/// `wType` of a block whose value is text (its length counts UTF-16 units, not bytes).
const VERSION_TEXT: u16 = 1;

/// One block of a version resource: its key, its value, and the blocks nested in it.
struct Block<'a> {
    key: String,
    value: &'a [u8],
    children: &'a [u8],
    /// Bytes this block takes, including the padding that aligns the next one.
    size: usize,
}

fn align4(n: usize) -> usize {
    (n + 3) & !3
}

/// Reads the block at the start of `data` (`VS_VERSIONINFO`, `StringFileInfo`, a string table, or a string).
fn block(data: &[u8]) -> Option<Block<'_>> {
    let header = data.get(..VERSION_HEADER_BYTES)?;
    let length = usize::from(u16::from_le_bytes([header[0], header[1]]));
    let value_len = usize::from(u16::from_le_bytes([header[2], header[3]]));
    let kind = u16::from_le_bytes([header[4], header[5]]);
    if length < VERSION_HEADER_BYTES || length > data.len() {
        return None;
    }
    let body = &data[..length];
    let units: Vec<u16> = body[VERSION_HEADER_BYTES..]
        .as_chunks::<2>()
        .0
        .iter()
        .map(|&pair| u16::from_le_bytes(pair))
        .take_while(|&unit| unit != 0)
        .collect();
    let key_end = VERSION_HEADER_BYTES + (units.len() + 1) * 2;
    let value_start = align4(key_end).min(length);
    let value_bytes = if kind == VERSION_TEXT { value_len * 2 } else { value_len };
    let value_end = value_start.saturating_add(value_bytes).min(length);
    Some(Block {
        key: String::from_utf16_lossy(&units),
        value: &body[value_start..value_end],
        children: &body[align4(value_end).min(length)..],
        size: align4(length),
    })
}

/// The blocks nested in `data`, in order.
fn blocks(mut data: &[u8]) -> Vec<Block<'_>> {
    let mut found = Vec::new();
    while found.len() < MAX_VERSION_BLOCKS {
        let Some(next) = block(data) else { break };
        data = data.get(next.size..).unwrap_or_default();
        found.push(next);
    }
    found
}

/// A string block's text, without its terminator.
fn text_value(value: &[u8]) -> String {
    let units: Vec<u16> =
        value.as_chunks::<2>().0.iter().map(|&pair| u16::from_le_bytes(pair)).take_while(|&unit| unit != 0).collect();
    String::from_utf16_lossy(&units).trim().to_owned()
}

/// Product, file version, company, and description from a `VS_VERSIONINFO` resource.
fn parse_version(data: &[u8]) -> VersionInfo {
    let mut info = VersionInfo::default();
    let Some(root) = block(data) else { return info };
    let Some(string_info) = blocks(root.children).into_iter().find(|b| b.key == "StringFileInfo") else { return info };
    // The first string table: tables are per language and a program usually has one.
    let Some(table) = blocks(string_info.children).into_iter().next() else { return info };
    for string in blocks(table.children) {
        let slot = match string.key.as_str() {
            "ProductName" => &mut info.product,
            "FileVersion" => &mut info.file_version,
            "CompanyName" => &mut info.company,
            "FileDescription" => &mut info.description,
            _ => continue,
        };
        *slot = Some(text_value(string.value)).filter(|text| !text.is_empty());
    }
    info
}

#[cfg(test)]
mod tests {
    use super::*;

    fn utf16z(text: &str) -> Vec<u8> {
        text.encode_utf16().chain([0]).flat_map(u16::to_le_bytes).collect()
    }

    /// One version block: header, key, padding, value, padding, children.
    fn make_block(key: &str, kind: u16, value: &[u8], value_len: u16, children: &[u8]) -> Vec<u8> {
        let mut body = vec![0u8; VERSION_HEADER_BYTES];
        body.extend(utf16z(key));
        body.resize(align4(body.len()), 0);
        body.extend_from_slice(value);
        body.resize(align4(body.len()), 0);
        body.extend_from_slice(children);
        let length = body.len() as u16;
        body[..2].copy_from_slice(&length.to_le_bytes());
        body[2..4].copy_from_slice(&value_len.to_le_bytes());
        body[4..6].copy_from_slice(&kind.to_le_bytes());
        body.resize(align4(body.len()), 0);
        body
    }

    fn string(key: &str, value: &str) -> Vec<u8> {
        let text = utf16z(value);
        make_block(key, VERSION_TEXT, &text, (text.len() / 2) as u16, &[])
    }

    fn version_resource(strings: &[(&str, &str)]) -> Vec<u8> {
        let table: Vec<u8> = strings.iter().flat_map(|(k, v)| string(k, v)).collect();
        let table = make_block("040904B0", VERSION_TEXT, &[], 0, &table);
        let string_info = make_block("StringFileInfo", VERSION_TEXT, &[], 0, &table);
        make_block("VS_VERSION_INFO", 0, &[0u8; 52], 52, &string_info)
    }

    #[test]
    fn a_version_resource_gives_product_version_company_and_description() {
        let data = version_resource(&[
            ("CompanyName", "Contoso Ltd."),
            ("FileDescription", "Contoso Notes"),
            ("FileVersion", "1.2.3.4"),
            ("InternalName", "notes"),
            ("ProductName", "Notes"),
        ]);
        assert_eq!(
            parse_version(&data),
            VersionInfo {
                product: Some("Notes".into()),
                file_version: Some("1.2.3.4".into()),
                company: Some("Contoso Ltd.".into()),
                description: Some("Contoso Notes".into()),
            }
        );
    }

    #[test]
    fn missing_or_empty_strings_stay_none() {
        let data = version_resource(&[("ProductName", ""), ("FileVersion", "9")]);
        let info = parse_version(&data);
        assert_eq!(info.product, None);
        assert_eq!(info.file_version.as_deref(), Some("9"));
        assert_eq!(info.company, None);
    }

    #[test]
    fn truncated_and_hostile_version_data_never_panics_or_loops() {
        let data = version_resource(&[("ProductName", "Notes"), ("CompanyName", "Contoso")]);
        // Every prefix of a good resource.
        for cut in 0..data.len() {
            let _ = parse_version(&data[..cut]);
        }
        // Every single byte overwritten with the extremes, including the length and value-length fields.
        for at in 0..data.len() {
            for byte in [0x00, 0xFF, 0x7F, 0x01] {
                let mut hostile = data.clone();
                hostile[at] = byte;
                let _ = parse_version(&hostile);
            }
        }
        assert_eq!(parse_version(&[]), VersionInfo::default());
        assert_eq!(parse_version(&[0xFF; 64]), VersionInfo::default());
        // A length smaller than its own header, and one longer than the data.
        assert!(block(&[2, 0, 0, 0, 0, 0, 0, 0]).is_none());
        assert!(block(&[0xFF, 0xFF, 0, 0, 0, 0, 0, 0]).is_none());
    }

    #[test]
    fn nesting_cannot_run_away() {
        // A block whose children are itself, over and over: reading stops at the block cap, not the data's end.
        let mut data = make_block("A", VERSION_TEXT, &[], 0, &[]);
        for _ in 0..200 {
            data = make_block("A", VERSION_TEXT, &[], 0, &data);
        }
        assert!(blocks(&data).len() <= MAX_VERSION_BLOCKS);
        let _ = parse_version(&data);
    }

    #[test]
    fn link_times_are_utc_dates() {
        assert_eq!(utc_minute(0), "1970-01-01 00:00 UTC");
        assert_eq!(utc_minute(951_782_400), "2000-02-29 00:00 UTC");
        assert_eq!(utc_minute(1_700_000_000), "2023-11-14 22:13 UTC");
        assert_eq!(utc_minute(u32::MAX), "2106-02-07 06:28 UTC");
    }

    #[test]
    fn a_zero_or_reproducible_stamp_is_not_shown_as_a_date() {
        assert_eq!(link_time(0, false), crate::style::UNKNOWN_VALUE);
        assert_eq!(link_time(EARLIEST_LINK_TIME - 1, false), crate::style::UNKNOWN_VALUE);
        assert_eq!(link_time(EARLIEST_LINK_TIME, false), "1990-01-01 00:00 UTC");
        assert_eq!(link_time(1_700_000_000, true), "Reproducible build (no date)");
        assert_eq!(link_time(1_700_000_000, false), "2023-11-14 22:13 UTC");
    }

    #[test]
    fn machines_and_subsystems_have_names() {
        assert_eq!(machine_name(0x8664), "x64");
        assert_eq!(machine_name(0x014C), "x86");
        assert_eq!(machine_name(0xAA64), "ARM64");
        assert_eq!(machine_name(0x1234), "Unknown (0x1234)");
        assert_eq!(subsystem_name(2), "Windows GUI");
        assert_eq!(subsystem_name(3), "Windows console");
        assert_eq!(subsystem_name(99), "Unknown (99)");
        assert_eq!(kind_name(true, 2), "Library");
        assert_eq!(kind_name(false, SUBSYSTEM_NATIVE), "Driver");
        assert_eq!(kind_name(false, 2), "Application");
    }

    #[test]
    fn notes_join_only_the_ones_that_exist() {
        assert_eq!(join_notes([None, None]), None);
        assert_eq!(join_notes([Some("a".into()), None, Some("b".into())]).as_deref(), Some("a \u{00B7} b"));
    }

    // ---- built files ----

    const SECTION_RVA: u32 = 0x1000;
    const SECTION_FILE_OFFSET: usize = 0x400;
    const SECTION_BYTES: usize = 0x800;

    fn put(bytes: &mut [u8], at: usize, value: &[u8]) {
        bytes[at..at + value.len()].copy_from_slice(value);
    }

    /// A 64-bit PE with one section whose bytes the caller fills, and the import and export directories pointing at
    /// the section's first and 0x400th byte.
    fn built_pe(fill: impl FnOnce(&mut [u8])) -> Vec<u8> {
        let mut pe = vec![0u8; SECTION_FILE_OFFSET + SECTION_BYTES];
        let nt = 0x40;
        put(&mut pe, 0, b"MZ");
        put(&mut pe, 0x3C, &(nt as u32).to_le_bytes());
        put(&mut pe, nt, b"PE\0\0");
        let file_header = nt + 4;
        put(&mut pe, file_header, &0x8664u16.to_le_bytes());
        put(&mut pe, file_header + 2, &1u16.to_le_bytes());
        put(&mut pe, file_header + 16, &0xF0u16.to_le_bytes());
        let optional = file_header + 20;
        put(&mut pe, optional, &0x20Bu16.to_le_bytes());
        put(&mut pe, optional + 32, &0x1000u32.to_le_bytes());
        put(&mut pe, optional + 36, &0x200u32.to_le_bytes());
        put(&mut pe, optional + 56, &0x2000u32.to_le_bytes());
        put(&mut pe, optional + 60, &0x400u32.to_le_bytes());
        put(&mut pe, optional + 68, &3u16.to_le_bytes());
        put(&mut pe, optional + 108, &16u32.to_le_bytes());
        let directories = optional + 112;
        put(&mut pe, directories + DIRECTORY_EXPORT * 8, &(SECTION_RVA + 0x400).to_le_bytes());
        put(&mut pe, directories + DIRECTORY_EXPORT * 8 + 4, &0x100u32.to_le_bytes());
        put(&mut pe, directories + DIRECTORY_IMPORT * 8, &SECTION_RVA.to_le_bytes());
        put(&mut pe, directories + DIRECTORY_IMPORT * 8 + 4, &0x100u32.to_le_bytes());
        let section = optional + 0xF0;
        put(&mut pe, section, b".data\0\0\0");
        put(&mut pe, section + 8, &(SECTION_BYTES as u32).to_le_bytes());
        put(&mut pe, section + 12, &SECTION_RVA.to_le_bytes());
        put(&mut pe, section + 16, &(SECTION_BYTES as u32).to_le_bytes());
        put(&mut pe, section + 20, &(SECTION_FILE_OFFSET as u32).to_le_bytes());
        fill(&mut pe[SECTION_FILE_OFFSET..]);
        pe
    }

    /// Import descriptor number `index` of the section's table, with its thunk array and DLL name at section offsets.
    fn descriptor(section: &mut [u8], index: usize, thunks: u32, name: u32) {
        let at = index * DESCRIPTOR_BYTES as usize;
        put(section, at, &(SECTION_RVA + thunks).to_le_bytes());
        put(section, at + 12, &(SECTION_RVA + name).to_le_bytes());
        put(section, at + 16, &(SECTION_RVA + thunks).to_le_bytes());
    }

    fn report_of(bytes: &[u8], name: &str) -> Option<Report> {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(name);
        std::fs::write(&path, bytes).unwrap();
        let report = report(&path, false, style::UNHURRIED);
        std::fs::remove_file(path).unwrap();
        report
    }

    #[test]
    fn a_built_program_lists_its_imports_and_names_by_ordinal() {
        let pe = built_pe(|section| {
            descriptor(section, 0, 0x100, 0x80);
            put(section, 0x80, b"good.dll\0");
            // Two thunks, a name (hint 0 then the text) and an ordinal, then the zero that ends them.
            put(section, 0x100, &(u64::from(SECTION_RVA) + 0x180).to_le_bytes());
            put(section, 0x108, &((1u64 << 63) | 7).to_le_bytes());
            put(section, 0x182, b"DoThing\0");
        });
        let report = report_of(&pe, "built.exe").expect("a built PE parses");
        assert_eq!(fact(&report, "Machine"), "x64");
        assert_eq!(fact(&report, "Subsystem"), "Windows console");
        let imports = &report.sections[0];
        let names: Vec<&str> = imports.rows.iter().map(|row| row.name.as_str()).collect();
        assert_eq!(names, ["good.dll", "DoThing", "Ordinal 7"]);
        assert_eq!(imports.rows[0].cols[1], "2");
        assert_eq!(imports.title, "Imports (2 functions)");
        assert!(report.sections[1].rows.is_empty());
    }

    #[test]
    fn hostile_tables_are_cut_not_followed() {
        let pe = built_pe(|section| {
            // 40 descriptors that never end and all point at the same endless run of thunks.
            for index in 0..40 {
                descriptor(section, index, 0x100, 0x80);
            }
            put(section, 0x80, b"loop.dll\0");
            for slot in 0..(0x300 / 8) {
                put(section, 0x100 + slot * 8, &(u64::from(SECTION_RVA) + 0x80 - 2).to_le_bytes());
            }
            // An export table that claims four billion names and functions.
            put(section, 0x400 + 16, &1u32.to_le_bytes());
            put(section, 0x400 + 20, &u32::MAX.to_le_bytes());
            put(section, 0x400 + 24, &u32::MAX.to_le_bytes());
            put(section, 0x400 + 28, &SECTION_RVA.to_le_bytes());
            put(section, 0x400 + 32, &SECTION_RVA.to_le_bytes());
            put(section, 0x400 + 36, &SECTION_RVA.to_le_bytes());
        });
        let report = report_of(&pe, "hostile.exe").expect("the headers are fine");
        let imports = &report.sections[0];
        assert!(imports.rows.len() <= MAX_DLL_ROWS + MAX_FUNCTION_ROWS);
        assert!(imports.rows.iter().all(|row| row.name.chars().count() <= 300));
        assert!(report.sections[1].rows.len() <= MAX_EXPORT_ROWS);
    }

    #[test]
    fn a_name_that_runs_off_the_section_is_a_dash() {
        let pe = built_pe(|section| {
            descriptor(section, 0, 0x100, 0x7F0);
            // The DLL name starts in the section's last bytes with no terminator.
            section[0x7F0..].fill(b'A');
        });
        let report = report_of(&pe, "unterminated.exe").expect("the headers are fine");
        assert_eq!(report.sections[0].rows[0].name, crate::style::UNKNOWN_VALUE);
    }

    /// A built PE whose export directory lists `functions` functions and `names` names, with the three tables where
    /// the caller says (section offsets). The section's other bytes come from `fill`.
    fn exporting(functions: u32, names: u32, tables: (u32, u32, u32), fill: impl FnOnce(&mut [u8])) -> Vec<u8> {
        built_pe(|section| {
            put(section, 0x400 + 16, &1u32.to_le_bytes());
            put(section, 0x400 + 20, &functions.to_le_bytes());
            put(section, 0x400 + 24, &names.to_le_bytes());
            let rva = |offset: u32| if offset == 0 { 0 } else { SECTION_RVA + offset };
            put(section, 0x400 + 28, &rva(tables.0).to_le_bytes());
            put(section, 0x400 + 32, &rva(tables.1).to_le_bytes());
            put(section, 0x400 + 36, &rva(tables.2).to_le_bytes());
            fill(section);
        })
    }

    #[test]
    fn a_library_that_exports_by_ordinal_only_says_so() {
        // MFC-style: functions but no names, so the names and ordinals tables have address 0, which no section maps.
        let report = report_of(&exporting(3, 0, (0x600, 0, 0), |_| {}), "ordinals.dll").expect("parses");
        let exports = &report.sections[1];
        assert!(exports.rows.is_empty());
        assert_eq!(exports.title, "Exports (3)");
        assert_eq!(exports.note.as_deref(), Some("3 more exported by ordinal only"));
    }

    #[test]
    fn a_names_table_cut_off_by_its_section_keeps_the_names_it_can_read() {
        // The table claims five names but only two fit before the section ends; the ordinals are all there.
        let pe = exporting(5, 5, (0x600, 0x7F8, 0x680), |section| {
            for index in 0..5u16 {
                put(section, 0x680 + usize::from(index) * 2, &index.to_le_bytes());
            }
            put(section, 0x7F8, &(SECTION_RVA + 0x700).to_le_bytes());
            put(section, 0x7FC, &(SECTION_RVA + 0x710).to_le_bytes());
            put(section, 0x700, b"Alpha\0");
            put(section, 0x710, b"Beta\0");
        });
        let report = report_of(&pe, "cut-names.dll").expect("parses");
        let exports = &report.sections[1];
        let names: Vec<&str> = exports.rows.iter().map(|row| row.name.as_str()).collect();
        assert_eq!(names, ["Alpha", "Beta"]);
        assert_eq!(exports.note.as_deref(), Some("First 2 of 5 named exports"));
    }

    #[test]
    fn a_thunk_run_that_reaches_the_section_end_costs_two_lookups_not_hundreds() {
        // Four thunks fill the section's last 32 bytes with no zero after them. The old search tried a read of every
        // length from 512 thunks down, each scanning the section table.
        let pe = built_pe(|section| {
            for slot in 0..4 {
                put(section, 0x7E0 + slot * 8, &1u64.to_le_bytes());
            }
        });
        with_image(&pe, "run.exe", |image| {
            assert_eq!(image.thunks(SECTION_RVA + 0x7E0, true, MAX_THUNKS_PER_DLL).len(), 4);
            assert!(image.lookups.get() <= 2, "{} lookups", image.lookups.get());
        });
    }

    #[test]
    fn address_lookups_are_budgeted() {
        with_image(&built_pe(|_| {}), "budget.exe", |image| {
            for _ in 0..MAX_LOOKUPS {
                assert!(image.locate(SECTION_RVA).is_some());
            }
            // The budget is spent: even an address the section maps is refused.
            assert!(image.locate(SECTION_RVA).is_none());
            assert!(image.at(SECTION_RVA, 4).is_none());
            assert!(image.cstring(SECTION_RVA, 8).is_none());
            assert!(image.entries(SECTION_RVA, 4, 4).is_none());
        });
    }

    fn with_image<R>(bytes: &[u8], name: &str, check: impl FnOnce(&Image) -> R) -> R {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(name);
        std::fs::write(&path, bytes).unwrap();
        let source = Source::open(&path, style::UNHURRIED).unwrap();
        let data = source.data();
        let file = PeFile64::parse(data).unwrap();
        let result = check(&Image::new(data, file.section_table()));
        std::fs::remove_file(path).unwrap();
        result
    }

    /// Where the first section header sits in `built_pe`.
    const FIRST_SECTION_HEADER: usize = 0x40 + 4 + 20 + 0xF0;
    const SECTION_HEADER_BYTES: usize = 40;

    /// A 64-bit PE with `count` empty sections and nothing else. Their addresses start past `SECTION_RVA`, so the
    /// import and export directories point at nothing.
    fn pe_with_sections(count: u16) -> Vec<u8> {
        let mut pe = built_pe(|_| {});
        pe.truncate(FIRST_SECTION_HEADER);
        put_count(&mut pe, count);
        for index in 0..u32::from(count) {
            let mut header = [0u8; SECTION_HEADER_BYTES];
            header[..4].copy_from_slice(b".sec");
            header[8..12].copy_from_slice(&0x10u32.to_le_bytes());
            header[12..16].copy_from_slice(&(0x2000 + index.wrapping_mul(0x1000)).to_le_bytes());
            pe.extend_from_slice(&header);
        }
        pe
    }

    fn put_count(pe: &mut [u8], count: u16) {
        put(pe, 0x40 + 4 + 2, &count.to_le_bytes());
    }

    /// A header can claim 65,535 sections (a 2.6 MB table). Every address lookup scans the whole table, and 4,096
    /// import descriptors with unmapped thunk addresses turned that into minutes on the card's thread. The loader
    /// accepts 96, so a file past that is not a program: it is refused, and quickly.
    #[test]
    fn a_header_claiming_too_many_sections_is_refused_without_scanning_them() {
        let started = Instant::now();
        assert!(report_of(&pe_with_sections(u16::MAX), "sections.exe").is_none());
        assert!(report_of(&pe_with_sections(MAX_SECTIONS as u16 + 1), "sections-97.exe").is_none());
        let at_the_limit = report_of(&pe_with_sections(MAX_SECTIONS as u16), "sections-96.exe");
        assert!(at_the_limit.is_some(), "96 sections are what the loader accepts");
        assert!(started.elapsed() < style::UNHURRIED, "took {:?}", started.elapsed());
    }

    /// The worst a 96-section file can do: 4,096 import descriptors, each with a thunk address no section maps.
    #[test]
    fn many_descriptors_with_unmapped_thunks_finish_quickly() {
        let mut pe = pe_with_sections(MAX_SECTIONS as u16);
        // The imports live in a real section: put one at SECTION_RVA with data past the section table.
        let table_end = pe.len();
        let data_at = table_end.div_ceil(0x200) * 0x200;
        pe.resize(data_at + MAX_DESCRIPTORS * DESCRIPTOR_BYTES as usize + 0x200, 0);
        let first = FIRST_SECTION_HEADER;
        put(&mut pe, first + 12, &SECTION_RVA.to_le_bytes());
        put(&mut pe, first + 8, &(MAX_DESCRIPTORS as u32 * DESCRIPTOR_BYTES).to_le_bytes());
        put(&mut pe, first + 16, &(MAX_DESCRIPTORS as u32 * DESCRIPTOR_BYTES).to_le_bytes());
        put(&mut pe, first + 20, &(data_at as u32).to_le_bytes());
        // The import directory entry (index 1) points at the table.
        let directories = 0x40 + 4 + 20 + 112;
        put(&mut pe, directories + DIRECTORY_IMPORT * 8, &SECTION_RVA.to_le_bytes());
        put(&mut pe, directories + DIRECTORY_IMPORT * 8 + 4, &0x100u32.to_le_bytes());
        for index in 0..MAX_DESCRIPTORS {
            let at = data_at + index * DESCRIPTOR_BYTES as usize;
            put(&mut pe, at, &0x7000_0000u32.to_le_bytes());
            put(&mut pe, at + 12, &0x7000_0000u32.to_le_bytes());
            put(&mut pe, at + 16, &0x7000_0000u32.to_le_bytes());
        }
        let started = Instant::now();
        let report = report_of(&pe, "descriptors.exe").expect("the headers are fine");
        assert!(started.elapsed() < style::UNHURRIED, "took {:?}", started.elapsed());
        // Every descriptor was counted, and none had a thunk to show.
        assert_eq!(report.sections[0].title, "Imports (0 functions)");
    }

    // ---- real and broken files ----

    fn system32(name: &str) -> std::path::PathBuf {
        let root = std::env::var_os("SystemRoot").map(std::path::PathBuf::from).unwrap_or_default();
        root.join("System32").join(name)
    }

    fn fact<'a>(report: &'a Report, label: &str) -> &'a str {
        report.facts.iter().find(|f| f.label == label).map(|f| f.value.as_str()).unwrap_or_default()
    }

    #[test]
    fn notepad_describes_itself() {
        let report = report(&system32("notepad.exe"), true, style::UNHURRIED).expect("notepad is a PE");
        assert_eq!(fact(&report, "Type"), "Application");
        assert_eq!(fact(&report, "Machine"), machine_name(if cfg!(target_arch = "aarch64") { 0xAA64 } else { 0x8664 }));
        assert_eq!(fact(&report, "Subsystem"), "Windows GUI");
        assert!(fact(&report, "Company").contains("Microsoft"), "{}", fact(&report, "Company"));
        assert!(fact(&report, "File version").contains('.'));
        assert!(
            report.sections[0]
                .rows
                .iter()
                .any(|row| row.name.eq_ignore_ascii_case("kernel32.dll")
                    || row.name.to_ascii_lowercase().starts_with("api-ms-win"))
        );
        // Either the answer came within the first frame's budget, or the card says "Checking…" and gets it later.
        assert!(report.late.is_some() || !fact(&report, "Signature").is_empty());
    }

    #[test]
    fn kernel32_lists_exports_and_a_library_type() {
        let report = report(&system32("kernel32.dll"), false, style::UNHURRIED).expect("kernel32 is a PE");
        assert_eq!(fact(&report, "Type"), "Library");
        let exports = &report.sections[1];
        assert!(exports.rows.iter().any(|row| row.name == "CreateFileW"), "{} rows", exports.rows.len());
        assert!(exports.rows.len() <= MAX_EXPORT_ROWS);
    }

    #[test]
    fn a_program_with_no_imports_or_resources_still_describes_itself() {
        // A resource-only DLL has a resource section and (almost) no code.
        let mui = std::fs::read_dir(system32("en-US"))
            .ok()
            .and_then(|entries| entries.flatten().map(|e| e.path()).find(|p| p.extension().is_some_and(|ext| ext == "mui")));
        if let Some(path) = mui {
            let report = report(&path, false, style::UNHURRIED).expect("a .mui file is a PE");
            assert!(report.sections[0].rows.len() <= MAX_DLL_ROWS + MAX_FUNCTION_ROWS);
        }
    }

    #[test]
    fn files_that_are_not_pe_images_are_refused() {
        let dir = tempfile::tempdir().unwrap();
        let cases: [(&str, Vec<u8>); 5] = [
            ("empty.exe", vec![]),
            ("text.exe", b"hello".to_vec()),
            ("mz.exe", b"MZ".to_vec()),
            ("elf.exe", b"\x7fELF\x02\x01\x01\0".to_vec()),
            ("dos.exe", {
                let mut dos = vec![0u8; 64];
                dos[..2].copy_from_slice(b"MZ");
                dos
            }),
        ];
        for (name, bytes) in cases {
            let path = dir.path().join(name);
            std::fs::write(&path, bytes).unwrap();
            assert!(report(&path, false, style::UNHURRIED).is_none(), "{name}");
        }
        assert!(report(&dir.path().join("missing.exe"), false, style::UNHURRIED).is_none());
    }

    /// Cuts a real program off at many places and flips bytes in its headers: it must parse or be refused, never
    /// panic, and never read more than the caps allow.
    #[test]
    fn truncated_and_damaged_programs_never_panic() {
        let original = std::fs::read(system32("notepad.exe")).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("damaged.exe");
        let head = original.len().min(4096);
        for cut in [0, 1, 2, 63, 64, 100, 200, 300, 400, 600, 1000, 2000, 4000, original.len() / 2, original.len() - 1] {
            std::fs::write(&path, &original[..cut.min(original.len())]).unwrap();
            let _ = report(&path, false, style::UNHURRIED);
        }
        // The DOS header's pointer to the NT headers, and the NT headers themselves.
        let nt = u32::from_le_bytes(original[0x3C..0x40].try_into().unwrap()) as usize;
        for at in (0x3C..0x40).chain(nt..(nt + 0x100).min(head)) {
            for byte in [0x00, 0xFF, 0x7F, 0x80] {
                let mut damaged = original[..head.max(nt + 0x200).min(original.len())].to_vec();
                damaged[at] = byte;
                std::fs::write(&path, &damaged).unwrap();
                let _ = report(&path, false, style::UNHURRIED);
            }
        }
        std::fs::remove_file(path).unwrap();
    }
}
