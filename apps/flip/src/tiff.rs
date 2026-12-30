//! How many pages a TIFF holds. The image decoder reads only the first, so a conversion or a turn of a multi-page
//! scan would drop the rest.
use anyhow::{Result, ensure};
use std::{
    fs::File,
    io::{BufReader, Read, Seek, SeekFrom},
    path::Path,
};

/// Why a TIFF with more than one page is refused; the card turns it into its own words.
pub const MULTIPLE_PAGES: &str = "multipage TIFF must keep every page";

/// TIFF 6.0's `NewSubfileType` tag, and the bits of its value that mark a smaller copy of another page and a mask for
/// one: neither is a page to lose.
const NEW_SUBFILE_TYPE: u64 = 254;
const REDUCED_OR_MASK: u64 = 0b101;
/// A chain of directories longer than this is taken for many pages; a damaged file's can loop.
const MAX_DIRECTORIES: usize = 1000;

/// Whether every directory after the first is a smaller copy or a mask. Damaged directories are errors.
pub(crate) fn single_page(path: &Path) -> Result<bool> {
    let mut reader = BufReader::new(File::open(path)?);
    let mut order = [0u8; 2];
    reader.read_exact(&mut order)?;
    let little = match &order {
        b"II" => true,
        b"MM" => false,
        _ => anyhow::bail!("invalid TIFF byte order"),
    };
    let number = |reader: &mut BufReader<File>, bytes: usize| -> Result<u64> {
        let mut raw = [0u8; 8];
        reader.read_exact(&mut raw[..bytes])?;
        if !little {
            raw[..bytes].reverse();
        }
        Ok(u64::from_le_bytes(raw))
    };
    // Bytes in an offset, in a directory's field count, and in a field: classic TIFF, then BigTIFF.
    let (offset, count, field) = match number(&mut reader, 2)? {
        42 => (4, 2, 12),
        43 => {
            // The offset size (always 8) and a zero.
            number(&mut reader, 4)?;
            (8, 8, 20)
        }
        _ => anyhow::bail!("unsupported TIFF directory format"),
    };
    let mut next = number(&mut reader, offset)?;
    ensure!(next >= 8, "missing TIFF page");
    for directory in 0..MAX_DIRECTORIES {
        if next == 0 {
            return Ok(true);
        }
        reader.seek(SeekFrom::Start(next))?;
        let fields = number(&mut reader, count)?;
        let mut kind = 0;
        for index in 0..fields {
            // A field is its tag and type (two bytes each), its value count, and the value, all from its start.
            let start = next + count as u64 + index * field;
            reader.seek(SeekFrom::Start(start))?;
            let tag = number(&mut reader, 2)?;
            // Tags are in ascending order.
            if tag >= NEW_SUBFILE_TYPE {
                if tag == NEW_SUBFILE_TYPE {
                    reader.seek(SeekFrom::Start(start + 4 + offset as u64))?;
                    kind = number(&mut reader, 4)?;
                }
                break;
            }
        }
        if directory > 0 && kind & REDUCED_OR_MASK == 0 {
            return Ok(false);
        }
        reader.seek(SeekFrom::Start(next + count as u64 + fields * field))?;
        next = number(&mut reader, offset)?;
    }
    Ok(false)
}

/// Refuses a TIFF whose later pages a decode would drop.
pub(crate) fn require_single_page(path: &Path) -> Result<()> {
    ensure!(single_page(path)?, MULTIPLE_PAGES);
    Ok(())
}

/// Writes a two-page TIFF: `first`, encoded by the image crate, with a copy of its page linked after it.
#[cfg(test)]
pub(crate) fn write_two_pages(path: &Path, first: &image::DynamicImage) {
    first.save(path).unwrap();
    let mut bytes = std::fs::read(path).unwrap();
    assert_eq!(&bytes[..4], b"II*\0");
    let page = u32::from_le_bytes(bytes[4..8].try_into().unwrap()) as usize;
    let fields = usize::from(u16::from_le_bytes([bytes[page], bytes[page + 1]]));
    let next = page + 2 + fields * 12;
    let directory = bytes[page..next + 4].to_vec();
    if !bytes.len().is_multiple_of(2) {
        bytes.push(0);
    }
    let second = u32::try_from(bytes.len()).unwrap();
    bytes[next..next + 4].copy_from_slice(&second.to_le_bytes());
    bytes.extend(directory);
    std::fs::write(path, bytes).unwrap();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tiff_next_ifd_is_a_second_page_in_either_byte_order() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pages.tiff");
        for little in [true, false] {
            let long = |n: u32| {
                if little {
                    n.to_le_bytes()
                } else {
                    n.to_be_bytes()
                }
            };
            let mut bytes = if little {
                b"II*\0".to_vec()
            } else {
                b"MM\0*".to_vec()
            };
            bytes.extend(long(8));
            bytes.extend([0, 0]);
            bytes.extend(long(0));
            std::fs::write(&path, &bytes).unwrap();
            assert!(single_page(&path).unwrap());
            bytes[10..14].copy_from_slice(&long(14));
            std::fs::write(&path, &bytes).unwrap();
            // The next offset now points past the end: no such page.
            assert!(single_page(&path).is_err());
            bytes.extend([0, 0]);
            bytes.extend(long(0));
            std::fs::write(&path, &bytes).unwrap();
            assert!(!single_page(&path).unwrap());
        }
    }

    #[test]
    fn a_smaller_copy_or_a_mask_is_no_page_in_classic_and_big_tiff() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("photo.tif");
        // Two directories, the first without fields and the second with only a `NewSubfileType` of `kind`.
        let classic = |kind: u32| {
            let mut bytes = b"II*\0\x08\0\0\0\0\0\x0e\0\0\0\x01\0".to_vec();
            bytes.extend([254, 0, 4, 0, 1, 0, 0, 0]);
            bytes.extend(kind.to_le_bytes());
            bytes.extend([0; 4]);
            bytes
        };
        let big = |kind: u64| {
            let mut bytes = b"II+\0\x08\0\0\0".to_vec();
            for value in [16u64, 0, 32, 1] {
                bytes.extend(value.to_le_bytes());
            }
            bytes.extend([254, 0, 4, 0]);
            for value in [1u64, kind, 0] {
                bytes.extend(value.to_le_bytes());
            }
            bytes
        };
        for (kind, single) in [(0, false), (1, true), (2, false), (4, true)] {
            for bytes in [classic(kind), big(u64::from(kind))] {
                std::fs::write(&path, bytes).unwrap();
                assert_eq!(single_page(&path).unwrap(), single, "kind {kind}");
            }
        }
    }
}
