//! Marks on a PDF, saved as annotations with their own appearance streams (`crates/preview-card/docs/canvas.md`,
//! section 13): Pen and Highlighter as `/Ink`, Arrow as `/Line`, Rectangle as `/Square`, Oval as `/Circle`, and Text
//! as `/FreeText` whose appearance is a picture of the letters. `inspect` is the preflight that says whether a file
//! can be marked up; `save` writes the marks, as an incremental update (the original bytes, then the new objects)
//! wherever the file's cross-reference data was read as written, and as a full rewrite otherwise. A page with a
//! Black out becomes a picture of itself and the whole file is rewritten (`black_out`), so the old revision with
//! the text under the box doesn't stay in the file.
//!
//! Everything here runs on a worker: `lopdf` holds the whole document in memory, and a text mark's picture needs
//! COM initialized on the calling thread. Nothing of it loads while viewing or drawing.

mod annotation;
mod black_out;
mod geometry;
mod load;
#[cfg(test)]
mod tests;
mod text_picture;

use crate::model::Model;
pub use black_out::{PIXELS_PER_POINT as BLACK_OUT_PIXELS_PER_POINT, PagePixels, RenderPage};
use geometry::PageGeometry;
use lopdf::{Dictionary, Document, IncrementalDocument, Object, ObjectId, Stream, StringFormat, xref::XrefEntry};
use std::time::{SystemTime, UNIX_EPOCH};

/// The largest PDF the card marks up: `lopdf` holds the whole document in memory, so peak memory grows with the
/// file, and 64 MiB is what Peep already reads into memory for a long-path PDF (`apps/peep/docs/viewers.md`).
pub const MAX_BYTES: u64 = 64 * 1024 * 1024;

/// The reasons a PDF can't be marked up or saved, for `outcome::failure("mark up" | "save", reason)`. Each fits
/// `outcome::MAX_REASON`, since the card's title row drops a longer one and says only "Couldn't save"; the log keeps
/// the details.
pub mod reason {
    pub const TOO_LARGE: &str = "PDF too large";
    /// Past one of the load's bounds on decoding and parsing (`pdf/load.rs`).
    pub const TOO_COMPLEX: &str = "PDF too complex";
    pub const PROTECTED: &str = "PDF is protected";
    pub const XFA: &str = "XFA forms aren't supported";
    pub const DAMAGED: &str = "PDF is damaged";
    pub const BLACK_OUT_FORMS: &str = "can't black out a PDF form";
    pub const PAGE_TOO_LARGE: &str = "page too large to black out";
    /// What the box covers (a logo, say) is drawn by other pages too, so removing it would change them.
    pub const SHARED_CONTENT: &str = "covered part is on other pages";
    pub const NO_PAGE: &str = "the page is gone";
    /// Writing the file anew would leave out what didn't read.
    pub const PARTLY_UNREADABLE: &str = "part of the PDF can't be read";

    /// Every reason, for the test that each fits the card.
    pub const ALL: [&str; 10] = [
        TOO_LARGE,
        TOO_COMPLEX,
        PROTECTED,
        XFA,
        DAMAGED,
        BLACK_OUT_FORMS,
        PAGE_TOO_LARGE,
        SHARED_CONTENT,
        NO_PAGE,
        PARTLY_UNREADABLE,
    ];
}

/// What the preflight found in a PDF that can be marked up.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Inspection {
    /// Signed (`/SigFlags` bit 1, a signature field with a value anywhere in the field tree, or the catalog's
    /// `/Perms`): saves only as a copy, since any save over it breaks or downgrades the signature (ISO 32000-1, 12.8).
    pub signed: bool,
    /// Has form fields.
    pub form_fields: bool,
}

/// The preflight: loads `bytes` and says whether the card can mark it up (`Err` is the reason it can't, worded for
/// `outcome::failure("mark up", ..)`).
pub fn inspect(bytes: &[u8]) -> Result<Inspection, &'static str> {
    if bytes.len() as u64 > MAX_BYTES {
        return Err(reason::TOO_LARGE);
    }
    let doc = load(bytes)?;
    refuse(&doc)?;
    if repaired(&doc) && lost_objects(&doc) > 0 {
        // Every save of a repaired file is a full rewrite, which would leave out what didn't read.
        return Err(reason::PARTLY_UNREADABLE);
    }
    // A document signature's permissions (DocMDP) or usage rights (UR3) live in the catalog (ISO 32000-1, 12.8.4).
    let perms = doc.catalog().is_ok_and(|catalog| catalog.has(b"Perms"));
    let Some(form) = acroform(&doc) else { return Ok(Inspection { signed: perms, form_fields: false }) };
    let fields = form_fields(&doc, form);
    let sig_flags = form.get(b"SigFlags").ok().and_then(|o| o.as_i64().ok()).unwrap_or(0);
    let signed = sig_flags & 1 != 0 || perms || signed_field(&doc, &fields);
    Ok(Inspection { signed, form_fields: !fields.is_empty() })
}

/// How deep `/Kids` are followed in the field tree, and how many fields are looked at, so a loop or a huge tree
/// can't hang the preflight. Real forms nest a few levels and hold at most thousands of fields.
const MAX_FIELD_DEPTH: usize = 32;
const MAX_FIELDS: usize = 100_000;

/// Whether any field under `fields` is a signature with a value. `/FT` and `/V` are inheritable (ISO 32000-1, table
/// 220), so a signature can be a kid whose parent names the type or holds the value.
fn signed_field(doc: &Document, fields: &[&Dictionary]) -> bool {
    let is_sig = |field: &Dictionary| field.get(b"FT").ok().and_then(|o| o.as_name().ok()).map(|n| n == b"Sig");
    let mut todo: Vec<(&Dictionary, Option<bool>, bool, usize)> = fields.iter().map(|f| (*f, None, false, 0)).collect();
    let mut seen = std::collections::BTreeSet::new();
    let mut looked = 0;
    while let Some((field, parent_sig, parent_value, depth)) = todo.pop() {
        looked += 1;
        if looked > MAX_FIELDS {
            // Too big to be sure: treat it as signed, so the original stays.
            return true;
        }
        let sig = is_sig(field).or(parent_sig);
        let value = parent_value || field.has(b"V");
        if sig == Some(true) && value {
            return true;
        }
        if depth >= MAX_FIELD_DEPTH {
            continue;
        }
        let kids = field.get(b"Kids").ok().and_then(|o| doc.dereference(o).ok()).and_then(|(_, o)| o.as_array().ok());
        for kid in kids.into_iter().flatten() {
            if let Ok(id) = kid.as_reference()
                && !seen.insert(id)
            {
                continue;
            }
            if let Ok((_, Object::Dictionary(kid))) = doc.dereference(kid) {
                todo.push((kid, sig, value, depth + 1));
            }
        }
    }
    false
}

/// Writes every page's marks into `original` and returns the new file. `pages` pairs a page index (from 0) with the
/// model drawn on it, in the page's shown points. Marks become annotations; a page with a Black out becomes a
/// picture drawn by `render` (only called for those pages). Text marks and Black out need COM on the calling thread.
pub fn save(original: Vec<u8>, pages: &[(u32, &Model)], render: RenderPage) -> Result<Vec<u8>, String> {
    if original.len() as u64 > MAX_BYTES {
        return Err(reason::TOO_LARGE.to_owned());
    }
    let doc = load(&original)?;
    refuse(&doc)?;
    let stamp = Stamp::now();
    let black_out = pages.iter().any(|(_, model)| black_out::blacks_out(model));
    // A full rewrite writes only what loaded; an incremental update keeps the original bytes, unreadable parts too.
    if (black_out || repaired(&doc)) && lost_objects(&doc) > 0 {
        crate::log(&format!("markup: {} PDF objects didn't read, so the file isn't rewritten", lost_objects(&doc)));
        return Err(reason::PARTLY_UNREADABLE.to_owned());
    }
    if black_out {
        // A field's value lives in the form, not only on the page, so a page picture would leave it readable.
        if acroform(&doc).is_some_and(|form| !form_fields(&doc, form).is_empty()) {
            return Err(reason::BLACK_OUT_FORMS.to_owned());
        }
        drop(original);
        return black_out::rewrite(doc, pages, &stamp, render);
    }
    let mut out = Vec::with_capacity(original.len() + 64 * 1024);
    if repaired(&doc) {
        // The reader rebuilt the cross-reference data, so there's no table an update could point back to: write the
        // whole file anew.
        crate::log("markup: PDF cross-reference data was repaired on reading, so the save rewrites the whole file");
        let mut target = doc;
        add_marks(None, &mut target, pages, &stamp)?;
        target.save_to(&mut out).map_err(|e| format!("{e}"))?;
    } else {
        let mut update = Document::new_from_prev(&doc);
        add_marks(Some(&doc), &mut update, pages, &stamp)?;
        let mut incremental = IncrementalDocument::create_from(original, doc);
        incremental.new_document = update;
        incremental.save_to(&mut out).map_err(|e| format!("{e}"))?;
    }
    Ok(out)
}

fn load(bytes: &[u8]) -> Result<Document, &'static str> {
    load::bounded(bytes).map_err(|failure| match failure {
        load::LoadFailure::TooComplex => reason::TOO_COMPLEX,
        load::LoadFailure::Lopdf(error) => {
            crate::log(&format!("markup: PDF didn't load: {error}"));
            // A file whose password lopdf can't supply fails to load; say why rather than "damaged".
            if contains(bytes, b"/Encrypt") { reason::PROTECTED } else { reason::DAMAGED }
        }
    })
}

/// Whether the reader rebuilt the cross-reference data, so there's no table an incremental update could point back to.
fn repaired(doc: &Document) -> bool {
    doc.xref_start == 0 || doc.xref_recovery.is_some()
}

/// How many objects the cross-reference data lists that didn't load: lopdf's lenient reader skips an object it
/// can't parse and still succeeds (`Reader::load_objects_raw`), which a full rewrite would then leave out.
fn lost_objects(doc: &Document) -> usize {
    let missing = |(&number, entry): (&u32, &XrefEntry)| match *entry {
        XrefEntry::Normal { generation, .. } => !doc.objects.contains_key(&(number, generation)),
        XrefEntry::Compressed { .. } => !doc.objects.contains_key(&(number, 0)),
        XrefEntry::Free | XrefEntry::UnusableFree => false,
    };
    doc.reference_table.entries.iter().filter(|e| missing(*e)).count()
}

/// The files `inspect` and `save` refuse: encrypted (a password, or restricted permissions) and XFA forms.
fn refuse(doc: &Document) -> Result<(), &'static str> {
    if doc.was_encrypted() || doc.trailer.has(b"Encrypt") {
        return Err(reason::PROTECTED);
    }
    if acroform(doc).is_some_and(|form| form.has(b"XFA")) {
        return Err(reason::XFA);
    }
    Ok(())
}

fn acroform(doc: &Document) -> Option<&Dictionary> {
    let form = doc.catalog().ok()?.get(b"AcroForm").ok()?;
    doc.dereference(form).ok()?.1.as_dict().ok()
}

/// The fields `form`'s `/Fields` lists, dereferenced.
fn form_fields<'a>(doc: &'a Document, form: &'a Dictionary) -> Vec<&'a Dictionary> {
    form.get(b"Fields")
        .ok()
        .and_then(|o| doc.dereference(o).ok())
        .and_then(|(_, o)| o.as_array().ok())
        .map(|a| a.iter().filter_map(|f| doc.dereference(f).ok().and_then(|(_, o)| o.as_dict().ok())).collect())
        .unwrap_or_default()
}

fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    haystack.windows(needle.len()).any(|w| w == needle)
}

/// The names and time every annotation of one save carries.
struct Stamp {
    /// `/M`, a PDF date (ISO 32000-1, 7.9.4), in UTC.
    date: String,
    /// The start of every `/NM` of this save; each annotation appends its number.
    name: String,
}

impl Stamp {
    fn now() -> Self {
        let since = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default();
        Self { date: pdf_date(since.as_secs()), name: format!("windowsill-{}", since.as_nanos()) }
    }
}

/// Seconds since 1970 as `D:YYYYMMDDHHmmSSZ`, by the civil-from-days algorithm (Howard Hinnant, "chrono-Compatible
/// Low-Level Date Algorithms").
fn pdf_date(secs: u64) -> String {
    let days = (secs / 86_400) as i64;
    let rest = secs % 86_400;
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!("D:{year:04}{month:02}{day:02}{:02}{:02}{:02}Z", rest / 3600, rest / 60 % 60, rest % 60)
}

/// Adds the annotations for `pages` to `target`. For an incremental update `prev` is the file as it was and `target`
/// holds only what changes (each object it touches is first copied from `prev`); for a full rewrite `prev` is None
/// and `target` is the whole document, changed in place, so the save never holds two copies of it.
fn add_marks(prev: Option<&Document>, target: &mut Document, pages: &[(u32, &Model)], stamp: &Stamp) -> Result<(), String> {
    let page_ids = prev.unwrap_or(target).get_pages();
    let mut count = 0;
    for &(index, model) in pages {
        let Some(&page) = page_ids.get(&(index + 1)) else { return Err(reason::NO_PAGE.to_owned()) };
        let geometry = PageGeometry::read(prev.unwrap_or(target), page, (model.full.width(), model.full.height()));
        let mut refs = Vec::new();
        for mark in &model.marks {
            let Some(built) = annotation::build(mark, &geometry)? else { continue };
            count += 1;
            refs.push(Object::Reference(write_annotation(target, built, page, stamp, count)));
        }
        if !refs.is_empty() {
            append_annots(prev, target, page, refs)?;
        }
    }
    Ok(())
}

/// Writes one built annotation and its appearance into `target`, returning the annotation's id.
fn write_annotation(target: &mut Document, built: annotation::Built, page: ObjectId, stamp: &Stamp, number: u32) -> ObjectId {
    let rect = || Object::Array(built.rect.iter().map(|v| Object::Real(*v)).collect());
    let mut resources = Dictionary::new();
    if let Some(opacity) = built.opacity {
        let state = Dictionary::from_iter([
            ("Type", Object::Name(b"ExtGState".to_vec())),
            ("CA", Object::Real(opacity)),
            ("ca", Object::Real(opacity)),
        ]);
        resources.set("ExtGState", Dictionary::from_iter([(annotation::STATE_NAME, Object::Dictionary(state))]));
    }
    if let Some(picture) = built.picture {
        let image = |colors: &[u8], space: &[u8], mask: Option<ObjectId>| {
            let mut dict = Dictionary::from_iter([
                ("Type", Object::Name(b"XObject".to_vec())),
                ("Subtype", Object::Name(b"Image".to_vec())),
                ("Width", Object::Integer(i64::from(picture.width))),
                ("Height", Object::Integer(i64::from(picture.height))),
                ("ColorSpace", Object::Name(space.to_vec())),
                ("BitsPerComponent", Object::Integer(8)),
            ]);
            if let Some(mask) = mask {
                dict.set("SMask", Object::Reference(mask));
            }
            compressed(dict, colors.to_vec())
        };
        let mask = target.add_object(image(&picture.alpha, b"DeviceGray", None));
        let rgb = target.add_object(image(&picture.rgb, b"DeviceRGB", Some(mask)));
        resources.set("XObject", Dictionary::from_iter([(annotation::IMAGE_NAME, Object::Reference(rgb))]));
    }
    let form = Dictionary::from_iter([
        ("Type", Object::Name(b"XObject".to_vec())),
        ("Subtype", Object::Name(b"Form".to_vec())),
        ("BBox", rect()),
        ("Resources", Object::Dictionary(resources)),
    ]);
    let appearance = target.add_object(compressed(form, built.content));
    let mut annot = built.annot;
    annot.set("Type", Object::Name(b"Annot".to_vec()));
    annot.set("Rect", rect());
    // Print: the mark prints, as it shows (ISO 32000-1, table 165).
    annot.set("F", Object::Integer(4));
    annot.set("P", Object::Reference(page));
    annot.set("NM", Object::String(format!("{}-{number}", stamp.name).into_bytes(), StringFormat::Literal));
    annot.set("M", Object::String(stamp.date.clone().into_bytes(), StringFormat::Literal));
    annot.set("AP", Dictionary::from_iter([("N", Object::Reference(appearance))]));
    target.add_object(annot)
}

/// A Flate-compressed stream; one left uncompressed if compressing fails, which still reads.
fn compressed(dict: Dictionary, content: Vec<u8>) -> Stream {
    let mut stream = Stream::new(dict, content);
    let _ = stream.compress();
    stream
}

/// Appends `refs` to `page`'s `/Annots`, keeping the annotations already there: an indirect array is updated in place,
/// an inline one on the page. `prev` is as for `add_marks`.
fn append_annots(prev: Option<&Document>, target: &mut Document, page: ObjectId, refs: Vec<Object>) -> Result<(), String> {
    copy_into(prev, target, page)?;
    let annots = target.get_dictionary(page).map_err(|e| format!("{e}"))?.get(b"Annots").ok().cloned();
    let indirect = |id| prev.unwrap_or(target).get_object(id).map(|o| matches!(o, Object::Array(_)));
    match annots {
        // An indirect array that didn't read: a fresh one would hide the annotations other readers can still read.
        Some(Object::Reference(id)) if indirect(id).is_err() => {
            return Err(reason::PARTLY_UNREADABLE.to_owned());
        }
        Some(Object::Reference(id)) if matches!(indirect(id), Ok(true)) => {
            copy_into(prev, target, id)?;
            if let Ok(Object::Array(array)) = target.get_object_mut(id) {
                array.extend(refs);
            }
        }
        Some(Object::Array(mut array)) => {
            array.extend(refs);
            set_annots(target, page, array)?;
        }
        // None, or something that isn't an array: the page gets a fresh one.
        _ => set_annots(target, page, refs)?,
    }
    Ok(())
}

fn set_annots(target: &mut Document, page: ObjectId, array: Vec<Object>) -> Result<(), String> {
    target.get_dictionary_mut(page).map_err(|e| format!("{e}"))?.set("Annots", Object::Array(array));
    Ok(())
}

/// Copies object `id` from `prev` into `target` unless it's there already, so an update can change it; nothing to do
/// for a full rewrite (no `prev`).
fn copy_into(prev: Option<&Document>, target: &mut Document, id: ObjectId) -> Result<(), String> {
    if let Some(prev) = prev
        && !target.has_object(id)
    {
        let object = prev.get_object(id).map_err(|e| format!("{e}"))?.clone();
        target.set_object(id, object);
    }
    Ok(())
}
