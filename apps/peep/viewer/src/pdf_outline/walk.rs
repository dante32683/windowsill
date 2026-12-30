//! The outline walk, run in the child process (`super::child_main`): it keeps at most `MAX_ENTRIES` entries
//! `MAX_DEPTH` levels deep, stops at the first item it sees twice, and resolves each item's destination to a page.
//! The child's job object bounds memory and time (`reader.rs`), so the bounds here are the ones that shape the answer
//! or save time.
//!
//! The walk reads objects through `Objects`: the lazy reader (`lazy.rs`), which fetches only the outline, its
//! destinations, and the page tree, or, for a file the lazy reader can't follow as written (encrypted, damaged), a
//! `lopdf` document loaded whole with page content dropped.

use super::{Entry, MAX_DEPTH, MAX_ENTRIES, MAX_TITLE_CHARS, Stamp, lazy};
use lopdf::{Dictionary, Document, LoadOptions, Object, ObjectId};
use std::{
    collections::{HashMap, HashSet},
    ops::Deref,
    rc::Rc,
};

/// The largest PDF whose outline is read: `lopdf` keeps byte offsets as `u32`, so it can't address past 4 GiB. The
/// whole-file load reads the file into memory, which the job's limit counts (`reader.rs`, `MEMORY_PER_FILE_BYTE`), so
/// the limit's cap stops the child well before this.
const MAX_FILE_BYTES: u64 = u32::MAX as u64;
/// The most one object or cross-reference stream decodes to while loading. Real object streams hold a few hundred
/// objects in well under 1 MiB (the card's markup load uses the same bound, `markup/src/pdf/load.rs`).
const MAX_STREAM_DECODED: usize = 16 << 20;
/// The most raw bytes of a title decoded: `MAX_TITLE_CHARS` characters of at most 4 bytes each (UTF-8; UTF-16 takes
/// 2 or 4) and a byte order mark (2 or 3 bytes), kept even for UTF-16, so a huge title shared by many items is cut
/// before it is decoded. A longer title ends in the ellipsis anyway.
const MAX_TITLE_BYTES: usize = MAX_TITLE_CHARS * 4 + 4;
/// The longest destination name followed. Writers name destinations briefly (LaTeX's hyperref writes `section.2.1`,
/// Word writes `_Toc` and digits); a longer name is treated as no destination rather than copied into every item.
const MAX_DEST_NAME_BYTES: usize = 1024;
/// The most steps of the named-destination tree's search, counting each node and each name it holds, and how deep it
/// goes. Real trees hold a few thousand names in a few levels.
const MAX_NAME_TREE_STEPS: usize = 1_000_000;
const MAX_NAME_TREE_DEPTH: usize = 32;
/// The most kids the page-tree walk visits, and how deep it goes: `lopdf`'s own page iterator stops at 256 levels.
/// A long book has a few thousand pages in a few levels.
const MAX_PAGE_TREE_STEPS: usize = 1 << 22;
const MAX_PAGE_TREE_DEPTH: usize = 256;
/// The most references followed from one value to the object it names (a reference to a reference), as `lopdf`'s
/// `Document::dereference` bounds them.
pub(super) const DEREF_LIMIT: usize = 128;

/// Why there is no outline to show, for the log.
#[derive(Debug)]
pub(super) struct Skip(pub String);

/// Where the walk gets its objects.
pub(crate) trait Objects {
    /// Object `id`, or None when the file has none by that id.
    fn object(&self, id: ObjectId) -> Option<Got<'_>>;
    /// The catalog's id, from the trailer's `Root`.
    fn root(&self) -> Option<ObjectId>;
}

/// An object the walk holds: borrowed from a whole `lopdf` document, or read on demand by the lazy reader.
pub(crate) enum Got<'a> {
    Kept(&'a Object),
    Read(Rc<Object>),
}

impl Deref for Got<'_> {
    type Target = Object;
    fn deref(&self) -> &Object {
        match self {
            Got::Kept(object) => object,
            Got::Read(object) => object,
        }
    }
}

impl Objects for Document {
    fn object(&self, id: ObjectId) -> Option<Got<'_>> {
        self.objects.get(&id).map(Got::Kept)
    }

    fn root(&self) -> Option<ObjectId> {
        self.trailer.get(b"Root").and_then(Object::as_reference).ok()
    }
}

/// `object` with references followed to what they name, or None for a reference to nothing.
fn resolve<'a>(src: &'a dyn Objects, object: &'a Object) -> Option<Got<'a>> {
    match object {
        Object::Reference(id) => fetch(src, *id),
        other => Some(Got::Kept(other)),
    }
}

/// Object `id` with references followed (at most `DEREF_LIMIT` of them).
fn fetch(src: &dyn Objects, id: ObjectId) -> Option<Got<'_>> {
    let mut got = src.object(id)?;
    for _ in 0..DEREF_LIMIT {
        let next = match &*got {
            Object::Reference(next) => *next,
            _ => return Some(got),
        };
        got = src.object(next)?;
    }
    None
}

/// Reads the outline of the open PDF `file` (in the child, the parent's handle, opened shared: std's default, so others
/// may read, write, rename, and delete it), which Windows says has `page_count` pages, with the stamp of the file it
/// read and how it read it, for the log. The lazy reader reads it in pieces through the handle, never mapped; a file
/// it can't follow is read into memory and the handle closed before `lopdf` parses it. Either way a program saving the
/// file is blocked by nothing but a read. (A mapped view held through the parse would make a save that shortens the
/// file fail: `SetEndOfFile` refuses while a view is mapped.)
pub(super) fn read_file(mut file: std::fs::File, page_count: usize) -> Result<(Stamp, Vec<Entry>, String), Skip> {
    use std::io::Read;
    let unreadable = |error: std::io::Error| Skip(format!("couldn't read the file ({error})"));
    let stamp = Stamp::of_file(&file).map_err(unreadable)?;
    let why_whole = match lazy::Lazy::open(&file, stamp.len, lazy::WALK) {
        Ok(reader) if reader.encrypted() => "encrypted".to_owned(),
        Ok(reader) => {
            let entries = read(&reader, page_count);
            match reader.trouble() {
                None if Stamp::of_file(&file).ok() == Some(stamp) => {
                    return Ok((stamp, entries, format!("objects read on demand, {}", reader.cost())));
                }
                None => return Err(Skip("skipped, the file changed while it was read".into())),
                Some(why) => why,
            }
        }
        Err(why) => why,
    };
    if stamp.len > MAX_FILE_BYTES {
        return Err(Skip(format!("skipped, file over {} GiB", (MAX_FILE_BYTES + 1) >> 30)));
    }
    // `seek_read` moved the file's position (Windows moves it with every positioned read), so start from the top.
    std::io::Seek::rewind(&mut file).map_err(unreadable)?;
    // `MAX_FILE_BYTES` fits in `usize` on 64-bit Windows, Peep's only target.
    let mut bytes = Vec::with_capacity(stamp.len as usize);
    // One byte past the stamp's length shows a file that grew while it was read.
    (&mut file).take(stamp.len + 1).read_to_end(&mut bytes).map_err(unreadable)?;
    drop(file);
    if bytes.len() as u64 != stamp.len {
        return Err(Skip("skipped, the file changed while it was read".into()));
    }
    let options = LoadOptions { filter: Some(keep), max_decompressed_size: Some(MAX_STREAM_DECODED), ..LoadOptions::default() };
    let doc =
        Document::load_mem_with_options(&bytes, options).map_err(|error| Skip(format!("couldn't read the PDF ({error})")))?;
    drop(bytes);
    Ok((stamp, read(&doc, page_count), format!("whole file loaded, {why_whole}")))
}

/// `lopdf`'s object filter: drops every stream but object streams. An outline, its destinations, and the page tree are
/// never streams, and page content is most of a PDF, so this saves most of the parse's time and memory. (An encrypted
/// file loads without the filter; the child's limits cover it.)
fn keep(id: ObjectId, object: &mut Object) -> Option<(ObjectId, Object)> {
    match object {
        Object::Stream(stream) if stream.dict.has_type(b"ObjStm") => {
            // A stream is never a member of an object stream (ISO 32000-1, 7.5.7), so this is a top-level object,
            // whose returned copy `lopdf` ignores.
            Some((id, Object::Null))
        }
        Object::Stream(_) => None,
        // The filter can't tell a top-level object, which `lopdf` keeps from its own copy, from a member of an
        // object stream, which it keeps from the returned one, so it returns a copy. Only dictionaries, arrays, and
        // small values get here.
        _ => Some((id, object.clone())),
    }
}

/// Where an outline item goes, before named destinations and page objects are looked up.
#[derive(Debug, PartialEq)]
enum Target {
    Page(ObjectId),
    /// A page number in the destination instead of a page object, as some writers put (0-based).
    Index(i64),
    /// A named destination named by a name object, which the catalog's `Dests` dictionary holds (PDF 1.1).
    Name(Vec<u8>),
    /// A named destination named by a string, which the `Names` tree's `Dests` holds (PDF 1.2 and later).
    String(Vec<u8>),
    Nowhere,
}

/// An outline item as the walk found it.
struct Item {
    title: String,
    depth: u8,
    target: Target,
}

/// The outline's first item, as the walk starts from it: the catalog's `Outlines` dictionary's `First`, when that is
/// a dictionary. The presence check asks only this (`lazy::presence`).
pub(super) fn first_item(src: &dyn Objects) -> Option<ObjectId> {
    let catalog = fetch(src, src.root()?)?;
    let outlines = resolve(src, catalog.as_dict().ok()?.get(b"Outlines").ok()?)?;
    let first = outlines.as_dict().ok()?.get(b"First").ok()?.as_reference().ok()?;
    fetch(src, first)?.as_dict().ok()?;
    Some(first)
}

/// The outline of `src`, a document Windows says has `page_count` pages: every item that resolves to one of those
/// pages, in document order. An item that doesn't resolve is left out and its children move up a level.
pub(crate) fn read(src: &dyn Objects, page_count: usize) -> Vec<Entry> {
    let Some(first) = first_item(src) else { return Vec::new() };
    let mut walk = Walk { src, seen: HashSet::new(), items: Vec::new() };
    walk.siblings(first, 0);
    if walk.items.is_empty() {
        return Vec::new();
    }
    // `first_item` found the catalog, so it is there.
    let Some(catalog) = src.root().and_then(|root| fetch(src, root)) else { return Vec::new() };
    let Ok(catalog) = catalog.as_dict() else { return Vec::new() };
    let pages = page_numbers(src, catalog, page_count);
    let wanted: HashSet<&[u8]> = walk
        .items
        .iter()
        .filter_map(|item| match &item.target {
            Target::Name(name) | Target::String(name) => Some(name.as_slice()),
            _ => None,
        })
        .collect();
    let named = named_destinations(src, catalog, &wanted);
    let direct = |target: Option<&Target>| match target {
        Some(Target::Page(id)) => pages.get(id).copied(),
        Some(Target::Index(n)) => u32::try_from(*n).ok().filter(|n| (*n as usize) < page_count),
        _ => None,
    };
    // A name is looked up where the standard keeps names, and a string where it keeps strings (ISO 32000-1,
    // 12.3.2.3); each falls back to the other place for writers that mix them up, but never ahead of its own.
    let page_of = |target: &Target| match target {
        Target::Name(name) => direct(named.by_name.get(name)).or_else(|| direct(named.by_string.get(name))),
        Target::String(name) => direct(named.by_string.get(name)).or_else(|| direct(named.by_name.get(name))),
        other => direct(Some(other)),
    };
    let items = std::mem::take(&mut walk.items);
    flatten(items, page_of)
}

/// The first `page_count` pages' ids and their numbers (0-based), in the page tree's order, as `lopdf`'s
/// `Document::page_iter` walks it: a kid whose type is `Page` is a page, one whose type is `Pages` is walked in turn,
/// and a kid that isn't a typed dictionary (missing, unreadable, or untyped) holds a page's place, as Windows draws
/// it blank. No recursion: the open nodes are a stack of at most `MAX_PAGE_TREE_DEPTH`.
fn page_numbers(src: &dyn Objects, catalog: &Dictionary, page_count: usize) -> HashMap<ObjectId, u32> {
    let mut pages = HashMap::new();
    let kids_of = |id: ObjectId| -> Option<Got<'_>> {
        let node = fetch(src, id)?;
        let kids = node.as_dict().ok()?.get(b"Kids").ok()?.clone();
        resolve_owned(src, kids).filter(|kids| kids.as_array().is_ok())
    };
    let Some(root) = catalog.get(b"Pages").ok().and_then(|pages| pages.as_reference().ok()) else { return pages };
    // Each open node: its kids and the next one to visit.
    let mut open: Vec<(Got<'_>, usize)> = kids_of(root).into_iter().map(|kids| (kids, 0)).collect();
    let (mut steps, mut found) = (0, 0u32);
    while let Some((kids, next)) = open.last_mut() {
        let Some(kid) = kids.as_array().ok().and_then(|kids| kids.get(*next)) else {
            open.pop();
            continue;
        };
        *next += 1;
        steps += 1;
        if steps > MAX_PAGE_TREE_STEPS || found as usize >= page_count {
            break;
        }
        let Ok(kid) = kid.as_reference() else { continue };
        let kind = fetch(src, kid).and_then(|node| node.as_dict().ok().and_then(|node| node.get_type().ok()).map(<[u8]>::to_vec));
        match kind.as_deref() {
            Some(b"Pages") => {
                if open.len() < MAX_PAGE_TREE_DEPTH
                    && let Some(kids) = kids_of(kid)
                {
                    open.push((kids, 0));
                }
            }
            // A page listed twice keeps its later number, as collecting `page_iter` into a map does.
            Some(b"Page") | None => {
                pages.insert(kid, found);
                found += 1;
            }
            Some(_) => {}
        }
    }
    pages
}

/// `object`, owned, with references followed.
fn resolve_owned(src: &dyn Objects, object: Object) -> Option<Got<'_>> {
    match object {
        Object::Reference(id) => fetch(src, id),
        other => Some(Got::Read(Rc::new(other))),
    }
}

/// The kept entries in order. An item with no page is dropped, and the items under it take its level, so the tree
/// still reads as a tree.
fn flatten(items: Vec<Item>, page_of: impl Fn(&Target) -> Option<u32>) -> Vec<Entry> {
    let mut entries = Vec::with_capacity(items.len());
    // The levels of the dropped items the current item sits under.
    let mut dropped: Vec<u8> = Vec::new();
    for item in items {
        while dropped.last().is_some_and(|depth| *depth >= item.depth) {
            dropped.pop();
        }
        match page_of(&item.target) {
            None => dropped.push(item.depth),
            Some(page) => {
                let title = if item.title.is_empty() { format!("Page {}", u64::from(page) + 1) } else { item.title };
                entries.push(Entry { title, depth: item.depth - dropped.len() as u8, page });
            }
        }
    }
    entries
}

struct Walk<'a> {
    src: &'a dyn Objects,
    seen: HashSet<ObjectId>,
    items: Vec<Item>,
}

impl Walk<'_> {
    /// Walks `first` and its `Next` siblings at level `depth`, each followed by its children (at most `MAX_DEPTH`
    /// levels of calls).
    fn siblings(&mut self, first: ObjectId, depth: usize) {
        let mut next = Some(first);
        while let Some(id) = next {
            // Each item is visited once, and each visit either keeps an item or ends the chain, so the walk ends
            // after `MAX_ENTRIES` visits at most.
            if !self.seen.insert(id) || self.items.len() >= MAX_ENTRIES {
                return;
            }
            let src = self.src;
            let Some(item) = fetch(src, id) else { return };
            let Ok(item) = item.as_dict() else { return };
            let title = item.get(b"Title").ok().map(|title| text(src, title)).unwrap_or_default();
            self.items.push(Item { title, depth: depth as u8, target: target_of_item(src, item) });
            if depth + 1 < MAX_DEPTH
                && let Ok(child) = item.get(b"First").and_then(Object::as_reference)
            {
                self.siblings(child, depth + 1);
            }
            next = item.get(b"Next").and_then(Object::as_reference).ok();
        }
    }
}

/// An outline item's destination: its `Dest`, or the `D` of a `GoTo` action (ISO 32000-1, 12.3.3 and 12.6.4.2).
fn target_of_item(src: &dyn Objects, item: &Dictionary) -> Target {
    if let Ok(dest) = item.get(b"Dest") {
        return target_of(src, dest);
    }
    let Some(action) = item.get(b"A").ok().and_then(|action| resolve(src, action)) else { return Target::Nowhere };
    let Ok(action) = action.as_dict() else { return Target::Nowhere };
    let go_to = action.get(b"S").and_then(Object::as_name).is_ok_and(|kind| kind == b"GoTo");
    match action.get(b"D") {
        Ok(dest) if go_to => target_of(src, dest),
        _ => Target::Nowhere,
    }
}

/// A destination: an explicit one (an array that starts with the page), or the name of one.
fn target_of(src: &dyn Objects, dest: &Object) -> Target {
    let Some(dest) = resolve(src, dest) else { return Target::Nowhere };
    match &*dest {
        Object::Name(name) | Object::String(name, _) if name.len() > MAX_DEST_NAME_BYTES => Target::Nowhere,
        Object::Name(name) => Target::Name(name.clone()),
        Object::String(name, _) => Target::String(name.clone()),
        other => explicit(src, other),
    }
}

/// An explicit destination, or a named destination's value: the array, or a dictionary whose `D` is the array
/// (ISO 32000-1, 12.3.2.3). A name here is not followed again, so names can't loop.
fn explicit(src: &dyn Objects, value: &Object) -> Target {
    let Some(value) = resolve(src, value) else { return Target::Nowhere };
    let held;
    let array = match &*value {
        Object::Array(array) => Some(array),
        Object::Dictionary(dict) => {
            held = dict.get(b"D").ok().and_then(|d| resolve(src, d));
            held.as_deref().and_then(|d| d.as_array().ok())
        }
        _ => None,
    };
    match array.and_then(|array| array.first()) {
        Some(Object::Reference(page)) => Target::Page(*page),
        Some(Object::Integer(index)) => Target::Index(*index),
        _ => Target::Nowhere,
    }
}

/// The named destinations an outline goes to, kept apart by where they were found.
#[derive(Default)]
struct Named {
    /// From the catalog's `Dests` dictionary (PDF 1.1), keyed by names.
    by_name: HashMap<Vec<u8>, Target>,
    /// From the `Names` tree's `Dests` (PDF 1.2 and later), keyed by strings.
    by_string: HashMap<Vec<u8>, Target>,
}

/// The values of the named destinations in `wanted`, from both places a PDF keeps them. The tree is searched from
/// an explicit stack, at most `MAX_NAME_TREE_DEPTH` deep and `MAX_NAME_TREE_STEPS` long.
fn named_destinations(src: &dyn Objects, catalog: &Dictionary, wanted: &HashSet<&[u8]>) -> Named {
    let mut found = Named::default();
    if wanted.is_empty() {
        return found;
    }
    if let Some(dests) = catalog.get(b"Dests").ok().and_then(|dests| resolve(src, dests))
        && let Ok(dests) = dests.as_dict()
    {
        for (name, value) in dests.iter().filter(|(name, _)| wanted.contains(name.as_slice())) {
            found.by_name.insert(name.clone(), explicit(src, value));
        }
    }
    let names = catalog.get(b"Names").ok().and_then(|names| resolve(src, names));
    let tree = names.as_deref().and_then(|names| names.as_dict().ok()).and_then(|names| names.get(b"Dests").ok());
    let mut stack: Vec<(Object, usize)> = tree.into_iter().map(|root| (root.clone(), 0)).collect();
    let (mut seen, mut steps) = (HashSet::new(), 0);
    while let Some((node, depth)) = stack.pop() {
        steps += 1;
        if steps > MAX_NAME_TREE_STEPS || found.by_string.len() >= wanted.len() {
            break;
        }
        if let Object::Reference(id) = node
            && !seen.insert(id)
        {
            continue;
        }
        let Some(node) = resolve(src, &node) else { continue };
        let Ok(node) = node.as_dict() else { continue };
        if let Some(names) = node.get(b"Names").ok().and_then(|names| resolve(src, names))
            && let Ok(names) = names.as_array()
        {
            for [key, value] in names.as_chunks::<2>().0.iter().take(MAX_NAME_TREE_STEPS - steps) {
                steps += 1;
                let key = resolve(src, key);
                if let Some(key) = key.as_deref().and_then(|key| key.as_str().ok()).filter(|key| wanted.contains(key)) {
                    found.by_string.entry(key.to_vec()).or_insert_with(|| explicit(src, value));
                }
            }
        }
        if depth < MAX_NAME_TREE_DEPTH
            && let Some(kids) = node.get(b"Kids").ok().and_then(|kids| resolve(src, kids))
            && let Ok(kids) = kids.as_array()
        {
            // Only as many kids as there are steps left, so a shared, huge `Kids` array can't fill the stack.
            let room = MAX_NAME_TREE_STEPS.saturating_sub(steps + stack.len());
            stack.extend(kids.iter().take(room).map(|kid| (kid.clone(), depth + 1)));
        }
    }
    found
}

/// A title as one clean line: its first `MAX_TITLE_BYTES` decoded as a PDF text string (ISO 32000-1, 7.9.2.2: UTF-16BE
/// or UTF-8 after a byte order mark, PDFDocEncoding otherwise), control characters and runs of spaces turned into one
/// space, and cut at `MAX_TITLE_CHARS`.
fn text(src: &dyn Objects, title: &Object) -> String {
    let Some(title) = resolve(src, title) else { return String::new() };
    let Ok(bytes) = title.as_str() else { return String::new() };
    clean(&decode_title(&bytes[..bytes.len().min(MAX_TITLE_BYTES)]))
}

/// Decodes a text string, replacing what doesn't decode (a cut can split a character) instead of failing.
fn decode_title(bytes: &[u8]) -> String {
    if let Some(utf16) = bytes.strip_prefix(b"\xFE\xFF") {
        let units = utf16.as_chunks::<2>().0.iter().map(|unit| u16::from_be_bytes(*unit));
        return char::decode_utf16(units).map(|ch| ch.unwrap_or(char::REPLACEMENT_CHARACTER)).collect();
    }
    if let Some(utf8) = bytes.strip_prefix(b"\xEF\xBB\xBF") {
        return String::from_utf8_lossy(utf8).into_owned();
    }
    lopdf::decode_text_string(&Object::String(bytes.to_vec(), lopdf::StringFormat::Literal))
        .unwrap_or_else(|_| String::from_utf8_lossy(bytes).into_owned())
}

fn clean(title: &str) -> String {
    let words: Vec<&str> = title.split(|c: char| c.is_whitespace() || c.is_control()).filter(|w| !w.is_empty()).collect();
    let line = words.join(" ");
    if line.chars().count() <= MAX_TITLE_CHARS {
        return line;
    }
    let mut cut: String = line.chars().take(MAX_TITLE_CHARS - 1).collect();
    cut.push('…');
    cut
}

#[cfg(test)]
mod tests;
