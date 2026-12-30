//! Removes the camera and location tags from an EXIF block without changing its length: the GPS directory
//! (values included) and its pointer, Make and Model, the owner, serial, and lens tags, and the MakerNote, in
//! every directory the walk reaches (IFD0, the thumbnail directory chained after it, and the sub-directories).
//! Every other entry (Orientation, the color profile pointer, exposure and date tags) is copied
//! as it was, and the directories that lost entries are closed up so no blank entry is left behind.
//!
//! The work is planned on the unchanged bytes first and applied only when the whole block checked out, so a
//! malformed block fails with the bytes as they were.
use super::*;

// EXIF 2.32, table 4 (IFD0 tags) and table 7 (Exif IFD tags).
const TAG_MAKE: u16 = 0x010f;
const TAG_MODEL: u16 = 0x0110;
const TAG_MAKER_NOTE: u16 = 0x927c;
const TAG_CAMERA_OWNER_NAME: u16 = 0xa430;
const TAG_BODY_SERIAL_NUMBER: u16 = 0xa431;
const TAG_LENS_SPECIFICATION: u16 = 0xa432;
const TAG_LENS_MAKE: u16 = 0xa433;
const TAG_LENS_MODEL: u16 = 0xa434;
const TAG_LENS_SERIAL_NUMBER: u16 = 0xa435;
/// The tags removed from every directory the walk reaches: IFD0, the directories chained after it, the Exif
/// and interoperability directories, and any other a pointer names. None of them means anything else in
/// another directory, and a writer may put them in any of these (a thumbnail directory carrying its own Make
/// and Model, for one).
const CAMERA_TAGS: [u16; 10] = [
    TAG_MAKE,
    TAG_MODEL,
    TAG_GPS_IFD,
    TAG_MAKER_NOTE,
    TAG_CAMERA_OWNER_NAME,
    TAG_BODY_SERIAL_NUMBER,
    TAG_LENS_SPECIFICATION,
    TAG_LENS_MAKE,
    TAG_LENS_MODEL,
    TAG_LENS_SERIAL_NUMBER,
];

// TIFF 6.0 and EXIF 2.32: tags whose value is a position in the block that no directory pointer names.
const TAG_STRIP_OFFSETS: u16 = 0x0111;
const TAG_STRIP_BYTE_COUNTS: u16 = 0x0117;
const TAG_TILE_OFFSETS: u16 = 0x0144;
const TAG_TILE_BYTE_COUNTS: u16 = 0x0145;
/// The embedded thumbnail: where it starts and how long it is (EXIF 2.32, table 4).
const TAG_JPEG_INTERCHANGE_FORMAT: u16 = 0x0201;
const TAG_JPEG_INTERCHANGE_FORMAT_LENGTH: u16 = 0x0202;
/// SubIFDs: a list of directory offsets the walk doesn't follow.
const TAG_SUB_IFDS: u16 = 0x014a;
/// Each pair is (offsets, byte counts): the data a kept entry of the first tag points at.
const DATA_POINTER_TAGS: [(u16, u16); 3] = [
    (
        TAG_JPEG_INTERCHANGE_FORMAT,
        TAG_JPEG_INTERCHANGE_FORMAT_LENGTH,
    ),
    (TAG_STRIP_OFFSETS, TAG_STRIP_BYTE_COUNTS),
    (TAG_TILE_OFFSETS, TAG_TILE_BYTE_COUNTS),
];

type Entry = [u8; IFD_ENTRY_SIZE];

/// A directory that lost entries: the entries it keeps, to be written back closed up.
struct Rewrite {
    at: usize,
    old_count: usize,
    kept: Vec<Entry>,
}

#[derive(Default)]
struct Plan {
    /// Value data and whole directories to blank.
    zero: Vec<Range<usize>>,
    /// Directories and values that stay.
    retained: Vec<Range<usize>>,
    rewrites: Vec<Rewrite>,
    /// Why the sweep of unreferenced bytes can't run: a kept entry refers to bytes the walk can't account for.
    sweep_blocked: Option<&'static str>,
}

impl Plan {
    fn block_sweep(&mut self, reason: &'static str) {
        self.sweep_blocked.get_or_insert(reason);
    }
}

/// Removes the camera and location tags from `exif` (a TIFF block, with or without the "Exif\0\0" prefix),
/// then blanks every byte nothing refers to: the header, the directories that stay, and the values and
/// thumbnail or strip data their entries point at are kept, and the rest (a directory a writer left behind
/// with no pointer to it, and its strings) is zeroed. A block with an entry the walk can't account for (an
/// unknown type, SubIFDs) skips that sweep and says so on stderr.
/// Whether it changed anything. On an error the block is as it was.
pub fn remove_camera_and_location(exif: &mut [u8]) -> Result<bool> {
    let base = tiff_start(exif);
    let t = &mut exif[base..];
    let (le, first) = header(t)?;
    let mut plan = Plan::default();
    plan_directory(t, first, le, &mut HashSet::new(), 0, &mut plan)?;
    ensure!(
        !plan.zero.iter().any(|zero| plan
            .retained
            .iter()
            .any(|kept| zero.start < kept.end && kept.start < zero.end)),
        "removed EXIF data overlaps data that stays"
    );
    let changed = !plan.zero.is_empty() || !plan.rewrites.is_empty();
    for range in plan.zero {
        t[range].fill(0);
    }
    let mut swept = false;
    let sweep_blocked = plan.sweep_blocked;
    let retained = std::mem::take(&mut plan.retained);
    for rewrite in plan.rewrites {
        let old_end = rewrite.at + IFD_COUNT_SIZE + rewrite.old_count * IFD_ENTRY_SIZE;
        let new_end = rewrite.at + IFD_COUNT_SIZE + rewrite.kept.len() * IFD_ENTRY_SIZE;
        let next: [u8; TIFF_OFFSET_SIZE] = t[old_end..old_end + TIFF_OFFSET_SIZE].try_into()?;
        t[rewrite.at..rewrite.at + IFD_COUNT_SIZE]
            .copy_from_slice(&short_bytes(rewrite.kept.len() as u16, le));
        for (index, entry) in rewrite.kept.iter().enumerate() {
            let at = rewrite.at + IFD_COUNT_SIZE + index * IFD_ENTRY_SIZE;
            t[at..at + IFD_ENTRY_SIZE].copy_from_slice(entry);
        }
        t[new_end..new_end + TIFF_OFFSET_SIZE].copy_from_slice(&next);
        t[new_end + TIFF_OFFSET_SIZE..old_end + TIFF_OFFSET_SIZE].fill(0);
    }
    match sweep_blocked {
        Some(reason) => eprintln!("flip: EXIF leftovers not swept: {reason}"),
        None => swept = sweep_unreferenced(t, &retained),
    }
    Ok(changed || swept)
}

/// Zeroes every byte of the TIFF block outside its header and `retained`. Whether it changed a byte.
fn sweep_unreferenced(t: &mut [u8], retained: &[Range<usize>]) -> bool {
    let mut keep = vec![false; t.len()];
    for range in std::iter::once(&(0..TIFF_HEADER_SIZE)).chain(retained) {
        keep[range.start.min(t.len())..range.end.min(t.len())].fill(true);
    }
    let mut changed = false;
    for (byte, keep) in t.iter_mut().zip(keep) {
        if !keep && *byte != 0 {
            *byte = 0;
            changed = true;
        }
    }
    changed
}

/// The numbers a SHORT or LONG entry holds, or None for another type or an array outside the block.
fn entry_numbers(t: &[u8], entry: usize, le: bool) -> Option<Vec<usize>> {
    let typ = u16_at(t, entry + ENTRY_TYPE_OFFSET, le).ok()?;
    let count = u32_at(t, entry + ENTRY_COUNT_OFFSET, le).ok()? as usize;
    let width = match typ {
        TIFF_TYPE_SHORT => TIFF_SHORT_WIDTH,
        TIFF_TYPE_LONG => TIFF_LONG_WIDTH,
        _ => return None,
    };
    let bytes = count.checked_mul(width)?;
    let start = if bytes <= TIFF_OFFSET_SIZE {
        entry + ENTRY_VALUE_OFFSET
    } else {
        u32_at(t, entry + ENTRY_VALUE_OFFSET, le).ok()? as usize
    };
    (0..count)
        .map(|index| {
            let at = start.checked_add(index * width)?;
            if width == TIFF_SHORT_WIDTH {
                u16_at(t, at, le).ok().map(usize::from)
            } else {
                u32_at(t, at, le).ok().map(|n| n as usize)
            }
        })
        .collect()
}

/// Keeps the thumbnail, strip, and tile data that the kept entries of one directory point at. `kept` holds
/// each kept entry's tag and position. An entry that can't be read stops the sweep instead.
fn retain_pointed_data(t: &[u8], le: bool, kept: &[(u16, usize)], plan: &mut Plan) {
    let find = |tag: u16| {
        kept.iter()
            .find(|(kept_tag, _)| *kept_tag == tag)
            .map(|(_, at)| *at)
    };
    for (offsets_tag, lengths_tag) in DATA_POINTER_TAGS {
        let Some(offsets_at) = find(offsets_tag) else {
            continue;
        };
        let pairs = find(lengths_tag).and_then(|lengths_at| {
            let offsets = entry_numbers(t, offsets_at, le)?;
            let lengths = entry_numbers(t, lengths_at, le)?;
            (offsets.len() == lengths.len()).then_some((offsets, lengths))
        });
        let Some((offsets, lengths)) = pairs else {
            plan.block_sweep("thumbnail or strip data with no readable offsets and lengths");
            return;
        };
        for (start, length) in offsets.into_iter().zip(lengths) {
            plan.retained.push(start..start.saturating_add(length));
        }
    }
}

/// Where a value too big for its entry's four bytes sits, if the entry has one. A type this module doesn't
/// know has no range.
fn value_range(t: &[u8], entry: usize, le: bool) -> Result<Option<Range<usize>>> {
    let typ = u16_at(t, entry + ENTRY_TYPE_OFFSET, le)?;
    let count = u32_at(t, entry + ENTRY_COUNT_OFFSET, le)? as usize;
    let Some(width) = type_width(typ) else {
        return Ok(None);
    };
    let bytes = count
        .checked_mul(width)
        .ok_or_else(|| anyhow::anyhow!("EXIF size overflow"))?;
    if bytes <= TIFF_OFFSET_SIZE {
        return Ok(None);
    }
    let start = u32_at(t, entry + ENTRY_VALUE_OFFSET, le)? as usize;
    let stop = start
        .checked_add(bytes)
        .ok_or_else(|| anyhow::anyhow!("EXIF size overflow"))?;
    Ok(Some(start..stop))
}

fn plan_directory(
    t: &[u8],
    at: usize,
    le: bool,
    seen: &mut HashSet<usize>,
    depth: usize,
    plan: &mut Plan,
) -> Result<()> {
    if at == 0 {
        return Ok(());
    }
    ensure!(
        depth < MAX_DEPTH && seen.insert(at),
        "cyclic or excessively nested EXIF"
    );
    let count = u16_at(t, at, le)? as usize;
    let end = at
        .checked_add(IFD_COUNT_SIZE + count * IFD_ENTRY_SIZE)
        .ok_or_else(|| anyhow::anyhow!("EXIF overflow"))?;
    ensure!(
        end + TIFF_OFFSET_SIZE <= t.len(),
        "truncated EXIF directory"
    );
    plan.retained.push(at..end + TIFF_OFFSET_SIZE);
    let mut kept: Vec<Entry> = Vec::with_capacity(count);
    let mut kept_tags: Vec<(u16, usize)> = Vec::with_capacity(count);
    for entry_at in (at + IFD_COUNT_SIZE..end).step_by(IFD_ENTRY_SIZE) {
        let tag = u16_at(t, entry_at + ENTRY_TAG_OFFSET, le)?;
        let value = value_range(t, entry_at, le)?;
        if CAMERA_TAGS.contains(&tag) {
            if tag == TAG_GPS_IFD {
                let gps = u32_at(t, entry_at + ENTRY_VALUE_OFFSET, le)? as usize;
                let mut erased = Edits {
                    zero: Vec::new(),
                    clear_entries: Vec::new(),
                    orientation: Vec::new(),
                    retained: Vec::new(),
                };
                visit(t, gps, le, true, true, seen, depth + 1, &mut erased)?;
                plan.zero.extend(erased.zero);
            } else if let Some(range) = value {
                // A camera's MakerNote often points past the block (its data was cut off); there is nothing
                // to blank beyond the end.
                let stop = range.end.min(t.len());
                if range.start < stop {
                    plan.zero.push(range.start..stop);
                }
            }
            continue;
        }
        if let Some(range) = value {
            plan.retained.push(range);
        }
        kept.push(t[entry_at..entry_at + IFD_ENTRY_SIZE].try_into()?);
        kept_tags.push((tag, entry_at));
        let typ = u16_at(t, entry_at + ENTRY_TYPE_OFFSET, le)?;
        if type_width(typ).is_none() || typ == TIFF_TYPE_IFD {
            plan.block_sweep("an entry has a type the walk can't size");
        } else if tag == TAG_SUB_IFDS {
            plan.block_sweep("SubIFDs point at directories the walk doesn't follow");
        }
        let pointee = u32_at(t, entry_at + ENTRY_VALUE_OFFSET, le)? as usize;
        if matches!(tag, TAG_EXIF_IFD | TAG_INTEROP_IFD) {
            plan_directory(t, pointee, le, seen, depth + 1, plan)?;
        }
    }
    retain_pointed_data(t, le, &kept_tags, plan);
    if kept.len() != count {
        plan.rewrites.push(Rewrite {
            at,
            old_count: count,
            kept,
        });
    }
    let next = u32_at(t, end, le)? as usize;
    plan_directory(t, next, le, seen, depth + 1, plan)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// A little-endian block: IFD0 (Make, Orientation 6, Model, Exif pointer, GPS pointer), an Exif directory
    /// (ExposureTime kept, MakerNote, LensModel), and a GPS directory with a value. Returns the block and the
    /// offsets of what must go.
    pub(crate) fn sample_exif() -> Vec<u8> {
        let mut b = vec![0u8; 400];
        b[..8].copy_from_slice(b"II*\0\x08\0\0\0");
        let entry = |tag: u16, typ: u16, count: u32, value: u32| {
            let mut e = Vec::new();
            e.extend(tag.to_le_bytes());
            e.extend(typ.to_le_bytes());
            e.extend(count.to_le_bytes());
            e.extend(value.to_le_bytes());
            e
        };
        let ifd0 = [
            entry(TAG_MAKE, 2, 8, 200),
            entry(TAG_ORIENTATION, 3, 1, 6),
            entry(TAG_MODEL, 2, 8, 210),
            entry(TAG_EXIF_IFD, 4, 1, 100),
            entry(TAG_GPS_IFD, 4, 1, 160),
        ];
        b[8..10].copy_from_slice(&(ifd0.len() as u16).to_le_bytes());
        for (i, e) in ifd0.iter().enumerate() {
            b[10 + i * 12..22 + i * 12].copy_from_slice(e);
        }
        let exif = [
            entry(0x829a, 5, 1, 230),
            entry(TAG_MAKER_NOTE, 7, 20, 250),
            entry(TAG_LENS_MODEL, 2, 8, 280),
        ];
        b[100..102].copy_from_slice(&(exif.len() as u16).to_le_bytes());
        for (i, e) in exif.iter().enumerate() {
            b[102 + i * 12..114 + i * 12].copy_from_slice(e);
        }
        b[160..162].copy_from_slice(&1u16.to_le_bytes());
        b[162..174].copy_from_slice(&entry(2, 5, 3, 300));
        b[200..208].copy_from_slice(b"Acme Co\0");
        b[210..218].copy_from_slice(b"Model X\0");
        b[230..238].copy_from_slice(&[1, 0, 0, 0, 250, 0, 0, 0]);
        b[250..270].fill(0x4d);
        b[280..288].copy_from_slice(b"Lens 50\0");
        b[300..324].fill(0x47);
        b
    }

    fn tags(t: &[u8], at: usize) -> Vec<u16> {
        let count = u16_at(t, at, true).unwrap() as usize;
        (0..count)
            .map(|i| u16_at(t, at + 2 + i * 12, true).unwrap())
            .collect()
    }

    #[test]
    fn camera_and_location_tags_go_and_orientation_stays() {
        let mut b = sample_exif();
        assert!(remove_camera_and_location(&mut b).unwrap());
        assert_eq!(tags(&b, 8), [TAG_ORIENTATION, TAG_EXIF_IFD]);
        assert_eq!(orientation(&b).unwrap(), Some(6));
        assert_eq!(tags(&b, 100), [0x829a]);
        // The kept exposure value stays; every removed value's bytes are blanked.
        assert_eq!(&b[230..238], &[1, 0, 0, 0, 250, 0, 0, 0]);
        for gone in [200..208, 210..218, 250..270, 280..288, 160..174, 300..324] {
            assert!(b[gone.clone()].iter().all(|x| *x == 0), "{gone:?}");
        }
        assert!(
            !remove_camera_and_location(&mut b).unwrap(),
            "second pass has nothing to do"
        );
    }

    #[test]
    fn a_block_with_none_of_it_is_left_alone() {
        let mut b = exif_with_orientation(6);
        let before = b.clone();
        assert!(!remove_camera_and_location(&mut b).unwrap());
        assert_eq!(b, before);
    }

    #[test]
    fn a_maker_note_pointing_past_the_block_is_dropped_without_blanking() {
        let mut b = sample_exif();
        let maker_note_value_at = 102 + 12 + 8;
        b[maker_note_value_at..maker_note_value_at + 4].copy_from_slice(&5000u32.to_le_bytes());
        assert!(remove_camera_and_location(&mut b).unwrap());
        assert_eq!(tags(&b, 100), [0x829a]);
    }

    #[test]
    fn a_malformed_block_fails_and_stays_as_it_was() {
        // The Exif pointer names a directory whose entries run past the block.
        let mut b = sample_exif();
        b[100..102].copy_from_slice(&5000u16.to_le_bytes());
        let before = b.clone();
        assert!(remove_camera_and_location(&mut b).is_err());
        assert_eq!(b, before);
        // A cycle: the Exif directory's next pointer names itself.
        let mut b = sample_exif();
        let next_at = 102 + 3 * 12;
        b[next_at..next_at + 4].copy_from_slice(&100u32.to_le_bytes());
        let before = b.clone();
        assert!(remove_camera_and_location(&mut b).is_err());
        assert_eq!(b, before);
        // A removed value that overlaps a kept one.
        let mut b = sample_exif();
        b[10 + 8..10 + 12].copy_from_slice(&230u32.to_le_bytes());
        let before = b.clone();
        assert!(remove_camera_and_location(&mut b).is_err());
        assert_eq!(b, before);
    }
}

#[cfg(test)]
pub(crate) mod chain_tests {
    use super::*;

    /// A big-endian block like a Pixel photo's: IFD0 (Make, Model, Orientation 6, GPS pointer) chained to IFD1
    /// (Make, Model, GPS pointer, thumbnail offset), each with its own values and its own GPS directory.
    pub(crate) fn pixel_like_exif() -> Vec<u8> {
        let mut b = vec![0u8; 400];
        b[..8].copy_from_slice(b"MM\0*\0\0\0\x08");
        let put = |b: &mut Vec<u8>, at: usize, tag: u16, typ: u16, count: u32, value: u32| {
            b[at..at + 2].copy_from_slice(&tag.to_be_bytes());
            b[at + 2..at + 4].copy_from_slice(&typ.to_be_bytes());
            b[at + 4..at + 8].copy_from_slice(&count.to_be_bytes());
            b[at + 8..at + 12].copy_from_slice(&value.to_be_bytes());
        };
        // IFD0 at 8: four entries, next IFD at 100.
        b[8..10].copy_from_slice(&4u16.to_be_bytes());
        put(&mut b, 10, TAG_MAKE, 2, 7, 200);
        put(&mut b, 22, TAG_MODEL, 2, 8, 210);
        put(&mut b, 34, TAG_ORIENTATION, 3, 1, 6 << 16);
        put(&mut b, 46, TAG_GPS_IFD, 4, 1, 300);
        b[58..62].copy_from_slice(&100u32.to_be_bytes());
        // IFD1 at 100: four entries, no next.
        b[100..102].copy_from_slice(&4u16.to_be_bytes());
        put(&mut b, 102, TAG_MAKE, 2, 7, 220);
        put(&mut b, 114, TAG_MODEL, 2, 8, 230);
        put(&mut b, 126, TAG_GPS_IFD, 4, 1, 330);
        put(&mut b, 138, 0x0201, 4, 1, 350);
        b[200..207].copy_from_slice(b"Google\0");
        b[210..218].copy_from_slice(b"Pixel 9\0");
        b[220..227].copy_from_slice(b"Google\0");
        b[230..238].copy_from_slice(b"Pixel 9\0");
        for gps in [300, 330] {
            b[gps..gps + 2].copy_from_slice(&1u16.to_be_bytes());
            put(&mut b, gps + 2, 2, 5, 1, gps as u32 + 20);
            b[gps + 20..gps + 28].fill(0x47);
        }
        b
    }

    #[test]
    fn make_model_and_gps_go_from_every_directory_in_the_chain() {
        let mut b = pixel_like_exif();
        assert!(remove_camera_and_location(&mut b).unwrap());
        for word in [&b"Google"[..], b"Pixel 9"] {
            assert!(!b.windows(word.len()).any(|w| w == word), "{word:?}");
        }
        assert!(!b.contains(&0x47), "both GPS directories are blanked");
        assert_eq!(orientation(&b).unwrap(), Some(6));
        // Both directories kept only what isn't camera or location.
        assert_eq!(u16_at(&b, 8, false).unwrap(), 1);
        let next = u32_at(&b, 8 + 2 + 12, false).unwrap() as usize;
        assert_eq!(next, 100);
        assert_eq!(u16_at(&b, 100, false).unwrap(), 1);
        assert_eq!(u16_at(&b, 102, false).unwrap(), 0x0201);
    }
}

#[cfg(test)]
mod placement_tests {
    use super::*;

    /// The thumbnail directory reached through the Exif directory's next pointer instead of IFD0's, and Make,
    /// Model, and lens tags sitting in the Exif directory: all of it goes, wherever it is.
    #[test]
    fn camera_tags_go_whichever_directory_carries_them() {
        let mut b = chain_tests_block();
        assert!(remove_camera_and_location(&mut b).unwrap());
        for word in [&b"Google"[..], b"Pixel 9", b"Lens 50"] {
            assert!(!b.windows(word.len()).any(|w| w == word), "{word:?}");
        }
        assert_eq!(orientation(&b).unwrap(), Some(6));
    }

    fn chain_tests_block() -> Vec<u8> {
        // IFD0 (Orientation, Exif pointer) -> Exif directory (Make, Model, LensModel, next -> IFD1) -> IFD1.
        let mut b = vec![0u8; 300];
        b[..8].copy_from_slice(b"MM\0*\0\0\0\x08");
        let put = |b: &mut Vec<u8>, at: usize, tag: u16, typ: u16, count: u32, value: u32| {
            b[at..at + 2].copy_from_slice(&tag.to_be_bytes());
            b[at + 2..at + 4].copy_from_slice(&typ.to_be_bytes());
            b[at + 4..at + 8].copy_from_slice(&count.to_be_bytes());
            b[at + 8..at + 12].copy_from_slice(&value.to_be_bytes());
        };
        b[8..10].copy_from_slice(&2u16.to_be_bytes());
        put(&mut b, 10, TAG_ORIENTATION, 3, 1, 6 << 16);
        put(&mut b, 22, TAG_EXIF_IFD, 4, 1, 60);
        b[60..62].copy_from_slice(&3u16.to_be_bytes());
        put(&mut b, 62, TAG_MAKE, 2, 7, 200);
        put(&mut b, 74, TAG_MODEL, 2, 8, 210);
        put(&mut b, 86, TAG_LENS_MODEL, 2, 8, 220);
        b[98..102].copy_from_slice(&120u32.to_be_bytes());
        b[120..122].copy_from_slice(&2u16.to_be_bytes());
        put(&mut b, 122, TAG_MAKE, 2, 7, 230);
        put(&mut b, 134, TAG_MODEL, 2, 8, 240);
        b[200..207].copy_from_slice(b"Google\0");
        b[210..218].copy_from_slice(b"Pixel 9\0");
        b[220..228].copy_from_slice(b"Lens 50\0");
        b[230..237].copy_from_slice(b"Google\0");
        b[240..248].copy_from_slice(b"Pixel 9\0");
        b
    }
}

#[cfg(test)]
mod sweep_tests {
    use super::*;

    fn put(b: &mut [u8], at: usize, tag: u16, typ: u16, count: u32, value: u32) {
        b[at..at + 2].copy_from_slice(&tag.to_be_bytes());
        b[at + 2..at + 4].copy_from_slice(&typ.to_be_bytes());
        b[at + 4..at + 8].copy_from_slice(&count.to_be_bytes());
        b[at + 8..at + 12].copy_from_slice(&value.to_be_bytes());
    }

    /// Like a Pixel's block: IFD0 (Model, Make, Orientation 6) and a directory at 100 that nothing points at,
    /// with its own Model and Make strings at 150.
    fn block_with_an_orphan_directory() -> Vec<u8> {
        let mut b = vec![0u8; 200];
        b[..8].copy_from_slice(b"MM\0*\0\0\0\x08");
        b[8..10].copy_from_slice(&3u16.to_be_bytes());
        put(&mut b, 10, TAG_MODEL, 2, 8, 120);
        put(&mut b, 22, TAG_MAKE, 2, 7, 130);
        put(&mut b, 34, TAG_ORIENTATION, 3, 1, 6 << 16);
        b[120..128].copy_from_slice(b"Pixel 9\0");
        b[130..137].copy_from_slice(b"Google\0");
        b[100..102].copy_from_slice(&2u16.to_be_bytes());
        put(&mut b, 102, TAG_MODEL, 2, 8, 150);
        put(&mut b, 114, TAG_MAKE, 2, 7, 158);
        b[150..158].copy_from_slice(b"Pixel 9\0");
        b[158..165].copy_from_slice(b"Google\0");
        b
    }

    #[test]
    fn a_directory_nothing_points_at_and_its_strings_are_zeroed() {
        let mut b = block_with_an_orphan_directory();
        let length = b.len();
        assert!(remove_camera_and_location(&mut b).unwrap());
        assert_eq!(b.len(), length);
        assert!(b[100..].iter().all(|byte| *byte == 0));
        for word in [&b"Pixel"[..], b"Google"] {
            assert!(!b.windows(word.len()).any(|w| w == word));
        }
        assert_eq!(orientation(&b).unwrap(), Some(6));
        assert!(!remove_camera_and_location(&mut b).unwrap());
    }

    #[test]
    fn a_kept_thumbnail_survives_byte_for_byte() {
        let mut b = block_with_an_orphan_directory();
        // IFD0 gains a thumbnail: offset 170, length 20, then IFD1 with the same pair would be redundant.
        b[8..10].copy_from_slice(&5u16.to_be_bytes());
        put(&mut b, 46, TAG_JPEG_INTERCHANGE_FORMAT, 4, 1, 170);
        put(&mut b, 58, TAG_JPEG_INTERCHANGE_FORMAT_LENGTH, 4, 1, 20);
        for (i, byte) in b[170..190].iter_mut().enumerate() {
            *byte = 0xd8 + i as u8;
        }
        let thumbnail = b[170..190].to_vec();
        assert!(remove_camera_and_location(&mut b).unwrap());
        assert_eq!(b[170..190], thumbnail[..]);
        assert!(b[100..170].iter().all(|byte| *byte == 0));
    }

    #[test]
    fn strip_data_is_kept_through_its_offsets_and_counts() {
        let mut b = block_with_an_orphan_directory();
        b[8..10].copy_from_slice(&5u16.to_be_bytes());
        put(&mut b, 46, TAG_STRIP_OFFSETS, 4, 1, 170);
        put(&mut b, 58, TAG_STRIP_BYTE_COUNTS, 4, 1, 10);
        b[170..180].fill(0x55);
        assert!(remove_camera_and_location(&mut b).unwrap());
        assert!(b[170..180].iter().all(|byte| *byte == 0x55));
    }

    #[test]
    fn an_entry_the_walk_cant_account_for_skips_the_sweep() {
        let mut b = block_with_an_orphan_directory();
        b[8..10].copy_from_slice(&4u16.to_be_bytes());
        put(&mut b, 46, TAG_SUB_IFDS, 4, 1, 100);
        assert!(remove_camera_and_location(&mut b).unwrap());
        // IFD0's own Make and Model are still removed, but the unreferenced bytes stay.
        assert_eq!(&b[150..158], b"Pixel 9\0");
        assert_eq!(&b[120..128], &[0; 8]);
    }
}
