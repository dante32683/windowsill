//! Black out on a PDF (`crates/preview-card/docs/canvas.md`, section 13.4): each page with a Black out becomes one
//! picture of itself, so nothing under a box survives in the file. The host's PDF renderer draws the page (its
//! annotations included) at `PIXELS_PER_POINT`, the page's marks are drawn over it by the same `Painter` as the
//! screen, and the page's content, resources, boxes, and annotations are replaced by that picture. The document's
//! accessibility tags go too (they can repeat the removed text), and the whole file is written anew without the
//! objects nothing uses any more, so no old content stream, font, or image is left behind. Inherited resources are
//! first copied onto each page and dropped from the page tree, and a save whose blacked-out page shares a content
//! stream, image, form, or pattern with what stays is refused (`reason::SHARED_CONTENT`): removing it would change
//! the other pages, and keeping it would keep what's under the box.

use super::geometry::{MAX_TREE_DEPTH, PageGeometry, inherited};
use super::{Stamp, add_marks, annotation, compressed, reason};
use crate::editor::export::{draw_on, read_pixels};
use crate::model::{Model, Tool};
use lopdf::{Dictionary, Document, Object, ObjectId};
use std::collections::BTreeSet;
use windows::Win32::{
    Graphics::Imaging::{CLSID_WICImagingFactory, GUID_WICPixelFormat32bppPBGRA, IWICImagingFactory, WICRect},
    System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance},
};
use windows_numerics::Matrix3x2;

/// 216 dpi: text stays crisp in print and at 200% zoom, and a Letter page is 1836 x 2376 pixels (about 17 MiB of
/// BGRA while it's drawn).
pub const PIXELS_PER_POINT: f32 = 3.0;
/// Bytes in one premultiplied BGRA pixel, and in one RGB pixel of the saved picture.
const BGRA: usize = 4;
const RGB: usize = 3;
/// Page entries a picture page drops: the other boxes (the media box becomes the shown page), what the old content
/// carried (annotations, whose link URLs can repeat the removed text; tags; thumbnails; private data; article beads;
/// actions; metadata), and its transparency group.
const DROPPED_PAGE_KEYS: [&[u8]; 13] = [
    b"CropBox",
    b"BleedBox",
    b"TrimBox",
    b"ArtBox",
    b"Annots",
    b"StructParents",
    b"Thumb",
    b"PieceInfo",
    b"B",
    b"AA",
    b"Metadata",
    b"Group",
    b"SeparationInfo",
];
/// The resource kinds that draw what a page shows: images and forms (`/XObject`) and tiling patterns (`/Pattern`)
/// can hold text and pictures. Fonts, color spaces, and graphics states only style it, so they may stay shared.
const CONTENT_RESOURCES: [&[u8]; 2] = [b"XObject", b"Pattern"];
/// How deep forms inside forms are followed when collecting a page's content, so a loop can't hang the save.
const MAX_FORM_DEPTH: usize = 32;

/// A page drawn by the host's PDF renderer: `width * height` premultiplied BGRA pixels, rows packed, upright as the
/// page shows, on white paper, annotations included.
pub struct PagePixels {
    pub width: u32,
    pub height: u32,
    pub bgra: Vec<u8>,
}

/// The host's PDF renderer: draws page `index` (from 0) about `width` x `height` pixels (`Err` is the reason, worded
/// for `outcome::failure("save", ..)`). The caller of `save` supplies it, since the renderer lives in Peep's viewer.
pub type RenderPage<'a> = &'a dyn Fn(u32, u32, u32) -> Result<PagePixels, String>;

/// Whether `model` has a Black out.
pub(super) fn blacks_out(model: &Model) -> bool {
    model.marks.iter().any(|m| m.tool == Tool::Blackout)
}

/// The whole file anew: the pages with a Black out as pictures, the others' marks as annotations.
/// `doc` is changed in place, so the save holds one copy of the document.
pub(super) fn rewrite(doc: Document, pages: &[(u32, &Model)], stamp: &Stamp, render: RenderPage) -> Result<Vec<u8>, String> {
    let mut target = doc;
    let (black, plain): (Vec<_>, Vec<_>) = pages.iter().copied().partition(|(_, model)| blacks_out(model));
    let page_ids = target.get_pages();
    // Each blacked-out page's geometry and content, read before anything changes.
    let mut covered = BTreeSet::new();
    let mut black_pages = Vec::with_capacity(black.len());
    for (index, model) in black {
        let Some(&page) = page_ids.get(&(index + 1)) else { return Err(reason::NO_PAGE.to_owned()) };
        page_content(&target, page, &mut covered);
        black_pages.push((index, model, page, PageGeometry::read(&target, page, (model.full.width(), model.full.height()))));
    }
    add_marks(None, &mut target, &plain, stamp)?;
    own_resources(&mut target);
    for (index, model, page, geometry) in black_pages {
        let (w, h) = geometry.shown();
        let pixels = render(index, pixel_length(w), pixel_length(h))?;
        let rgb = flatten(pixels, model, &geometry).map_err(|e| format!("drawing the page: {e}"))?;
        replace_page(&mut target, page, (w, h), rgb)?;
    }
    // Tags carry `/ActualText` and `/Alt` strings that can repeat the removed text (13.4, step 4).
    if let Ok(catalog) = target.catalog_mut() {
        catalog.remove(b"StructTreeRoot");
        catalog.remove(b"MarkInfo");
    }
    // A hybrid file's pointer to its old cross-reference stream would point into the old layout.
    target.trailer.remove(b"XRefStm");
    target.prune_objects();
    // Whatever the old page drew that is still in the file is still reachable from somewhere else.
    if let Some(kept) = covered.iter().find(|id| target.objects.contains_key(id)) {
        crate::log(&format!("markup: Black out refused: object {} {} is shared with what stays", kept.0, kept.1));
        return Err(reason::SHARED_CONTENT.to_owned());
    }
    let mut out = Vec::new();
    target.save_to(&mut out).map_err(|e| format!("{e}"))?;
    Ok(out)
}

/// Adds to `found` the objects that carry what `page` shows: its content streams, the images, forms, and patterns
/// its resources name (inherited ones included, and a form's own, form within form), and its annotations with their
/// appearances.
fn page_content(doc: &Document, page: ObjectId, found: &mut BTreeSet<ObjectId>) {
    let Ok(dict) = doc.get_dictionary(page) else { return };
    if let Ok(contents) = dict.get(b"Contents") {
        let ids = match doc.dereference(contents) {
            Ok((_, Object::Array(array))) => array.iter().filter_map(|o| o.as_reference().ok()).collect(),
            _ => contents.as_reference().into_iter().collect::<Vec<_>>(),
        };
        found.extend(ids);
    }
    if let Some(resources) = inherited(doc, page, b"Resources") {
        content_resources(doc, resources, found, 0);
    }
    let annots = dict.get(b"Annots").ok().and_then(|o| doc.dereference(o).ok()).and_then(|(_, o)| o.as_array().ok());
    for annot in annots.into_iter().flatten() {
        let Ok(id) = annot.as_reference() else { continue };
        found.insert(id);
        let appearance = doc.get_dictionary(id).ok().and_then(|a| a.get(b"AP").ok());
        let Some(Ok((_, Object::Dictionary(states)))) = appearance.map(|o| doc.dereference(o)) else { continue };
        // `/N`, `/R`, and `/D`, each a form or a dictionary of forms by state.
        for (_, entry) in states.iter() {
            let forms = match doc.dereference(entry) {
                Ok((_, Object::Dictionary(by_state))) => by_state.iter().map(|(_, o)| o).collect(),
                _ => vec![entry],
            };
            for form in forms {
                drawn_object(doc, form, found, 0);
            }
        }
    }
}

/// Adds the images, forms, and patterns that `resources` names (`CONTENT_RESOURCES`), following each form's own.
fn content_resources(doc: &Document, resources: &Object, found: &mut BTreeSet<ObjectId>, depth: usize) {
    let Ok((_, Object::Dictionary(resources))) = doc.dereference(resources) else { return };
    for kind in CONTENT_RESOURCES {
        let named = resources.get(kind).ok().and_then(|o| doc.dereference(o).ok()).and_then(|(_, o)| o.as_dict().ok());
        for (_, object) in named.into_iter().flat_map(|d| d.iter()) {
            drawn_object(doc, object, found, depth);
        }
    }
}

/// Adds one drawn object (an image, form, or pattern) when it's indirect, then whatever its resources name.
fn drawn_object(doc: &Document, object: &Object, found: &mut BTreeSet<ObjectId>, depth: usize) {
    if depth >= MAX_FORM_DEPTH {
        return;
    }
    if let Ok(id) = object.as_reference()
        && !found.insert(id)
    {
        return;
    }
    let resources = match doc.dereference(object) {
        Ok((_, Object::Stream(stream))) => stream.dict.get(b"Resources").ok(),
        Ok((_, Object::Dictionary(dict))) => dict.get(b"Resources").ok(),
        _ => None,
    };
    if let Some(resources) = resources {
        content_resources(doc, resources, found, depth + 1);
    }
}

/// Gives every page its own `/Resources`, the ones it inherits, and removes them from the page tree's inner nodes, so
/// an image a blacked-out page drew can't stay reachable through a parent no page needs any more.
fn own_resources(doc: &mut Document) {
    let mut nodes = BTreeSet::new();
    let mut copies = Vec::new();
    for page in doc.page_iter() {
        let mut id = page;
        let mut found = None;
        for depth in 0..MAX_TREE_DEPTH {
            let Ok(node) = doc.get_dictionary(id) else { break };
            if depth > 0 {
                nodes.insert(id);
            }
            if found.is_none()
                && let Ok(resources) = node.get(b"Resources")
            {
                found = Some((depth, resources.clone()));
            }
            let Ok(parent) = node.get(b"Parent").and_then(Object::as_reference) else { break };
            id = parent;
        }
        if let Some((depth, resources)) = found
            && depth > 0
        {
            copies.push((page, resources));
        }
    }
    for (page, resources) in copies {
        if let Ok(dict) = doc.get_dictionary_mut(page) {
            dict.set("Resources", resources);
        }
    }
    for node in nodes {
        if let Ok(dict) = doc.get_dictionary_mut(node) {
            dict.remove(b"Resources");
        }
    }
}

fn pixel_length(points: f32) -> u32 {
    (points * PIXELS_PER_POINT).round().max(1.0) as u32
}

/// The page's pixels with `model` drawn over them, as straight RGB rows composited on white (the renderer's paper
/// is opaque, so this only matters at a stray transparent pixel). The calling thread needs COM initialized.
fn flatten(pixels: PagePixels, model: &Model, geometry: &PageGeometry) -> windows::core::Result<(u32, u32, Vec<u8>)> {
    let PagePixels { width, height, bgra } = pixels;
    if width == 0 || height == 0 || bgra.len() != width as usize * height as usize * BGRA {
        return Err(windows::Win32::Foundation::E_INVALIDARG.into());
    }
    // The model is the shown page in `geometry.model` units across its width, as the card maps it.
    let per_unit = width as f32 / geometry.model.0;
    let pixels = unsafe {
        let wic: IWICImagingFactory = CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER)?;
        let bitmap = wic.CreateBitmapFromMemory(width, height, &GUID_WICPixelFormat32bppPBGRA, width * BGRA as u32, &bgra)?;
        drop(bgra);
        draw_on(&bitmap, model, Matrix3x2::scale(per_unit, per_unit))?;
        read_pixels(&bitmap, WICRect { X: 0, Y: 0, Width: width as i32, Height: height as i32 })?
    };
    let mut rgb = Vec::with_capacity(pixels.len() * RGB);
    for pixel in pixels {
        let [b, g, r, a] = pixel.to_le_bytes();
        let paper = 255 - a;
        rgb.extend_from_slice(&[r.saturating_add(paper), g.saturating_add(paper), b.saturating_add(paper)]);
    }
    Ok((width, height, rgb))
}

/// Makes `page` one picture: a content stream that draws `rgb` over the whole shown page, the picture its only
/// resource, the media and crop boxes the shown size, no rotation, and none of the rest of `DROPPED_PAGE_KEYS`. The
/// crop box is set rather than left out, since a page without one inherits its parent's (ISO 32000-1, table 30),
/// which would clip the new picture.
fn replace_page(
    doc: &mut Document,
    page: ObjectId,
    shown: (f32, f32),
    (width, height, rgb): (u32, u32, Vec<u8>),
) -> Result<(), String> {
    let image = Dictionary::from_iter([
        ("Type", Object::Name(b"XObject".to_vec())),
        ("Subtype", Object::Name(b"Image".to_vec())),
        ("Width", Object::Integer(i64::from(width))),
        ("Height", Object::Integer(i64::from(height))),
        ("ColorSpace", Object::Name(b"DeviceRGB".to_vec())),
        ("BitsPerComponent", Object::Integer(8)),
    ]);
    // Flate is lossless, so text in the picture stays as sharp as it was drawn.
    let image = doc.add_object(compressed(image, rgb));
    let (w, h) = (annotation::n(shown.0), annotation::n(shown.1));
    let name = String::from_utf8_lossy(annotation::IMAGE_NAME);
    let content = doc.add_object(compressed(Dictionary::new(), format!("q {w} 0 0 {h} 0 0 cm /{name} Do Q").into_bytes()));
    let dict = doc.get_dictionary_mut(page).map_err(|e| format!("{e}"))?;
    for key in DROPPED_PAGE_KEYS {
        dict.remove(key);
    }
    let shown_box = Object::Array(vec![0.into(), 0.into(), Object::Real(shown.0), Object::Real(shown.1)]);
    dict.set("MediaBox", shown_box.clone());
    dict.set("CropBox", shown_box);
    dict.set("Rotate", Object::Integer(0));
    dict.set("Contents", Object::Reference(content));
    let images = Dictionary::from_iter([(annotation::IMAGE_NAME, Object::Reference(image))]);
    dict.set("Resources", Dictionary::from_iter([("XObject", Object::Dictionary(images))]));
    Ok(())
}
