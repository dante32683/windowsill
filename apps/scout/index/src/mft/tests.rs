//! Record parsing against synthetic records built here (`record`, `resident`, and the attribute helpers), which
//! `apply` and `store` tests reuse.
use super::*;

/// Record size and fixup stride used by the synthetic records: 1 KiB records, 512-byte strides.
pub const RECORD_SIZE: usize = 1024;
pub const STRIDE: usize = 512;
const USA_OFFSET: usize = 0x30;
pub const FIRST_ATTRIBUTE: usize = 0x38;

fn put_u16(r: &mut [u8], at: usize, v: u16) {
    r[at..at + 2].copy_from_slice(&v.to_le_bytes());
}
fn put_u32(r: &mut [u8], at: usize, v: u32) {
    r[at..at + 4].copy_from_slice(&v.to_le_bytes());
}
fn put_u64(r: &mut [u8], at: usize, v: u64) {
    r[at..at + 8].copy_from_slice(&v.to_le_bytes());
}

/// A resident attribute with its value at offset 0x18.
fn resident(kind: u32, value: &[u8]) -> Vec<u8> {
    let length = (0x18 + value.len()).next_multiple_of(8);
    let mut a = vec![0u8; length];
    put_u32(&mut a, ATTR_TYPE, kind);
    put_u32(&mut a, ATTR_LENGTH, length as u32);
    put_u32(&mut a, ATTR_RESIDENT_VALUE_LENGTH, value.len() as u32);
    put_u16(&mut a, ATTR_RESIDENT_VALUE_OFFSET, 0x18);
    a[0x18..0x18 + value.len()].copy_from_slice(value);
    a
}

pub fn file_name(parent: u64, name: &str, namespace: u8) -> Vec<u8> {
    let units: Vec<u16> = name.encode_utf16().collect();
    let mut v = vec![0u8; FN_NAME + 2 * units.len()];
    put_u64(&mut v, FN_PARENT, parent | (7 << 48)); // a sequence number in the high bits
    v[FN_NAME_LENGTH] = units.len() as u8;
    v[FN_NAMESPACE] = namespace;
    for (i, u) in units.iter().enumerate() {
        put_u16(&mut v, FN_NAME + 2 * i, *u);
    }
    resident(TYPE_FILE_NAME, &v)
}

pub fn standard_information(modified: u64) -> Vec<u8> {
    let mut v = vec![0u8; 0x48];
    put_u64(&mut v, SI_MODIFIED, modified);
    resident(TYPE_STANDARD_INFORMATION, &v)
}

/// A record as it sits on disk: header, attributes, end marker, and fixups applied in reverse.
pub fn record(flags: u16, base: u64, attributes: &[Vec<u8>]) -> Vec<u8> {
    let mut r = vec![0u8; RECORD_SIZE];
    r[..4].copy_from_slice(FILE_SIGNATURE);
    put_u16(&mut r, HEADER_USA_OFFSET, USA_OFFSET as u16);
    put_u16(&mut r, HEADER_USA_COUNT, (RECORD_SIZE / STRIDE + 1) as u16);
    put_u16(&mut r, HEADER_FIRST_ATTRIBUTE, FIRST_ATTRIBUTE as u16);
    put_u16(&mut r, HEADER_FLAGS, flags);
    put_u64(&mut r, HEADER_BASE_RECORD, base);
    let mut at = FIRST_ATTRIBUTE;
    for a in attributes {
        r[at..at + a.len()].copy_from_slice(a);
        at += a.len();
    }
    put_u32(&mut r, at, TYPE_END);
    // Save each stride's last word into the array and stamp the sequence number there.
    let usn = 0x0042u16;
    put_u16(&mut r, USA_OFFSET, usn);
    for i in 1..=RECORD_SIZE / STRIDE {
        let end = i * STRIDE - 2;
        let saved = u16_at(&r, end).unwrap();
        put_u16(&mut r, USA_OFFSET + 2 * i, saved);
        put_u16(&mut r, end, usn);
    }
    r
}

#[test]
fn the_security_id_is_read_from_standard_information() {
    let mut value = vec![0u8; 0x48];
    put_u32(&mut value, SI_SECURITY_ID, 0x1234);
    let mut with_id = record(
        RECORD_IN_USE,
        0,
        &[resident(TYPE_STANDARD_INFORMATION, &value)],
    );
    apply_fixups(&mut with_id).unwrap();
    assert_eq!(security_id(&with_id), Some(0x1234));
    assert_eq!(parse_record(&with_id).unwrap().security, Some(0x1234));
    // ID 0, an NTFS 1.x value (48 bytes, no ID), and a record without the attribute: none.
    let mut zero = record(RECORD_IN_USE, 0, &[standard_information(1)]);
    apply_fixups(&mut zero).unwrap();
    assert_eq!(security_id(&zero), None);
    let mut old = record(
        RECORD_IN_USE,
        0,
        &[resident(TYPE_STANDARD_INFORMATION, &[0u8; 0x30])],
    );
    apply_fixups(&mut old).unwrap();
    assert_eq!(security_id(&old), None);
    let mut bare = record(RECORD_IN_USE, 0, &[file_name(5, "x", 1)]);
    apply_fixups(&mut bare).unwrap();
    assert_eq!(security_id(&bare), None);
}

/// The change stamp differs when the record's log sequence number or its `$STANDARD_INFORMATION` does: a
/// descriptor changed and changed back (same ID) still moves the log sequence number.
#[test]
fn the_change_stamp_follows_the_log_sequence_number_and_standard_information() {
    let with_si = |modified| {
        let mut r = record(RECORD_IN_USE, 0, &[standard_information(modified)]);
        apply_fixups(&mut r).unwrap();
        r
    };
    let a = with_si(1);
    assert_eq!(change_stamp(&a), change_stamp(&with_si(1)));
    assert_ne!(change_stamp(&a), change_stamp(&with_si(2)));
    let mut relogged = a.clone();
    put_u64(&mut relogged, HEADER_LSN, 0x1234);
    assert_ne!(change_stamp(&a), change_stamp(&relogged));
    assert_eq!(security_id(&a), security_id(&relogged));
}

#[test]
fn hard_links_dos_aliases_and_fixups() {
    // Put a name across the first stride boundary so the fixup matters.
    let mut r = record(
        RECORD_IN_USE,
        0,
        &[
            standard_information(133_000_000_000_000_000),
            file_name(5, "Long Name Document.txt", 1),
            file_name(5, "LONGNA~1.TXT", NAMESPACE_DOS),
            file_name(900, &"x".repeat(200), 0),
        ],
    );
    apply_fixups(&mut r).unwrap();
    let parsed = parse_record(&r).unwrap();
    assert_eq!(parsed.base, None);
    assert!(!parsed.is_directory);
    assert_eq!(parsed.modified, Some(133_000_000_000_000_000));
    assert_eq!(parsed.size, None, "a record without $DATA has no size");
    assert_eq!(
        parsed.names,
        [
            Name {
                parent: 5,
                name: "Long Name Document.txt".into()
            },
            Name {
                parent: 900,
                name: "x".repeat(200)
            }
        ]
    );
}

#[test]
fn torn_writes_unused_records_and_extensions() {
    let mut torn = record(RECORD_IN_USE, 0, &[file_name(5, "a", 3)]);
    torn[STRIDE - 2] ^= 1;
    assert_eq!(apply_fixups(&mut torn), Err(Skip::Corrupt));
    let mut free = record(0, 0, &[file_name(5, "a", 3)]);
    apply_fixups(&mut free).unwrap();
    assert_eq!(parse_record(&free), Err(Skip::Unused));
    let mut extension = record(
        RECORD_IN_USE | RECORD_IS_DIRECTORY,
        77 | (3 << 48),
        &[file_name(5, "b", 1)],
    );
    apply_fixups(&mut extension).unwrap();
    let parsed = parse_record(&extension).unwrap();
    assert_eq!(parsed.base, Some(77));
    assert!(parsed.is_directory);
    assert_eq!(parsed.modified, None);
}

/// A non-resident attribute header of `kind` whose first VCN is `first_vcn` and data size `size`, with no runs.
fn non_resident(kind: u32, first_vcn: u64, size: u64) -> Vec<u8> {
    const LENGTH: usize = 0x48;
    let mut a = vec![0u8; LENGTH];
    put_u32(&mut a, ATTR_TYPE, kind);
    put_u32(&mut a, ATTR_LENGTH, LENGTH as u32);
    a[ATTR_NON_RESIDENT] = 1;
    put_u64(&mut a, ATTR_NONRESIDENT_STARTING_VCN, first_vcn);
    put_u16(&mut a, ATTR_NONRESIDENT_RUNS_OFFSET, 0x40);
    put_u64(&mut a, ATTR_NONRESIDENT_DATA_SIZE, size);
    a
}

/// The unnamed `$DATA` gives the size: a resident value's length, or the first extent's data size. A named
/// stream (`Zone.Identifier`) and a later extent don't.
#[test]
fn the_unnamed_data_stream_gives_the_size() {
    let parse = |attributes: &[Vec<u8>]| {
        let mut r = record(RECORD_IN_USE, 0, attributes);
        apply_fixups(&mut r).unwrap();
        parse_record(&r).unwrap().size
    };
    let name = file_name(5, "a.bin", 1);
    assert_eq!(
        parse(&[name.clone(), resident(TYPE_DATA, b"hello")]),
        Some(5)
    );
    assert_eq!(parse(&[name.clone(), resident(TYPE_DATA, b"")]), Some(0));
    let big = 6 << 30;
    assert_eq!(
        parse(&[name.clone(), non_resident(TYPE_DATA, 0, big)]),
        Some(big)
    );
    assert_eq!(
        parse(&[name.clone(), non_resident(TYPE_DATA, 9, big)]),
        None
    );
    let mut stream = resident(TYPE_DATA, b"[ZoneTransfer]");
    stream[ATTR_NAME_LENGTH] = 4;
    assert_eq!(parse(&[name, stream]), None);
}

/// The folder `docs` (in-use, a standard information and one name), with `damage` done to its bytes before
/// the fixups are applied, parsed. The damage stays clear of the stride ends, so the fixups still hold.
pub fn damaged_folder(damage: impl FnOnce(&mut [u8])) -> Result<Record, Skip> {
    let mut r = record(
        RECORD_IN_USE | RECORD_IS_DIRECTORY,
        0,
        &[standard_information(1), file_name(5, "docs", 1)],
    );
    damage(&mut r);
    apply_fixups(&mut r).unwrap();
    parse_record(&r)
}

/// Where the folder's `$FILE_NAME` attribute starts: after its `$STANDARD_INFORMATION`.
fn name_attribute() -> usize {
    FIRST_ATTRIBUTE + standard_information(1).len()
}

/// Review (index stage 3), Medium: a walk that hit a malformed header ended as if at the end marker,
/// and a cut name was skipped, so a damaged folder parsed as a nameless one, its subtree was dropped, and
/// the build still counted as complete.
#[test]
fn a_walk_that_misses_the_end_marker_or_a_cut_name_is_corrupt() {
    assert_eq!(damaged_folder(|_| {}).unwrap().names.len(), 1);
    const FIRST_LENGTH: usize = FIRST_ATTRIBUTE + ATTR_LENGTH;
    type Damage = fn(&mut [u8]);
    let damages: [(&str, Damage); 7] = [
        ("a length below a header's", |r| {
            put_u32(r, FIRST_LENGTH, 0x10)
        }),
        ("an attribute past the record", |r| {
            put_u32(r, FIRST_LENGTH, RECORD_SIZE as u32)
        }),
        ("a first attribute past the record", |r| {
            put_u16(r, HEADER_FIRST_ATTRIBUTE, RECORD_SIZE as u16)
        }),
        ("no end marker", |r| {
            let end = name_attribute() + file_name(5, "docs", 1).len();
            put_u32(r, end, 0);
        }),
        ("a name past its value", |r| {
            let value_length = name_attribute() + ATTR_RESIDENT_VALUE_LENGTH;
            put_u32(r, value_length, FN_NAME as u32);
        }),
        ("a non-resident name", |r| {
            r[name_attribute() + ATTR_NON_RESIDENT] = 1
        }),
        ("the BAAD signature", |r| {
            r[..4].copy_from_slice(BAAD_SIGNATURE)
        }),
    ];
    for (what, damage) in damages {
        assert_eq!(damaged_folder(damage), Err(Skip::Corrupt), "{what}");
    }
    assert!(claims_record(BAAD_SIGNATURE) && claims_record(FILE_SIGNATURE));
    assert!(!claims_record(&[0; 8]));
}

/// One `$ATTRIBUTE_LIST` entry naming the record that holds an attribute of type `kind`.
fn list_entry(kind: u32, segment: u64) -> Vec<u8> {
    let length = LIST_ENTRY_MIN.next_multiple_of(8);
    let mut e = vec![0u8; length];
    put_u32(&mut e, LIST_TYPE, kind);
    put_u16(&mut e, LIST_ENTRY_LENGTH, length as u16);
    put_u64(&mut e, LIST_SEGMENT, segment);
    e
}

#[test]
fn sequences_and_attribute_lists() {
    let mut list = Vec::new();
    for (kind, segment) in [
        (TYPE_STANDARD_INFORMATION, 40),
        (TYPE_FILE_NAME, 40 | (2 << 48)),
        (TYPE_FILE_NAME, 41 | (9 << 48)),
        (TYPE_FILE_NAME, 41 | (9 << 48)),
        (TYPE_FILE_NAME, 52),
    ] {
        list.extend(list_entry(kind, segment));
    }
    // Names in the base itself are already read; each extension record is listed once.
    assert_eq!(name_records(&list, 40), [41, 52]);
    // A truncated or zero-length entry ends the list instead of looping.
    assert_eq!(name_records(&list[..list.len() - 4], 40), [41]);
    assert_eq!(name_records(&[0u8; 32], 40), Vec::<u64>::new());

    // A list is complete when its entries fill the size the record reports. A stale read has the older,
    // shorter entries followed by whatever filled the rest of the clusters (zeros here), or a cut entry.
    assert!(list_is_complete(&list));
    assert!(list_is_complete(&[]));
    assert!(!list_is_complete(&list[..list.len() - 4]));
    let mut stale_tail = list[..list.len() - 32].to_vec();
    stale_tail.extend_from_slice(&[0u8; 32]);
    assert!(!list_is_complete(&stale_tail));
    assert!(!list_is_complete(&[0u8; 32]));
    assert!(!list_is_complete(&[list.as_slice(), &[0u8; 8]].concat()));

    let mut r = record(
        RECORD_IN_USE,
        0,
        &[resident(TYPE_ATTRIBUTE_LIST, &list), file_name(5, "a", 1)],
    );
    put_u16(&mut r, HEADER_SEQUENCE, 9);
    apply_fixups(&mut r).unwrap();
    let parsed = parse_record(&r).unwrap();
    assert_eq!(parsed.sequence, 9);
    assert_eq!(parsed.attribute_list, Some(AttributeValue::Resident(list)));
    assert_eq!(reference(40, 9), 40 | (9 << 48));
    assert_eq!(record_number(reference(40, 9)), 40);
}

/// A non-resident unnamed `$DATA` extent starting at `vcn`, with `runs` as its encoded mapping pairs.
fn data_extent(vcn: u64, runs: &[u8], size: u64) -> Vec<u8> {
    extent(TYPE_DATA, vcn, runs, size)
}

/// A non-resident unnamed extent of type `kind` starting at `vcn`, with `runs` as its encoded mapping pairs.
fn extent(kind: u32, vcn: u64, runs: &[u8], size: u64) -> Vec<u8> {
    const RUNS_AT: usize = 0x40;
    let length = (RUNS_AT + runs.len() + 1).next_multiple_of(8);
    let mut a = vec![0u8; length];
    put_u32(&mut a, ATTR_TYPE, kind);
    put_u32(&mut a, ATTR_LENGTH, length as u32);
    a[ATTR_NON_RESIDENT] = 1;
    put_u64(&mut a, ATTR_NONRESIDENT_STARTING_VCN, vcn);
    put_u16(&mut a, ATTR_NONRESIDENT_RUNS_OFFSET, RUNS_AT as u16);
    put_u64(&mut a, ATTR_NONRESIDENT_DATA_SIZE, size);
    a[RUNS_AT..RUNS_AT + runs.len()].copy_from_slice(runs);
    a
}

/// One `$ATTRIBUTE_LIST` entry for an unnamed `$DATA` extent at `vcn` in record `segment`.
fn data_list_entry(vcn: u64, segment: u64) -> Vec<u8> {
    let mut e = list_entry(TYPE_DATA, segment);
    put_u64(&mut e, LIST_STARTING_VCN, vcn);
    e
}

/// A fixed-up extension record of record 0 holding one `$DATA` extent.
fn extension_with(vcn: u64, runs: &[u8]) -> Vec<u8> {
    let mut r = record(RECORD_IN_USE, 0, &[data_extent(vcn, runs, 0)]);
    put_u64(&mut r, HEADER_BASE_RECORD, 0);
    apply_fixups(&mut r).unwrap();
    r
}

#[test]
fn a_fragmented_mft_joins_the_extents_its_attribute_list_names() {
    // Record 0: the first extent (0x10 clusters at LCN 0x100) and a list that also names extents at VCN
    // 0x10 (record 5) and VCN 0x30 (record 6, in the order the list happens to give them), plus an entry
    // for record 0's own extent, which is skipped.
    let list = [
        data_list_entry(0, 0),
        data_list_entry(0x30, 6),
        data_list_entry(0x10, 5),
    ]
    .concat();
    let mut r0 = record(
        RECORD_IN_USE,
        0,
        &[
            resident(TYPE_ATTRIBUTE_LIST, &list),
            data_extent(0, &[0x21, 0x10, 0x00, 0x01], 0x40 * 4096),
        ],
    );
    apply_fixups(&mut r0).unwrap();
    let data = mft_data(&r0).unwrap();
    assert_eq!(data.size, 0x40 * 4096);
    let Some(AttributeValue::Resident(list_bytes)) = data.attribute_list else {
        panic!("record 0's attribute list is missing");
    };
    // 0x20 clusters at LCN 0x5000 for VCN 0x10, then 0x10 clusters at LCN 0x4000 for VCN 0x30 (each
    // extent's offsets start from 0 again).
    let five = extension_with(0x10, &[0x31, 0x20, 0x00, 0x50, 0x00, 0x00]);
    let six = extension_with(0x30, &[0x31, 0x10, 0x00, 0x40, 0x00, 0x00]);
    let mut asked = Vec::new();
    let runs = complete_data_runs(data.runs, &list_bytes, |so_far, number| {
        asked.push((number, so_far.iter().map(|r| r.clusters).sum::<u64>()));
        Ok(if number == 5 {
            five.clone()
        } else {
            six.clone()
        })
    })
    .unwrap();
    // Read in VCN order, each through the runs mapped so far.
    assert_eq!(asked, [(5, 0x10), (6, 0x30)]);
    let lcns: Vec<_> = runs.iter().map(|r| (r.lcn, r.clusters)).collect();
    assert_eq!(
        lcns,
        [
            (Some(0x100), 0x10),
            (Some(0x5000), 0x20),
            (Some(0x4000), 0x10)
        ]
    );
    // A byte in the second extent maps through the joined list.
    assert_eq!(
        locate(&runs, 4096, 0x10 * 4096 + 5),
        Some(0x5000 * 4096 + 5)
    );
    assert_eq!(locate(&runs, 4096, 0x40 * 4096), None);
}

#[test]
fn duplicate_or_missing_mft_extents_fail_the_build() {
    let first = vec![Run {
        lcn: Some(0x100),
        clusters: 0x10,
    }];
    let extension = extension_with(0x10, &[0x11, 0x08, 0x20, 0x00]);
    let read = |_: &[Run], _| Ok(extension.clone());
    // The same VCN listed twice, a gap before the extent, and an overlap with the first extent.
    for list in [
        [data_list_entry(0x10, 5), data_list_entry(0x10, 6)].concat(),
        [data_list_entry(0x20, 5)].concat(),
        [data_list_entry(0x08, 5)].concat(),
    ] {
        assert!(complete_data_runs(first.clone(), &list, read).is_err());
    }
    // An extension record without the extent the list promised.
    let list = data_list_entry(0x10, 5);
    assert!(
        complete_data_runs(first.clone(), &list, |_, _| Ok(extension_with(
            0x99,
            &[0x11, 1, 2, 0]
        )))
        .is_err()
    );
}

#[test]
fn the_mft_bitmap_is_found_in_record_0_and_its_bits_go_least_significant_first() {
    // Resident.
    let mut r0 = record(
        RECORD_IN_USE,
        0,
        &[
            data_extent(0, &[0x21, 0x10, 0x00, 0x01], 0x10 * 4096),
            resident(TYPE_BITMAP, &[0b0000_0101, 0x80]),
        ],
    );
    apply_fixups(&mut r0).unwrap();
    let AttributeValue::Resident(bytes) = mft_bitmap(&r0, None, |_| unreachable!()).unwrap() else {
        panic!("a resident bitmap");
    };
    let bitmap = RecordBitmap::new(bytes);
    let bits: Vec<_> = (0..17).map(|n| bitmap.allocated(n)).collect();
    let mut expected = vec![Some(false); 16];
    (expected[0], expected[2], expected[15]) = (Some(true), Some(true), Some(true));
    expected.push(None);
    assert_eq!(bits, expected);

    // Non-resident: its first extent's runs and data size, joined with a later extent in record 5.
    let later = |vcn: u64, segment: u64| {
        let mut e = list_entry(TYPE_BITMAP, segment);
        put_u64(&mut e, LIST_STARTING_VCN, vcn);
        e
    };
    let list = [later(0, 0), later(1, 5)].concat();
    let mut r0 = record(
        RECORD_IN_USE,
        0,
        &[
            resident(TYPE_ATTRIBUTE_LIST, &list),
            data_extent(0, &[0x21, 0x10, 0x00, 0x01], 0x10 * 4096),
            extent(TYPE_BITMAP, 0, &[0x11, 0x01, 0x20], 2 * 4096),
        ],
    );
    apply_fixups(&mut r0).unwrap();
    let extension = |attribute: Vec<u8>| {
        let mut r = record(RECORD_IN_USE, 0, &[attribute]);
        apply_fixups(&mut r).unwrap();
        r
    };
    let five = extension(extent(TYPE_BITMAP, 1, &[0x11, 0x01, 0x40], 0));
    // The data extents of the same list are none of the bitmap's.
    assert_eq!(extents(&list, TYPE_DATA), []);
    let joined = mft_bitmap(&r0, Some(&list), |number| {
        assert_eq!(number, 5);
        Ok(five.clone())
    })
    .unwrap();
    let AttributeValue::NonResident { runs, size } = joined else {
        panic!("a non-resident bitmap");
    };
    assert_eq!(size, 2 * 4096);
    let lcns: Vec<_> = runs.iter().map(|r| (r.lcn, r.clusters)).collect();
    assert_eq!(lcns, [(Some(0x20), 1), (Some(0x40), 1)]);

    // A fragmented `$MFT` (a laptop's C:) keeps the whole bitmap in an extension record: record 7 holds VCN
    // 0, record 5 VCN 1.
    let list = [later(1, 5), later(0, 7)].concat();
    let mut r0 = record(
        RECORD_IN_USE,
        0,
        &[
            resident(TYPE_ATTRIBUTE_LIST, &list),
            data_extent(0, &[0x21, 0x10, 0x00, 0x01], 0x10 * 4096),
        ],
    );
    apply_fixups(&mut r0).unwrap();
    let seven = extension(extent(TYPE_BITMAP, 0, &[0x11, 0x01, 0x20], 2 * 4096));
    let mut asked = Vec::new();
    let joined = mft_bitmap(&r0, Some(&list), |number| {
        asked.push(number);
        Ok(if number == 7 {
            seven.clone()
        } else {
            five.clone()
        })
    })
    .unwrap();
    assert_eq!(asked, [7, 5]);
    let AttributeValue::NonResident { runs, size } = joined else {
        panic!("a non-resident bitmap");
    };
    assert_eq!(size, 2 * 4096);
    let lcns: Vec<_> = runs.iter().map(|r| (r.lcn, r.clusters)).collect();
    assert_eq!(lcns, [(Some(0x20), 1), (Some(0x40), 1)]);
    // An extension record of another file, or one without the extent the list promised, is an error.
    let mut stranger = seven.clone();
    put_u64(&mut stranger, HEADER_BASE_RECORD, 9);
    assert!(mft_bitmap(&r0, Some(&list), |_| Ok(stranger.clone())).is_err());
    assert!(mft_bitmap(&r0, Some(&list), |_| Ok(five.clone())).is_err());

    // No bitmap at all is an error the reader turns into "read without the bitmap".
    let mut bare = record(
        RECORD_IN_USE,
        0,
        &[data_extent(0, &[0x21, 0x10, 0x00, 0x01], 0x10 * 4096)],
    );
    apply_fixups(&mut bare).unwrap();
    assert!(mft_bitmap(&bare, None, |_| unreachable!()).is_err());
}

#[test]
fn run_lists_with_negative_and_sparse_runs() {
    // 0x21: 1-byte length 0x18, 2-byte offset 0x5634 -> LCN 0x5634.
    // 0x31: 1-byte length 0x10, 3-byte offset -0x10 (0xFFFFF0) -> LCN 0x5624.
    // 0x01: 1-byte length 0x08, no offset -> sparse.
    let runs = decode_runs(&[
        0x21, 0x18, 0x34, 0x56, 0x31, 0x10, 0xF0, 0xFF, 0xFF, 0x01, 0x08, 0x00,
    ])
    .unwrap();
    assert_eq!(
        runs,
        [
            Run {
                lcn: Some(0x5634),
                clusters: 0x18
            },
            Run {
                lcn: Some(0x5624),
                clusters: 0x10
            },
            Run {
                lcn: None,
                clusters: 0x08
            },
        ]
    );
    assert!(decode_runs(&[0x21, 0x18]).is_err());
}
