//! The device-neutral drawing: marks in image pixels under the caller's transform, and the editing overlays
//! (pending crop, selection, caret) at fixed DIP sizes. It draws into any Direct2D device context made from its
//! factory: the editor window's swap chain, a WIC bitmap on the save worker, and later the preview card's surface.

use super::layer::Layer;
use super::model::{self, Mark, Model, Point, Rect, Tool};
use super::view_map::ViewMap;
use windows::{
    Win32::Graphics::{
        Direct2D::{
            Common::{
                D2D_RECT_F, D2D1_COLOR_F, D2D1_FIGURE_BEGIN_FILLED, D2D1_FIGURE_BEGIN_HOLLOW, D2D1_FIGURE_END_CLOSED,
                D2D1_FIGURE_END_OPEN,
            },
            *,
        },
        DirectWrite::{
            DWRITE_FACTORY_TYPE_SHARED, DWRITE_FONT_STRETCH_NORMAL, DWRITE_FONT_STYLE_NORMAL, DWRITE_FONT_WEIGHT_NORMAL,
            DWRITE_HIT_TEST_METRICS, DWRITE_MEASURING_MODE_NATURAL, DWRITE_TEXT_METRICS, DWRITE_WORD_WRAPPING_NO_WRAP,
            DWriteCreateFactory, IDWriteFactory, IDWriteTextFormat, IDWriteTextLayout,
        },
    },
    core::{Result, w},
};
use windows_numerics::{Matrix3x2, Vector2};

/// A layout box no text mark can fill, so DirectWrite never wraps or clips it.
const UNBOUNDED_TEXT: f32 = 100_000.;
/// Highlighter strokes are painted opaque into a layer that is then blended at this opacity.
pub(crate) const HIGHLIGHTER_OPACITY: f32 = 0.35;
/// An arrowhead is five stroke widths long (and as wide), never longer than the arrow, so it grows and shrinks
/// with the weight. A fixed floor (16 px until 2026-11-23) gave Thin and Medium arrows the same head.
const ARROW_HEAD_PER_WIDTH: f32 = 5.0;
const BLACK: u32 = 0x000000;
const WHITE: u32 = 0xffffff;
/// How dark the image gets outside a pending crop (alpha of black).
const CROP_SHADE: f32 = 0.55;
/// Width of the accent outline around a crop or selected mark, in DIPs.
pub(crate) const OUTLINE_DIP: f32 = 1.5;
/// Half of a selection handle's 8-DIP tile, the editor's existing handle size.
const HANDLE_HALF_DIP: f32 = 4.0;
/// The text caret's width in target units (the editor window's pixels, as it has always been drawn).
const CARET_WIDTH: f32 = 1.5;

/// A new single-threaded Direct2D factory, for a `Painter` and the contexts it draws into.
pub fn d2d_factory() -> Result<ID2D1Factory1> {
    unsafe { D2D1CreateFactory(D2D1_FACTORY_TYPE_SINGLE_THREADED, None) }
}

/// The factories and the shared round stroke the marks are drawn with. Geometry and stroke styles belong to a
/// factory, so every context `draw_marks` is given must come from `factory()`.
pub struct Painter {
    factory: ID2D1Factory1,
    pub(crate) write: IDWriteFactory,
    stroke: ID2D1StrokeStyle1,
}

impl Painter {
    pub fn new(factory: ID2D1Factory1) -> Result<Self> {
        unsafe {
            let stroke = factory.CreateStrokeStyle(
                &D2D1_STROKE_STYLE_PROPERTIES1 {
                    startCap: D2D1_CAP_STYLE_ROUND,
                    endCap: D2D1_CAP_STYLE_ROUND,
                    dashCap: D2D1_CAP_STYLE_ROUND,
                    lineJoin: D2D1_LINE_JOIN_ROUND,
                    ..Default::default()
                },
                None,
            )?;
            Ok(Self { factory, write: DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED)?, stroke })
        }
    }

    pub fn factory(&self) -> &ID2D1Factory1 {
        &self.factory
    }

    /// Draws `model`'s marks, then `live` (a stroke in progress or the open text), clipped to the crop, in image
    /// pixels under the context's current transform.
    pub fn draw_marks(&self, dc: &ID2D1DeviceContext, model: &Model, live: Option<&Mark>) -> Result<()> {
        unsafe {
            dc.PushAxisAlignedClip(&rect(model.crop), D2D1_ANTIALIAS_MODE_ALIASED);
            let result = model.marks.iter().chain(live).try_for_each(|mark| self.draw_mark(dc, mark, model.crop));
            dc.PopAxisAlignedClip();
            result
        }
    }

    /// The area a text mark's letters cover, in image coordinates.
    pub fn text_bounds(&self, mark: &Mark) -> Result<Rect> {
        let at = mark.points.first().copied().unwrap_or_default();
        unsafe {
            let format = self.text_format(mark.thickness.max(1.0))?;
            let text: Vec<u16> = mark.text.encode_utf16().collect();
            let layout = self.write.CreateTextLayout(&text, &format, UNBOUNDED_TEXT, UNBOUNDED_TEXT)?;
            let mut metrics = DWRITE_TEXT_METRICS::default();
            layout.GetMetrics(&mut metrics)?;
            Ok(Rect::new(at.x, at.y, at.x + metrics.widthIncludingTrailingWhitespace, at.y + metrics.height))
        }
    }

    /// Segoe UI at `size`, never wrapping: a crop hides existing text, it must not reflow it into a different
    /// annotation.
    fn text_format(&self, size: f32) -> Result<IDWriteTextFormat> {
        unsafe {
            let format = self.write.CreateTextFormat(
                w!("Segoe UI"),
                None,
                DWRITE_FONT_WEIGHT_NORMAL,
                DWRITE_FONT_STYLE_NORMAL,
                DWRITE_FONT_STRETCH_NORMAL,
                size,
                w!("en-us"),
            )?;
            format.SetWordWrapping(DWRITE_WORD_WRAPPING_NO_WRAP)?;
            Ok(format)
        }
    }

    fn draw_mark(&self, dc: &ID2D1DeviceContext, mark: &Mark, crop: Rect) -> Result<()> {
        let Some(first) = mark.points.first().copied() else { return Ok(()) };
        let last = mark.points.last().copied().unwrap_or(first);
        let thickness = mark.thickness.max(1.0);
        unsafe {
            let brush =
                dc.CreateSolidColorBrush(&color(if mark.tool == Tool::Blackout { BLACK } else { mark.color }, 1.), None)?;
            let bounds = D2D_RECT_F {
                left: first.x.min(last.x),
                top: first.y.min(last.y),
                right: first.x.max(last.x),
                bottom: first.y.max(last.y),
            };
            match mark.tool {
                Tool::Pen | Tool::Highlighter => {
                    if mark.tool == Tool::Highlighter {
                        // Paint the whole stroke opaque into a layer, then composite once. Crossings retain one opacity.
                        dc.PushLayer(
                            &D2D1_LAYER_PARAMETERS1 {
                                contentBounds: rect(crop),
                                maskAntialiasMode: D2D1_ANTIALIAS_MODE_PER_PRIMITIVE,
                                maskTransform: Matrix3x2::identity(),
                                opacity: HIGHLIGHTER_OPACITY,
                                ..Default::default()
                            },
                            None,
                        );
                    }
                    // A press with no movement yet has no segments, and Direct2D can't draw an empty figure.
                    if mark.points.iter().all(|p| p.x == first.x && p.y == first.y) {
                        dc.FillEllipse(
                            &D2D1_ELLIPSE { point: vector(first), radiusX: thickness / 2.0, radiusY: thickness / 2.0 },
                            &brush,
                        );
                    } else {
                        let path = self.factory.CreatePathGeometry()?;
                        let sink = path.Open()?;
                        sink.BeginFigure(vector(first), D2D1_FIGURE_BEGIN_HOLLOW);
                        let points: Vec<_> = mark.points.iter().skip(1).map(|p| vector(*p)).collect();
                        sink.AddLines(&points);
                        sink.EndFigure(D2D1_FIGURE_END_OPEN);
                        sink.Close()?;
                        dc.DrawGeometry(&path, &brush, thickness, &self.stroke);
                    }
                    if mark.tool == Tool::Highlighter {
                        dc.PopLayer();
                    }
                }
                Tool::Arrow => {
                    if let Some(head) = arrow_head(first, last, thickness) {
                        dc.DrawLine(vector(first), vector(head.base), &brush, thickness, &self.stroke);
                        let triangle = self.factory.CreatePathGeometry()?;
                        let sink = triangle.Open()?;
                        sink.BeginFigure(vector(last), D2D1_FIGURE_BEGIN_FILLED);
                        sink.AddLines(&[vector(head.left), vector(head.right)]);
                        sink.EndFigure(D2D1_FIGURE_END_CLOSED);
                        sink.Close()?;
                        dc.FillGeometry(&triangle, &brush, None);
                    }
                }
                Tool::Rect => dc.DrawRectangle(&bounds, &brush, thickness, &self.stroke),
                Tool::Oval => dc.DrawEllipse(
                    &D2D1_ELLIPSE {
                        point: Vector2 { X: (bounds.left + bounds.right) / 2.0, Y: (bounds.top + bounds.bottom) / 2.0 },
                        radiusX: (bounds.right - bounds.left) / 2.0,
                        radiusY: (bounds.bottom - bounds.top) / 2.0,
                    },
                    &brush,
                    thickness,
                    &self.stroke,
                ),
                Tool::Blackout => dc.FillRectangle(&bounds, &brush),
                Tool::Text => {
                    let format = self.text_format(thickness)?;
                    let text: Vec<_> = mark.text.encode_utf16().collect();
                    dc.DrawText(
                        &text,
                        &format,
                        &D2D_RECT_F {
                            left: first.x,
                            top: first.y,
                            right: crop.right.max(first.x + 1.0),
                            bottom: crop.bottom.max(first.y + thickness),
                        },
                        &brush,
                        D2D1_DRAW_TEXT_OPTIONS_NONE,
                        DWRITE_MEASURING_MODE_NATURAL,
                    );
                }
                Tool::Crop | Tool::Dropper | Tool::Select => {}
            }
            Ok(())
        }
    }

    /// Draws `layer`'s editing aids over the picture: the shade and handles of a pending crop, the selected mark's
    /// outline and handles, and the text caret. They are drawn in target units at fixed DIP sizes through `view`,
    /// so the caller resets the image transform first. `accent` (0xRRGGBB) colors the outlines.
    pub fn draw_overlays(&self, dc: &ID2D1DeviceContext, layer: &Layer, view: ViewMap, accent: u32) -> Result<()> {
        unsafe {
            if let Some(r) = layer.pending {
                let v = layer.model.crop;
                let shade = dc.CreateSolidColorBrush(&color(BLACK, CROP_SHADE), None)?;
                for r in [
                    Rect { bottom: r.top, ..v },
                    Rect { top: r.bottom, ..v },
                    Rect { top: r.top, bottom: r.bottom, right: r.left, ..v },
                    Rect { top: r.top, bottom: r.bottom, left: r.right, ..v },
                ] {
                    dc.FillRectangle(&rect(view.rect_to_view(r)), &shade);
                }
                let white = dc.CreateSolidColorBrush(&color(WHITE, 1.), None)?;
                let outline = dc.CreateSolidColorBrush(&color(accent, 1.), None)?;
                dc.DrawRectangle(&rect(view.rect_to_view(r)), &outline, view.dips(OUTLINE_DIP), None);
                for (_, p) in model::crop_handles(r) {
                    draw_handle(dc, view.to_view(p), view, &white, &outline);
                }
            }
            if let Some(i) = layer.selected {
                let bounds = layer.mark_box(i, self);
                let mark = &layer.model.marks[i];
                let white = dc.CreateSolidColorBrush(&color(WHITE, 1.), None)?;
                let outline = dc.CreateSolidColorBrush(&color(accent, 1.), None)?;
                if mark.tool != Tool::Arrow {
                    dc.DrawRectangle(&rect(view.rect_to_view(bounds)), &outline, view.dips(OUTLINE_DIP), None);
                }
                for (_, p) in model::mark_handles(mark, bounds) {
                    draw_handle(dc, view.to_view(p), view, &white, &outline);
                }
            }
            if let Some(t) = &layer.text {
                let format = self.text_format(t.size)?;
                let wide: Vec<u16> = t.edit.text.encode_utf16().collect();
                let layout = self.write.CreateTextLayout(&wide, &format, layer.model.full.width().max(1.), UNBOUNDED_TEXT)?;
                if t.edit.all {
                    let tint = dc.CreateSolidColorBrush(&color(accent, sill::chips::SELECTION_ALPHA as f32), None)?;
                    for line in selected_lines(&layout, wide.len() as u32)? {
                        let (left, top) = (t.at.x + line.left, t.at.y + line.top);
                        let selected = Rect::new(left, top, left + line.width, top + line.height);
                        dc.FillRectangle(&rect(view.rect_to_view(selected)), &tint);
                    }
                }
                let pos = t.edit.text[..t.edit.cursor].encode_utf16().count() as u32;
                let (mut x, mut y, mut metric) = (0., 0., DWRITE_HIT_TEST_METRICS::default());
                layout.HitTestTextPosition(pos, false, &mut x, &mut y, &mut metric)?;
                let caret = dc.CreateSolidColorBrush(&color(t.color, 1.), None)?;
                let top = view.to_view(Point::new(t.at.x + x, t.at.y + y));
                let bottom = view.to_view(Point::new(t.at.x + x, t.at.y + y + metric.height.max(t.size)));
                dc.DrawLine(vector(top), vector(bottom), &caret, CARET_WIDTH, None);
            }
        }
        Ok(())
    }
}

/// Where the first `length` UTF-16 units of `layout` lie, one box per line (DirectWrite's `HitTestTextRange`, in the
/// layout's own units): the highlight of text Ctrl+A selected.
fn selected_lines(layout: &IDWriteTextLayout, length: u32) -> Result<Vec<DWRITE_HIT_TEST_METRICS>> {
    let mut count = 0;
    // SAFETY: the first call only counts the boxes (it fails with E_NOT_SUFFICIENT_BUFFER when there are any); the
    // second writes at most `count` metrics into a buffer that long, which outlives the call.
    unsafe {
        if layout.HitTestTextRange(0, length, 0.0, 0.0, None, &mut count).is_ok() {
            return Ok(Vec::new());
        }
        let mut lines = vec![DWRITE_HIT_TEST_METRICS::default(); count as usize];
        layout.HitTestTextRange(0, length, 0.0, 0.0, Some(&mut lines), &mut count)?;
        lines.truncate(count as usize);
        Ok(lines)
    }
}

/// Handles are the same everywhere: a white tile with an accent edge, so they show on light and dark images.
/// `at` is in target units.
unsafe fn draw_handle(
    dc: &ID2D1DeviceContext,
    at: Point,
    view: ViewMap,
    fill: &ID2D1SolidColorBrush,
    edge: &ID2D1SolidColorBrush,
) {
    let half = view.dips(HANDLE_HALF_DIP);
    let rect = D2D_RECT_F { left: at.x - half, top: at.y - half, right: at.x + half, bottom: at.y + half };
    // The suite's control radius on an 8-DIP tile makes the handle a circle.
    let radius = view.dips(sill::shape::CONTROL_RADIUS);
    let tile = D2D1_ROUNDED_RECT { rect, radiusX: radius, radiusY: radius };
    unsafe {
        dc.FillRoundedRectangle(&tile, fill);
        dc.DrawRoundedRectangle(&tile, edge, view.dips(1.), None);
    }
}

/// An arrow's filled head: the shaft ends at `base`, and the triangle is `base`'s two corners and the tip.
pub(crate) struct ArrowHead {
    pub(crate) base: Point,
    pub(crate) left: Point,
    pub(crate) right: Point,
}

/// The head of an arrow from `first` to `last` drawn `thickness` wide, or None for an arrow of no length. The screen
/// and the PDF writer (`crate::pdf`) both draw from it, so they can't disagree.
pub(crate) fn arrow_head(first: Point, last: Point, thickness: f32) -> Option<ArrowHead> {
    let (dx, dy) = (last.x - first.x, last.y - first.y);
    let length = dx.hypot(dy);
    if length <= 0.0 {
        return None;
    }
    let (ux, uy) = (dx / length, dy / length);
    let head = (thickness * ARROW_HEAD_PER_WIDTH).min(length);
    let half = head * 0.5;
    let base = Point { x: last.x - ux * head, y: last.y - uy * head };
    Some(ArrowHead {
        base,
        left: Point { x: base.x - uy * half, y: base.y + ux * half },
        right: Point { x: base.x + uy * half, y: base.y - ux * half },
    })
}

fn vector(p: Point) -> Vector2 {
    Vector2 { X: p.x, Y: p.y }
}

pub(crate) fn rect(r: Rect) -> D2D_RECT_F {
    D2D_RECT_F { left: r.left, top: r.top, right: r.right, bottom: r.bottom }
}

/// 0xRRGGBB at `alpha`, as Direct2D takes it.
pub(crate) fn color(rgb: u32, alpha: f32) -> D2D1_COLOR_F {
    D2D1_COLOR_F {
        r: ((rgb >> 16) & 255) as f32 / 255.0,
        g: ((rgb >> 8) & 255) as f32 / 255.0,
        b: (rgb & 255) as f32 / 255.0,
        a: alpha,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn head_length(thickness: f32) -> f32 {
        let (first, last) = (Point { x: 0.0, y: 0.0 }, Point { x: 500.0, y: 0.0 });
        let head = arrow_head(first, last, thickness).unwrap();
        last.x - head.base.x
    }

    #[test]
    fn each_weight_gets_a_head_in_proportion() {
        // Thin, Medium, and Thick lines (2, 4, and 8 px) get 10, 20, and 40 px heads, not one size for the
        // two thinner ones (hand check, 2026-11-23).
        assert_eq!(head_length(2.0), 10.0);
        assert_eq!(head_length(4.0), 20.0);
        assert_eq!(head_length(8.0), 40.0);
    }

    #[test]
    fn a_head_is_never_longer_than_its_arrow() {
        let head = arrow_head(Point { x: 0.0, y: 0.0 }, Point { x: 6.0, y: 0.0 }, 8.0).unwrap();
        assert_eq!(head.base.x, 0.0);
    }
}
