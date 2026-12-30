//! Builds Multi-Picture Format JPEG files for tests: a primary image whose APP2 index describes it and the
//! secondary images that follow it. Shared by `src/mpf.rs`'s unit tests and `tests/lossless.rs`.
#![allow(dead_code)]

/// The first IFD sits right after the 8-byte TIFF header; it holds three tags (version, image count, entry
/// list) and a next-IFD pointer, and the MP entries follow it.
const TIFF_HEADER_BYTES: u32 = 8;
const IFD_TAGS: u16 = 3;
const IFD_ENTRY_BYTES: u32 = 12;
const MP_ENTRIES_OFFSET: u32 = TIFF_HEADER_BYTES + 2 + IFD_TAGS as u32 * IFD_ENTRY_BYTES + 4;
const PRIMARY_ATTRIBUTES: u32 = 0x2003_0000;

fn segment(marker: u8, payload: &[u8]) -> Vec<u8> {
    let mut out = vec![0xff, marker];
    out.extend((payload.len() as u16 + 2).to_be_bytes());
    out.extend(payload);
    out
}

/// The MPF APP2 payload for entries of (size, offset) with `little_endian` byte order.
fn index_payload(entries: &[(u32, u32)], little_endian: bool) -> Vec<u8> {
    let long = |value: u32| {
        if little_endian {
            value.to_le_bytes()
        } else {
            value.to_be_bytes()
        }
    };
    let short = |value: u16| {
        if little_endian {
            value.to_le_bytes()
        } else {
            value.to_be_bytes()
        }
    };
    let mut out = b"MPF\0".to_vec();
    out.extend(if little_endian { b"II" } else { b"MM" });
    out.extend(short(0x2a));
    out.extend(long(TIFF_HEADER_BYTES));
    out.extend(short(IFD_TAGS));
    // MPFVersion: UNDEFINED, 4 bytes, "0100".
    out.extend(short(0xb000));
    out.extend(short(7));
    out.extend(long(4));
    out.extend(b"0100");
    // NumberOfImages: LONG, one value.
    out.extend(short(0xb001));
    out.extend(short(4));
    out.extend(long(1));
    out.extend(long(entries.len() as u32));
    // MPEntry: UNDEFINED, 16 bytes per image, stored at an offset.
    out.extend(short(0xb002));
    out.extend(short(7));
    out.extend(long(entries.len() as u32 * 16));
    out.extend(long(MP_ENTRIES_OFFSET));
    out.extend(long(0)); // no next IFD
    for (number, (size, offset)) in entries.iter().enumerate() {
        out.extend(long(if number == 0 { PRIMARY_ATTRIBUTES } else { 0 }));
        out.extend(long(*size));
        out.extend(long(*offset));
        out.extend([0; 4]);
    }
    out
}

/// `primary` (one plain JPEG) with an optional XMP packet and an MPF index inserted after its SOI. The
/// index describes the resulting primary and `secondary_sizes` images placed right after it.
pub fn with_index(
    primary: &[u8],
    secondary_sizes: &[usize],
    little_endian: bool,
    xmp: Option<&[u8]>,
) -> Vec<u8> {
    let mut head = vec![0xff, 0xd8];
    if let Some(xmp) = xmp {
        let mut payload = b"http://ns.adobe.com/xap/1.0/\0".to_vec();
        payload.extend(xmp);
        head.extend(segment(0xe1, &payload));
    }
    let entries_len = (secondary_sizes.len() + 1) * 16;
    let index_len = index_payload(&vec![(0, 0); secondary_sizes.len() + 1], little_endian).len();
    assert_eq!(index_len, 4 + MP_ENTRIES_OFFSET as usize + entries_len);
    // SOI, XMP, then the index segment: marker (2), length (2), "MPF\0" (4), and the byte order mark.
    let origin = head.len() + 4 + 4;
    let primary_len = head.len() + 4 + index_len + (primary.len() - 2);
    let mut entries = vec![(primary_len as u32, 0)];
    let mut next = primary_len;
    for size in secondary_sizes {
        entries.push((*size as u32, (next - origin) as u32));
        next += size;
    }
    head.extend(segment(0xe2, &index_payload(&entries, little_endian)));
    head.extend(&primary[2..]);
    assert_eq!(head.len(), primary_len);
    head
}

/// A whole multi-picture file: `with_index`'s primary followed by each secondary image.
pub fn multi_picture(
    primary: &[u8],
    secondaries: &[Vec<u8>],
    little_endian: bool,
    xmp: Option<&[u8]>,
) -> Vec<u8> {
    let sizes: Vec<usize> = secondaries.iter().map(Vec::len).collect();
    let mut file = with_index(primary, &sizes, little_endian, xmp);
    for image in secondaries {
        file.extend(image);
    }
    file
}
