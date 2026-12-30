//! Android's binary XML (AXML), the form of `AndroidManifest.xml` inside an APK: a string pool, an optional table
//! of resource ids for attribute names, and one chunk per start element. Only start elements are read, into plain
//! [`Element`]s; the layout is that of Android's `ResourceTypes.h` (`ResChunk_header`, `ResStringPool_header`,
//! `ResXMLTree_attrExt`, `ResXMLTree_attribute`, `Res_value`).
//!
//! The input is untrusted. Every chunk size, string offset, count, and index is checked against the bytes in hand,
//! only bounded string prefixes are decoded, and retained bytes, elements, and attributes are capped. A damaged
//! or hostile file is refused (None), and nothing is allocated from an unchecked number the file claims.

use std::collections::HashMap;

// Chunk types (`ResourceTypes.h`, `RES_*_TYPE`).
const RES_STRING_POOL: u16 = 0x0001;
const RES_XML: u16 = 0x0003;
const RES_XML_START_ELEMENT: u16 = 0x0102;
const RES_XML_RESOURCE_MAP: u16 = 0x0180;

/// A chunk header: type and header size (two bytes each), then the chunk's total size (four).
const CHUNK_HEADER_BYTES: usize = 8;
/// `ResStringPool_header` after the chunk header: string count, style count, flags, strings start, styles start.
const POOL_STRING_COUNT_AT: usize = 8;
const POOL_FLAGS_AT: usize = 16;
const POOL_STRINGS_START_AT: usize = 20;
/// Set in the pool's flags when strings are UTF-8 rather than UTF-16.
const POOL_UTF8_FLAG: u32 = 1 << 8;
/// `ResXMLTree_node` is a chunk header, a line number, and a comment index; `ResXMLTree_attrExt` follows it.
const ELEMENT_NAME_AT: usize = 20;
const ELEMENT_ATTRIBUTE_START_AT: usize = 24;
const ELEMENT_ATTRIBUTE_SIZE_AT: usize = 26;
const ELEMENT_ATTRIBUTE_COUNT_AT: usize = 28;
/// `ResXMLTree_attribute`: namespace, name, raw value (each four bytes), then a `Res_value` of size (two), a
/// reserved byte, type (one), and data (four).
const ATTRIBUTE_BYTES: usize = 20;
const ATTRIBUTE_NAME_AT: usize = 4;
const ATTRIBUTE_TYPE_AT: usize = 15;
const ATTRIBUTE_DATA_AT: usize = 16;

// `Res_value` data types.
const TYPE_REFERENCE: u8 = 0x01;
const TYPE_STRING: u8 = 0x03;
const TYPE_INT_DEC: u8 = 0x10;
const TYPE_INT_HEX: u8 = 0x11;
const TYPE_INT_BOOLEAN: u8 = 0x12;

/// Start elements read from one file; a real manifest has a few hundred.
pub(crate) const MAX_ELEMENTS: usize = 20_000;
/// Attributes kept for one element (a real one has up to a dozen).
const MAX_ATTRIBUTES: usize = 64;
/// Resource ids kept from the map, one per attribute name.
const MAX_RESOURCE_IDS: usize = 100_000;
/// Characters kept of one string.
const MAX_STRING_CHARS: usize = 512;
/// Four bytes can encode one Unicode scalar; inspect no more than this prefix before cutting UTF-8 text.
const MAX_STRING_PREFIX_BYTES: usize = MAX_STRING_CHARS * 4;
/// All returned names and values combined. Two MiB allows thousands of normal declarations without repeated
/// pool references amplifying a one-MiB manifest into tens of MiB of strings on the UI thread.
const MAX_OUTPUT_STRING_BYTES: usize = 2 * 1024 * 1024;
/// Bound attribute structures even when every string is empty; normal manifests have hundreds of attributes.
const MAX_TOTAL_ATTRIBUTES: usize = 20_000;
/// A UTF-8 string's two lengths, and a UTF-16 string's one, use a second byte or unit above this.
const LENGTH_CONTINUES_U8: u8 = 0x80;
const LENGTH_CONTINUES_U16: u16 = 0x8000;

/// One attribute of a start element.
#[derive(Debug, PartialEq, Eq, Clone)]
pub(crate) struct Attribute {
    /// The attribute's name from the string pool; obfuscated manifests blank it, so use `resource_id` first.
    pub name: String,
    /// The framework's id for the attribute (`android:versionCode` is `0x0101021b`), when the file has a map.
    pub resource_id: Option<u32>,
    /// What the value reads as: the string, a decimal or hex number, `true` or `false`, or a reference such as
    /// `@0x7F0A0001` (a resource this reader can't look up).
    pub value: String,
}

#[derive(Debug, PartialEq, Eq, Clone)]
pub(crate) struct Element {
    pub name: String,
    pub attributes: Vec<Attribute>,
}

/// A little-endian reader over a slice that answers None instead of reading past the end.
#[derive(Clone, Copy)]
struct Bytes<'a>(&'a [u8]);

impl<'a> Bytes<'a> {
    fn u8(self, at: usize) -> Option<u8> {
        self.0.get(at).copied()
    }

    fn u16(self, at: usize) -> Option<u16> {
        Some(u16::from_le_bytes(self.0.get(at..at.checked_add(2)?)?.try_into().ok()?))
    }

    fn u32(self, at: usize) -> Option<u32> {
        Some(u32::from_le_bytes(self.0.get(at..at.checked_add(4)?)?.try_into().ok()?))
    }

    fn slice(self, at: usize, len: usize) -> Option<&'a [u8]> {
        self.0.get(at..at.checked_add(len)?)
    }

    fn usize(self, at: usize) -> Option<usize> {
        usize::try_from(self.u32(at)?).ok()
    }
}

/// The strings of one pool, decoded on demand.
struct Pool<'a> {
    chunk: Bytes<'a>,
    count: usize,
    offsets_at: usize,
    strings_start: usize,
    utf8: bool,
}

impl<'a> Pool<'a> {
    fn parse(chunk: &'a [u8]) -> Option<Pool<'a>> {
        let bytes = Bytes(chunk);
        let count = bytes.usize(POOL_STRING_COUNT_AT)?;
        let offsets_at = usize::from(bytes.u16(2)?);
        // The offset table must fit in the chunk: a hostile count can't make anything bigger than the chunk.
        offsets_at.checked_add(count.checked_mul(4)?).filter(|&end| end <= chunk.len())?;
        Some(Pool {
            chunk: bytes,
            count,
            offsets_at,
            strings_start: bytes.usize(POOL_STRINGS_START_AT)?,
            utf8: bytes.u32(POOL_FLAGS_AT)? & POOL_UTF8_FLAG != 0,
        })
    }

    /// String `index`, cut to `MAX_STRING_CHARS`; None when the index or what it points to is out of bounds.
    fn get(&self, index: usize) -> Option<String> {
        if index >= self.count {
            return None;
        }
        let at = self.strings_start.checked_add(self.chunk.usize(self.offsets_at + index * 4)?)?;
        if self.utf8 { self.utf8_at(at) } else { self.utf16_at(at) }
    }

    /// A UTF-8 string: its length in UTF-16 units, then in bytes (each one byte, or two when the first has the high
    /// bit set), then the bytes.
    fn utf8_at(&self, at: usize) -> Option<String> {
        let (_, after_chars) = self.length_u8(at)?;
        let (bytes, start) = self.length_u8(after_chars)?;
        // Check the entire claimed range without scanning it; only decode the displayable prefix. Even lossy
        // decoding cannot consume more than four input bytes per output character.
        let raw = self.chunk.slice(start, bytes)?;
        let prefix = &raw[..raw.len().min(MAX_STRING_PREFIX_BYTES)];
        Some(String::from_utf8_lossy(prefix).chars().take(MAX_STRING_CHARS).collect())
    }

    /// A length of one or two bytes, and where it ends.
    fn length_u8(&self, at: usize) -> Option<(usize, usize)> {
        let first = self.chunk.u8(at)?;
        if first & LENGTH_CONTINUES_U8 == 0 {
            return Some((usize::from(first), at + 1));
        }
        let second = self.chunk.u8(at + 1)?;
        Some(((usize::from(first & !LENGTH_CONTINUES_U8) << 8) | usize::from(second), at + 2))
    }

    /// A UTF-16 string: its length in units (one unit, or two when the first has the high bit set), then the units.
    fn utf16_at(&self, at: usize) -> Option<String> {
        let first = self.chunk.u16(at)?;
        let (units, start) = if first & LENGTH_CONTINUES_U16 == 0 {
            (usize::from(first), at + 2)
        } else {
            let second = self.chunk.u16(at + 2)?;
            ((usize::from(first & !LENGTH_CONTINUES_U16) << 16) | usize::from(second), at + 4)
        };
        let raw = self.chunk.slice(start, units.checked_mul(2)?)?;
        let units = raw.as_chunks::<2>().0.iter().map(|pair| u16::from_le_bytes(*pair));
        // Take characters after decoding so a supplementary-plane character is never split at the limit.
        Some(char::decode_utf16(units).take(MAX_STRING_CHARS).map(|value| value.unwrap_or(char::REPLACEMENT_CHARACTER)).collect())
    }
}

struct OutputBudget {
    string_bytes: usize,
    attributes: usize,
}

impl OutputBudget {
    fn new() -> Self {
        Self { string_bytes: MAX_OUTPUT_STRING_BYTES, attributes: MAX_TOTAL_ATTRIBUTES }
    }

    /// Charge each retained copy, including repeated references to the same string-pool entry.
    fn keep(&mut self, text: String) -> Option<String> {
        self.string_bytes = self.string_bytes.checked_sub(text.len())?;
        Some(text)
    }
}

/// The start elements of a binary XML file, in order. None when it isn't one, is damaged anywhere, or has no
/// element.
pub(crate) fn parse(bytes: &[u8]) -> Option<Vec<Element>> {
    let file = Bytes(bytes);
    if file.u16(0)? != RES_XML {
        return None;
    }
    let header = usize::from(file.u16(2)?);
    let end = file.usize(4)?;
    if header < CHUNK_HEADER_BYTES || end < header || end > bytes.len() {
        return None;
    }
    let mut pool: Option<Pool> = None;
    let mut resource_ids: HashMap<usize, u32> = HashMap::new();
    let mut elements = Vec::new();
    let mut output = OutputBudget::new();
    let mut at = header;
    while at < end {
        let kind = file.u16(at)?;
        let chunk_header = usize::from(file.u16(at + 2)?);
        let size = file.usize(at + 4)?;
        // A chunk smaller than its own header would never advance the walk.
        if size < CHUNK_HEADER_BYTES || chunk_header < CHUNK_HEADER_BYTES || chunk_header > size || at.checked_add(size)? > end {
            return None;
        }
        let chunk = &bytes[at..at + size];
        match kind {
            RES_STRING_POOL => pool = Some(Pool::parse(chunk)?),
            RES_XML_RESOURCE_MAP => {
                let ids = chunk.get(chunk_header..)?;
                for (index, id) in ids.as_chunks::<4>().0.iter().take(MAX_RESOURCE_IDS).enumerate() {
                    resource_ids.insert(index, u32::from_le_bytes(*id));
                }
            }
            RES_XML_START_ELEMENT => {
                if elements.len() == MAX_ELEMENTS {
                    return None;
                }
                let strings = pool.as_ref()?;
                let next = element(chunk, chunk_header, strings, &resource_ids, &mut output)?;
                elements.push(next);
            }
            _ => {}
        }
        at += size;
    }
    (!elements.is_empty()).then_some(elements)
}

fn element(
    chunk: &[u8],
    header: usize,
    pool: &Pool,
    resource_ids: &HashMap<usize, u32>,
    output: &mut OutputBudget,
) -> Option<Element> {
    let bytes = Bytes(chunk);
    let name_index = bytes.usize(ELEMENT_NAME_AT)?;
    let name = pool.get(name_index)?;
    let name = output.keep(name)?;
    // The attributes start this many bytes after the element's extension, which follows the node header.
    let first = header.checked_add(usize::from(bytes.u16(ELEMENT_ATTRIBUTE_START_AT)?))?;
    let stride = usize::from(bytes.u16(ELEMENT_ATTRIBUTE_SIZE_AT)?);
    let count = usize::from(bytes.u16(ELEMENT_ATTRIBUTE_COUNT_AT)?);
    if count > 0 && stride < ATTRIBUTE_BYTES {
        return None;
    }
    let kept = count.min(MAX_ATTRIBUTES);
    output.attributes = output.attributes.checked_sub(kept)?;
    let mut attributes = Vec::new();
    for index in 0..kept {
        let at = first.checked_add(index.checked_mul(stride)?)?;
        let attribute = Bytes(bytes.slice(at, ATTRIBUTE_BYTES)?);
        let name_index = attribute.usize(ATTRIBUTE_NAME_AT)?;
        let name = output.keep(pool.get(name_index).unwrap_or_default())?;
        let kind = attribute.u8(ATTRIBUTE_TYPE_AT)?;
        let data = attribute.u32(ATTRIBUTE_DATA_AT)?;
        let value = output.keep(value_text(pool, kind, data))?;
        attributes.push(Attribute { name, resource_id: resource_ids.get(&name_index).copied(), value });
    }
    Some(Element { name, attributes })
}

fn value_text(pool: &Pool, kind: u8, data: u32) -> String {
    match kind {
        TYPE_STRING => pool.get(data as usize).unwrap_or_default(),
        TYPE_REFERENCE => format!("@0x{data:08X}"),
        TYPE_INT_DEC => data.to_string(),
        TYPE_INT_HEX => format!("0x{data:X}"),
        TYPE_INT_BOOLEAN => (data != 0).to_string(),
        _ => format!("0x{data:X}"),
    }
}

/// Binary XML files made by hand for the tests of this module and of the APK viewer.
#[cfg(test)]
pub(crate) mod test_builder {
    use super::*;

    /// One attribute to write: name index, type, and data (a string index for `TYPE_STRING`).
    pub type Attr = (u32, u8, u32);

    pub const STRING: u8 = TYPE_STRING;
    pub const DECIMAL: u8 = TYPE_INT_DEC;
    pub const REFERENCE: u8 = TYPE_REFERENCE;
    pub const BOOLEAN: u8 = TYPE_INT_BOOLEAN;

    /// A chunk: the eight-byte header (type, header size, total size), then `body`, which holds everything after
    /// it, the rest of a longer header included.
    fn chunk(kind: u16, header: u16, body: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend(kind.to_le_bytes());
        out.extend(header.to_le_bytes());
        out.extend((CHUNK_HEADER_BYTES as u32 + body.len() as u32).to_le_bytes());
        out.extend(body);
        out
    }

    pub(super) fn pool(strings: &[&str], utf8: bool) -> Vec<u8> {
        let mut data = Vec::new();
        let mut offsets = Vec::new();
        for text in strings {
            offsets.push(data.len() as u32);
            if utf8 {
                for length in [text.encode_utf16().count(), text.len()] {
                    assert!(length <= 0x7FFF);
                    if length >= usize::from(LENGTH_CONTINUES_U8) {
                        data.push(LENGTH_CONTINUES_U8 | (length >> 8) as u8);
                    }
                    data.push(length as u8);
                }
                data.extend(text.as_bytes());
                data.push(0);
            } else {
                let units: Vec<u16> = text.encode_utf16().collect();
                data.extend((units.len() as u16).to_le_bytes());
                for unit in &units {
                    data.extend(unit.to_le_bytes());
                }
                data.extend([0, 0]);
            }
        }
        const HEADER: u32 = 28;
        let mut body = Vec::new();
        body.extend((strings.len() as u32).to_le_bytes());
        body.extend(0u32.to_le_bytes());
        body.extend((if utf8 { POOL_UTF8_FLAG } else { 0 }).to_le_bytes());
        body.extend((HEADER + 4 * strings.len() as u32).to_le_bytes());
        body.extend(0u32.to_le_bytes());
        for offset in offsets {
            body.extend(offset.to_le_bytes());
        }
        body.extend(data);
        chunk(RES_STRING_POOL, HEADER as u16, &body)
    }

    fn start_element(name: u32, attributes: &[Attr]) -> Vec<u8> {
        let mut body = Vec::new();
        body.extend(1u32.to_le_bytes()); // line number
        body.extend((-1i32).to_le_bytes()); // comment
        body.extend((-1i32).to_le_bytes()); // namespace
        body.extend(name.to_le_bytes());
        body.extend(0x14u16.to_le_bytes()); // attributes start right after this extension
        body.extend((ATTRIBUTE_BYTES as u16).to_le_bytes());
        body.extend((attributes.len() as u16).to_le_bytes());
        body.extend([0u8; 6]); // id, class, and style indexes
        for &(attribute, kind, data) in attributes {
            body.extend((-1i32).to_le_bytes());
            body.extend(attribute.to_le_bytes());
            body.extend((if kind == STRING { data as i32 } else { -1 }).to_le_bytes());
            body.extend(8u16.to_le_bytes());
            body.extend([0, kind]);
            body.extend(data.to_le_bytes());
        }
        chunk(RES_XML_START_ELEMENT, 16, &body)
    }

    /// A whole file: the pool, a resource map (one id per leading attribute name, 0 for none), and the elements as
    /// `(name index, attributes)`.
    pub fn build(strings: &[&str], resource_ids: &[u32], elements: &[(u32, Vec<Attr>)], utf8: bool) -> Vec<u8> {
        let mut body = pool(strings, utf8);
        if !resource_ids.is_empty() {
            let ids: Vec<u8> = resource_ids.iter().flat_map(|id| id.to_le_bytes()).collect();
            body.extend(chunk(RES_XML_RESOURCE_MAP, 8, &ids));
        }
        for (name, attributes) in elements {
            body.extend(start_element(*name, attributes));
        }
        chunk(RES_XML, 8, &body)
    }
}

#[cfg(test)]
mod tests {
    use super::test_builder::*;
    use super::*;

    #[test]
    fn elements_attributes_and_values_are_read_from_both_string_encodings() {
        for utf8 in [true, false] {
            let strings = ["manifest", "package", "com.example.app", "versionCode", "debuggable", "caf\u{e9}", "label"];
            let file = build(
                &strings,
                &[],
                &[
                    (0, vec![(1, STRING, 2), (3, DECIMAL, 42), (4, BOOLEAN, 1)]),
                    (0, vec![(6, REFERENCE, 0x7F0A_0001), (6, STRING, 5)]),
                ],
                utf8,
            );
            let elements = parse(&file).unwrap_or_else(|| panic!("utf8 {utf8}"));
            assert_eq!(elements.len(), 2);
            assert_eq!(elements[0].name, "manifest");
            let values: Vec<_> = elements[0].attributes.iter().map(|a| (a.name.as_str(), a.value.as_str())).collect();
            assert_eq!(values, [("package", "com.example.app"), ("versionCode", "42"), ("debuggable", "true")]);
            assert_eq!(elements[1].attributes[0].value, "@0x7F0A0001");
            assert_eq!(elements[1].attributes[1].value, "caf\u{e9}");
        }
    }

    #[test]
    fn the_resource_map_gives_attribute_names_their_framework_ids() {
        let file = build(
            &["manifest", "versionCode", "package"],
            &[0, 0x0101_021B],
            &[(0, vec![(1, DECIMAL, 7), (2, DECIMAL, 1)])],
            true,
        );
        let elements = parse(&file).unwrap();
        assert_eq!(elements[0].attributes[0].resource_id, Some(0x0101_021B));
        // `package` is past the end of the map: no id.
        assert_eq!(elements[0].attributes[1].resource_id, None);
    }

    #[test]
    fn a_missing_string_reads_as_empty_not_as_damage() {
        let file = build(&["manifest"], &[], &[(0, vec![(99, DECIMAL, 1), (0, STRING, 77)])], true);
        let elements = parse(&file).unwrap();
        assert_eq!(elements[0].attributes[0].name, "");
        assert_eq!(elements[0].attributes[1].value, "");
    }

    #[test]
    fn broken_files_are_refused_not_panicked_on() {
        let good = build(&["manifest", "package", "x"], &[0], &[(0, vec![(1, STRING, 2)])], true);
        assert!(parse(&good).is_some());
        // Every truncation, and every single byte replaced, must give a result and never a panic.
        for length in 0..good.len() {
            let _ = parse(&good[..length]);
        }
        for at in 0..good.len() {
            for value in [0x00, 0x01, 0x7F, 0x80, 0xFF] {
                let mut damaged = good.clone();
                damaged[at] = value;
                let _ = parse(&damaged);
            }
        }
        assert!(parse(&[]).is_none());
        assert!(parse(&good[..good.len() - 1]).is_none());
        let mut wrong_type = good.clone();
        wrong_type[0] = 0x04;
        assert!(parse(&wrong_type).is_none());
        // A file that claims to be longer than it is.
        let mut too_long = good.clone();
        too_long[4..8].copy_from_slice(&u32::MAX.to_le_bytes());
        assert!(parse(&too_long).is_none());
        assert!(parse(b"<manifest/>").is_none());
    }

    #[test]
    fn absurd_counts_and_sizes_are_refused_before_anything_is_allocated() {
        let good = build(&["manifest", "package", "x"], &[], &[(0, vec![(1, STRING, 2)])], false);
        // A string pool claiming 4 billion strings.
        let mut many_strings = good.clone();
        many_strings[16..20].copy_from_slice(&u32::MAX.to_le_bytes());
        assert!(parse(&many_strings).is_none());
        // A chunk of size zero (would never advance) and one far past the end.
        let pool_size_at = CHUNK_HEADER_BYTES + 4;
        let mut zero_chunk = good.clone();
        zero_chunk[pool_size_at..pool_size_at + 4].copy_from_slice(&0u32.to_le_bytes());
        assert!(parse(&zero_chunk).is_none());
        let mut huge_chunk = good.clone();
        huge_chunk[pool_size_at..pool_size_at + 4].copy_from_slice(&u32::MAX.to_le_bytes());
        assert!(parse(&huge_chunk).is_none());
        // An element claiming 65,535 attributes of 65,535 bytes each, in a chunk that holds one.
        let element_at = good.len() - (16 + 20 + 20);
        let mut many_attributes = good.clone();
        many_attributes[element_at + ELEMENT_ATTRIBUTE_SIZE_AT..element_at + ELEMENT_ATTRIBUTE_SIZE_AT + 2]
            .copy_from_slice(&u16::MAX.to_le_bytes());
        many_attributes[element_at + ELEMENT_ATTRIBUTE_COUNT_AT..element_at + ELEMENT_ATTRIBUTE_COUNT_AT + 2]
            .copy_from_slice(&u16::MAX.to_le_bytes());
        assert!(parse(&many_attributes).is_none());
        // An attribute stride too small to hold an attribute.
        let mut thin = good.clone();
        thin[element_at + ELEMENT_ATTRIBUTE_SIZE_AT..element_at + ELEMENT_ATTRIBUTE_SIZE_AT + 2]
            .copy_from_slice(&4u16.to_le_bytes());
        assert!(parse(&thin).is_none());
    }

    #[test]
    fn too_many_elements_are_refused() {
        let elements: Vec<(u32, Vec<Attr>)> = (0..MAX_ELEMENTS + 1).map(|_| (0, Vec::new())).collect();
        assert!(parse(&build(&["manifest"], &[], &elements, true)).is_none());
        assert!(parse(&build(&["manifest"], &[], &elements[..MAX_ELEMENTS], true)).is_some());
    }

    #[test]
    fn long_strings_are_cut_and_attributes_are_capped() {
        let long = "a".repeat(100);
        let strings = ["manifest", long.as_str()];
        let attributes: Vec<Attr> = (0..MAX_ATTRIBUTES as u32 + 10).map(|_| (1, STRING, 1)).collect();
        let file = build(&strings, &[], &[(0, attributes)], true);
        let elements = parse(&file).unwrap();
        assert_eq!(elements[0].attributes.len(), MAX_ATTRIBUTES);
        let huge = "b".repeat(MAX_STRING_CHARS * 3);
        let file = build(&["manifest", huge.as_str()], &[], &[(0, vec![(1, STRING, 1)])], false);
        assert_eq!(parse(&file).unwrap()[0].attributes[0].value.chars().count(), MAX_STRING_CHARS);
    }

    #[test]
    fn repeated_long_pool_references_cannot_amplify_a_small_manifest() {
        // Exact review shape: 770 elements each copy one 32,767-byte name and 128 attribute strings.
        let long = "A".repeat(32_767);
        let attributes = vec![(1, STRING, 1); MAX_ATTRIBUTES];
        let mut elements = vec![(0, Vec::new())];
        elements.extend((0..770).map(|_| (1, attributes.clone())));
        let file = build(&["manifest", &long], &[], &elements, true);
        assert!(file.len() < 1024 * 1024);
        assert!(parse(&file).is_none());
        let file = build(&["manifest", &long], &[], &elements[..2], true);
        let parsed = parse(&file).unwrap();
        assert_eq!(parsed[1].name.len(), MAX_STRING_CHARS);
        assert_eq!(parsed[1].attributes[0].value.len(), MAX_STRING_CHARS);
    }

    #[test]
    fn bounded_prefixes_preserve_unicode_and_validate_the_full_claimed_range() {
        for utf8 in [true, false] {
            let long = "\u{1F600}".repeat(MAX_STRING_CHARS + 100);
            let pool_bytes = test_builder::pool(&[&long], utf8);
            let pool = Pool::parse(&pool_bytes).unwrap();
            assert_eq!(pool.get(0).unwrap(), "\u{1F600}".repeat(MAX_STRING_CHARS));
            // Even a displayable prefix must not make an out-of-bounds claimed string readable.
            let truncated = Pool::parse(&pool_bytes[..pool_bytes.len() - 10]).unwrap();
            assert!(truncated.get(0).is_none());
        }
    }

    #[test]
    fn aggregate_output_bytes_are_charged_for_each_copy() {
        let mut budget = OutputBudget::new();
        assert!(budget.keep("a".repeat(MAX_OUTPUT_STRING_BYTES - 1)).is_some());
        assert!(budget.keep("a".into()).is_some());
        assert!(budget.keep(String::new()).is_some());
        assert!(budget.keep("a".into()).is_none());
    }

    #[test]
    fn empty_strings_cannot_bypass_the_total_attribute_limit() {
        let attributes = vec![(1, STRING, 1); MAX_ATTRIBUTES];
        let mut elements = vec![(0, attributes); MAX_TOTAL_ATTRIBUTES / MAX_ATTRIBUTES];
        elements.push((0, vec![(1, STRING, 1); MAX_TOTAL_ATTRIBUTES % MAX_ATTRIBUTES]));
        let at_limit = build(&["manifest", ""], &[], &elements, true);
        assert!(parse(&at_limit).is_some());
        elements.last_mut().unwrap().1.push((1, STRING, 1));
        assert!(parse(&build(&["manifest", ""], &[], &elements, true)).is_none());
    }
}
