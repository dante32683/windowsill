//! Minimal TIFF/EXIF edits: normalize orientation and erase the GPS IFD and
//! its pointed-to values, not just its directory pointer. Other tags stay raw.
use anyhow::{Result, bail, ensure};
use std::{collections::HashSet, ops::Range};

pub(crate) mod camera;
pub use camera::remove_camera_and_location;

// TIFF 6.0 section 2 and EXIF 2.32 define these tags, types, and field widths.
const TAG_ORIENTATION: u16 = 0x0112;
const TAG_EXIF_IFD: u16 = 0x8769;
const TAG_INTEROP_IFD: u16 = 0xa005;
const TAG_GPS_IFD: u16 = 0x8825;
// TIFF 6.0, section 2, and EXIF 2.32 define these on-disk type codes.
const TIFF_TYPE_BYTE: u16 = 1;
const TIFF_TYPE_ASCII: u16 = 2;
const TIFF_TYPE_SHORT: u16 = 3;
const TIFF_TYPE_LONG: u16 = 4;
const TIFF_TYPE_RATIONAL: u16 = 5;
const TIFF_TYPE_SBYTE: u16 = 6;
const TIFF_TYPE_UNDEFINED: u16 = 7;
const TIFF_TYPE_SSHORT: u16 = 8;
const TIFF_TYPE_SLONG: u16 = 9;
const TIFF_TYPE_SRATIONAL: u16 = 10;
const TIFF_TYPE_FLOAT: u16 = 11;
const TIFF_TYPE_DOUBLE: u16 = 12;
const TIFF_TYPE_IFD: u16 = 13;

/// The six bytes before the TIFF block in a JPEG's APP1 segment (EXIF 2.32, section 4.7.2).
pub const EXIF_PREFIX: &[u8] = b"Exif\0\0";
const EXIF_PREFIX_SIZE: usize = EXIF_PREFIX.len();
const TIFF_BYTE_ORDER_OFFSET: usize = 0;
const TIFF_MAGIC_OFFSET: usize = 2;
const TIFF_FIRST_IFD_OFFSET: usize = 4;
// TIFF 6.0 section 2: byte order, magic, and first-IFD offset make an 8-byte header.
const TIFF_MAGIC: u16 = 42;
const TIFF_HEADER_SIZE: usize = 8;
const TIFF_BYTE_ORDER_SIZE: usize = 2;
const TIFF_BYTE_WIDTH: usize = 1;
const TIFF_SHORT_WIDTH: usize = 2;
const TIFF_LONG_WIDTH: usize = 4;
const TIFF_RATIONAL_WIDTH: usize = 8;
const IFD_COUNT_SIZE: usize = TIFF_SHORT_WIDTH;
// TIFF 6.0 section 2 defines each IFD entry as tag, type, count, and value/offset.
const IFD_ENTRY_SIZE: usize = 12;
const TIFF_OFFSET_SIZE: usize = TIFF_LONG_WIDTH;
const ENTRY_TAG_OFFSET: usize = 0;
const ENTRY_TYPE_OFFSET: usize = TIFF_SHORT_WIDTH;
const ENTRY_COUNT_OFFSET: usize = ENTRY_TYPE_OFFSET + TIFF_SHORT_WIDTH;
const ENTRY_VALUE_OFFSET: usize = IFD_ENTRY_SIZE - TIFF_OFFSET_SIZE;
const ORIENTATION_NORMAL: u16 = 1;
// Preserve the existing EXIF traversal limit.
const MAX_DEPTH: usize = 16;

struct Edits {
    zero: Vec<Range<usize>>,
    clear_entries: Vec<usize>,
    orientation: Vec<usize>,
    retained: Vec<Range<usize>>,
}

fn type_width(typ: u16) -> Option<usize> {
    match typ {
        TIFF_TYPE_BYTE | TIFF_TYPE_ASCII | TIFF_TYPE_SBYTE | TIFF_TYPE_UNDEFINED => {
            Some(TIFF_BYTE_WIDTH)
        }
        TIFF_TYPE_SHORT | TIFF_TYPE_SSHORT => Some(TIFF_SHORT_WIDTH),
        TIFF_TYPE_LONG | TIFF_TYPE_SLONG | TIFF_TYPE_FLOAT | TIFF_TYPE_IFD => Some(TIFF_LONG_WIDTH),
        TIFF_TYPE_RATIONAL | TIFF_TYPE_SRATIONAL | TIFF_TYPE_DOUBLE => Some(TIFF_RATIONAL_WIDTH),
        _ => None,
    }
}

/// Where the TIFF block starts inside an EXIF payload: after the "Exif\0\0" prefix when there is one.
fn tiff_start(exif: &[u8]) -> usize {
    if exif.starts_with(EXIF_PREFIX) {
        EXIF_PREFIX_SIZE
    } else {
        0
    }
}

/// Reads the TIFF header: whether the block is little-endian, and the first IFD's offset.
fn header(t: &[u8]) -> Result<(bool, usize)> {
    ensure!(t.len() >= TIFF_HEADER_SIZE, "truncated EXIF");
    let le = match &t[TIFF_BYTE_ORDER_OFFSET..TIFF_BYTE_ORDER_OFFSET + TIFF_BYTE_ORDER_SIZE] {
        b"II" => true,
        b"MM" => false,
        _ => bail!("invalid EXIF byte order"),
    };
    ensure!(
        u16_at(t, TIFF_MAGIC_OFFSET, le)? == TIFF_MAGIC,
        "invalid EXIF TIFF header"
    );
    Ok((le, u32_at(t, TIFF_FIRST_IFD_OFFSET, le)? as usize))
}

/// Walks every directory from the first, collecting what `normalize` and the orientation edits need.
fn survey(t: &[u8], le: bool, first: usize, drop_gps: bool) -> Result<Edits> {
    let mut seen = HashSet::new();
    let mut edits = Edits {
        zero: Vec::new(),
        clear_entries: Vec::new(),
        orientation: Vec::new(),
        retained: Vec::new(),
    };
    visit(t, first, le, drop_gps, false, &mut seen, 0, &mut edits)?;
    Ok(edits)
}

fn short_bytes(value: u16, le: bool) -> [u8; TIFF_SHORT_WIDTH] {
    if le {
        value.to_le_bytes()
    } else {
        value.to_be_bytes()
    }
}

fn long_bytes(value: u32, le: bool) -> [u8; TIFF_LONG_WIDTH] {
    if le {
        value.to_le_bytes()
    } else {
        value.to_be_bytes()
    }
}

/// The orientation tag's value (1 to 8), if the block has one.
pub fn orientation(exif: &[u8]) -> Result<Option<u16>> {
    let t = &exif[tiff_start(exif)..];
    let (le, first) = header(t)?;
    let edits = survey(t, le, first, false)?;
    edits
        .orientation
        .first()
        .map(|at| u16_at(t, *at, le))
        .transpose()
}

/// Sets the orientation tag to `value` wherever the block has one. When no directory has the tag, the first
/// directory is copied to the end of the block with the entry added in tag order and the header points at the
/// copy; every other offset in a TIFF block is absolute, so the copied entries and the rest stay valid.
pub fn set_orientation(exif: &mut Vec<u8>, value: u16) -> Result<()> {
    let base = tiff_start(exif);
    let (le, first) = header(&exif[base..])?;
    let edits = survey(&exif[base..], le, first, false)?;
    if !edits.orientation.is_empty() {
        for at in edits.orientation {
            exif[base + at..base + at + TIFF_SHORT_WIDTH].copy_from_slice(&short_bytes(value, le));
        }
        return Ok(());
    }
    let t = &exif[base..];
    let count = u16_at(t, first, le)? as usize;
    let entries_at = first + IFD_COUNT_SIZE;
    let end = entries_at + count * IFD_ENTRY_SIZE;
    let next_ifd = t
        .get(end..end + TIFF_OFFSET_SIZE)
        .ok_or_else(|| anyhow::anyhow!("truncated EXIF directory"))?
        .to_vec();
    let mut entries: Vec<Vec<u8>> = (entries_at..end)
        .step_by(IFD_ENTRY_SIZE)
        .map(|e| t[e..e + IFD_ENTRY_SIZE].to_vec())
        .collect();
    let mut added = Vec::with_capacity(IFD_ENTRY_SIZE);
    added.extend_from_slice(&short_bytes(TAG_ORIENTATION, le));
    added.extend_from_slice(&short_bytes(TIFF_TYPE_SHORT, le));
    added.extend_from_slice(&long_bytes(1, le));
    // A SHORT value sits left-justified in the four-byte value field (TIFF 6.0, section 2).
    added.extend_from_slice(&short_bytes(value, le));
    added.extend_from_slice(&[0; TIFF_OFFSET_SIZE - TIFF_SHORT_WIDTH]);
    let tag_of = |entry: &[u8]| u16_at(entry, ENTRY_TAG_OFFSET, le).unwrap_or(u16::MAX);
    let place = entries
        .iter()
        .position(|entry| tag_of(entry) > TAG_ORIENTATION)
        .unwrap_or(entries.len());
    entries.insert(place, added);
    // Directories start on a word boundary (TIFF 6.0, section 2).
    if (exif.len() - base) % 2 == 1 {
        exif.push(0);
    }
    let copy_offset =
        u32::try_from(exif.len() - base).map_err(|_| anyhow::anyhow!("EXIF block too large"))?;
    exif.extend_from_slice(&short_bytes(entries.len() as u16, le));
    for entry in entries {
        exif.extend_from_slice(&entry);
    }
    exif.extend_from_slice(&next_ifd);
    let offset_at = base + TIFF_FIRST_IFD_OFFSET;
    exif[offset_at..offset_at + TIFF_OFFSET_SIZE].copy_from_slice(&long_bytes(copy_offset, le));
    Ok(())
}

/// The smallest EXIF payload (with its "Exif\0\0" prefix): a little-endian TIFF header and one directory holding
/// only the orientation `value`.
pub fn exif_with_orientation(value: u16) -> Vec<u8> {
    let mut exif = EXIF_PREFIX.to_vec();
    exif.extend_from_slice(b"II");
    exif.extend_from_slice(&TIFF_MAGIC.to_le_bytes());
    exif.extend_from_slice(&(TIFF_HEADER_SIZE as u32).to_le_bytes());
    exif.extend_from_slice(&0u16.to_le_bytes());
    exif.extend_from_slice(&[0; TIFF_OFFSET_SIZE]);
    set_orientation(&mut exif, value).expect("a fresh header with an empty directory is valid");
    exif
}

pub fn normalize(exif: &mut [u8], drop_gps: bool) -> Result<()> {
    let base = tiff_start(exif);
    let t = &mut exif[base..];
    let (le, first) = header(t)?;
    let edits = survey(t, le, first, drop_gps)?;
    if edits.zero.iter().any(|zero| {
        edits
            .retained
            .iter()
            .any(|kept| zero.start < kept.end && kept.start < zero.end)
    }) {
        bail!("GPS data overlaps retained EXIF metadata");
    }
    for range in edits.zero {
        t[range].fill(0);
    }
    for entry in edits.clear_entries {
        t[entry..entry + IFD_ENTRY_SIZE].fill(0);
    }
    for at in edits.orientation {
        t[at..at + TIFF_SHORT_WIDTH].copy_from_slice(&if le {
            ORIENTATION_NORMAL.to_le_bytes()
        } else {
            ORIENTATION_NORMAL.to_be_bytes()
        });
    }
    Ok(())
}
fn u16_at(b: &[u8], at: usize, le: bool) -> Result<u16> {
    let a: [u8; TIFF_SHORT_WIDTH] = b
        .get(at..at + TIFF_SHORT_WIDTH)
        .ok_or_else(|| anyhow::anyhow!("truncated EXIF entry"))?
        .try_into()?;
    Ok(if le {
        u16::from_le_bytes(a)
    } else {
        u16::from_be_bytes(a)
    })
}
fn u32_at(b: &[u8], at: usize, le: bool) -> Result<u32> {
    let a: [u8; TIFF_LONG_WIDTH] = b
        .get(at..at + TIFF_LONG_WIDTH)
        .ok_or_else(|| anyhow::anyhow!("truncated EXIF offset"))?
        .try_into()?;
    Ok(if le {
        u32::from_le_bytes(a)
    } else {
        u32::from_be_bytes(a)
    })
}
#[allow(clippy::too_many_arguments)]
fn visit(
    t: &[u8],
    at: usize,
    le: bool,
    drop_gps: bool,
    erase: bool,
    seen: &mut HashSet<usize>,
    depth: usize,
    edits: &mut Edits,
) -> Result<()> {
    if at == 0 {
        return Ok(());
    }
    ensure!(
        depth < MAX_DEPTH && seen.insert(at),
        "cyclic or excessively nested EXIF"
    );
    let n = u16_at(t, at, le)? as usize;
    let end = at
        .checked_add(IFD_COUNT_SIZE + n * IFD_ENTRY_SIZE)
        .ok_or_else(|| anyhow::anyhow!("EXIF overflow"))?;
    ensure!(
        end + TIFF_OFFSET_SIZE <= t.len(),
        "truncated EXIF directory"
    );
    if !erase {
        edits.retained.push(at..end + TIFF_OFFSET_SIZE);
    }
    for e in (at + IFD_COUNT_SIZE..end).step_by(IFD_ENTRY_SIZE) {
        let tag = u16_at(t, e + ENTRY_TAG_OFFSET, le)?;
        let typ = u16_at(t, e + ENTRY_TYPE_OFFSET, le)?;
        let count = u32_at(t, e + ENTRY_COUNT_OFFSET, le)? as usize;
        let width = type_width(typ);
        if erase && width.is_none() {
            bail!("unknown EXIF GPS data type");
        }
        if let Some(size) = width {
            let bytes = count
                .checked_mul(size)
                .ok_or_else(|| anyhow::anyhow!("EXIF size overflow"))?;
            if bytes > TIFF_OFFSET_SIZE {
                let start = u32_at(t, e + ENTRY_VALUE_OFFSET, le)? as usize;
                let stop = start
                    .checked_add(bytes)
                    .ok_or_else(|| anyhow::anyhow!("EXIF size overflow"))?;
                if erase {
                    t.get(start..stop)
                        .ok_or_else(|| anyhow::anyhow!("invalid EXIF GPS value"))?;
                    edits.zero.push(start..stop);
                } else {
                    // Retained values are never written, so an out-of-bounds offset
                    // (common in camera MakerNotes) stays tolerated, as before.
                    edits.retained.push(start..stop);
                }
            }
        }
        if erase {
            edits.clear_entries.push(e);
        } else if tag == TAG_ORIENTATION && typ == TIFF_TYPE_SHORT && count == 1 {
            edits.orientation.push(e + ENTRY_VALUE_OFFSET);
        } else if matches!(tag, TAG_EXIF_IFD | TAG_INTEROP_IFD | TAG_GPS_IFD) {
            let next = u32_at(t, e + ENTRY_VALUE_OFFSET, le)? as usize;
            if tag == TAG_GPS_IFD && drop_gps {
                visit(t, next, le, drop_gps, true, seen, depth + 1, edits)?;
                edits.clear_entries.push(e);
            } else {
                visit(t, next, le, drop_gps, false, seen, depth + 1, edits)?;
            }
        }
    }
    let next = u32_at(t, end, le)? as usize;
    if erase {
        edits.zero.push(at..end + TIFF_OFFSET_SIZE);
    }
    if next != 0 {
        visit(t, next, le, drop_gps, erase, seen, depth + 1, edits)?;
    }
    Ok(())
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn erases_gps_values_and_normalizes_orientation() {
        let mut b = vec![0u8; 100];
        b[..8].copy_from_slice(b"II*\0\x08\0\0\0");
        b[8..10].copy_from_slice(&2u16.to_le_bytes());
        b[10..22].copy_from_slice(&[0x12, 1, 3, 0, 1, 0, 0, 0, 6, 0, 0, 0]);
        b[22..34].copy_from_slice(&[0x25, 0x88, 4, 0, 1, 0, 0, 0, 40, 0, 0, 0]);
        b[40..42].copy_from_slice(&1u16.to_le_bytes());
        b[42..54].copy_from_slice(&[2, 0, 5, 0, 3, 0, 0, 0, 60, 0, 0, 0]);
        b[60..84].fill(77);
        normalize(&mut b, true).unwrap();
        assert_eq!(b[18], 1);
        assert!(b[40..84].iter().all(|x| *x == 0));
    }
    #[test]
    fn orientation_is_read_and_rewritten_in_place() {
        let mut b = vec![0u8; 30];
        b[..8].copy_from_slice(b"II*\0\x08\0\0\0");
        b[8..10].copy_from_slice(&1u16.to_le_bytes());
        b[10..22].copy_from_slice(&[0x12, 1, 3, 0, 1, 0, 0, 0, 6, 0, 0, 0]);
        assert_eq!(orientation(&b).unwrap(), Some(6));
        let before = b.len();
        set_orientation(&mut b, 3).unwrap();
        assert_eq!(b.len(), before);
        assert_eq!(orientation(&b).unwrap(), Some(3));
    }
    #[test]
    fn a_missing_orientation_is_added_in_tag_order_and_other_entries_survive() {
        // Big-endian IFD0 with Make (0x010F, ASCII at offset 26) and the Exif pointer (0x8769) to an empty
        // directory at 40; the new directory lands at 46, past everything.
        let mut b = vec![0u8; 46];
        b[..8].copy_from_slice(b"MM\0*\0\0\0\x08");
        b[8..10].copy_from_slice(&2u16.to_be_bytes());
        b[10..22].copy_from_slice(&[0x01, 0x0F, 0, 2, 0, 0, 0, 4, 0, 0, 0, 26]);
        b[22..34].copy_from_slice(&[0x87, 0x69, 0, 4, 0, 0, 0, 1, 0, 0, 0, 40]);
        b[26..30].copy_from_slice(b"Cam\0");
        assert_eq!(orientation(&b).unwrap(), None);
        set_orientation(&mut b, 8).unwrap();
        assert_eq!(orientation(&b).unwrap(), Some(8));
        let (le, first) = header(&b).unwrap();
        assert!(!le);
        assert_eq!(first, 46);
        let tags: Vec<u16> = (0..3)
            .map(|i| u16_at(&b, first + IFD_COUNT_SIZE + i * IFD_ENTRY_SIZE, le).unwrap())
            .collect();
        assert_eq!(tags, vec![0x010F, 0x0112, 0x8769]);
        assert_eq!(&b[26..30], b"Cam\0");
        normalize(&mut b, true).unwrap();
        assert_eq!(orientation(&b).unwrap(), Some(1));
    }
    #[test]
    fn the_minimal_exif_block_carries_its_orientation() {
        let exif = exif_with_orientation(6);
        assert!(exif.starts_with(b"Exif\0\0"));
        assert_eq!(orientation(&exif).unwrap(), Some(6));
        let mut copy = exif.clone();
        normalize(&mut copy, true).unwrap();
        assert_eq!(orientation(&copy).unwrap(), Some(1));
    }
    #[test]
    fn retained_value_past_end_is_tolerated() {
        // The existing fixture plus an IFD0 ASCII entry whose value offset is past the end.
        const PAST_END: u8 = 200;
        let mut b = vec![0u8; 100];
        b[..8].copy_from_slice(b"II*\0\x08\0\0\0");
        b[8..10].copy_from_slice(&3u16.to_le_bytes());
        b[10..22].copy_from_slice(&[0x12, 1, 3, 0, 1, 0, 0, 0, 6, 0, 0, 0]);
        b[22..34].copy_from_slice(&[0x25, 0x88, 4, 0, 1, 0, 0, 0, 40, 0, 0, 0]);
        b[34..46].copy_from_slice(&[0x0f, 1, 2, 0, 8, 0, 0, 0, PAST_END, 0, 0, 0]);
        b[50..52].copy_from_slice(&1u16.to_le_bytes());
        b[52..64].copy_from_slice(&[2, 0, 5, 0, 3, 0, 0, 0, 70, 0, 0, 0]);
        b[70..94].fill(77);
        // IFD0 now ends at 46 plus its 4-byte next pointer; point GPS at 50.
        b[30] = 50;
        normalize(&mut b, true).unwrap();
        assert_eq!(b[18], 1);
        assert!(b[50..94].iter().all(|x| *x == 0));
    }
    #[test]
    fn gps_value_overlapping_retained_data_fails_unchanged() {
        // TIFF layout matches the existing fixture; GPS value points inside IFD0.
        const LENGTH: usize = 100;
        const OVERLAPPING_VALUE: u32 = 10;
        let mut b = vec![0u8; LENGTH];
        b[..8].copy_from_slice(b"II*\0\x08\0\0\0");
        b[8..10].copy_from_slice(&2u16.to_le_bytes());
        b[10..22].copy_from_slice(&[0x12, 1, 3, 0, 1, 0, 0, 0, 6, 0, 0, 0]);
        b[22..34].copy_from_slice(&[0x25, 0x88, 4, 0, 1, 0, 0, 0, 40, 0, 0, 0]);
        b[40..42].copy_from_slice(&1u16.to_le_bytes());
        b[42..54].copy_from_slice(&[2, 0, 5, 0, 3, 0, 0, 0, 60, 0, 0, 0]);
        b[50..54].copy_from_slice(&OVERLAPPING_VALUE.to_le_bytes());
        let before = b.clone();
        assert!(normalize(&mut b, true).is_err());
        assert_eq!(b, before);
    }
    #[test]
    fn truncated_later_gps_entry_fails_unchanged() {
        // Two GPS entries: the first value fits; the second extends past the fixture.
        const LENGTH: usize = 100;
        let mut b = vec![0u8; LENGTH];
        b[..8].copy_from_slice(b"II*\0\x08\0\0\0");
        b[8..10].copy_from_slice(&1u16.to_le_bytes());
        b[10..22].copy_from_slice(&[0x25, 0x88, 4, 0, 1, 0, 0, 0, 40, 0, 0, 0]);
        b[40..42].copy_from_slice(&2u16.to_le_bytes());
        b[42..54].copy_from_slice(&[2, 0, 5, 0, 1, 0, 0, 0, 70, 0, 0, 0]);
        b[54..66].copy_from_slice(&[3, 0, 5, 0, 3, 0, 0, 0, 90, 0, 0, 0]);
        b[70..78].fill(77);
        let before = b.clone();
        assert!(normalize(&mut b, true).is_err());
        assert_eq!(b, before);
    }
    #[test]
    fn big_endian_gps_is_erased() {
        // Existing fixture encoded in TIFF's MM byte order.
        const LENGTH: usize = 100;
        let mut b = vec![0u8; LENGTH];
        b[..8].copy_from_slice(b"MM\0*\0\0\0\x08");
        b[8..10].copy_from_slice(&2u16.to_be_bytes());
        b[10..22].copy_from_slice(&[1, 0x12, 0, 3, 0, 0, 0, 1, 0, 6, 0, 0]);
        b[22..34].copy_from_slice(&[0x88, 0x25, 0, 4, 0, 0, 0, 1, 0, 0, 0, 40]);
        b[40..42].copy_from_slice(&1u16.to_be_bytes());
        b[42..54].copy_from_slice(&[0, 2, 0, 5, 0, 0, 0, 3, 0, 0, 0, 60]);
        b[60..84].fill(77);
        normalize(&mut b, true).unwrap();
        assert_eq!(u16_at(&b, 18, false).unwrap(), ORIENTATION_NORMAL);
        assert!(b[40..84].iter().all(|x| *x == 0));
    }

    #[test]
    fn gps_cycle_fails_without_changing_bytes() {
        const LENGTH: usize = 64;
        const GPS_IFD_OFFSET: u32 = 40;
        let mut b = vec![0u8; LENGTH];
        b[..TIFF_HEADER_SIZE].copy_from_slice(b"II*\0\x08\0\0\0");
        b[8..10].copy_from_slice(&1u16.to_le_bytes());
        b[10..22].copy_from_slice(&[0x25, 0x88, 4, 0, 1, 0, 0, 0, 40, 0, 0, 0]);
        b[40..42].copy_from_slice(&0u16.to_le_bytes());
        // The GPS IFD's next-directory pointer loops back to itself.
        b[42..46].copy_from_slice(&GPS_IFD_OFFSET.to_le_bytes());
        let before = b.clone();

        assert!(normalize(&mut b, true).is_err());
        assert_eq!(b, before);
    }

    #[test]
    fn unrelated_tags_and_icc_payload_stay_byte_identical() {
        const LENGTH: usize = 160;
        const GPS_IFD_OFFSET: usize = 64;
        const MAKE_OFFSET: usize = 88;
        const ICC_OFFSET: usize = 96;
        const GPS_VALUE_OFFSET: usize = 120;
        let mut b = vec![0u8; LENGTH];
        b[..TIFF_HEADER_SIZE].copy_from_slice(b"II*\0\x08\0\0\0");
        b[8..10].copy_from_slice(&4u16.to_le_bytes());
        b[10..22].copy_from_slice(&[0x12, 0x01, 3, 0, 1, 0, 0, 0, 6, 0, 0, 0]);
        b[22..34].copy_from_slice(&[0x25, 0x88, 4, 0, 1, 0, 0, 0, GPS_IFD_OFFSET as u8, 0, 0, 0]);
        b[34..46].copy_from_slice(&[0x0f, 0x01, 2, 0, 6, 0, 0, 0, MAKE_OFFSET as u8, 0, 0, 0]);
        b[46..58].copy_from_slice(&[0x73, 0x87, 7, 0, 11, 0, 0, 0, ICC_OFFSET as u8, 0, 0, 0]);
        b[64..66].copy_from_slice(&1u16.to_le_bytes());
        b[66..78].copy_from_slice(&[2, 0, 5, 0, 1, 0, 0, 0, GPS_VALUE_OFFSET as u8, 0, 0, 0]);
        b[MAKE_OFFSET..MAKE_OFFSET + 6].copy_from_slice(b"Camera");
        b[96..107].copy_from_slice(b"icc-profile");
        b[GPS_VALUE_OFFSET..GPS_VALUE_OFFSET + TIFF_RATIONAL_WIDTH].fill(77);

        let before = b.clone();
        normalize(&mut b, true).unwrap();

        assert_eq!(&b[18..20], &ORIENTATION_NORMAL.to_le_bytes());
        for retained in [34..46, 46..58, MAKE_OFFSET..MAKE_OFFSET + 6, 96..107] {
            assert_eq!(&b[retained.clone()], &before[retained]);
        }
        assert!(b[22..34].iter().all(|byte| *byte == 0));
        assert!(
            b[GPS_IFD_OFFSET..GPS_IFD_OFFSET + 18]
                .iter()
                .all(|byte| *byte == 0)
        );
        assert!(
            b[GPS_VALUE_OFFSET..GPS_VALUE_OFFSET + TIFF_RATIONAL_WIDTH]
                .iter()
                .all(|byte| *byte == 0)
        );
    }
}
