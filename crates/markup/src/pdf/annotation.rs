//! One mark as a PDF annotation: its dictionary and the content of its appearance stream, in default user space, by
//! the rules in `crates/preview-card/docs/canvas.md`, section 13.2 (`/BBox` = `/Rect`, opacity only in the
//! appearance's ExtGState) and the mapping in 13.3.

use super::geometry::PageGeometry;
use super::text_picture::{self, Picture};
use crate::editor::painter::{HIGHLIGHTER_OPACITY, arrow_head};
use crate::model::{Mark, Point, Tool, mark_bounds};
use lopdf::{Dictionary, Object, StringFormat};
use std::fmt::Write;

/// The control distance that makes four cubic Béziers a circle: 4/3 (sqrt 2 - 1).
const BEZIER_CIRCLE: f32 = 0.552_284_8;
/// Room past the stroke's half width in `/Rect`, in points, so antialiased edges aren't clipped by the box.
const RECT_MARGIN: f32 = 1.0;
/// The name the highlighter's opacity goes by in the appearance's resources.
pub(crate) const STATE_NAME: &[u8] = b"G0";
/// The name a text picture goes by in the appearance's resources.
pub(crate) const IMAGE_NAME: &[u8] = b"Im0";
/// The standard font name `/DA` gives a text box, for apps that redraw it when edited (ISO 32000-1, 12.7.3.3).
const TEXT_FONT: &str = "Helv";

/// A mark ready to write: the annotation's own entries (without `/P`, `/AP`, and the per-save names), its `/Rect`
/// (also the appearance's `/BBox`), and the appearance stream's content and resources.
pub(crate) struct Built {
    pub(crate) annot: Dictionary,
    pub(crate) rect: [f32; 4],
    pub(crate) content: Vec<u8>,
    /// Stroke and fill opacity for the appearance's ExtGState, when below 1.
    pub(crate) opacity: Option<f32>,
    /// A text mark's picture, drawn by the content as `/Im0`.
    pub(crate) picture: Option<Picture>,
}

/// Builds `mark` for the page with geometry `g`, or None for a mark that draws nothing (an arrow of no length, the
/// tools that make no marks). Black out never reaches here (`super::save` refuses it).
pub(crate) fn build(mark: &Mark, g: &PageGeometry) -> Result<Option<Built>, String> {
    let Some(&first) = mark.points.first() else { return Ok(None) };
    let last = mark.points.last().copied().unwrap_or(first);
    let width = mark.thickness.max(1.0) * g.scale();
    let rgb = rgb(mark.color);
    let mut annot = Dictionary::new();
    annot.set("C", Object::Array(rgb.iter().map(|c| Object::Real(*c)).collect()));
    annot.set("BS", Object::Dictionary(Dictionary::from_iter([("W", Object::Real(width))])));
    let mut content = String::new();
    let built = match mark.tool {
        Tool::Pen | Tool::Highlighter => {
            let points: Vec<(f32, f32)> = mark.points.iter().map(|p| g.to_user(*p)).collect();
            annot.set("Subtype", Object::Name(b"Ink".to_vec()));
            let list = points.iter().flat_map(|&(x, y)| [Object::Real(x), Object::Real(y)]).collect();
            annot.set("InkList", Object::Array(vec![Object::Array(list)]));
            let highlighter = mark.tool == Tool::Highlighter;
            if highlighter {
                let _ = write!(content, "/G0 gs ");
            }
            if points.iter().all(|p| *p == points[0]) {
                // A press with no movement draws a dot, as the screen does (`Painter`).
                let _ = write!(content, "{} rg ", color(rgb));
                circle(&mut content, points[0], width / 2.0, width / 2.0);
                content.push('f');
            } else {
                let _ = write!(content, "{} RG {} w 1 J 1 j ", color(rgb), n(width));
                let _ = write!(content, "{} {} m", n(points[0].0), n(points[0].1));
                for p in &points[1..] {
                    let _ = write!(content, " {} {} l", n(p.0), n(p.1));
                }
                content.push_str(" S");
            }
            Built {
                rect: outset(bounds_of(&points), width / 2.0),
                annot,
                content: Vec::new(),
                opacity: highlighter.then_some(HIGHLIGHTER_OPACITY),
                picture: None,
            }
        }
        Tool::Arrow => {
            let Some(head) = arrow_head(first, last, mark.thickness.max(1.0)) else { return Ok(None) };
            let [a, b, base, left, right] = [first, last, head.base, head.left, head.right].map(|p| g.to_user(p));
            annot.set("Subtype", Object::Name(b"Line".to_vec()));
            annot.set("L", Object::Array([a.0, a.1, b.0, b.1].into_iter().map(Object::Real).collect()));
            annot.set("LE", Object::Array(vec![Object::Name(b"None".to_vec()), Object::Name(b"ClosedArrow".to_vec())]));
            annot.set("IC", Object::Array(rgb.iter().map(|c| Object::Real(*c)).collect()));
            let c = color(rgb);
            let _ = write!(content, "{c} RG {c} rg {} w 1 J 1 j ", n(width));
            let _ = write!(content, "{} {} m {} {} l S ", n(a.0), n(a.1), n(base.0), n(base.1));
            let _ = write!(content, "{} {} m {} {} l {} {} l h f", n(b.0), n(b.1), n(left.0), n(left.1), n(right.0), n(right.1));
            Built {
                rect: outset(bounds_of(&[a, b, left, right]), width / 2.0),
                annot,
                content: Vec::new(),
                opacity: None,
                picture: None,
            }
        }
        Tool::Rect | Tool::Oval => {
            let [x0, y0, x1, y1] = g.rect_to_user(mark_bounds(mark));
            let _ = write!(content, "{} RG {} w 1 J 1 j ", color(rgb), n(width));
            if mark.tool == Tool::Rect {
                annot.set("Subtype", Object::Name(b"Square".to_vec()));
                let _ = write!(content, "{} {} {} {} re S", n(x0), n(y0), n(x1 - x0), n(y1 - y0));
            } else {
                annot.set("Subtype", Object::Name(b"Circle".to_vec()));
                circle(&mut content, ((x0 + x1) / 2.0, (y0 + y1) / 2.0), (x1 - x0) / 2.0, (y1 - y0) / 2.0);
                content.push('S');
            }
            Built { rect: outset([x0, y0, x1, y1], width / 2.0), annot, content: Vec::new(), opacity: None, picture: None }
        }
        Tool::Text => {
            if mark.text.is_empty() {
                return Ok(None);
            }
            let picture = text_picture::render(mark, g.scale()).map_err(|e| format!("text: {}", e.message()))?;
            let b = picture.bounds;
            // The picture's unit square goes upright on the shown page: its bottom-left, bottom-right, and top-left
            // corners are the shown rectangle's.
            let origin = g.to_user(Point::new(b.left, b.bottom));
            let right = g.to_user(Point::new(b.right, b.bottom));
            let up = g.to_user(Point::new(b.left, b.top));
            let _ = write!(
                content,
                "q {} {} {} {} {} {} cm /Im0 Do Q",
                n(right.0 - origin.0),
                n(right.1 - origin.1),
                n(up.0 - origin.0),
                n(up.1 - origin.1),
                n(origin.0),
                n(origin.1)
            );
            annot.set("Subtype", Object::Name(b"FreeText".to_vec()));
            annot.set("Contents", text_string(&mark.text));
            let size = mark.thickness.max(1.0) * g.scale();
            annot.set(
                "DA",
                Object::String(format!("/{TEXT_FONT} {} Tf {} rg", n(size), color(rgb)).into_bytes(), StringFormat::Literal),
            );
            annot.set("BS", Object::Dictionary(Dictionary::from_iter([("W", Object::Integer(0))])));
            Built { rect: g.rect_to_user(b), annot, content: Vec::new(), opacity: None, picture: Some(picture) }
        }
        // A page with a Black out becomes a picture (`black_out`) and never reaches here; an annotation would only
        // cover the text.
        Tool::Blackout => return Err("a Black out can't be saved as an annotation".to_owned()),
        Tool::Crop | Tool::Dropper | Tool::Select => return Ok(None),
    };
    let rect = if built.picture.is_some() { built.rect } else { outset(built.rect, RECT_MARGIN) };
    Ok(Some(Built { rect, content: content.into_bytes(), ..built }))
}

/// A PDF text string: UTF-16BE with a byte order mark, so any script survives (ISO 32000-1, 7.9.2.2).
pub(crate) fn text_string(text: &str) -> Object {
    let mut bytes = vec![0xFE, 0xFF];
    bytes.extend(text.encode_utf16().flat_map(u16::to_be_bytes));
    Object::String(bytes, StringFormat::Hexadecimal)
}

/// 0xRRGGBB as three 0..1 components.
fn rgb(color: u32) -> [f32; 3] {
    [(color >> 16) & 255, (color >> 8) & 255, color & 255].map(|c| c as f32 / 255.0)
}

fn color(rgb: [f32; 3]) -> String {
    format!("{} {} {}", n(rgb[0]), n(rgb[1]), n(rgb[2]))
}

/// A number for a content stream: at most three decimals, with no trailing zeros.
pub(crate) fn n(value: f32) -> String {
    let value = if value.is_finite() { value } else { 0.0 };
    let text = format!("{value:.3}");
    let text = text.trim_end_matches('0').trim_end_matches('.');
    if text == "-0" { "0".to_owned() } else { text.to_owned() }
}

/// An ellipse at `center` with radii `rx` and `ry` as four Bézier curves, ending with a space (the caller paints it).
fn circle(out: &mut String, center: (f32, f32), rx: f32, ry: f32) {
    let (cx, cy) = center;
    let (kx, ky) = (rx * BEZIER_CIRCLE, ry * BEZIER_CIRCLE);
    let _ = write!(out, "{} {} m ", n(cx + rx), n(cy));
    for [(x1, y1), (x2, y2), (x3, y3)] in [
        [(cx + rx, cy + ky), (cx + kx, cy + ry), (cx, cy + ry)],
        [(cx - kx, cy + ry), (cx - rx, cy + ky), (cx - rx, cy)],
        [(cx - rx, cy - ky), (cx - kx, cy - ry), (cx, cy - ry)],
        [(cx + kx, cy - ry), (cx + rx, cy - ky), (cx + rx, cy)],
    ] {
        let _ = write!(out, "{} {} {} {} {} {} c ", n(x1), n(y1), n(x2), n(y2), n(x3), n(y3));
    }
}

fn bounds_of(points: &[(f32, f32)]) -> [f32; 4] {
    points.iter().fold([f32::MAX, f32::MAX, f32::MIN, f32::MIN], |[a, b, c, d], &(x, y)| [a.min(x), b.min(y), c.max(x), d.max(y)])
}

fn outset(r: [f32; 4], by: f32) -> [f32; 4] {
    [r[0] - by, r[1] - by, r[2] + by, r[3] + by]
}
