//! Where a page's model points land in the page's own user space: the model is the page as shown (top-left origin,
//! y down, after `/Rotate`, inside the crop box), and the file's coordinates are default user space (bottom-left
//! origin, y up, before rotation; ISO 32000-1, 8.3.2.3 and 7.7.3.3).

use crate::model::{Point, Rect};
use lopdf::{Dictionary, Document, Object, ObjectId};

/// Default user space units per inch, and the US Letter size a page with no usable box falls back to (ISO 32000-1,
/// 7.7.3.3 makes `/MediaBox` required; a reader's fallback is the common size).
const LETTER: [f32; 4] = [0.0, 0.0, 612.0, 792.0];
/// How deep `/Parent` inheritance is followed before giving up, so a page tree with a loop can't hang the save.
pub(crate) const MAX_TREE_DEPTH: usize = 64;

/// One page's crop box in user space, its rotation, and the size of the model drawn on it.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct PageGeometry {
    /// The crop box (or the media box), normalized so `left < right` and `bottom < top`.
    pub(crate) left: f32,
    pub(crate) bottom: f32,
    pub(crate) right: f32,
    pub(crate) top: f32,
    /// Clockwise quarter turns the page is shown at: 0, 90, 180, or 270.
    pub(crate) rotate: u32,
    /// The model's width and height (the page's shown size in points, rounded).
    pub(crate) model: (f32, f32),
}

impl PageGeometry {
    /// Reads `page`'s boxes and rotation, following inheritance up the page tree.
    pub(crate) fn read(doc: &Document, page: ObjectId, model: (f32, f32)) -> Self {
        let crop = inherited(doc, page, b"CropBox").and_then(|o| rect_of(doc, o));
        let media = inherited(doc, page, b"MediaBox").and_then(|o| rect_of(doc, o));
        let rotate = inherited(doc, page, b"Rotate").and_then(|o| o.as_i64().ok()).unwrap_or(0);
        Self::new(shown_box(crop, media), rotate, model)
    }

    pub(crate) fn new(rect: [f32; 4], rotate: i64, model: (f32, f32)) -> Self {
        let [x0, y0, x1, y1] = rect;
        Self {
            left: x0.min(x1),
            bottom: y0.min(y1),
            right: x0.max(x1),
            top: y0.max(y1),
            rotate: rotate.rem_euclid(360) as u32 / 90 * 90,
            model: (model.0.max(1.0), model.1.max(1.0)),
        }
    }

    /// The page's shown width and height in points: the crop box, turned by `/Rotate`.
    pub(crate) fn shown(self) -> (f32, f32) {
        let (w, h) = (self.right - self.left, self.top - self.bottom);
        if self.rotate.is_multiple_of(180) { (w, h) } else { (h, w) }
    }

    /// Points per model unit, on both axes: the model is the shown size rounded, and the card maps it through the
    /// page's width alone (`peep_viewer::Placement::per_pixel`), so the file does too and a mark lands where it was
    /// drawn whatever the rounding.
    pub(crate) fn scale(self) -> f32 {
        self.shown().0 / self.model.0
    }

    /// The user-space point under model point `p`.
    pub(crate) fn to_user(self, p: Point) -> (f32, f32) {
        let k = self.scale();
        let (u, v) = (p.x * k, p.y * k);
        match self.rotate {
            90 => (self.left + v, self.bottom + u),
            180 => (self.right - u, self.bottom + v),
            270 => (self.right - v, self.top - u),
            _ => (self.left + u, self.top - v),
        }
    }

    /// The user-space rectangle `[left, bottom, right, top]` that holds model rectangle `r`.
    pub(crate) fn rect_to_user(self, r: Rect) -> [f32; 4] {
        let (ax, ay) = self.to_user(Point::new(r.left, r.top));
        let (bx, by) = self.to_user(Point::new(r.right, r.bottom));
        [ax.min(bx), ay.min(by), ax.max(bx), ay.max(by)]
    }
}

/// The box a page shows: the crop box clipped to the media box (ISO 32000-1, 14.11.2: a box reaching past the media
/// box is effectively reduced to their intersection); the media box when there's no crop box or they don't
/// overlap; Letter when neither is usable.
fn shown_box(crop: Option<[f32; 4]>, media: Option<[f32; 4]>) -> [f32; 4] {
    let normalized = |[x0, y0, x1, y1]: [f32; 4]| [x0.min(x1), y0.min(y1), x0.max(x1), y0.max(y1)];
    let (crop, media) = (crop.map(normalized), media.map(normalized));
    match (crop, media) {
        (Some(c), Some(m)) => {
            let clipped = [c[0].max(m[0]), c[1].max(m[1]), c[2].min(m[2]), c[3].min(m[3])];
            if clipped[0] < clipped[2] && clipped[1] < clipped[3] { clipped } else { m }
        }
        (Some(only), None) | (None, Some(only)) => only,
        (None, None) => LETTER,
    }
}

/// `key` on the page or the nearest ancestor that has it (`/MediaBox`, `/CropBox`, `/Rotate`, and `/Resources` are
/// inheritable: ISO 32000-1, table 30).
pub(crate) fn inherited<'a>(doc: &'a Document, page: ObjectId, key: &[u8]) -> Option<&'a Object> {
    let mut node = doc.get_dictionary(page).ok()?;
    for _ in 0..MAX_TREE_DEPTH {
        if let Ok(value) = node.get(key) {
            return doc.dereference(value).ok().map(|(_, o)| o);
        }
        node = parent(doc, node)?;
    }
    None
}

fn parent<'a>(doc: &'a Document, node: &Dictionary) -> Option<&'a Dictionary> {
    let id = node.get(b"Parent").ok()?.as_reference().ok()?;
    doc.get_dictionary(id).ok()
}

/// A four-number array as `[x0, y0, x1, y1]`, its members dereferenced.
fn rect_of(doc: &Document, object: &Object) -> Option<[f32; 4]> {
    let array = object.as_array().ok()?;
    let mut out = [0.0; 4];
    if array.len() != 4 {
        return None;
    }
    for (slot, member) in out.iter_mut().zip(array) {
        *slot = number(doc.dereference(member).ok()?.1)?;
    }
    (out[0] != out[2] && out[1] != out[3]).then_some(out)
}

/// An integer or real as f32.
pub(crate) fn number(object: &Object) -> Option<f32> {
    match object {
        Object::Integer(i) => Some(*i as f32),
        Object::Real(r) => Some(*r),
        _ => None,
    }
}
