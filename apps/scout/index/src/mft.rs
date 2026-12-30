//! Pure parsing of NTFS file records: update-sequence fixups, attribute walking, `$STANDARD_INFORMATION`,
//! `$FILE_NAME`, and the `$DATA` run list. Offsets follow Microsoft's `FILE_RECORD_SEGMENT_HEADER`,
//! `ATTRIBUTE_RECORD_HEADER`, `STANDARD_INFORMATION`, and `FILE_NAME` layouts (NTFS on-disk format, as documented
//! in the Windows Driver Kit headers and the Linux-NTFS project's "NTFS Documentation").
use crate::names;
use anyhow::{Context, Result, bail, ensure};

/// "FILE": the signature at the start of every in-use file record.
const FILE_SIGNATURE: &[u8; 4] = b"FILE";
/// "BAAD": the signature NTFS gives a record whose update-sequence check failed (the Linux-NTFS project's
/// "NTFS Documentation", file record magic). Such a record is damaged, not free.
const BAAD_SIGNATURE: &[u8; 4] = b"BAAD";
/// Header field offsets in a file record. `HEADER_LSN` is the record's `$LogFile` sequence number, which NTFS
/// changes every time it modifies the record (Linux-NTFS "NTFS Documentation", file record header: "Changed
/// every time the record is modified").
const HEADER_USA_OFFSET: usize = 0x04;
const HEADER_USA_COUNT: usize = 0x06;
const HEADER_LSN: usize = 0x08;
const HEADER_SEQUENCE: usize = 0x10;
const HEADER_FIRST_ATTRIBUTE: usize = 0x14;
const HEADER_FLAGS: usize = 0x16;
const HEADER_BASE_RECORD: usize = 0x20;
/// Record header flags.
const RECORD_IN_USE: u16 = 0x0001;
const RECORD_IS_DIRECTORY: u16 = 0x0002;

/// Attribute header field offsets.
const ATTR_TYPE: usize = 0x00;
const ATTR_LENGTH: usize = 0x04;
const ATTR_NON_RESIDENT: usize = 0x08;
const ATTR_NAME_LENGTH: usize = 0x09;
const ATTR_RESIDENT_VALUE_LENGTH: usize = 0x10;
const ATTR_RESIDENT_VALUE_OFFSET: usize = 0x14;
/// A non-resident attribute's first virtual cluster number: 0 for the first extent, and the VCN an extension
/// record's extent continues at.
const ATTR_NONRESIDENT_STARTING_VCN: usize = 0x10;
const ATTR_NONRESIDENT_RUNS_OFFSET: usize = 0x20;
const ATTR_NONRESIDENT_DATA_SIZE: usize = 0x30;
/// Attribute type codes.
const TYPE_STANDARD_INFORMATION: u32 = 0x10;
const TYPE_ATTRIBUTE_LIST: u32 = 0x20;
const TYPE_FILE_NAME: u32 = 0x30;
const TYPE_DATA: u32 = 0x80;
/// `$BITMAP`: in `$MFT`'s record 0, one bit per record saying whether it is allocated.
const TYPE_BITMAP: u32 = 0xB0;
const TYPE_END: u32 = 0xFFFF_FFFF;

/// `$STANDARD_INFORMATION` value: last write time (FILETIME) at offset 8.
const SI_MODIFIED: usize = 0x08;
/// `$STANDARD_INFORMATION` value, NTFS 3.0 and later (72 bytes): the security ID at 0x34, the key of the
/// file's security descriptor in `$Secure`. Files with the same ID share one descriptor; 0 means none was
/// assigned (a volume upgraded from NTFS 1.x may still keep a `$SECURITY_DESCRIPTOR` attribute instead).
const SI_SECURITY_ID: usize = 0x34;
/// `$FILE_NAME` value: parent reference at 0, name length (UTF-16 units) at 0x40, namespace at 0x41, name at 0x42.
const FN_PARENT: usize = 0x00;
const FN_NAME_LENGTH: usize = 0x40;
const FN_NAMESPACE: usize = 0x41;
const FN_NAME: usize = 0x42;
/// `$FILE_NAME` namespace 2 is the generated 8.3 DOS alias; Everything lists only the long name.
const NAMESPACE_DOS: u8 = 2;
/// `$ATTRIBUTE_LIST` entry (`ATTRIBUTE_LIST_ENTRY`): type at 0, entry length at 4, and the file reference of the
/// record holding the attribute at 0x10.
const LIST_TYPE: usize = 0x00;
const LIST_ENTRY_LENGTH: usize = 0x04;
const LIST_SEGMENT: usize = 0x10;
/// Attribute name length (UTF-16 units; 0 for an unnamed attribute) at 6, and the entry's starting VCN at 8.
const LIST_NAME_LENGTH: usize = 0x06;
const LIST_STARTING_VCN: usize = 0x08;
/// The shortest attribute list entry: the fixed fields up to the attribute name at 0x1A.
const LIST_ENTRY_MIN: usize = 0x1A;
/// The low 48 bits of a file reference are the record number; the high 16 are its sequence number.
pub const RECORD_NUMBER_MASK: u64 = 0x0000_FFFF_FFFF_FFFF;
/// Shift from a file reference to its sequence number.
pub const SEQUENCE_SHIFT: u32 = 48;

/// The record number part of a file reference.
pub fn record_number(reference: u64) -> u64 {
    reference & RECORD_NUMBER_MASK
}

/// A file reference from a record number and its sequence number.
pub fn reference(record: u64, sequence: u16) -> u64 {
    record_number(record) | (sequence as u64) << SEQUENCE_SHIFT
}

fn u16_at(bytes: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_le_bytes(bytes.get(at..at + 2)?.try_into().ok()?))
}
fn u32_at(bytes: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_le_bytes(bytes.get(at..at + 4)?.try_into().ok()?))
}
fn u64_at(bytes: &[u8], at: usize) -> Option<u64> {
    Some(u64::from_le_bytes(bytes.get(at..at + 8)?.try_into().ok()?))
}

/// Why a record was skipped. Only `Corrupt` is worth counting; the rest are normal.
#[derive(Debug, PartialEq, Eq)]
pub enum Skip {
    /// Free slot or never used.
    Unused,
    /// The fixups ("bad US" in Everything's log), the `BAAD` signature, the attribute walk, or a name attribute
    /// doesn't check out.
    Corrupt,
}

/// Whether a record whose fixups failed still claims to be one by its signature, so it is worth reading again
/// through the file system; free records often hold zeros or stale bytes and don't.
pub fn claims_record(record: &[u8]) -> bool {
    record.starts_with(FILE_SIGNATURE) || record.starts_with(BAAD_SIGNATURE)
}

/// One `$FILE_NAME` of a record: a record with hard links has several.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Name {
    /// Record number of the parent directory.
    pub parent: u64,
    pub name: String,
}

/// What Scout needs from one file record.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Record {
    /// The record this one extends, when it is an extension record holding overflow attributes; its names
    /// belong to that base record.
    pub base: Option<u64>,
    /// The record's sequence number, bumped by NTFS each time the record is reused; with the record number it
    /// makes the file reference that change journal records carry.
    pub sequence: u16,
    pub is_directory: bool,
    /// `$STANDARD_INFORMATION` last write time, as FILETIME ticks; only base records carry it.
    pub modified: Option<u64>,
    /// `$STANDARD_INFORMATION` security ID: files with the same ID share one descriptor in `$Secure`. None when
    /// the record has none (an extension record, an NTFS 1.x value, or ID 0).
    pub security: Option<u32>,
    /// The unnamed `$DATA` stream's size in bytes (what Explorer and Everything show as a file's size): a resident
    /// value's length, or a non-resident attribute's data size from its first extent (VCN 0). None when this
    /// record holds no such attribute; a fragmented file's may sit in an extension record instead.
    pub size: Option<u64>,
    pub names: Vec<Name>,
    /// Where this record's `$ATTRIBUTE_LIST` lives, when it has one: some names may then sit in extension
    /// records. The full `$MFT` read sees those records anyway; a live re-read of one file has to follow it.
    pub attribute_list: Option<AttributeValue>,
}

/// An attribute's value (a record's `$ATTRIBUTE_LIST`, `$MFT`'s `$BITMAP`): in the record itself, or in
/// clusters elsewhere on the volume.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AttributeValue {
    Resident(Vec<u8>),
    NonResident { runs: Vec<Run>, size: u64 },
}

/// The (offset, length) of each well-formed entry of an attribute list's value, in order. The walk ends at the
/// first entry that is cut off by the end of the value, shorter than an entry's fixed part (a zero length
/// included), or missing its length field.
fn list_entries(list: &[u8]) -> impl Iterator<Item = (usize, usize)> + '_ {
    let mut at = 0;
    std::iter::from_fn(move || {
        let length = u16_at(list, at + LIST_ENTRY_LENGTH)? as usize;
        if length < LIST_ENTRY_MIN || at + length > list.len() {
            return None;
        }
        let entry = (at, length);
        at += length;
        Some(entry)
    })
}

/// The extension records that hold a `$FILE_NAME` of record `base`, from its attribute list's value.
pub fn name_records(list: &[u8], base: u64) -> Vec<u64> {
    let mut out = Vec::new();
    for (at, _) in list_entries(list) {
        if u32_at(list, at + LIST_TYPE) == Some(TYPE_FILE_NAME)
            && let Some(segment) = u64_at(list, at + LIST_SEGMENT)
        {
            let record = record_number(segment);
            if record != base && !out.contains(&record) {
                out.push(record);
            }
        }
    }
    out
}

/// Whether the entries of an attribute list's value fill it exactly. NTFS packs the entries and reports the
/// value's size as their total, so a shortfall means the bytes are older than the record that gave the size:
/// the list's clusters were read raw from the volume before NTFS wrote them back (stage 1 report, "Stale
/// attribute list"). Entries that cover only part of a value never pass, whatever the rest holds.
pub fn list_is_complete(list: &[u8]) -> bool {
    list_entries(list).map(|(_, length)| length).sum::<usize>() == list.len()
}

/// Replace the last two bytes of each update-sequence stride with the saved originals, checking each against
/// the record's update sequence number. NTFS writes these to detect torn multi-sector writes.
pub fn apply_fixups(record: &mut [u8]) -> Result<(), Skip> {
    let usa_offset = u16_at(record, HEADER_USA_OFFSET).ok_or(Skip::Corrupt)? as usize;
    let usa_count = u16_at(record, HEADER_USA_COUNT).ok_or(Skip::Corrupt)? as usize;
    // The first entry is the sequence number itself; one saved word follows per stride.
    if usa_count < 2 || !record.len().is_multiple_of(usa_count - 1) {
        return Err(Skip::Corrupt);
    }
    let stride = record.len() / (usa_count - 1);
    let usn = u16_at(record, usa_offset).ok_or(Skip::Corrupt)?;
    for i in 1..usa_count {
        let saved = u16_at(record, usa_offset + 2 * i).ok_or(Skip::Corrupt)?;
        let end = i * stride - 2;
        if u16_at(record, end) != Some(usn) {
            return Err(Skip::Corrupt);
        }
        record[end..end + 2].copy_from_slice(&saved.to_le_bytes());
    }
    Ok(())
}

/// One attribute's header fields that the parser uses, with its full bytes.
struct Attribute<'a> {
    kind: u32,
    named: bool,
    bytes: &'a [u8],
}
impl<'a> Attribute<'a> {
    /// The value of a resident attribute.
    fn resident_value(&self) -> Option<&'a [u8]> {
        if self.bytes[ATTR_NON_RESIDENT] != 0 {
            return None;
        }
        let length = u32_at(self.bytes, ATTR_RESIDENT_VALUE_LENGTH)? as usize;
        let offset = u16_at(self.bytes, ATTR_RESIDENT_VALUE_OFFSET)? as usize;
        self.bytes.get(offset..offset.checked_add(length)?)
    }
}

/// What sits at one offset of a record's attribute area.
enum Step<'a> {
    /// An attribute, and the offset of the next.
    Attribute(Attribute<'a>, usize),
    End,
    /// A header past the record, a length shorter than a header, or an attribute running past the record.
    Malformed,
}

fn step_at(record: &[u8], at: usize) -> Step<'_> {
    // An attribute header is at least 0x18 bytes; anything shorter would loop or overrun.
    const MIN_ATTRIBUTE_LENGTH: usize = 0x18;
    let Some(kind) = u32_at(record, at + ATTR_TYPE) else {
        return Step::Malformed;
    };
    if kind == TYPE_END {
        return Step::End;
    }
    let Some(length) = u32_at(record, at + ATTR_LENGTH).map(|l| l as usize) else {
        return Step::Malformed;
    };
    let bytes = match at.checked_add(length).and_then(|end| record.get(at..end)) {
        Some(bytes) if length >= MIN_ATTRIBUTE_LENGTH => bytes,
        _ => return Step::Malformed,
    };
    Step::Attribute(
        Attribute {
            kind,
            named: bytes[ATTR_NAME_LENGTH] != 0,
            bytes,
        },
        at + length,
    )
}

/// The attributes of a fixed-up record, up to its end marker. A walk that ends any other way yields one
/// `Err(Skip::Corrupt)` and stops: an in-use record always reaches its end marker, so its attributes are
/// damaged, and one of them may be the only name of a folder whose whole subtree would vanish with it.
fn attributes(record: &[u8]) -> impl Iterator<Item = Result<Attribute<'_>, Skip>> {
    let mut at = Some(u16_at(record, HEADER_FIRST_ATTRIBUTE).unwrap_or(u16::MAX) as usize);
    std::iter::from_fn(move || match step_at(record, at?) {
        Step::Attribute(attribute, next) => {
            at = Some(next);
            Some(Ok(attribute))
        }
        Step::End => {
            at = None;
            None
        }
        Step::Malformed => {
            at = None;
            Some(Err(Skip::Corrupt))
        }
    })
}

/// The security ID in a fixed-up base record's `$STANDARD_INFORMATION`; None when it has none (an extension
/// record, an NTFS 1.x value too short to hold one, or ID 0).
pub fn security_id(record: &[u8]) -> Option<u32> {
    attributes(record)
        .map_while(Result::ok)
        .find(|a| a.kind == TYPE_STANDARD_INFORMATION)
        .and_then(|a| a.resident_value().and_then(value_security_id))
}

/// A fixed-up record's `$LogFile` sequence number and its `$STANDARD_INFORMATION` value (which holds the
/// security ID and the record's change time): equal before and after an operation, the record wasn't modified in
/// between, so its descriptor didn't change. None when the record is too short.
pub fn change_stamp(record: &[u8]) -> Option<(u64, Vec<u8>)> {
    let lsn = u64_at(record, HEADER_LSN)?;
    let standard = attributes(record)
        .map_while(Result::ok)
        .find(|a| a.kind == TYPE_STANDARD_INFORMATION)
        .and_then(|a| a.resident_value().map(<[u8]>::to_vec))
        .unwrap_or_default();
    Some((lsn, standard))
}

/// The security ID in a `$STANDARD_INFORMATION` value; ID 0 means none.
fn value_security_id(value: &[u8]) -> Option<u32> {
    u32_at(value, SI_SECURITY_ID).filter(|&id| id != 0)
}

/// Parse a record whose fixups are already applied.
pub fn parse_record(record: &[u8]) -> Result<Record, Skip> {
    if record.starts_with(BAAD_SIGNATURE) {
        return Err(Skip::Corrupt);
    }
    if record.get(..4) != Some(FILE_SIGNATURE) {
        return Err(Skip::Unused);
    }
    let flags = u16_at(record, HEADER_FLAGS).ok_or(Skip::Corrupt)?;
    if flags & RECORD_IN_USE == 0 {
        return Err(Skip::Unused);
    }
    let base = u64_at(record, HEADER_BASE_RECORD).ok_or(Skip::Corrupt)? & RECORD_NUMBER_MASK;
    let mut parsed = Record {
        base: (base != 0).then_some(base),
        sequence: u16_at(record, HEADER_SEQUENCE).ok_or(Skip::Corrupt)?,
        is_directory: flags & RECORD_IS_DIRECTORY != 0,
        modified: None,
        security: None,
        size: None,
        names: Vec::new(),
        attribute_list: None,
    };
    for attribute in attributes(record) {
        let attribute = attribute?;
        match attribute.kind {
            TYPE_STANDARD_INFORMATION => {
                let value = attribute.resident_value();
                parsed.modified = value.and_then(|v| u64_at(v, SI_MODIFIED));
                parsed.security = value.and_then(value_security_id);
            }
            TYPE_ATTRIBUTE_LIST => {
                parsed.attribute_list = if attribute.bytes[ATTR_NON_RESIDENT] == 0 {
                    attribute
                        .resident_value()
                        .map(|v| AttributeValue::Resident(v.to_vec()))
                } else {
                    let size = u64_at(attribute.bytes, ATTR_NONRESIDENT_DATA_SIZE).unwrap_or(0);
                    let offset =
                        u16_at(attribute.bytes, ATTR_NONRESIDENT_RUNS_OFFSET).unwrap_or(0) as usize;
                    decode_runs(attribute.bytes.get(offset..).unwrap_or_default())
                        .ok()
                        .map(|runs| AttributeValue::NonResident { runs, size })
                };
            }
            TYPE_FILE_NAME => {
                // A name attribute is always resident and holds its whole name. One that doesn't is damage,
                // not a name to skip: skipping it would drop the file, or a folder's whole subtree, unseen.
                let value = attribute.resident_value().ok_or(Skip::Corrupt)?;
                let (Some(&units), Some(&namespace)) =
                    (value.get(FN_NAME_LENGTH), value.get(FN_NAMESPACE))
                else {
                    return Err(Skip::Corrupt);
                };
                let raw = value
                    .get(FN_NAME..FN_NAME + 2 * units as usize)
                    .ok_or(Skip::Corrupt)?;
                if namespace == NAMESPACE_DOS {
                    continue;
                }
                let utf16 = raw
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .map(|&c| u16::from_le_bytes(c));
                let name = names::from_utf16(utf16);
                let parent = u64_at(value, FN_PARENT).unwrap_or(0) & RECORD_NUMBER_MASK;
                parsed.names.push(Name { parent, name });
            }
            TYPE_DATA if !attribute.named => {
                parsed.size = if attribute.bytes[ATTR_NON_RESIDENT] == 0 {
                    attribute.resident_value().map(|v| v.len() as u64)
                } else {
                    let first_vcn = u64_at(attribute.bytes, ATTR_NONRESIDENT_STARTING_VCN);
                    // Only the first extent carries the stream's sizes; a later one's fields are zero.
                    first_vcn
                        .filter(|&vcn| vcn == 0)
                        .and_then(|_| u64_at(attribute.bytes, ATTR_NONRESIDENT_DATA_SIZE))
                        .or(parsed.size)
                };
            }
            _ => {}
        }
    }
    Ok(parsed)
}

/// One extent of a non-resident attribute: `clusters` clusters starting at logical cluster `lcn`, or a sparse
/// hole when `lcn` is None.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Run {
    pub lcn: Option<u64>,
    pub clusters: u64,
}

/// What record 0 (`$MFT` itself) says about `$MFT`'s unnamed `$DATA`.
#[derive(Debug, PartialEq, Eq)]
pub struct MftData {
    /// The runs of the extent record 0 holds (the first, from VCN 0).
    pub runs: Vec<Run>,
    pub size: u64,
    /// Record 0's `$ATTRIBUTE_LIST`, present when `$MFT` is fragmented enough that later `$DATA` extents live in
    /// extension records.
    pub attribute_list: Option<AttributeValue>,
}

/// The unnamed `$DATA` attribute's first extent and data size, and the attribute list, from record 0.
pub fn mft_data(record: &[u8]) -> Result<MftData> {
    for attribute in attributes(record) {
        let Ok(attribute) = attribute else {
            bail!("$MFT record 0 has a malformed attribute");
        };
        if attribute.kind != TYPE_DATA || attribute.named {
            continue;
        }
        ensure!(
            attribute.bytes[ATTR_NON_RESIDENT] != 0,
            "$MFT's $DATA is resident"
        );
        let first_vcn = u64_at(attribute.bytes, ATTR_NONRESIDENT_STARTING_VCN).unwrap_or(0);
        ensure!(
            first_vcn == 0,
            "record 0's $DATA extent starts at VCN {first_vcn}, not 0"
        );
        let size = u64_at(attribute.bytes, ATTR_NONRESIDENT_DATA_SIZE).unwrap_or(0);
        let offset = u16_at(attribute.bytes, ATTR_NONRESIDENT_RUNS_OFFSET).unwrap_or(0) as usize;
        let runs = decode_runs(attribute.bytes.get(offset..).unwrap_or_default())?;
        let attribute_list = parse_record(record).ok().and_then(|r| r.attribute_list);
        return Ok(MftData {
            runs,
            size,
            attribute_list,
        });
    }
    bail!("$MFT has no unnamed $DATA in record 0")
}

/// `$MFT`'s unnamed `$BITMAP`: resident bytes, or its complete run list and data size. `record0` is record 0
/// fixed up and `list` its attribute list's value, if it has one. The attribute's first extent (VCN 0) is in
/// record 0 or, on a fragmented `$MFT` (a laptop's C:, 2026-11-24), in an extension record the list names;
/// any later extents join as in `complete_data_runs`. `read_record(number)` returns extension record `number`
/// fixed up.
pub fn mft_bitmap(
    record0: &[u8],
    list: Option<&[u8]>,
    mut read_record: impl FnMut(u64) -> Result<Vec<u8>>,
) -> Result<AttributeValue> {
    let (first, holder) = match first_bitmap_extent(record0)? {
        Some(first) => (first, 0),
        None => {
            let holder = list
                .and_then(|list| {
                    extents(list, TYPE_BITMAP)
                        .into_iter()
                        .find(|&(vcn, _)| vcn == 0)
                })
                .map(|(_, record)| record)
                .context("$MFT has no unnamed $BITMAP in record 0 or its attribute list")?;
            let record = read_record(holder)?;
            let base = u64_at(&record, HEADER_BASE_RECORD).unwrap_or(0) & RECORD_NUMBER_MASK;
            ensure!(
                base == 0,
                "$MFT's $BITMAP record {holder} extends record {base}, not 0"
            );
            let first = first_bitmap_extent(&record)
                .with_context(|| format!("$MFT extension record {holder}"))?
                .with_context(|| {
                    format!("$MFT extension record {holder} has no $BITMAP at VCN 0")
                })?;
            (first, holder)
        }
    };
    Ok(match (first, list) {
        (AttributeValue::NonResident { runs, size }, Some(list)) => AttributeValue::NonResident {
            runs: complete_runs(TYPE_BITMAP, "$BITMAP", holder, runs, list, |_, number| {
                read_record(number)
            })?,
            size,
        },
        (first, _) => first,
    })
}

/// The unnamed `$BITMAP` attribute starting at VCN 0 in a fixed-up record: resident bytes, or that extent's
/// runs and the attribute's data size. None when the record holds no such attribute.
fn first_bitmap_extent(record: &[u8]) -> Result<Option<AttributeValue>> {
    for attribute in attributes(record) {
        let Ok(attribute) = attribute else {
            bail!("a malformed attribute");
        };
        if attribute.kind != TYPE_BITMAP || attribute.named {
            continue;
        }
        if attribute.bytes[ATTR_NON_RESIDENT] == 0 {
            let value = attribute
                .resident_value()
                .context("a resident $BITMAP runs past its attribute")?;
            return Ok(Some(AttributeValue::Resident(value.to_vec())));
        }
        if u64_at(attribute.bytes, ATTR_NONRESIDENT_STARTING_VCN) != Some(0) {
            continue;
        }
        let size = u64_at(attribute.bytes, ATTR_NONRESIDENT_DATA_SIZE).unwrap_or(0);
        let offset = u16_at(attribute.bytes, ATTR_NONRESIDENT_RUNS_OFFSET).unwrap_or(0) as usize;
        let runs = decode_runs(attribute.bytes.get(offset..).unwrap_or_default())?;
        return Ok(Some(AttributeValue::NonResident { runs, size }));
    }
    Ok(None)
}

/// `$MFT`'s `$BITMAP` value: record `n` is allocated when bit `n % 8` (least significant first) of byte
/// `n / 8` is set (Linux-NTFS "NTFS Documentation", `$MFT`; ntfs-3g `mft.c` searches it the same way). A
/// record's own in-use flag says the same thing from the other side; the bitmap still says "allocated" when a
/// damaged record's header no longer can.
pub struct RecordBitmap(Vec<u8>);

impl RecordBitmap {
    pub fn new(bytes: Vec<u8>) -> Self {
        Self(bytes)
    }

    /// Whether record `number` is allocated; None past the bitmap's end, where it says nothing.
    pub fn allocated(&self, number: u64) -> Option<bool> {
        let byte = self.0.get(usize::try_from(number / 8).ok()?)?;
        Some(byte & (1 << (number % 8)) != 0)
    }
}

/// The extents of `$MFT`'s unnamed attribute of type `kind` that an attribute list names, as (starting VCN,
/// record number) in VCN order.
fn extents(list: &[u8], kind: u32) -> Vec<(u64, u64)> {
    let mut extents: Vec<(u64, u64)> = list_entries(list)
        .filter_map(|(at, _)| {
            if u32_at(list, at + LIST_TYPE)? != kind || *list.get(at + LIST_NAME_LENGTH)? != 0 {
                return None;
            }
            let record = record_number(u64_at(list, at + LIST_SEGMENT)?);
            Some((u64_at(list, at + LIST_STARTING_VCN)?, record))
        })
        .collect();
    extents.sort_unstable();
    extents
}

/// The runs of the unnamed extent of type `kind` that starts at `starting_vcn` in a fixed-up extension record
/// of record 0.
fn extent_runs(record: &[u8], kind: u32, starting_vcn: u64) -> Result<Vec<Run>> {
    let base = u64_at(record, HEADER_BASE_RECORD).unwrap_or(0) & RECORD_NUMBER_MASK;
    ensure!(base == 0, "an extension record of record {base}, not 0");
    for attribute in attributes(record) {
        let Ok(attribute) = attribute else {
            bail!("the extension record has a malformed attribute");
        };
        if attribute.kind == kind
            && !attribute.named
            && attribute.bytes[ATTR_NON_RESIDENT] != 0
            && u64_at(attribute.bytes, ATTR_NONRESIDENT_STARTING_VCN) == Some(starting_vcn)
        {
            let offset =
                u16_at(attribute.bytes, ATTR_NONRESIDENT_RUNS_OFFSET).unwrap_or(0) as usize;
            return decode_runs(attribute.bytes.get(offset..).unwrap_or_default());
        }
    }
    bail!("no extent at VCN {starting_vcn} in the extension record")
}

/// `$MFT`'s whole run list: record 0's extent followed by the extents `list` (record 0's attribute list value)
/// places in extension records, in VCN order. `read_extension(runs_so_far, number)` returns record `number`
/// fixed up; it is found through the runs so far, which is why the extents are read in order (NTFS keeps these
/// records inside the part of `$MFT` the earlier extents map). Each extent must start exactly where the
/// previous one ends: a duplicated, overlapping, or missing VCN fails the build, since records read through a
/// wrong run would give entries the wrong names.
pub fn complete_data_runs(
    runs: Vec<Run>,
    list: &[u8],
    read_extension: impl FnMut(&[Run], u64) -> Result<Vec<u8>>,
) -> Result<Vec<Run>> {
    complete_runs(TYPE_DATA, "$DATA", 0, runs, list, read_extension)
}

/// `runs`, the first extent of `$MFT`'s attribute `kind` (`name`, for messages), which record `holder` holds,
/// followed by the extents `list` places in other records, in VCN order and each starting where the last
/// ended. `read_extension(runs_so_far, number)` returns record `number` fixed up.
fn complete_runs(
    kind: u32,
    name: &str,
    holder: u64,
    mut runs: Vec<Run>,
    list: &[u8],
    mut read_extension: impl FnMut(&[Run], u64) -> Result<Vec<u8>>,
) -> Result<Vec<Run>> {
    // The holder's own extent is already in hand.
    for (vcn, record) in extents(list, kind)
        .into_iter()
        .filter(|&(_, record)| record != holder)
    {
        let mapped: u64 = runs.iter().map(|r| r.clusters).sum();
        ensure!(
            vcn == mapped,
            "$MFT's {name} extent at VCN {vcn} follows {mapped} mapped clusters (duplicate, overlapping, or missing extent)"
        );
        let bytes = read_extension(&runs, record)?;
        runs.extend(
            extent_runs(&bytes, kind, vcn)
                .with_context(|| format!("$MFT extension record {record}, {name}"))?,
        );
    }
    Ok(runs)
}

/// The volume byte offset of byte `offset` of an attribute mapped by `runs` (`cluster` bytes per cluster).
/// None past the last run or in a sparse run.
pub fn locate(runs: &[Run], cluster: u64, offset: u64) -> Option<u64> {
    let mut start = 0;
    for run in runs {
        let end = start + run.clusters * cluster;
        if offset < end {
            return run.lcn.map(|lcn| lcn * cluster + (offset - start));
        }
        start = end;
    }
    None
}

/// Decode NTFS mapping pairs: each run starts with a header byte whose low nibble is the length field's size
/// and high nibble the offset field's size. The offset is signed and relative to the previous run's LCN; a zero
/// offset size marks a sparse run. A zero header byte ends the list.
pub fn decode_runs(mut bytes: &[u8]) -> Result<Vec<Run>> {
    let mut runs = Vec::new();
    let mut lcn: i64 = 0;
    while let Some((&header, rest)) = bytes.split_first() {
        if header == 0 {
            break;
        }
        let length_size = (header & 0x0F) as usize;
        let offset_size = (header >> 4) as usize;
        ensure!(
            (1..=8).contains(&length_size)
                && offset_size <= 8
                && rest.len() >= length_size + offset_size,
            "malformed run list"
        );
        let mut clusters = 0u64;
        for (i, &b) in rest[..length_size].iter().enumerate() {
            clusters |= (b as u64) << (8 * i);
        }
        let run_lcn = if offset_size == 0 {
            None
        } else {
            let field = &rest[length_size..length_size + offset_size];
            let mut delta = 0i64;
            for (i, &b) in field.iter().enumerate() {
                delta |= (b as i64) << (8 * i);
            }
            // Sign-extend from the field's top bit.
            let unused_bits = 64 - 8 * offset_size as u32;
            delta = (delta << unused_bits) >> unused_bits;
            lcn += delta;
            ensure!(lcn >= 0, "run list points before the volume start");
            Some(lcn as u64)
        };
        runs.push(Run {
            lcn: run_lcn,
            clusters,
        });
        bytes = &rest[length_size + offset_size..];
    }
    Ok(runs)
}

#[cfg(test)]
pub(crate) mod tests;
