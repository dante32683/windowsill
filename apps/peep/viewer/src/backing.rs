//! A light checkerboard behind transparent pictures whose visible pixels are mostly dark: black icons, logos, and
//! line art on transparency nearly vanish on the dark card otherwise. The choice is made once per picture from an
//! even grid of samples (`MAX_SAMPLES`) of its first decoded bitmap; everything else draws straight onto the card as
//! before. The look (`style::BACKING_*`) and the thresholds here were picked on 2026-11-16, open to
//! adjustment.

use crate::style;
use windows::{
    Win32::Graphics::{
        Direct2D::{
            Common::{D2D_RECT_F, D2D_SIZE_U, D2D1_ALPHA_MODE_PREMULTIPLIED, D2D1_COLOR_F, D2D1_PIXEL_FORMAT},
            D2D1_BITMAP_BRUSH_PROPERTIES1, D2D1_BITMAP_OPTIONS_NONE, D2D1_BITMAP_PROPERTIES1, D2D1_EXTEND_MODE_WRAP,
            D2D1_INTERPOLATION_MODE_NEAREST_NEIGHBOR, ID2D1DeviceContext,
        },
        Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM,
    },
    core::Result,
};
use windows_numerics::Matrix3x2;

/// At most this many pixels are looked at, on an even grid: enough to put the dark share within about a percentage
/// point (the binomial standard error at 50% is sqrt(0.25 / 4096), 0.8%), in well under a millisecond.
pub(crate) const MAX_SAMPLES: u64 = 4096;
/// A sample at least this opaque (of 255) is visible; one below it is transparency.
const VISIBLE_ALPHA: u8 = 128;
/// The share of transparent samples a picture needs before a backing can show anywhere; below it the picture is
/// opaque but for antialiased edges.
const MIN_TRANSPARENT_SHARE: f32 = 0.01;
/// A visible sample is dark when its contrast with the card is under 2:1 (the WCAG 2 contrast ratio, (L1 + 0.05) /
/// (L2 + 0.05) of relative luminances). Against `style::CARD` that is sRGB gray 77 and below: the range the
/// 2026-11-13 prior-art test found barely legible.
const DARK_CONTRAST: f32 = 2.0;
/// The backing shows when more than this share of the visible samples is dark ("mostly dark").
const DARK_SHARE: f32 = 0.5;
/// WCAG 2's flare term in the contrast ratio.
const CONTRAST_FLARE: f32 = 0.05;
const BGRA_BYTES_PER_PIXEL: usize = 4;

/// sRGB-encoded 0..1 to linear light (IEC 61966-2-1).
fn linear(c: f32) -> f32 {
    if c <= 0.04045 { c / 12.92 } else { ((c + 0.055) / 1.055).powf(2.4) }
}

fn luminance(r: f32, g: f32, b: f32) -> f32 {
    0.2126 * linear(r) + 0.7152 * linear(g) + 0.0722 * linear(b)
}

/// The relative luminance below which a pixel is dark on the card (`DARK_CONTRAST`).
fn dark_below() -> f32 {
    let D2D1_COLOR_F { r, g, b, .. } = style::CARD;
    DARK_CONTRAST * (luminance(r, g, b) + CONTRAST_FLARE) - CONTRAST_FLARE
}

/// The step between samples on each side of a `width` x `height` picture, so at most `MAX_SAMPLES` are taken.
pub(crate) fn sample_step(width: u32, height: u32) -> u32 {
    let pixels = u64::from(width) * u64::from(height);
    ((pixels as f64 / MAX_SAMPLES as f64).sqrt().ceil() as u32).max(1)
}

/// Whether premultiplied BGRA samples call for the backing: some real transparency, and mostly dark visible pixels.
pub(crate) fn wants(samples: impl IntoIterator<Item = [u8; 4]>) -> bool {
    let limit = dark_below();
    let (mut total, mut clear, mut visible, mut dark) = (0u32, 0u32, 0u32, 0u32);
    for [b, g, r, a] in samples {
        total += 1;
        if a < VISIBLE_ALPHA {
            clear += 1;
            continue;
        }
        visible += 1;
        // Undo the premultiplication to get the color the pixel shows.
        let straight = |c: u8| f32::from(c) / f32::from(a);
        if luminance(straight(r), straight(g), straight(b)) < limit {
            dark += 1;
        }
    }
    total > 0 && clear as f32 >= MIN_TRANSPARENT_SHARE * total as f32 && visible > 0 && dark as f32 > DARK_SHARE * visible as f32
}

/// `wants` over a whole premultiplied BGRA buffer of `width` x `height` with rows `stride` bytes apart.
pub(crate) fn wants_buffer(pixels: &[u8], width: u32, height: u32, stride: usize) -> bool {
    let step = sample_step(width, height) as usize;
    let samples = (0..height as usize).step_by(step).flat_map(|y| {
        (0..width as usize).step_by(step).filter_map(move |x| {
            let at = y * stride + x * BGRA_BYTES_PER_PIXEL;
            pixels.get(at..at + BGRA_BYTES_PER_PIXEL).map(|p| [p[0], p[1], p[2], p[3]])
        })
    });
    wants(samples)
}

fn bgra(c: D2D1_COLOR_F) -> [u8; 4] {
    let byte = |v: f32| (v.clamp(0.0, 1.0) * 255.0).round() as u8;
    [byte(c.b), byte(c.g), byte(c.r), 255]
}

/// Fills `area` with the checkerboard, its squares aligned to the area's top-left corner so they move with a pan.
pub(crate) fn draw(dc: &ID2D1DeviceContext, area: D2D_RECT_F) -> Result<()> {
    let (light, dark) = (bgra(style::BACKING_LIGHT), bgra(style::BACKING_DARK));
    // Two by two pixels, one per square, repeated by the brush and scaled to `BACKING_SQUARE` DIPs each.
    let pattern: Vec<u8> = [light, dark, dark, light].concat();
    let properties = D2D1_BITMAP_PROPERTIES1 {
        pixelFormat: D2D1_PIXEL_FORMAT { format: DXGI_FORMAT_B8G8R8A8_UNORM, alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED },
        dpiX: style::DIPS_PER_INCH,
        dpiY: style::DIPS_PER_INCH,
        bitmapOptions: D2D1_BITMAP_OPTIONS_NONE,
        ..Default::default()
    };
    let brush_properties = D2D1_BITMAP_BRUSH_PROPERTIES1 {
        extendModeX: D2D1_EXTEND_MODE_WRAP,
        extendModeY: D2D1_EXTEND_MODE_WRAP,
        interpolationMode: D2D1_INTERPOLATION_MODE_NEAREST_NEIGHBOR,
    };
    let square = style::BACKING_SQUARE;
    // SAFETY: drawing calls on the context of the open drawing session; `pattern` holds the 2 rows of 8 bytes the
    // bitmap is given and outlives the call, which copies it.
    unsafe {
        let bitmap = dc.CreateBitmap(
            D2D_SIZE_U { width: 2, height: 2 },
            Some(pattern.as_ptr().cast()),
            2 * BGRA_BYTES_PER_PIXEL as u32,
            &properties,
        )?;
        let brush = dc.CreateBitmapBrush(&bitmap, Some(&brush_properties), None)?;
        brush.SetTransform(&(Matrix3x2::scale(square, square) * Matrix3x2::translation(area.left, area.top)));
        dc.FillRectangle(&area, &brush);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const CLEAR: [u8; 4] = [0, 0, 0, 0];
    const BLACK: [u8; 4] = [0, 0, 0, 255];
    const WHITE: [u8; 4] = [255, 255, 255, 255];

    fn mix(parts: &[([u8; 4], usize)]) -> Vec<[u8; 4]> {
        parts.iter().flat_map(|(pixel, n)| std::iter::repeat_n(*pixel, *n)).collect()
    }

    #[test]
    fn black_art_on_transparency_gets_the_backing() {
        assert!(wants(mix(&[(BLACK, 30), (CLEAR, 70)])));
        // Dark gray as dim as gray 70 still vanishes on the card; gray 90 reads.
        assert!(wants(mix(&[([70, 70, 70, 255], 30), (CLEAR, 70)])));
        assert!(!wants(mix(&[([90, 90, 90, 255], 30), (CLEAR, 70)])));
    }

    #[test]
    fn light_art_opaque_pictures_and_empty_ones_keep_the_card() {
        assert!(!wants(mix(&[(WHITE, 30), (CLEAR, 70)])));
        assert!(!wants(mix(&[(BLACK, 100)])), "an opaque black picture covers its backing anyway");
        assert!(!wants(mix(&[(CLEAR, 100)])), "nothing visible");
        assert!(!wants([]));
        // Mostly light with a dark outline: readable as is.
        assert!(!wants(mix(&[(WHITE, 40), (BLACK, 20), (CLEAR, 40)])));
    }

    #[test]
    fn premultiplied_colors_are_judged_by_the_color_they_show() {
        // White at half alpha is stored as 128s: still white, not dark gray.
        assert!(!wants(mix(&[([128, 128, 128, 128], 30), (CLEAR, 70)])));
    }

    #[test]
    fn the_grid_samples_whole_buffers_within_the_budget() {
        assert_eq!(sample_step(64, 64), 1);
        assert_eq!(sample_step(65, 64), 2);
        let (w, h) = (4000u32, 3000u32);
        let step = u64::from(sample_step(w, h));
        assert!(u64::from(w).div_ceil(step) * u64::from(h).div_ceil(step) <= MAX_SAMPLES);
        // A 4 x 4 picture: the left half black, the right half clear.
        let mut pixels = Vec::new();
        for _ in 0..4 {
            pixels.extend_from_slice(&[BLACK, BLACK, CLEAR, CLEAR].concat());
        }
        assert!(wants_buffer(&pixels, 4, 4, 16));
    }
}
