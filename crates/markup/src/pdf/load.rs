//! Loading a PDF within named bounds. `MAX_BYTES` bounds the file, but not what parsing it builds: object streams
//! decode while the document loads, and a crafted one can decode far past its size, or list one big object at many
//! offsets so it's parsed again for each. So the load decodes at most `MAX_STREAM_DECODED` per stream (lopdf's own
//! limit, 256 MiB by default) and `MAX_DECODED_TOTAL` over all object streams, checks each object stream's index
//! before lopdf parses its members (`members_are_separate`), and stops keeping objects past `MAX_LOADED_WEIGHT`. A
//! file past any bound is refused as `reason::TOO_COMPLEX`.
//!
//! The bounds are counted through lopdf's object filter, a plain function, so the count lives in a thread-local: it
//! holds because the filter runs on the loading thread, which it does while lopdf's `rayon` feature stays off (the
//! crate's `AGENTS.md`). Isolating the parse in a helper process with a job object's memory and time limits is the
//! full answer, and waits.

use lopdf::{Document, LoadOptions, Object, ObjectId, Stream, xref::XrefRecovery};
use std::cell::Cell;

/// The most one stream decodes to while loading (object and cross-reference streams). Real object streams hold a
/// few hundred objects in well under 1 MiB.
const MAX_STREAM_DECODED: usize = 16 << 20;
/// The most all object streams together decode to: twice the largest file, so even one made only of object streams
/// compressed two to one loads.
const MAX_DECODED_TOTAL: usize = 128 << 20;
/// The most the loaded objects weigh, estimated by `weight`: a 64 MiB file of large streams weighs about its size,
/// and one of many small objects a few times that.
const MAX_LOADED_WEIGHT: usize = 384 << 20;
/// The most members one object stream lists. Writers put 100 to a few thousand in one.
const MAX_STREAM_MEMBERS: usize = 100_000;
/// About what one object costs in memory beyond its bytes: the `Object` value and its slot in a map.
const NODE_BYTES: usize = 64;

#[derive(Clone, Copy, Default)]
struct Budget {
    decoded: usize,
    weight: usize,
    over: bool,
}

thread_local! {
    static BUDGET: Cell<Budget> = Cell::new(Budget::default());
}

/// Loads `bytes` within the bounds, or says why it can't.
pub(super) fn bounded(bytes: &[u8]) -> Result<Document, LoadFailure> {
    let doc = once(bytes, false)?;
    // lopdf retries with the table rebuilt when the page tree didn't load, but not for a filtered load: do it here.
    if doc.xref_recovery != Some(XrefRecovery::Reconstructed)
        && !page_tree_loaded(&doc)
        && let Ok(rebuilt) = once(bytes, true)
        && page_tree_loaded(&rebuilt)
    {
        return Ok(rebuilt);
    }
    Ok(doc)
}

/// Why a load failed.
pub(super) enum LoadFailure {
    TooComplex,
    Lopdf(lopdf::Error),
}

fn once(bytes: &[u8], force_reconstruct: bool) -> Result<Document, LoadFailure> {
    BUDGET.set(Budget::default());
    let options = LoadOptions {
        filter: Some(count),
        max_decompressed_size: Some(MAX_STREAM_DECODED),
        force_reconstruct,
        ..LoadOptions::default()
    };
    let loaded = Document::load_mem_with_options(bytes, options);
    let budget = BUDGET.replace(Budget::default());
    if budget.over {
        crate::log(&format!(
            "markup: PDF past the load bounds ({} MiB decoded, {} MiB loaded)",
            budget.decoded >> 20,
            budget.weight >> 20
        ));
        return Err(LoadFailure::TooComplex);
    }
    loaded.map_err(|error| match error {
        lopdf::Error::Decompress(lopdf::DecompressError::MemoryLimitExceeded { .. }) => LoadFailure::TooComplex,
        error => LoadFailure::Lopdf(error),
    })
}

/// lopdf's object filter: counts each object against the budget and drops it once the budget is spent. lopdf calls
/// it for each object in the file before decoding an object stream, and for each member after; for an object in the
/// file it reads the object in place and ignores what's returned, for a member it keeps what's returned.
fn count(id: ObjectId, object: &mut Object) -> Option<(ObjectId, Object)> {
    let mut budget = BUDGET.get();
    if budget.over {
        return None;
    }
    if let Object::Stream(stream) = object
        && stream.dict.has_type(b"ObjStm")
    {
        match decoded_members(stream) {
            Some(decoded) => budget.decoded += decoded,
            None => budget.over = true,
        }
    }
    budget.weight += weight(object);
    budget.over |= budget.decoded > MAX_DECODED_TOTAL || budget.weight > MAX_LOADED_WEIGHT;
    BUDGET.set(budget);
    if budget.over {
        return None;
    }
    // A stream is never a member (ISO 32000-1, 7.5.7), so its returned copy is ignored: skip copying its bytes.
    let kept = if matches!(object, Object::Stream(_)) { Object::Null } else { object.clone() };
    Some((id, kept))
}

/// The decoded size of an object stream whose index is sound, or None: past `MAX_STREAM_DECODED`, more than
/// `MAX_STREAM_MEMBERS` members, or members that aren't separate (`members_are_separate`).
fn decoded_members(stream: &Stream) -> Option<usize> {
    let content = stream.get_plain_content_with_limit(MAX_STREAM_DECODED).ok()?;
    // An index lopdf can't read fails the whole stream there (`ObjectStream::new_with_limit`), so nothing of it is
    // parsed: count its bytes and let it go.
    let first = stream.dict.get(b"First").ok().and_then(|o| o.as_i64().ok()).and_then(|f| usize::try_from(f).ok());
    let Some(index) = first.and_then(|f| content.get(..f)).and_then(|i| std::str::from_utf8(i).ok()) else {
        return Some(content.len());
    };
    let first = first.unwrap_or_default();
    // The index as lopdf reads it: numbers in pairs, a comment running to the end of its line, a pair with anything
    // but two numbers skipped, and an offset past the end skipped.
    let numbers: Vec<Option<usize>> = index
        .split(['\r', '\n'])
        .flat_map(|line| line.split('%').next().unwrap_or_default().split_whitespace())
        .map(|n| n.parse::<u32>().ok().map(|n| n as usize))
        .collect();
    if numbers.len() / 2 > MAX_STREAM_MEMBERS {
        return None;
    }
    let offsets: Vec<usize> = numbers
        .as_chunks::<2>()
        .0
        .iter()
        .filter_map(|[id, offset]| id.and(*offset).map(|offset| first.saturating_add(offset)))
        .filter(|&offset| offset < content.len())
        .collect();
    members_are_separate(&content, &offsets).then_some(content.len())
}

/// Whether each member of an object stream lies whole in its own stretch, from its offset to the next one's: the
/// offsets rise, and each stretch closes every array, dictionary, and string it opens. Then lopdf parses each member
/// within its stretch, and all of them together within the stream's size, however the index is written. Without
/// this, many offsets into one large array would each parse a copy of it.
fn members_are_separate(content: &[u8], offsets: &[usize]) -> bool {
    if !offsets.windows(2).all(|w| w[0] < w[1]) {
        return false;
    }
    let ends = offsets.iter().skip(1).copied().chain([content.len()]);
    offsets.iter().zip(ends).all(|(&start, end)| balanced(&content[start..end]))
}

/// Whether `bytes` closes every array, dictionary, and string it opens, and closes none it didn't open (comments and
/// strings skipped, as PDF's syntax reads them: ISO 32000-1, 7.2 and 7.3.4).
fn balanced(bytes: &[u8]) -> bool {
    let mut depth = 0usize;
    let mut i = 0;
    while i < bytes.len() {
        match (bytes[i], bytes.get(i + 1)) {
            (b'%', _) => {
                while i < bytes.len() && bytes[i] != b'\r' && bytes[i] != b'\n' {
                    i += 1;
                }
            }
            (b'(', _) => {
                let mut open = 1;
                i += 1;
                while i < bytes.len() && open > 0 {
                    match bytes[i] {
                        b'\\' => i += 1,
                        b'(' => open += 1,
                        b')' => open -= 1,
                        _ => {}
                    }
                    i += 1;
                }
                if open > 0 {
                    return false;
                }
                continue;
            }
            (b'<', Some(b'<')) | (b'[', _) => {
                depth += 1;
                i += usize::from(bytes[i] == b'<');
            }
            (b'>', Some(b'>')) | (b']', _) => {
                let Some(less) = depth.checked_sub(1) else { return false };
                depth = less;
                i += usize::from(bytes[i] == b'>');
            }
            (b'<', _) => match bytes[i..].iter().position(|&b| b == b'>') {
                Some(close) => i += close,
                None => return false,
            },
            _ => {}
        }
        i += 1;
    }
    depth == 0
}

/// An estimate of what `object` holds in memory: its bytes and `NODE_BYTES` for each value in it.
fn weight(object: &Object) -> usize {
    NODE_BYTES
        + match object {
            Object::String(bytes, _) | Object::Name(bytes) => bytes.len(),
            Object::Array(array) => array.iter().map(weight).sum(),
            Object::Dictionary(dict) => dict.iter().map(|(key, value)| key.len() + weight(value)).sum(),
            Object::Stream(stream) => {
                stream.content.len() + stream.dict.iter().map(|(key, value)| key.len() + weight(value)).sum::<usize>()
            }
            _ => 0,
        }
}

/// Whether the catalog leads to a page tree root with `/Kids`, as lopdf checks before its own retry.
fn page_tree_loaded(doc: &Document) -> bool {
    let root = doc.catalog().ok().and_then(|c| c.get(b"Pages").ok()).and_then(|p| p.as_reference().ok());
    root.and_then(|id| doc.get_dictionary(id).ok())
        .is_some_and(|pages| pages.get_deref(b"Kids", doc).is_ok_and(|k| k.as_array().is_ok()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_stretch_is_balanced_when_it_closes_what_it_opens() {
        assert!(balanced(b"<< /A [1 2] /B (x\\)y (z)) /C <00ff> >> % [ in a comment\n"));
        assert!(!balanced(b"[1 2"));
        assert!(!balanced(b"] ["));
        assert!(!balanced(b"(never closed"));
        assert!(!balanced(b"<00ff"));
    }

    #[test]
    fn members_are_separate_only_with_rising_offsets_each_holding_its_own_object() {
        let content = b"[1 2 3] [4 5]";
        assert!(members_are_separate(content, &[0, 8]));
        assert!(!members_are_separate(content, &[0, 1]), "the second member starts inside the first");
        assert!(!members_are_separate(content, &[8, 0]));
        assert!(!members_are_separate(content, &[0, 0]), "one object listed twice");
    }
}
