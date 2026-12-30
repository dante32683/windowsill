//! Outline parsing and destination resolution on small PDFs built here with `lopdf`.
use super::*;
use lopdf::{Stream, StringFormat, dictionary};
use std::path::Path;

/// A document with `count` pages and a catalog, and the pages' ids.
fn document(count: usize) -> (Document, Vec<ObjectId>) {
    let mut doc = Document::with_version("1.7");
    let pages_id = doc.new_object_id();
    let content = doc.add_object(Stream::new(dictionary! {}, b"BT /F1 12 Tf (page) Tj ET".to_vec()));
    let pages: Vec<ObjectId> = (0..count)
        .map(|_| {
            doc.add_object(dictionary! {
                "Type" => "Page",
                "Parent" => pages_id,
                "MediaBox" => vec![0.into(), 0.into(), 612.into(), 792.into()],
                "Contents" => content,
            })
        })
        .collect();
    let kids: Vec<Object> = pages.iter().map(|id| Object::Reference(*id)).collect();
    doc.objects.insert(pages_id, Object::Dictionary(dictionary! { "Type" => "Pages", "Kids" => kids, "Count" => count as i64 }));
    let catalog = doc.add_object(dictionary! { "Type" => "Catalog", "Pages" => pages_id });
    doc.trailer.set("Root", catalog);
    (doc, pages)
}

fn catalog_mut(doc: &mut Document) -> &mut Dictionary {
    doc.catalog_mut().unwrap()
}

/// An explicit destination: the top of `page`.
fn to_page(page: ObjectId) -> Object {
    Object::Array(vec![page.into(), "Fit".into()])
}

fn literal(text: &str) -> Object {
    Object::String(text.as_bytes().to_vec(), StringFormat::Literal)
}

/// Builds an outline from `(depth, title, destination key, destination)` rows in document order: each row is an
/// item, linked as a child of the nearest earlier row one level up. Returns the outline root's id.
fn outline(doc: &mut Document, rows: &[(usize, &str, &str, Object)]) -> ObjectId {
    let root = doc.new_object_id();
    let ids: Vec<ObjectId> = rows.iter().map(|_| doc.new_object_id()).collect();
    let mut items: Vec<Dictionary> = rows
        .iter()
        .map(|(_, title, key, dest)| {
            let mut item = dictionary! { "Title" => literal(title) };
            item.set(key.as_bytes().to_vec(), dest.clone());
            item
        })
        .collect();
    let mut root_dict = dictionary! { "Type" => "Outlines" };
    for (i, (depth, ..)) in rows.iter().enumerate() {
        let parent = (0..i).rev().find(|j| rows[*j].0 + 1 == *depth);
        let sibling = (0..i).rev().take_while(|j| rows[*j].0 >= *depth).find(|j| rows[*j].0 == *depth);
        match sibling {
            Some(previous) => items[previous].set("Next", ids[i]),
            None => match parent {
                Some(parent) => items[parent].set("First", ids[i]),
                None => root_dict.set("First", ids[i]),
            },
        }
        items[i].set("Parent", parent.map_or(root, |p| ids[p]));
    }
    for (id, item) in ids.iter().zip(items) {
        doc.objects.insert(*id, Object::Dictionary(item));
    }
    doc.objects.insert(root, Object::Dictionary(root_dict));
    catalog_mut(doc).set("Outlines", root);
    root
}

/// The outline of `doc` as each reader finds it: from the document itself, as the whole-file load gives it, and
/// through the lazy reader from the document saved with a classic table, and saved with object streams and a
/// cross-reference stream. All three must agree, and the presence check must never say the opposite (it may say it
/// can't tell, as it does for a title too long for its window in Peep's process).
fn every_way(doc: &Document, page_count: usize) -> Vec<Entry> {
    let whole = read(doc, page_count);
    let present = if first_item(doc).is_some() { lazy::Presence::Present } else { lazy::Presence::Absent };
    for modern in [false, true] {
        let mut bytes = Vec::new();
        let mut copy = doc.clone();
        if modern { copy.save_modern(&mut bytes) } else { copy.save_to(&mut bytes) }.unwrap();
        let reader = lazy::Lazy::open(&bytes, bytes.len() as u64, lazy::WALK).unwrap();
        let lazily = read(&reader, page_count);
        assert_eq!(reader.trouble(), None, "modern: {modern}");
        assert_eq!(lazily, whole, "modern: {modern}");
        match lazy::presence(&bytes, bytes.len() as u64) {
            lazy::Presence::Unsure(why) => assert!(why.contains("window"), "modern: {modern}: {why}"),
            found => assert_eq!(found, present, "modern: {modern}"),
        }
    }
    whole
}

fn entry(title: &str, depth: u8, page: u32) -> Entry {
    Entry { title: title.into(), depth, page }
}

#[test]
fn nested_entries_keep_their_levels_and_pages() {
    let (mut doc, pages) = document(4);
    outline(
        &mut doc,
        &[
            (0, "Chapter 1", "Dest", to_page(pages[0])),
            (1, "Section 1.1", "Dest", to_page(pages[1])),
            (2, "Part 1.1.a", "Dest", to_page(pages[1])),
            (1, "Section 1.2", "Dest", to_page(pages[2])),
            (0, "Chapter 2", "Dest", to_page(pages[3])),
        ],
    );
    assert_eq!(
        every_way(&doc, 4),
        vec![
            entry("Chapter 1", 0, 0),
            entry("Section 1.1", 1, 1),
            entry("Part 1.1.a", 2, 1),
            entry("Section 1.2", 1, 2),
            entry("Chapter 2", 0, 3),
        ]
    );
}

#[test]
fn named_destinations_and_go_to_actions_resolve() {
    let (mut doc, pages) = document(5);
    // PDF 1.2 and later: a name tree of strings, here with a kid node and a value that is a dictionary holding `D`.
    let leaf = doc.add_object(dictionary! {
        "Names" => vec![literal("intro"), to_page(pages[1]), literal("results"), Object::Dictionary(dictionary! { "D" => to_page(pages[3]) })],
        "Limits" => vec![literal("intro"), literal("results")],
    });
    let tree = doc.add_object(dictionary! { "Kids" => vec![leaf.into()] });
    let names = doc.add_object(dictionary! { "Dests" => tree });
    catalog_mut(&mut doc).set("Names", names);
    // PDF 1.1: the catalog's Dests dictionary, keyed by names.
    catalog_mut(&mut doc).set("Dests", dictionary! { "appendix" => to_page(pages[4]) });
    let go_to = |dest: Object| Object::Dictionary(dictionary! { "S" => "GoTo", "D" => dest });
    outline(
        &mut doc,
        &[
            (0, "Intro", "Dest", literal("intro")),
            (0, "Methods", "A", go_to(to_page(pages[2]))),
            (0, "Results", "A", go_to(literal("results"))),
            (0, "Appendix", "Dest", Object::Name(b"appendix".to_vec())),
            // A page number instead of a page object, as some writers put.
            (0, "Cover", "Dest", Object::Array(vec![0.into(), "Fit".into()])),
        ],
    );
    assert_eq!(
        every_way(&doc, 5),
        vec![entry("Intro", 0, 1), entry("Methods", 0, 2), entry("Results", 0, 3), entry("Appendix", 0, 4), entry("Cover", 0, 0)]
    );
}

#[test]
fn broken_references_are_dropped_and_their_children_move_up() {
    let (mut doc, pages) = document(3);
    let missing: ObjectId = (9999, 0);
    let launch = Object::Dictionary(dictionary! { "S" => "Launch", "F" => literal("calc.exe") });
    outline(
        &mut doc,
        &[
            (0, "Missing page", "Dest", to_page(missing)),
            (1, "Child of the missing one", "Dest", to_page(pages[1])),
            // The page tree's root (the first object `document` made), which isn't a page.
            (0, "Not a page", "Dest", to_page((1, 0))),
            (0, "Unknown name", "Dest", literal("nowhere")),
            (0, "Launch action", "A", launch),
            (0, "Past the last page", "Dest", Object::Array(vec![7.into(), "Fit".into()])),
            (0, "Last", "Dest", to_page(pages[2])),
        ],
    );
    assert_eq!(every_way(&doc, 3), vec![entry("Child of the missing one", 0, 1), entry("Last", 0, 2)]);
    // A document Windows counts fewer pages in keeps only entries on its pages.
    assert_eq!(every_way(&doc, 2), vec![entry("Child of the missing one", 0, 1)]);
}

#[test]
fn a_loop_or_a_dangling_link_ends_the_walk() {
    let (mut doc, pages) = document(2);
    let root = outline(&mut doc, &[(0, "One", "Dest", to_page(pages[0])), (0, "Two", "Dest", to_page(pages[1]))]);
    let first = doc.get_dictionary(root).unwrap().get(b"First").unwrap().as_reference().unwrap();
    let second = doc.get_dictionary(first).unwrap().get(b"Next").unwrap().as_reference().unwrap();
    // Two's Next goes back to One, and its First is One too.
    let two = doc.get_object_mut(second).unwrap().as_dict_mut().unwrap();
    two.set("Next", first);
    two.set("First", first);
    assert_eq!(every_way(&doc, 2), vec![entry("One", 0, 0), entry("Two", 0, 1)]);
    doc.get_object_mut(second).unwrap().as_dict_mut().unwrap().set("Next", (4242, 0));
    assert_eq!(every_way(&doc, 2).len(), 2);
}

#[test]
fn no_outline_gives_no_entries() {
    let (mut doc, _) = document(2);
    assert!(every_way(&doc, 2).is_empty());
    // An outline root with no items, and one that isn't a dictionary.
    let empty = doc.add_object(dictionary! { "Type" => "Outlines" });
    catalog_mut(&mut doc).set("Outlines", empty);
    assert!(every_way(&doc, 2).is_empty());
    catalog_mut(&mut doc).set("Outlines", 5);
    assert!(every_way(&doc, 2).is_empty());
}

#[test]
fn huge_or_deep_outlines_stop_at_their_bounds() {
    let (mut doc, pages) = document(1);
    let wide: Vec<(usize, &str, &str, Object)> = (0..MAX_ENTRIES + 50).map(|_| (0, "Row", "Dest", to_page(pages[0]))).collect();
    outline(&mut doc, &wide);
    assert_eq!(every_way(&doc, 1).len(), MAX_ENTRIES);
    let (mut doc, pages) = document(1);
    let deep: Vec<(usize, &str, &str, Object)> =
        (0..MAX_DEPTH + 10).map(|depth| (depth, "Level", "Dest", to_page(pages[0]))).collect();
    outline(&mut doc, &deep);
    let entries = every_way(&doc, 1);
    assert_eq!(entries.len(), MAX_DEPTH);
    assert!(entries.iter().all(|entry| (entry.depth as usize) < MAX_DEPTH));
}

#[test]
fn titles_are_one_clean_line_and_untitled_entries_name_their_page() {
    assert_eq!(clean("  Chapter\r\n 1:\tThe   start "), "Chapter 1: The start");
    let long = clean(&"x".repeat(MAX_TITLE_CHARS + 10));
    assert_eq!(long.chars().count(), MAX_TITLE_CHARS);
    assert!(long.ends_with('…'));
    let (mut doc, pages) = document(2);
    outline(&mut doc, &[(0, "", "Dest", to_page(pages[1]))]);
    // UTF-16BE with its byte order mark, as most writers store a title with any non-ASCII letter.
    let (mut utf16, pages16) = document(1);
    let root = outline(&mut utf16, &[(0, "placeholder", "Dest", to_page(pages16[0]))]);
    let first = utf16.get_dictionary(root).unwrap().get(b"First").unwrap().as_reference().unwrap();
    let title: Vec<u8> = [0xFE, 0xFF].into_iter().chain("Café".encode_utf16().flat_map(u16::to_be_bytes)).collect();
    utf16.get_object_mut(first).unwrap().as_dict_mut().unwrap().set("Title", Object::String(title, StringFormat::Hexadecimal));
    assert_eq!(every_way(&doc, 2), vec![entry("Page 2", 0, 1)]);
    assert_eq!(every_way(&utf16, 1), vec![entry("Café", 0, 0)]);
}

#[test]
fn a_name_and_a_string_with_the_same_bytes_go_to_their_own_destinations() {
    let (mut doc, pages) = document(3);
    // The old catalog `Dests` names "dup" for page 3, and the name tree's string "dup" is page 2.
    let tree = doc.add_object(dictionary! { "Names" => vec![literal("dup"), to_page(pages[1])] });
    let names = doc.add_object(dictionary! { "Dests" => tree });
    catalog_mut(&mut doc).set("Names", names);
    catalog_mut(&mut doc).set("Dests", dictionary! { "dup" => to_page(pages[2]), "old" => to_page(pages[0]) });
    outline(
        &mut doc,
        &[
            (0, "By string", "Dest", literal("dup")),
            (0, "By name", "Dest", Object::Name(b"dup".to_vec())),
            // A writer that names a catalog destination with a string still finds it.
            (0, "Mixed up", "Dest", literal("old")),
            (0, "Name too long", "Dest", literal(&"n".repeat(MAX_DEST_NAME_BYTES + 1))),
        ],
    );
    assert_eq!(every_way(&doc, 3), vec![entry("By string", 0, 1), entry("By name", 0, 2), entry("Mixed up", 0, 0)]);
}

#[test]
fn a_huge_title_is_cut_before_it_is_decoded() {
    let (mut doc, pages) = document(1);
    let root = outline(&mut doc, &[(0, "placeholder", "Dest", to_page(pages[0]))]);
    let first = doc.get_dictionary(root).unwrap().get(b"First").unwrap().as_reference().unwrap();
    // UTF-16 whose cut falls inside a surrogate pair: the end is replaced and then cut off with the ellipsis.
    let title: Vec<u8> = [0xFE, 0xFF].into_iter().chain("😀".repeat(1 << 16).encode_utf16().flat_map(u16::to_be_bytes)).collect();
    doc.get_object_mut(first).unwrap().as_dict_mut().unwrap().set("Title", Object::String(title, StringFormat::Hexadecimal));
    let entries = every_way(&doc, 1);
    assert_eq!(entries[0].title.chars().count(), MAX_TITLE_CHARS);
    assert!(entries[0].title.starts_with("😀😀") && entries[0].title.ends_with("😀…"), "{}", entries[0].title);
}

#[test]
fn a_saved_file_reads_through_the_filtered_load() {
    let (mut doc, pages) = document(3);
    outline(&mut doc, &[(0, "Start", "Dest", to_page(pages[0])), (0, "End", "Dest", to_page(pages[2]))]);
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("outlined.pdf");
    doc.save(&path).unwrap();
    let open = |path: &Path| std::fs::File::open(path).unwrap();
    let (stamp, entries, how) = read_file(open(&path), 3).unwrap();
    assert!(how.starts_with("objects read on demand, "), "{how}");
    // A file the lazy reader can't follow (its startxref lost) still reads, through lopdf's repair.
    let mut bytes = std::fs::read(&path).unwrap();
    let mark = bytes.windows(9).rposition(|w| w == b"startxref").unwrap();
    bytes.truncate(mark);
    let lost = dir.path().join("lost.pdf");
    std::fs::write(&lost, &bytes).unwrap();
    let (_, repaired, how) = read_file(open(&lost), 3).unwrap();
    assert_eq!(repaired, vec![entry("Start", 0, 0), entry("End", 0, 2)], "{how}");
    assert!(how.starts_with("whole file loaded, no startxref"), "{how}");
    assert_eq!(entries, vec![entry("Start", 0, 0), entry("End", 0, 2)]);
    assert_eq!(Some(stamp), Stamp::of_path(&path));
    // Not a PDF: no entries, a reason for the log, and no panic.
    let junk = dir.path().join("junk.pdf");
    std::fs::write(&junk, b"%PDF-1.7\nthis is not a pdf at all").unwrap();
    assert!(read_file(open(&junk), 3).is_err());
}
