//! How the card's text, buttons, rim, and progress tracks are painted with Direct2D and DirectWrite.
//! `card.rs` decides when; this file knows how.

use crate::surface::painted_brush;
use crate::view::{BUTTON, BUTTON_INSET, PADDING};
use sill::palette::Rgba;
use sill::shape::{WINDOW_RADIUS, nested_radius};
use windows::{
    UI::Composition::{CompositionBrush, CompositionGraphicsDevice, Compositor},
    Win32::Graphics::{
        Direct2D::{
            Common::{D2D_RECT_F, D2D1_COLOR_F},
            D2D1_DRAW_TEXT_OPTIONS_NONE, D2D1_ROUNDED_RECT, ID2D1DeviceContext,
        },
        DirectWrite::{
            DWRITE_FACTORY_TYPE_SHARED, DWRITE_FONT_STRETCH_NORMAL, DWRITE_FONT_STYLE_NORMAL,
            DWRITE_FONT_WEIGHT, DWRITE_FONT_WEIGHT_NORMAL, DWRITE_FONT_WEIGHT_SEMI_BOLD,
            DWRITE_MEASURING_MODE_NATURAL, DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
            DWRITE_TEXT_ALIGNMENT_CENTER, DWRITE_TEXT_METRICS, DWRITE_TRIMMING,
            DWRITE_TRIMMING_GRANULARITY_CHARACTER, DWRITE_WORD_WRAPPING_NO_WRAP,
            DWriteCreateFactory, IDWriteFactory, IDWriteTextFormat,
        },
    },
    core::{HSTRING, Result, w},
};

// Notify Banners' smoke theme title (14, weight 600), in apps/banners/assets/themes/smoke.json.
pub(crate) const TITLE_FONT_DIP: f32 = 14.0;
pub(crate) const TITLE_WEIGHT: DWRITE_FONT_WEIGHT = DWRITE_FONT_WEIGHT_SEMI_BOLD;
pub(crate) const TITLE_INK: f32 = 0.96; // Glimpse tip.rs ink.
// Glimpse's badge and failure-strip text size; the smoke theme's body color is white at 85%.
pub(crate) const DETAIL_FONT_DIP: f32 = 12.0;
pub(crate) const DETAIL_INK: f32 = 0.85;
/// A row's name is the badge text size at the title's ink; its second line is a point smaller and dimmer.
pub(crate) const ROW_NAME_FONT_DIP: f32 = 12.0;
pub(crate) const ROW_DETAIL_FONT_DIP: f32 = 11.0;
pub(crate) const ROW_DETAIL_INK: f32 = 0.65;
pub(crate) const TEXT_FONT: &str = "Segoe UI Variable Text"; // Glimpse's badge font and the smoke theme's family.
pub(crate) const BUTTON_FONT: &str = "Segoe UI Semibold"; // Glimpse's text button ("T").
/// Fluent's button text size (14), the same as the card title, so the button never outranks the title.
/// Glimpse's ButtonPainter uses 15 for its one-letter "T" glyph, not for a word.
pub(crate) const BUTTON_FONT_DIP: f32 = 14.0;
pub(crate) const TRACK_HEIGHT_DIP: f32 = 4.0;
pub(crate) const TRACK_RADIUS_DIP: f32 = TRACK_HEIGHT_DIP / 2.0;
pub(crate) const TRACK_OPACITY: f32 = 0.22;
pub(crate) const TRACK_BOTTOM_DIP: f32 = BUTTON_INSET as f32;
// D2D normalized color components divide an 8-bit channel by its maximum.
pub(crate) const CHANNEL_MAX: f32 = u8::MAX as f32;
// Glimpse ButtonPainter's black backing alpha, retained for the Undo/Cancel text buttons.
pub(crate) const BUTTON_BACKING_ALPHA: f32 = 0.62;

pub(crate) struct ButtonPainter<'a> {
    pub(crate) compositor: &'a Compositor,
    pub(crate) device: &'a CompositionGraphicsDevice,
    pub(crate) scale: f64,
}

impl ButtonPainter<'_> {
    /// A button `width` pixels wide with `text` centered on Glimpse's black backing.
    pub(crate) fn paint(&self, font: &str, text: &str, width: f64) -> Result<CompositionBrush> {
        let width32 = width as f32;
        let scale = self.scale as f32;
        painted_brush(
            self.compositor,
            self.device,
            width,
            BUTTON * self.scale,
            |dc| unsafe {
                let black = dc.CreateSolidColorBrush(
                    &D2D1_COLOR_F {
                        r: 0.0,
                        g: 0.0,
                        b: 0.0,
                        a: BUTTON_BACKING_ALPHA,
                    },
                    None,
                )?;
                let white = dc.CreateSolidColorBrush(
                    &D2D1_COLOR_F {
                        r: 1.0,
                        g: 1.0,
                        b: 1.0,
                        a: 1.0,
                    },
                    None,
                )?;
                let whole = D2D_RECT_F {
                    left: 0.0,
                    top: 0.0,
                    right: width32,
                    bottom: BUTTON as f32 * scale,
                };
                let radius = nested_radius(WINDOW_RADIUS, (PADDING + BUTTON_INSET) as f32) * scale;
                dc.FillRoundedRectangle(
                    &D2D1_ROUNDED_RECT {
                        rect: whole,
                        radiusX: radius,
                        radiusY: radius,
                    },
                    &black,
                );
                let factory: IDWriteFactory = DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED)?;
                let format = factory.CreateTextFormat(
                    &HSTRING::from(font),
                    None,
                    DWRITE_FONT_WEIGHT_NORMAL,
                    DWRITE_FONT_STYLE_NORMAL,
                    DWRITE_FONT_STRETCH_NORMAL,
                    BUTTON_FONT_DIP * scale,
                    w!("en-us"),
                )?;
                format.SetTextAlignment(DWRITE_TEXT_ALIGNMENT_CENTER)?;
                format.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_CENTER)?;
                let text: Vec<u16> = text.encode_utf16().collect();
                dc.DrawText(
                    &text,
                    &format,
                    &whole,
                    &white,
                    D2D1_DRAW_TEXT_OPTIONS_NONE,
                    DWRITE_MEASURING_MODE_NATURAL,
                );
                Ok(())
            },
        )
    }
}

/// One line's look: size, weight, and ink.
pub(crate) struct Style {
    pub(crate) font_dip: f32,
    pub(crate) weight: DWRITE_FONT_WEIGHT,
    pub(crate) ink: f32,
}
pub(crate) const TITLE: Style = Style {
    font_dip: TITLE_FONT_DIP,
    weight: TITLE_WEIGHT,
    ink: TITLE_INK,
};
pub(crate) const DETAIL: Style = Style {
    font_dip: DETAIL_FONT_DIP,
    weight: DWRITE_FONT_WEIGHT_NORMAL,
    ink: DETAIL_INK,
};
pub(crate) const ROW_NAME: Style = Style {
    font_dip: ROW_NAME_FONT_DIP,
    weight: DWRITE_FONT_WEIGHT_NORMAL,
    ink: TITLE_INK,
};
pub(crate) const ROW_DETAIL: Style = Style {
    font_dip: ROW_DETAIL_FONT_DIP,
    weight: DWRITE_FONT_WEIGHT_NORMAL,
    ink: ROW_DETAIL_INK,
};

pub(crate) fn text_format(
    factory: &IDWriteFactory,
    style: &Style,
    scale: f32,
) -> Result<IDWriteTextFormat> {
    unsafe {
        let format = factory.CreateTextFormat(
            &HSTRING::from(TEXT_FONT),
            None,
            style.weight,
            DWRITE_FONT_STYLE_NORMAL,
            DWRITE_FONT_STRETCH_NORMAL,
            style.font_dip * scale,
            w!("en-us"),
        )?;
        // Hard line breaks in codec errors are removed before this; long lines end in an ellipsis.
        format.SetWordWrapping(DWRITE_WORD_WRAPPING_NO_WRAP)?;
        let trim = DWRITE_TRIMMING {
            granularity: DWRITE_TRIMMING_GRANULARITY_CHARACTER,
            ..Default::default()
        };
        format.SetTrimming(&trim, &factory.CreateEllipsisTrimmingSign(&format)?)?;
        Ok(format)
    }
}

/// Smoke's hairline rim around a card of `w` by `h` pixels, faded by the sprite's opacity.
pub(crate) fn paint_rim(
    compositor: &Compositor,
    device: &CompositionGraphicsDevice,
    color: Rgba,
    w: f64,
    h: f64,
    scale: f64,
) -> Result<CompositionBrush> {
    painted_brush(compositor, device, w, h, |dc| unsafe {
        let brush = dc.CreateSolidColorBrush(
            &D2D1_COLOR_F {
                r: f32::from(color.r) / CHANNEL_MAX,
                g: f32::from(color.g) / CHANNEL_MAX,
                b: f32::from(color.b) / CHANNEL_MAX,
                a: 1.0,
            },
            None,
        )?;
        let half = 0.5 * scale as f32;
        let radius = (f64::from(WINDOW_RADIUS) * scale) as f32 - half;
        let rect = D2D1_ROUNDED_RECT {
            rect: D2D_RECT_F {
                left: half,
                top: half,
                right: w as f32 - half,
                bottom: h as f32 - half,
            },
            radiusX: radius,
            radiusY: radius,
        };
        dc.DrawRoundedRectangle(&rect, &brush, scale as f32, None);
        Ok(())
    })
}

/// How much room `text` takes on one unwrapped line, in pixels; an empty line takes none.
pub(crate) fn measure(
    factory: &IDWriteFactory,
    text: &str,
    format: &IDWriteTextFormat,
) -> Result<(f32, f32)> {
    if text.is_empty() {
        return Ok((0.0, 0.0));
    }
    let utf16: Vec<u16> = text.encode_utf16().collect();
    unsafe {
        let layout = factory.CreateTextLayout(&utf16, format, f32::MAX, f32::MAX)?;
        let mut metrics = DWRITE_TEXT_METRICS::default();
        layout.GetMetrics(&mut metrics)?;
        Ok((metrics.widthIncludingTrailingWhitespace, metrics.height))
    }
}

/// DirectWrite no-wrap still honors hard line breaks in codec errors.
pub(crate) fn one_line(text: &str) -> String {
    text.replace(['\r', '\n'], " ")
}

/// Draws `text` in `style` inside `rect`, left-aligned and trimmed with an ellipsis.
pub(crate) fn draw_text(
    dc: &ID2D1DeviceContext,
    factory: &IDWriteFactory,
    style: &Style,
    scale: f32,
    text: &str,
    rect: &D2D_RECT_F,
) -> Result<()> {
    unsafe {
        let ink = dc.CreateSolidColorBrush(
            &D2D1_COLOR_F {
                r: style.ink,
                g: style.ink,
                b: style.ink,
                a: 1.0,
            },
            None,
        )?;
        let format = text_format(factory, style, scale)?;
        dc.DrawText(
            &text.encode_utf16().collect::<Vec<_>>(),
            &format,
            rect,
            &ink,
            D2D1_DRAW_TEXT_OPTIONS_NONE,
            DWRITE_MEASURING_MODE_NATURAL,
        );
    }
    Ok(())
}

/// Draws a progress track from `left` to `right` at `top`, filled to `fraction` (none for an empty or
/// indeterminate track, which the sweep sprite fills).
pub(crate) fn draw_track(
    dc: &ID2D1DeviceContext,
    accent: Rgba,
    scale: f32,
    (left, right, top): (f32, f32, f32),
    fraction: Option<f64>,
) -> Result<()> {
    unsafe {
        let radius = TRACK_RADIUS_DIP * scale;
        let track = D2D_RECT_F {
            left,
            top,
            right,
            bottom: top + TRACK_HEIGHT_DIP * scale,
        };
        let track_ink = dc.CreateSolidColorBrush(
            &D2D1_COLOR_F {
                r: 1.0,
                g: 1.0,
                b: 1.0,
                a: TRACK_OPACITY,
            },
            None,
        )?;
        dc.FillRoundedRectangle(
            &D2D1_ROUNDED_RECT {
                rect: track,
                radiusX: radius,
                radiusY: radius,
            },
            &track_ink,
        );
        if let Some(fraction) = fraction.filter(|f| *f > 0.0) {
            let fill = dc.CreateSolidColorBrush(&accent_color(accent), None)?;
            dc.FillRoundedRectangle(
                &D2D1_ROUNDED_RECT {
                    rect: D2D_RECT_F {
                        right: left + (right - left) * fraction.clamp(0.0, 1.0) as f32,
                        ..track
                    },
                    radiusX: radius,
                    radiusY: radius,
                },
                &fill,
            );
        }
    }
    Ok(())
}

pub(crate) fn accent_color(accent: Rgba) -> D2D1_COLOR_F {
    D2D1_COLOR_F {
        r: f32::from(accent.r) / CHANNEL_MAX,
        g: f32::from(accent.g) / CHANNEL_MAX,
        b: f32::from(accent.b) / CHANNEL_MAX,
        a: 1.0,
    }
}
