//! Decoding a text file's bytes: UTF-32 and UTF-16 by their marks, UTF-16 without one by its zero bytes, UTF-8 even
//! with a few bad bytes, else Windows-1252.

fn cp1252(b: u8) -> char {
    const HIGH: [char; 32] = [
        '\u{20AC}', '\u{81}', '\u{201A}', '\u{192}', '\u{201E}', '\u{2026}', '\u{2020}', '\u{2021}', '\u{2C6}', '\u{2030}',
        '\u{160}', '\u{2039}', '\u{152}', '\u{8D}', '\u{17D}', '\u{8F}', '\u{90}', '\u{2018}', '\u{2019}', '\u{201C}',
        '\u{201D}', '\u{2022}', '\u{2013}', '\u{2014}', '\u{2DC}', '\u{2122}', '\u{161}', '\u{203A}', '\u{153}', '\u{9D}',
        '\u{17E}', '\u{178}',
    ];
    match b {
        0x80..=0x9F => HIGH[(b - 0x80) as usize],
        _ => b as char,
    }
}

/// A UTF-8 file with invalid bytes is still UTF-8 (a stray byte, a truncated download, one pasted Latin-1
/// line) while the invalid sequences are no more than this share of its non-ASCII sequences. A Windows-1252
/// file has almost only invalid ones, because its accented letters are single high bytes. A chosen threshold.
const INVALID_UTF8_MAX_PERCENT: usize = 20;
/// Bytes of a file examined for UTF-16 without a byte-order mark, the same 8 KB `looks_like_text` samples.
const UTF16_SNIFF_BYTES: usize = 8 * 1024;
/// Fewest UTF-16 units that make a pattern worth believing.
const UTF16_MIN_UNITS: usize = 2;
/// BOM-less UTF-16 is recognized when this share of units has a zero byte in the same position (the high byte of
/// ASCII and Latin-1 text), and at most `UTF16_STRAY_ZERO_PERCENT` has one in the other position.
const UTF16_ZERO_PERCENT: usize = 90;
const UTF16_STRAY_ZERO_PERCENT: usize = 1;
/// Control bytes (other than tab, LF, CR) in the text half of BOM-less UTF-16 must stay under one in this many.
const UTF16_CONTROL_RATIO: usize = 100;

/// Byte order of UTF-16 text.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Utf16Order {
    Little,
    Big,
}

/// Whether `sample` is UTF-16 text with no byte-order mark: mostly ASCII or Latin-1 characters, so one byte of
/// every unit is zero. Other scripts have no such pattern and stay undetected (a BOM still works for them).
pub(crate) fn utf16_without_bom(sample: &[u8]) -> Option<Utf16Order> {
    let units = sample.as_chunks::<2>().0;
    if units.len() < UTF16_MIN_UNITS {
        return None;
    }
    let zeros = |at: usize| units.iter().filter(|unit| unit[at] == 0).count();
    let (zero_first, zero_second) = (zeros(0), zeros(1));
    let at_least = |count: usize, percent: usize| count * 100 >= units.len() * percent;
    let at_most = |count: usize, percent: usize| count * 100 <= units.len() * percent;
    let (order, text_at) = if at_least(zero_second, UTF16_ZERO_PERCENT) && at_most(zero_first, UTF16_STRAY_ZERO_PERCENT) {
        (Utf16Order::Little, 0)
    } else if at_least(zero_first, UTF16_ZERO_PERCENT) && at_most(zero_second, UTF16_STRAY_ZERO_PERCENT) {
        (Utf16Order::Big, 1)
    } else {
        return None;
    };
    let controls = units
        .iter()
        .filter(|unit| unit[text_at] != 0 && (unit[text_at] < b'\t' || (b'\r' + 1..b' ').contains(&unit[text_at])))
        .count();
    (controls * UTF16_CONTROL_RATIO < units.len()).then_some(order)
}

fn decode_utf16(bytes: &[u8], order: Utf16Order) -> String {
    let unit = |pair: &[u8; 2]| match order {
        Utf16Order::Little => u16::from_le_bytes(*pair),
        Utf16Order::Big => u16::from_be_bytes(*pair),
    };
    char::decode_utf16(bytes.as_chunks::<2>().0.iter().map(unit)).map(|r| r.unwrap_or('\u{FFFD}')).collect()
}

/// UTF-32 byte-order marks (Unicode standard, section 3.10). The little-endian mark begins with the UTF-16
/// little-endian one, so UTF-32 is checked first.
pub(crate) const UTF32_LE_BOM: [u8; 4] = [0xFF, 0xFE, 0x00, 0x00];
pub(crate) const UTF32_BE_BOM: [u8; 4] = [0x00, 0x00, 0xFE, 0xFF];

/// UTF-32 text after its mark; a scalar out of range (or a surrogate) becomes U+FFFD.
fn decode_utf32(bytes: &[u8], big_endian: bool) -> String {
    let scalar = |quad: &[u8; 4]| if big_endian { u32::from_be_bytes(*quad) } else { u32::from_le_bytes(*quad) };
    bytes.as_chunks::<4>().0.iter().map(|quad| char::from_u32(scalar(quad)).unwrap_or('\u{FFFD}')).collect()
}

/// UTF-8 (BOM stripped), UTF-16 (with a BOM, or recognized without one), UTF-32 (with a BOM), otherwise
/// Windows-1252. `cut` means the
/// bytes end mid-file, so a character split at the end is dropped instead of making the file look like
/// Windows-1252. UTF-8 with a few invalid bytes keeps UTF-8, the bad bytes becoming U+FFFD.
pub(crate) fn decode(bytes: &[u8], cut: bool) -> String {
    if let Some(rest) = bytes.strip_prefix(&UTF32_LE_BOM) {
        return decode_utf32(rest, false);
    }
    if let Some(rest) = bytes.strip_prefix(&UTF32_BE_BOM) {
        return decode_utf32(rest, true);
    }
    if let Some(rest) = bytes.strip_prefix(&[0xFF, 0xFE]) {
        return decode_utf16(rest, Utf16Order::Little);
    }
    if let Some(rest) = bytes.strip_prefix(&[0xFE, 0xFF]) {
        return decode_utf16(rest, Utf16Order::Big);
    }
    if let Some(order) = utf16_without_bom(&bytes[..bytes.len().min(UTF16_SNIFF_BYTES)]) {
        return decode_utf16(bytes, order);
    }
    let bytes = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(bytes);
    match std::str::from_utf8(bytes) {
        Ok(s) => s.to_string(),
        Err(e) if cut && e.error_len().is_none() => String::from_utf8_lossy(&bytes[..e.valid_up_to()]).into_owned(),
        Err(_) if mostly_utf8(bytes) => String::from_utf8_lossy(bytes).into_owned(),
        Err(_) => bytes.iter().map(|&b| cp1252(b)).collect(),
    }
}

/// True if the invalid UTF-8 sequences in `bytes` are at most `INVALID_UTF8_MAX_PERCENT` of its non-ASCII ones.
fn mostly_utf8(bytes: &[u8]) -> bool {
    let (mut valid, mut invalid) = (0usize, 0usize);
    for chunk in bytes.utf8_chunks() {
        valid += chunk.valid().chars().filter(|c| !c.is_ascii()).count();
        invalid += usize::from(!chunk.invalid().is_empty());
    }
    invalid * 100 <= (valid + invalid) * INVALID_UTF8_MAX_PERCENT
}
