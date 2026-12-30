use super::geometry::PageGeometry;
use super::*;
use crate::model::{Mark, Point, Tool};
use lopdf::dictionary;
use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx};

/// A page as the tests build it: its media box, an optional crop box and rotation, and whether it already has an
/// annotation (inline, or through an indirect array).
#[derive(Clone, Copy, Default)]
struct PageSpec {
    media: [i64; 4],
    crop: Option<[i64; 4]>,
    rotate: i64,
    annots: Option<bool>,
    /// The page's words; "page N" when empty.
    text: &'static str,
}

#[test]
fn every_reason_shows_whole_on_the_card() {
    for why in reason::ALL {
        assert_eq!(crate::outcome::short_reason(why).as_deref(), Some(why), "{why} is cut from the card's notice");
    }
}

fn letter() -> PageSpec {
    PageSpec { media: [0, 0, 612, 792], ..Default::default() }
}

/// A PDF with one page per spec, each drawing "page N" in Helvetica, written with a classic cross-reference table.
fn pdf(specs: &[PageSpec], extra: impl FnOnce(&mut Document, ObjectId)) -> Vec<u8> {
    let mut doc = Document::with_version("1.7");
    let pages_id = doc.new_object_id();
    let font = doc.add_object(dictionary! { "Type" => "Font", "Subtype" => "Type1", "BaseFont" => "Helvetica" });
    let mut kids = Vec::new();
    for (i, spec) in specs.iter().enumerate() {
        let words = if spec.text.is_empty() { format!("page {}", i + 1) } else { spec.text.to_owned() };
        let content = doc.add_object(Stream::new(dictionary! {}, format!("BT /F1 24 Tf 72 700 Td ({words}) Tj ET").into_bytes()));
        let mut page = dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
            "MediaBox" => spec.media.iter().map(|v| Object::Integer(*v)).collect::<Vec<_>>(),
            "Contents" => content,
            "Resources" => dictionary! { "Font" => dictionary! { "F1" => font } },
        };
        if let Some(crop) = spec.crop {
            page.set("CropBox", crop.iter().map(|v| Object::Integer(*v)).collect::<Vec<_>>());
        }
        if spec.rotate != 0 {
            page.set("Rotate", spec.rotate);
        }
        if let Some(indirect) = spec.annots {
            let existing = doc.add_object(dictionary! { "Type" => "Annot", "Subtype" => "Text", "Rect" => vec![10.into(), 10.into(), 30.into(), 30.into()] });
            let array = Object::Array(vec![Object::Reference(existing)]);
            if indirect {
                let id = doc.add_object(array);
                page.set("Annots", id);
            } else {
                page.set("Annots", array);
            }
        }
        kids.push(Object::Reference(doc.add_object(page)));
    }
    let count = kids.len() as i64;
    doc.objects.insert(pages_id, Object::Dictionary(dictionary! { "Type" => "Pages", "Kids" => kids, "Count" => count }));
    let catalog = doc.add_object(dictionary! { "Type" => "Catalog", "Pages" => pages_id });
    doc.trailer.set("Root", catalog);
    extra(&mut doc, catalog);
    let mut bytes = Vec::new();
    doc.save_to(&mut bytes).unwrap();
    bytes
}

fn mark(tool: Tool, points: &[(f32, f32)]) -> Mark {
    Mark {
        tool,
        points: points.iter().map(|&(x, y)| Point::new(x, y)).collect(),
        color: 0xee3333,
        thickness: 4.0,
        text: String::new(),
    }
}

/// The host's renderer, as the tests stand it in: blank white paper of the asked size.
fn white(_: u32, width: u32, height: u32) -> Result<PagePixels, String> {
    Ok(PagePixels { width, height, bgra: vec![255; width as usize * height as usize * 4] })
}

fn model(w: u32, h: u32, marks: Vec<Mark>) -> Model {
    let mut model = Model::new(w, h);
    model.marks = marks;
    model
}

/// The annotations on page `index` (from 0) of `bytes`, dereferenced.
fn annots(bytes: &[u8], index: u32) -> (Document, Vec<Dictionary>) {
    let doc = Document::load_mem(bytes).unwrap();
    let page = doc.get_pages()[&(index + 1)];
    let list = doc.get_page_annotations(page).unwrap().into_iter().cloned().collect();
    (doc, list)
}

fn subtype(annot: &Dictionary) -> Vec<u8> {
    annot.get(b"Subtype").unwrap().as_name().unwrap().to_vec()
}

fn floats(object: &Object) -> Vec<f32> {
    object.as_array().unwrap().iter().map(|o| geometry::number(o).unwrap()).collect()
}

#[test]
fn each_tool_saves_as_its_annotation_with_the_box_equal_to_the_rect_and_opacity_only_in_the_appearance() {
    let original = pdf(&[letter()], |_, _| {});
    let marks = vec![
        mark(Tool::Pen, &[(100., 100.), (150., 120.), (200., 100.)]),
        mark(Tool::Highlighter, &[(100., 200.), (300., 200.)]),
        mark(Tool::Arrow, &[(100., 300.), (300., 350.)]),
        mark(Tool::Rect, &[(100., 400.), (200., 450.)]),
        mark(Tool::Oval, &[(300., 400.), (400., 480.)]),
        mark(Tool::Select, &[(1., 1.)]),
    ];
    let page = model(612, 792, marks);
    let saved = save(original.clone(), &[(0, &page)], &white).unwrap();
    assert!(saved.starts_with(&original), "an incremental update keeps the original bytes as they were");
    let (doc, list) = annots(&saved, 0);
    let kinds: Vec<Vec<u8>> = list.iter().map(subtype).collect();
    assert_eq!(kinds, [&b"Ink"[..], b"Ink", b"Line", b"Square", b"Circle"].map(|k| k.to_vec()));
    for annot in &list {
        assert!(!annot.has(b"CA"), "opacity lives only in the appearance, so Acrobat doesn't apply it twice");
        assert_eq!(annot.get(b"F").unwrap().as_i64().unwrap(), 4);
        assert!(annot.has(b"NM") && annot.has(b"M") && annot.has(b"P") && !annot.has(b"T"));
        let ap = annot.get(b"AP").unwrap().as_dict().unwrap().get(b"N").unwrap().as_reference().unwrap();
        let form = doc.get_object(ap).unwrap().as_stream().unwrap();
        assert_eq!(floats(form.dict.get(b"BBox").unwrap()), floats(annot.get(b"Rect").unwrap()));
        assert!(!form.dict.has(b"Matrix"));
    }
    let highlight_ap = list[1].get(b"AP").unwrap().as_dict().unwrap().get(b"N").unwrap().as_reference().unwrap();
    let form = doc.get_object(highlight_ap).unwrap().as_stream().unwrap();
    let state = form.dict.get(b"Resources").unwrap().as_dict().unwrap().get(b"ExtGState").unwrap().as_dict().unwrap();
    let g0 = state.get(b"G0").unwrap().as_dict().unwrap();
    assert!((geometry::number(g0.get(b"CA").unwrap()).unwrap() - crate::editor::painter::HIGHLIGHTER_OPACITY).abs() < 1e-6);
    let content = String::from_utf8(form.decompressed_content().unwrap()).unwrap();
    assert!(content.starts_with("/G0 gs") && content.ends_with(" S"), "{content}");
    // The pen's ink list is the stroke in user space: y flips on an unrotated page.
    let ink = floats(&list[0].get(b"InkList").unwrap().as_array().unwrap()[0]);
    assert_eq!(&ink[..2], &[100., 692.]);
}

#[test]
fn marks_are_added_beside_the_annotations_already_on_a_page() {
    for indirect in [false, true] {
        let original = pdf(&[PageSpec { annots: Some(indirect), ..letter() }], |_, _| {});
        let page = model(612, 792, vec![mark(Tool::Rect, &[(100., 100.), (200., 200.)])]);
        let saved = save(original, &[(0, &page)], &white).unwrap();
        let (_, list) = annots(&saved, 0);
        assert_eq!(list.iter().map(subtype).collect::<Vec<_>>(), [b"Text".to_vec(), b"Square".to_vec()], "indirect {indirect}");
    }
}

#[test]
fn marks_land_on_their_own_pages_and_untouched_pages_stay_as_they_were() {
    let original = pdf(&[letter(), letter(), letter()], |_, _| {});
    let first = model(612, 792, vec![mark(Tool::Pen, &[(10., 10.), (20., 20.)])]);
    let third = model(612, 792, vec![mark(Tool::Oval, &[(10., 10.), (90., 60.)]), mark(Tool::Arrow, &[(5., 5.), (80., 80.)])]);
    let saved = save(original, &[(0, &first), (2, &third)], &white).unwrap();
    assert_eq!(annots(&saved, 0).1.len(), 1);
    assert_eq!(annots(&saved, 1).1.len(), 0);
    assert_eq!(annots(&saved, 2).1.len(), 2);
}

#[test]
fn a_rotated_or_crop_offset_page_maps_shown_points_to_where_they_show() {
    // Letter turned a quarter clockwise shows 792 wide and 612 tall. The shown top-left corner is the media box's
    // bottom-left; going right on screen goes up the page, and going down goes right.
    let g = PageGeometry::new([0., 0., 612., 792.], 90, (792., 612.));
    assert_eq!(g.shown(), (792., 612.));
    assert_eq!(g.to_user(Point::new(0., 0.)), (0., 0.));
    assert_eq!(g.to_user(Point::new(100., 0.)), (0., 100.));
    assert_eq!(g.to_user(Point::new(0., 50.)), (50., 0.));
    let g = PageGeometry::new([0., 0., 612., 792.], 180, (612., 792.));
    assert_eq!(g.to_user(Point::new(0., 0.)), (612., 0.));
    let g = PageGeometry::new([0., 0., 612., 792.], 270, (792., 612.));
    assert_eq!(g.to_user(Point::new(0., 0.)), (612., 792.));
    assert_eq!(g.to_user(Point::new(100., 0.)), (612., 692.));
    let g = PageGeometry::new([0., 0., 612., 792.], -90, (792., 612.));
    assert_eq!(g.rotate, 270, "a negative rotation counts the other way round");
    // A crop box offset into the media box: the shown origin is the crop box's top-left.
    let g = PageGeometry::new([50., 100., 350., 500.], 0, (300., 400.));
    assert_eq!(g.to_user(Point::new(0., 0.)), (50., 500.));
    assert_eq!(g.to_user(Point::new(300., 400.)), (350., 100.));
    // A model rounded from a fractional page size maps through the page's width on both axes, as the card does.
    let g = PageGeometry::new([0., 0., 595.28, 841.89], 0, (595., 842.));
    let (x, y) = g.to_user(Point::new(595., 595.));
    assert!((x - 595.28).abs() < 1e-3 && (y - (841.89 - 595.28)).abs() < 1e-3);

    // The same through a saved file: the crop box and rotation are read from the page (and its parents).
    let original = pdf(&[PageSpec { crop: Some([50, 100, 350, 500]), rotate: 90, ..letter() }], |_, _| {});
    let page = model(400, 300, vec![mark(Tool::Pen, &[(10., 20.), (30., 40.)])]);
    let saved = save(original, &[(0, &page)], &white).unwrap();
    let ink = floats(&annots(&saved, 0).1[0].get(b"InkList").unwrap().as_array().unwrap()[0]);
    assert_eq!(ink, [70., 110., 90., 130.]);
}

#[test]
fn text_saves_its_letters_as_a_picture_and_its_words_in_the_contents() {
    // S_FALSE when this thread already has COM; either way it's ready.
    let _ = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
    let words = "Zoë 日本語 Ελληνικά العربية";
    let original = pdf(&[letter()], |_, _| {});
    let mut text = mark(Tool::Text, &[(72., 72.)]);
    text.text = words.to_owned();
    text.color = 0x000000;
    text.thickness = 18.0;
    let page = model(612, 792, vec![text]);
    let saved = save(original, &[(0, &page)], &white).unwrap();
    let (doc, list) = annots(&saved, 0);
    let annot = &list[0];
    assert_eq!(subtype(annot), b"FreeText");
    let Object::String(bytes, _) = annot.get(b"Contents").unwrap() else { panic!("no contents") };
    let units: Vec<u16> = bytes[2..].chunks(2).map(|c| u16::from_be_bytes([c[0], c[1]])).collect();
    assert_eq!(&bytes[..2], &[0xFE, 0xFF]);
    assert_eq!(String::from_utf16(&units).unwrap(), words);
    let ap = annot.get(b"AP").unwrap().as_dict().unwrap().get(b"N").unwrap().as_reference().unwrap();
    let form = doc.get_object(ap).unwrap().as_stream().unwrap();
    let image_id =
        form.dict.get(b"Resources").unwrap().as_dict().unwrap().get(b"XObject").unwrap().as_dict().unwrap().get(b"Im0").unwrap();
    let image = doc.get_object(image_id.as_reference().unwrap()).unwrap().as_stream().unwrap();
    let width = image.dict.get(b"Width").unwrap().as_i64().unwrap() as usize;
    let mask_id = image.dict.get(b"SMask").unwrap().as_reference().unwrap();
    let alpha = doc.get_object(mask_id).unwrap().as_stream().unwrap().decompressed_content().unwrap();
    let height = alpha.len() / width;
    // Ink in every fifth of the picture's width: each script drew, none came out as an empty box.
    for fifth in 0..5 {
        let (from, to) = (width * fifth / 5, width * (fifth + 1) / 5);
        let inked = (0..height).any(|y| alpha[y * width + from..y * width + to].iter().any(|&a| a > 128));
        assert!(inked, "no ink in fifth {fifth} of {width} x {height}");
    }
    // The picture covers the annotation's rectangle at 4 pixels per point.
    let rect = floats(annot.get(b"Rect").unwrap());
    assert!(((rect[2] - rect[0]) * text_picture::PIXELS_PER_POINT - width as f32).abs() <= 1.0);
}

#[test]
fn black_out_turns_its_page_into_a_picture_and_leaves_none_of_its_text_anywhere_in_the_file() {
    let _ = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
    let secret = PageSpec { text: "SECRET-4711", annots: Some(false), ..letter() };
    let keep = PageSpec { text: "KEEP-ME", ..letter() };
    // Tags that repeat the text, as a tagged PDF's `/ActualText` does.
    let original = pdf(&[secret, keep], |doc, catalog| {
        let tags = doc.add_object(dictionary! { "Type" => "StructTreeRoot", "K" => dictionary! {
        "S" => "P", "ActualText" => Object::string_literal("SECRET-4711") } });
        let root = doc.get_dictionary_mut(catalog).unwrap();
        root.set("StructTreeRoot", tags);
        root.set("MarkInfo", dictionary! { "Marked" => true });
    });
    let first = model(612, 792, vec![mark(Tool::Blackout, &[(100., 100.), (300., 200.)])]);
    let second = model(612, 792, vec![mark(Tool::Rect, &[(100., 100.), (200., 200.)])]);
    let saved = save(original.clone(), &[(0, &first), (1, &second)], &white).unwrap();

    let doc = Document::load_mem(&saved).unwrap();
    let mut everything = saved.clone();
    for object in doc.objects.values() {
        if let Ok(stream) = object.as_stream() {
            everything.extend(stream.decompressed_content().unwrap_or_else(|_| stream.content.clone()));
        }
    }
    assert!(!contains(&everything, b"SECRET-4711"), "the blacked-out text is gone from every byte");
    assert!(contains(&everything, b"KEEP-ME"), "the other page's text stays");
    assert!(!doc.catalog().unwrap().has(b"StructTreeRoot") && !doc.catalog().unwrap().has(b"MarkInfo"));

    let pages = doc.get_pages();
    let page = doc.get_dictionary(pages[&1]).unwrap();
    let resources = page.get(b"Resources").unwrap().as_dict().unwrap();
    assert!(!resources.has(b"Font") && !page.has(b"Annots"), "page 1 is only its picture");
    assert_eq!(floats(page.get(b"MediaBox").unwrap()), [0., 0., 612., 792.]);
    let image_id = resources.get(b"XObject").unwrap().as_dict().unwrap().get(b"Im0").unwrap().as_reference().unwrap();
    let image = doc.get_object(image_id).unwrap().as_stream().unwrap();
    assert_eq!(image.dict.get(b"Width").unwrap().as_i64().unwrap(), 1836);
    let rgb = image.decompressed_content().unwrap();
    let at = |x: usize, y: usize| &rgb[(y * 1836 + x) * 3..][..3];
    assert_eq!(at(600, 450), [0, 0, 0], "black under the box (3 pixels per point)");
    assert_eq!(at(60, 60), [255, 255, 255], "the page's own pixels elsewhere");

    let before = Document::load_mem(&original).unwrap();
    let content = |doc: &Document| doc.get_page_content(doc.get_pages()[&2]);
    assert_eq!(content(&doc), content(&before), "page 2's content is carried over byte for byte");
    let (_, list) = annots(&saved, 1);
    assert_eq!(list.iter().map(subtype).collect::<Vec<_>>(), [b"Square".to_vec()], "page 2's marks are annotations");
}

#[test]
fn black_out_on_a_turned_page_draws_the_page_as_it_shows() {
    let _ = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
    let original = pdf(&[PageSpec { rotate: 90, ..letter() }], |_, _| {});
    let asked = std::cell::Cell::new((0, 0));
    let render = |index: u32, w: u32, h: u32| {
        assert_eq!(index, 0);
        asked.set((w, h));
        white(index, w, h)
    };
    let page = model(792, 612, vec![mark(Tool::Blackout, &[(10., 10.), (60., 60.)])]);
    let saved = save(original, &[(0, &page)], &render).unwrap();
    assert_eq!(asked.get(), (2376, 1836), "the renderer is asked for the page as shown, turned");
    let doc = Document::load_mem(&saved).unwrap();
    let page = doc.get_dictionary(doc.get_pages()[&1]).unwrap();
    assert_eq!(floats(page.get(b"MediaBox").unwrap()), [0., 0., 792., 612.]);
    assert_eq!(page.get(b"Rotate").unwrap().as_i64().unwrap(), 0);
}

#[test]
fn black_out_is_refused_on_a_form_and_a_bad_render_fails_the_save() {
    let _ = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
    let page = model(612, 792, vec![mark(Tool::Blackout, &[(1., 1.), (50., 50.)])]);
    let form = pdf(&[letter()], |doc, catalog| {
        let field = doc.add_object(dictionary! { "FT" => "Tx", "T" => Object::string_literal("name") });
        let form = doc.add_object(dictionary! { "Fields" => vec![Object::Reference(field)] });
        doc.get_dictionary_mut(catalog).unwrap().set("AcroForm", form);
    });
    assert_eq!(save(form, &[(0, &page)], &white).unwrap_err(), reason::BLACK_OUT_FORMS);
    let failing = |_: u32, _: u32, _: u32| Err(reason::PAGE_TOO_LARGE.to_owned());
    assert_eq!(save(pdf(&[letter()], |_, _| {}), &[(0, &page)], &failing).unwrap_err(), reason::PAGE_TOO_LARGE);
    let short = |_: u32, w: u32, h: u32| Ok(PagePixels { width: w, height: h, bgra: vec![255; 16] });
    assert!(save(pdf(&[letter()], |_, _| {}), &[(0, &page)], &short).is_err(), "pixels that don't fill the page fail");
}

#[test]
fn inspect_flags_signed_forms_and_refuses_xfa_encrypted_large_and_damaged_files() {
    assert_eq!(inspect(&pdf(&[letter()], |_, _| {})), Ok(Inspection::default()));
    let form = |doc: &mut Document, catalog: ObjectId, form: Dictionary| {
        let id = doc.add_object(form);
        doc.get_dictionary_mut(catalog).unwrap().set("AcroForm", id);
    };
    let field = dictionary! { "FT" => "Tx", "T" => Object::string_literal("name") };
    let with_field = pdf(&[letter()], |doc, catalog| {
        let f = doc.add_object(field.clone());
        form(doc, catalog, dictionary! { "Fields" => vec![Object::Reference(f)] });
    });
    assert_eq!(inspect(&with_field), Ok(Inspection { signed: false, form_fields: true }));
    let signed = pdf(&[letter()], |doc, catalog| {
        let f = doc.add_object(dictionary! { "FT" => "Sig", "V" => dictionary! {} });
        form(doc, catalog, dictionary! { "Fields" => vec![Object::Reference(f)], "SigFlags" => 3 });
    });
    assert_eq!(inspect(&signed), Ok(Inspection { signed: true, form_fields: true }));
    let xfa = pdf(&[letter()], |doc, catalog| form(doc, catalog, dictionary! { "Fields" => vec![], "XFA" => vec![] }));
    assert_eq!(inspect(&xfa), Err(reason::XFA));
    let encrypted = pdf(&[letter()], |doc, _| {
        let e = doc.add_object(dictionary! { "Filter" => "Standard", "V" => 2, "R" => 3, "Length" => 128, "P" => -4,
        "O" => Object::string_literal(vec![0u8; 32]), "U" => Object::string_literal(vec![0u8; 32]) });
        doc.trailer.set("Encrypt", e);
    });
    assert_eq!(inspect(&encrypted), Err(reason::PROTECTED));
    assert_eq!(inspect(b"not a pdf at all"), Err(reason::DAMAGED));
    assert_eq!(inspect(&vec![b' '; MAX_BYTES as usize + 1]), Err(reason::TOO_LARGE));
}

#[test]
fn a_file_whose_cross_reference_table_was_repaired_is_rewritten_whole_and_still_has_its_pages() {
    let mut original = pdf(&[letter(), letter()], |_, _| {});
    // Point startxref at nothing, so the reader rebuilds the table by scanning.
    let at = original.windows(9).rposition(|w| w == b"startxref").unwrap() + 10;
    let end = at + original[at..].iter().position(|b| !b.is_ascii_digit()).unwrap();
    original.splice(at..end, b"999".iter().copied());
    let page = model(612, 792, vec![mark(Tool::Rect, &[(100., 100.), (200., 200.)])]);
    let saved = save(original.clone(), &[(1, &page)], &white).unwrap();
    assert!(!saved.starts_with(&original));
    let (doc, list) = annots(&saved, 1);
    assert_eq!(doc.get_pages().len(), 2);
    assert_eq!(list.len(), 1);
}

#[test]
fn pdf_dates_are_utc_in_the_pdf_form() {
    assert_eq!(pdf_date(0), "D:19700101000000Z");
    // 2026-11-17 07:30:05 UTC.
    assert_eq!(pdf_date(1_794_900_605), "D:20261117073005Z");
}

#[test]
fn numbers_in_content_streams_are_short() {
    assert_eq!(annotation::n(1.0), "1");
    assert_eq!(annotation::n(0.35), "0.35");
    assert_eq!(annotation::n(-0.0001), "0");
    assert_eq!(annotation::n(f32::NAN), "0");
}

/// Every stream of `bytes`, decompressed, after the file's own bytes: what a search for leaked text has to cover.
fn every_byte(bytes: &[u8]) -> Vec<u8> {
    let doc = Document::load_mem(bytes).unwrap();
    let mut everything = bytes.to_vec();
    for object in doc.objects.values() {
        if let Ok(stream) = object.as_stream() {
            everything.extend(stream.decompressed_content().unwrap_or_else(|_| stream.content.clone()));
        }
    }
    everything
}

/// A two-page PDF with a form `/Fx` that draws "HIDDEN-FORM", named by the page tree's root resources, which page 1
/// inherits; `page2` says how page 2 reaches it: 0 not at all (its own resources), 1 by inheriting it too, 2 by
/// naming the same form in its own resources.
fn shared_form_pdf(page2: u8) -> Vec<u8> {
    pdf(&[letter(), letter()], |doc, _| {
        let form = doc.add_object(Stream::new(
            dictionary! { "Type" => "XObject", "Subtype" => "Form", "BBox" => vec![0.into(), 0.into(), 100.into(), 100.into()] },
            b"BT /F1 12 Tf (HIDDEN-FORM) Tj ET".to_vec(),
        ));
        let pages = doc.get_pages();
        let font = doc.get_dictionary(pages[&1]).unwrap().get(b"Resources").unwrap().clone();
        let mut root_resources = font.as_dict().unwrap().clone();
        root_resources.set("XObject", dictionary! { "Fx" => form });
        let root = doc.get_dictionary(pages[&1]).unwrap().get(b"Parent").unwrap().as_reference().unwrap();
        doc.get_dictionary_mut(root).unwrap().set("Resources", root_resources.clone());
        doc.get_dictionary_mut(pages[&1]).unwrap().remove(b"Resources");
        match page2 {
            1 => drop(doc.get_dictionary_mut(pages[&2]).unwrap().remove(b"Resources")),
            2 => doc.get_dictionary_mut(pages[&2]).unwrap().set("Resources", root_resources),
            _ => {}
        }
    })
}

#[test]
fn black_out_drops_a_form_only_its_page_inherited_and_refuses_one_another_page_still_draws() {
    let _ = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
    let first = model(612, 792, vec![mark(Tool::Blackout, &[(100., 100.), (300., 200.)])]);
    let saved = save(shared_form_pdf(0), &[(0, &first)], &white).unwrap();
    assert!(!contains(&every_byte(&saved), b"HIDDEN-FORM"), "the inherited form went with its page");
    let doc = Document::load_mem(&saved).unwrap();
    let pages = doc.get_pages();
    let second = doc.get_dictionary(pages[&2]).unwrap();
    assert!(second.get(b"Resources").unwrap().as_dict().unwrap().has(b"Font"), "page 2 keeps its own resources");
    let root = second.get(b"Parent").unwrap().as_reference().unwrap();
    assert!(!doc.get_dictionary(root).unwrap().has(b"Resources"), "the page tree holds no resources any more");

    for page2 in [1, 2] {
        let refused = save(shared_form_pdf(page2), &[(0, &first)], &white).unwrap_err();
        assert_eq!(refused, reason::SHARED_CONTENT, "page 2 reaches the form ({page2})");
    }
    // A page that inherits resources but isn't blacked out keeps drawing them.
    let second_only = model(612, 792, vec![mark(Tool::Blackout, &[(1., 1.), (5., 5.)])]);
    let saved = save(shared_form_pdf(1), &[(0, &first), (1, &second_only)], &white).unwrap();
    assert!(!contains(&every_byte(&saved), b"HIDDEN-FORM"), "both pages that drew it are pictures");
}

#[test]
fn a_blacked_out_page_sets_its_own_crop_box_so_an_inherited_one_cant_clip_it() {
    let _ = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
    let original = pdf(&[letter()], |doc, _| {
        let page = doc.get_pages()[&1];
        let root = doc.get_dictionary(page).unwrap().get(b"Parent").unwrap().as_reference().unwrap();
        let crop: Vec<Object> = [50, 100, 350, 500].into_iter().map(Object::Integer).collect();
        doc.get_dictionary_mut(root).unwrap().set("CropBox", crop);
    });
    let page = model(300, 400, vec![mark(Tool::Blackout, &[(10., 10.), (60., 60.)])]);
    let saved = save(original, &[(0, &page)], &white).unwrap();
    let doc = Document::load_mem(&saved).unwrap();
    let page = doc.get_dictionary(doc.get_pages()[&1]).unwrap();
    assert_eq!(floats(page.get(b"MediaBox").unwrap()), [0., 0., 300., 400.]);
    assert_eq!(floats(page.get(b"CropBox").unwrap()), [0., 0., 300., 400.]);
}

#[test]
fn a_crop_box_reaching_past_the_media_box_is_clipped_to_it() {
    let doc_with = |crop: [i64; 4]| {
        let bytes = pdf(&[PageSpec { crop: Some(crop), ..letter() }], |_, _| {});
        let doc = Document::load_mem(&bytes).unwrap();
        let page = doc.get_pages()[&1];
        PageGeometry::read(&doc, page, (1., 1.))
    };
    let g = doc_with([-100, 50, 400, 900]);
    assert_eq!((g.left, g.bottom, g.right, g.top), (0., 50., 400., 792.));
    let g = doc_with([700, 800, 900, 1000]);
    assert_eq!((g.left, g.bottom, g.right, g.top), (0., 0., 612., 792.), "no overlap shows the media box");
}

#[test]
fn a_signature_nested_in_the_field_tree_or_named_by_the_catalog_saves_as_a_copy() {
    // The parent names the type, its kid holds the value, and there's no `/SigFlags`.
    let nested = pdf(&[letter()], |doc, catalog| {
        let kid = doc.add_object(dictionary! { "V" => dictionary! {} });
        let parent = doc.add_object(
            dictionary! { "FT" => "Sig", "T" => Object::string_literal("sign"), "Kids" => vec![Object::Reference(kid)] },
        );
        doc.get_dictionary_mut(kid).unwrap().set("Parent", parent);
        let group =
            doc.add_object(dictionary! { "T" => Object::string_literal("group"), "Kids" => vec![Object::Reference(parent)] });
        let form = doc.add_object(dictionary! { "Fields" => vec![Object::Reference(group)] });
        doc.get_dictionary_mut(catalog).unwrap().set("AcroForm", form);
    });
    assert_eq!(inspect(&nested), Ok(Inspection { signed: true, form_fields: true }));
    let unsigned = pdf(&[letter()], |doc, catalog| {
        let kid = doc.add_object(dictionary! { "T" => Object::string_literal("empty") });
        let parent = doc.add_object(dictionary! { "FT" => "Sig", "Kids" => vec![Object::Reference(kid)] });
        let form = doc.add_object(dictionary! { "Fields" => vec![Object::Reference(parent)] });
        doc.get_dictionary_mut(catalog).unwrap().set("AcroForm", form);
    });
    assert_eq!(inspect(&unsigned), Ok(Inspection { signed: false, form_fields: true }), "an empty signature field");
    let certified = pdf(&[letter()], |doc, catalog| {
        doc.get_dictionary_mut(catalog).unwrap().set("Perms", dictionary! { "DocMDP" => dictionary! {} });
    });
    assert_eq!(inspect(&certified), Ok(Inspection { signed: true, form_fields: false }));
}

#[test]
fn a_file_with_an_object_that_didnt_read_is_never_rewritten_but_still_takes_annotations() {
    let _ = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
    let mut original = pdf(&[letter(), letter()], |_, _| {});
    // Break the font's dictionary without moving a byte, so the lenient reader skips it and loads the rest.
    let font = original.windows(10).position(|w| w == b"/Type/Font").unwrap();
    let open = original[..font].windows(2).rposition(|w| w == b"<<").unwrap();
    original[open..open + 2].copy_from_slice(b"[[");
    let black = model(612, 792, vec![mark(Tool::Blackout, &[(1., 1.), (50., 50.)])]);
    assert_eq!(save(original.clone(), &[(0, &black)], &white).unwrap_err(), reason::PARTLY_UNREADABLE);
    let plain = model(612, 792, vec![mark(Tool::Rect, &[(100., 100.), (200., 200.)])]);
    let saved = save(original.clone(), &[(0, &plain)], &white).unwrap();
    assert!(saved.starts_with(&original), "an incremental update keeps the unreadable object's bytes");
    assert_eq!(inspect(&original), Ok(Inspection::default()));
}

/// A one-page PDF, written by hand since lopdf's writer leaves object streams out, that also holds an uncompressed
/// object stream with `index` (pairs of object number and offset) over `members`.
fn with_object_stream(index: &str, members: &str) -> Vec<u8> {
    let objects = [
        "<< /Type /Catalog /Pages 2 0 R >>".to_owned(),
        "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_owned(),
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] >>".to_owned(),
        format!(
            "<< /Type /ObjStm /N 2 /First {} /Length {} >>\nstream\n{index}{members}\nendstream",
            index.len(),
            index.len() + members.len()
        ),
    ];
    let mut out = b"%PDF-1.7\n".to_vec();
    let mut offsets = Vec::new();
    for (i, body) in objects.iter().enumerate() {
        offsets.push(out.len());
        out.extend(format!("{} 0 obj\n{body}\nendobj\n", i + 1).into_bytes());
    }
    let xref = out.len();
    out.extend(format!("xref\n0 {}\n0000000000 65535 f \n", objects.len() + 1).into_bytes());
    for offset in offsets {
        out.extend(format!("{offset:010} 00000 n \n").into_bytes());
    }
    out.extend(format!("trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n", objects.len() + 1).into_bytes());
    out
}

#[test]
fn an_object_stream_listing_one_object_many_times_is_refused_before_it_is_parsed() {
    assert_eq!(inspect(&with_object_stream("90 0 91 4 ", "[1] [2]")), Ok(Inspection::default()));
    assert_eq!(inspect(&with_object_stream("90 0 91 0 ", "[1] [2]")), Err(reason::TOO_COMPLEX));
    assert_eq!(inspect(&with_object_stream("90 0 91 1 ", "[1 [2]]")), Err(reason::TOO_COMPLEX));
}
