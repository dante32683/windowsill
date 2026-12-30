//! Where the image's pixels sit on a drawing target: the one mapping between mark coordinates (image pixels) and
//! the target's own units, for input, marks, and overlays alike.

use super::model::{Point, Rect};
use windows_numerics::Matrix3x2;

/// Image pixel to target unit. A target unit is whatever the drawing context draws in: physical pixels in the
/// editor window (whose Direct2D context runs at 96 DPI), DIPs in the preview card. `per_pixel` is how many target
/// units one image pixel spans at the current zoom, and `dip_scale` how many target units one DIP spans, so
/// overlays (handles, outlines, the caret) and hit tolerances stay the same on-screen size at any zoom.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ViewMap {
    /// Where image pixel (0, 0) lands, in target units.
    pub origin: (f32, f32),
    pub per_pixel: f32,
    pub dip_scale: f32,
}

impl ViewMap {
    /// A map with `origin` and scales; a scale that isn't a positive finite number becomes 1, so the inverse is
    /// always defined.
    pub fn new(origin: (f32, f32), per_pixel: f32, dip_scale: f32) -> Self {
        let positive = |scale: f32| if scale.is_finite() && scale > 0.0 { scale } else { 1.0 };
        Self { origin, per_pixel: positive(per_pixel), dip_scale: positive(dip_scale) }
    }

    /// Fits `image` (a rectangle of image pixels, such as the crop) centered inside `area` (target units), never
    /// enlarging past `max_zoom` target units per image pixel: the editor window's layout.
    pub fn fit(image: Rect, area: Rect, max_zoom: f32, dip_scale: f32) -> Self {
        let zoom = (area.width() / image.width().max(1.0)).min(area.height() / image.height().max(1.0)).min(max_zoom);
        let zoom = if zoom.is_finite() && zoom > 0.0 { zoom } else { 1.0 };
        let origin = (
            area.left + (area.width() - image.width() * zoom) / 2.0 - image.left * zoom,
            area.top + (area.height() - image.height() * zoom) / 2.0 - image.top * zoom,
        );
        Self::new(origin, zoom, dip_scale)
    }

    /// An image point in target units.
    pub fn to_view(self, p: Point) -> Point {
        Point::new(self.origin.0 + p.x * self.per_pixel, self.origin.1 + p.y * self.per_pixel)
    }

    /// A target point (a pointer position) in image pixels.
    pub fn to_image(self, p: Point) -> Point {
        Point::new((p.x - self.origin.0) / self.per_pixel, (p.y - self.origin.1) / self.per_pixel)
    }

    pub fn rect_to_view(self, r: Rect) -> Rect {
        Rect::between(self.to_view(Point::new(r.left, r.top)), self.to_view(Point::new(r.right, r.bottom)))
    }

    /// `dips` in target units, for overlays drawn after the image transform is reset.
    pub fn dips(self, dips: f32) -> f32 {
        dips * self.dip_scale
    }

    /// `dips` in image pixels: a hit tolerance that stays the same size on screen at any zoom.
    pub fn image_length(self, dips: f32) -> f32 {
        dips * self.dip_scale / self.per_pixel
    }

    /// The transform that draws image pixels into the target, for `Painter::draw_marks`. A caller whose context
    /// already has a transform (a surface offset) multiplies this by it.
    pub fn transform(self) -> Matrix3x2 {
        Matrix3x2 { M11: self.per_pixel, M12: 0., M21: 0., M22: self.per_pixel, M31: self.origin.0, M32: self.origin.1 }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn near(a: Point, b: Point) {
        assert!((a.x - b.x).abs() < 1e-3 && (a.y - b.y).abs() < 1e-3, "{a:?} != {b:?}");
    }

    #[test]
    fn points_round_trip_at_fit_and_zoomed_with_pan() {
        let points = [Point::new(0., 0.), Point::new(12.5, 7.25), Point::new(1919., 1079.), Point::new(-3., 4000.)];
        // At fit on a 1.5x display, then zoomed 2x and 8x with the image panned off the target's origin.
        for map in [
            ViewMap::fit(Rect::new(0., 0., 1920., 1080.), Rect::new(24., 24., 1000., 700.), 3., 1.5),
            ViewMap::new((-350.5, 120.25), 2., 1.25),
            ViewMap::new((-9000., -4321.), 8., 1.),
        ] {
            for p in points {
                near(map.to_image(map.to_view(p)), p);
                near(map.to_view(map.to_image(p)), p);
            }
            // The transform the marks are drawn with agrees with the point mapping.
            let t = map.transform();
            let p = Point::new(31., 17.);
            near(Point::new(p.x * t.M11 + t.M31, p.y * t.M22 + t.M32), map.to_view(p));
        }
    }

    #[test]
    fn fit_centers_the_crop_and_never_enlarges_past_the_limit() {
        let crop = Rect::new(100., 50., 300., 150.);
        let map = ViewMap::fit(crop, Rect::new(0., 0., 400., 400.), 3., 1.);
        assert_eq!(map.per_pixel, 2.);
        near(map.to_view(Point::new(100., 50.)), Point::new(0., 100.));
        near(map.to_view(Point::new(300., 150.)), Point::new(400., 300.));
        let tiny = ViewMap::fit(Rect::new(0., 0., 10., 10.), Rect::new(0., 0., 400., 400.), 3., 1.);
        assert_eq!(tiny.per_pixel, 3.);
    }

    #[test]
    fn tolerances_stay_the_same_size_on_screen() {
        let map = ViewMap::new((0., 0.), 4., 2.);
        // 7 DIPs at 2 units per DIP is 14 units, which is 3.5 image pixels at 4 units per pixel.
        assert_eq!(map.dips(7.), 14.);
        assert_eq!(map.image_length(7.), 3.5);
        assert_eq!(ViewMap::new((0., 0.), 0., f32::NAN), ViewMap::new((0., 0.), 1., 1.));
    }
}
