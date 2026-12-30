//! DirectWrite card layout and Direct2D ink. Geometry follows CardView.cs.
use super::{copy_button::CopyButton, icons::Pixels};
use banners::{
    engine::Card,
    placement::stack_geometry::{
        PILL_FILL, PILL_FONT_SIZE, PILL_GAP, PILL_HEIGHT, PILL_INK, PILL_PADDING, PILL_RADIUS,
    },
    themes::{self, IconTreatment, ResolvedFont, ResolvedTheme, Rgba},
};
use windows::{
    Win32::Graphics::{
        Direct2D::{
            Common::{
                D2D_RECT_F, D2D_SIZE_U, D2D1_ALPHA_MODE_PREMULTIPLIED, D2D1_COLOR_F,
                D2D1_PIXEL_FORMAT,
            },
            D2D1_ANTIALIAS_MODE_PER_PRIMITIVE, D2D1_BITMAP_INTERPOLATION_MODE_LINEAR,
            D2D1_BITMAP_PROPERTIES, D2D1_DRAW_TEXT_OPTIONS_CLIP,
            D2D1_DRAW_TEXT_OPTIONS_ENABLE_COLOR_FONT, D2D1_ELLIPSE, D2D1_LAYER_PARAMETERS,
            D2D1_ROUNDED_RECT, ID2D1DeviceContext, ID2D1RenderTarget,
        },
        DirectWrite::*,
        Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM,
    },
    core::{HSTRING, Interface, Result, w},
};
use windows_numerics::{Matrix3x2, Vector2};

mod time;

// A fixed seven header ems fit "59 min ago" or "23:59" without moving the name/count.
const TIME_WIDTH_EM: f64 = 7.;
const TIME_GAP_DIP: f64 = 8.;

const HEADER_COLUMN_SPACING_SHARE: f64 = 0.8; // CardView.cs:288.
const HEADER_TOP_INSET: f64 = 8.; // CardView.cs:285.
const HEADER_BAND_HEIGHT: f64 = 32.; // CardView.cs:36, 284-285.
const TILE_LOGO_SIZE_SHARE: f64 = 0.7; // CardView.cs:309, inset the logo within its tile.
const INITIAL_FONT_SIZE_SHARE: f64 = 0.5; // CardView.cs:310.
// WPF CompositeFontFamily.cpp's fallback metrics when the requested font is absent.
const FALLBACK_LINE_ADVANCE_EM: f32 = 1.2;
const FALLBACK_BASELINE_EM: f32 = 0.9;
// Existing layout ceiling: measure the natural wrapped text before applying line limits.
const TEXT_MEASUREMENT_HEIGHT_DIP: f32 = 10_000.;

pub fn color(c: Rgba) -> D2D1_COLOR_F {
    D2D1_COLOR_F {
        r: c.r as f32 / 255.,
        g: c.g as f32 / 255.,
        b: c.b as f32 / 255.,
        a: c.a as f32 / 255.,
    }
}
pub struct Text {
    pub layout: IDWriteTextLayout,
    pub height: f64,
    pub width: f64,
    rounding_offset: f64,
}
impl Text {
    fn round_for_dpi(&mut self, scale: f64) {
        let rounded = (self.height * scale).ceil() / scale;
        self.rounding_offset = rounded - self.height;
        self.height = rounded;
    }
}
pub fn text(
    factory: &IDWriteFactory,
    value: &str,
    font: &ResolvedFont,
    family: &str,
    width: f64,
    max_lines: usize,
) -> Result<Text> {
    unsafe {
        // Match WinUI 2.4's typographic collection and TextBlock uniform line metrics.
        // CompositeFontFamily.cpp supplies 0.9 / 1.2 when a requested family is absent.
        let collection = factory
            .cast::<IDWriteFactory6>()?
            .GetSystemFontCollection(false, DWRITE_FONT_FAMILY_MODEL_TYPOGRAPHIC)?;
        let mut index = 0;
        let mut exists = windows::core::BOOL(0);
        collection.FindFamilyName(&HSTRING::from(family), &mut index, &mut exists)?;
        let (advance, baseline) = if exists.as_bool() {
            let face = collection.GetFontFamily(index)?.GetFirstMatchingFont(
                DWRITE_FONT_WEIGHT_NORMAL,
                DWRITE_FONT_STRETCH_NORMAL,
                DWRITE_FONT_STYLE_NORMAL,
            )?;
            let mut metrics = DWRITE_FONT_METRICS::default();
            face.GetMetrics(&mut metrics);
            let units = metrics.designUnitsPerEm as f32;
            (
                (metrics.ascent as f32 + metrics.descent as f32 + metrics.lineGap as f32) / units,
                metrics.ascent as f32 / units,
            )
        } else {
            (FALLBACK_LINE_ADVANCE_EM, FALLBACK_BASELINE_EM)
        };
        let format = factory.CreateTextFormat(
            &HSTRING::from(family),
            &collection,
            DWRITE_FONT_WEIGHT(font.weight),
            DWRITE_FONT_STYLE_NORMAL,
            DWRITE_FONT_STRETCH_NORMAL,
            font.size as f32,
            w!("en-us"),
        )?;
        format.SetLineSpacing(
            DWRITE_LINE_SPACING_METHOD_UNIFORM,
            font.size as f32 * advance,
            font.size as f32 * baseline,
        )?;
        format.SetWordWrapping(if max_lines == 1 {
            DWRITE_WORD_WRAPPING_NO_WRAP
        } else {
            DWRITE_WORD_WRAPPING_WRAP
        })?;
        let value: Vec<u16> = value.encode_utf16().collect();
        let layout = factory.CreateTextLayout(
            &value,
            &format,
            width.max(1.) as f32,
            TEXT_MEASUREMENT_HEIGHT_DIP,
        )?;
        let mut metrics = DWRITE_TEXT_METRICS::default();
        layout.GetMetrics(&mut metrics)?;
        let mut count = 0;
        // Sizing call: with no buffer it reports E_NOT_SUFFICIENT_BUFFER and sets `count`;
        // the second call below checks the real result.
        let _ = layout.GetLineMetrics(None, &mut count);
        let mut lines = vec![DWRITE_LINE_METRICS::default(); count as usize];
        layout.GetLineMetrics(Some(&mut lines), &mut count)?;
        let height = lines
            .iter()
            .take(max_lines)
            .map(|l| l.height as f64)
            .sum::<f64>();
        layout.SetMaxHeight(height.max(1.) as f32)?;
        let trimming = DWRITE_TRIMMING {
            granularity: DWRITE_TRIMMING_GRANULARITY_CHARACTER,
            ..Default::default()
        };
        let ellipsis = factory.CreateEllipsisTrimmingSign(&format)?;
        layout.SetTrimming(&trimming, &ellipsis)?;
        Ok(Text {
            layout,
            height,
            width: metrics.widthIncludingTrailingWhitespace as f64,
            rounding_offset: 0.,
        })
    }
}
/// Draws `text` with its top-left corner at (`x`, `y`) DIPs.
pub fn draw_text(dc: &ID2D1DeviceContext, text: &Text, x: f64, y: f64, c: Rgba) -> Result<()> {
    // SAFETY: the caller holds `dc` open for drawing on this thread.
    unsafe {
        dc.DrawTextLayout(
            Vector2 {
                X: x as f32,
                Y: (y + text.rounding_offset) as f32,
            },
            &text.layout,
            &dc.CreateSolidColorBrush(&color(c), None)?,
            // Color fonts draw emoji (Segoe UI Emoji) in color instead of as outlines.
            D2D1_DRAW_TEXT_OPTIONS_CLIP | D2D1_DRAW_TEXT_OPTIONS_ENABLE_COLOR_FONT,
        );
    }
    Ok(())
}
pub struct Content {
    pub initial: Text,
    pub header: Text,
    pub title: Option<Text>,
    pub body: Option<Text>,
    pub pill: Option<Text>,
    pub time: Option<Text>,
    /// The "Copy 482913" button under the text, when the featured notice holds a one-time code.
    pub copy: Option<CopyButton>,
    pub time_width: f64,
    pub height: f64,
    pub x: f64,
    pub header_top: f64,
    pub lines_top: f64,
}
impl Content {
    pub fn layout(
        factory: &IDWriteFactory,
        card: &Card,
        t: &ResolvedTheme,
        scale: f64,
    ) -> Result<Self> {
        let mut initial = text(
            factory,
            &card
                .app_name()
                .chars()
                .next()
                .map(|c| c.to_uppercase().collect::<String>())
                .unwrap_or_else(|| "?".into()),
            &ResolvedFont {
                size: t.icon_size * INITIAL_FONT_SIZE_SHARE,
                weight: DWRITE_FONT_WEIGHT_SEMI_BOLD.0,
                color: t.title.color,
            },
            &t.font_family,
            t.icon_size,
            1,
        )?;
        let x =
            t.padding + t.icon_size + (t.padding * HEADER_COLUMN_SPACING_SHARE).round_ties_even();
        let width = t.width - x - t.padding;
        let time_width = if card.time_sample.is_some() {
            t.header.size * TIME_WIDTH_EM + TIME_GAP_DIP
        } else {
            0.
        };
        let mut time = if let Some(sample) = card.time_sample {
            let label = time::label(card.featured().created, sample)?;
            Some(text(
                factory,
                &label,
                &t.header,
                &t.font_family,
                time_width - TIME_GAP_DIP,
                1,
            )?)
        } else {
            None
        };
        let mut pill = if card.count() > 1 {
            Some(text(
                factory,
                &format!("+{}", card.count() - 1),
                &ResolvedFont {
                    size: PILL_FONT_SIZE,
                    weight: DWRITE_FONT_WEIGHT_SEMI_BOLD.0,
                    color: t.title.color,
                },
                &t.font_family,
                width,
                1,
            )?)
        } else {
            None
        };
        let pill_w = pill
            .as_ref()
            .map_or(0., |p| p.width + 2. * PILL_PADDING + PILL_GAP);
        let mut header = text(
            factory,
            card.app_name(),
            &t.header,
            &t.font_family,
            width - pill_w - time_width,
            1,
        )?;
        let n = card.featured();
        let message_only = card.key.sub_app.is_some() && n.body.is_empty();
        let mut title = if message_only || n.title.is_empty() {
            None
        } else {
            Some(text(factory, &n.title, &t.title, &t.font_family, width, 1)?)
        };
        let body = if message_only { &n.title } else { &n.body };
        let mut body = if body.is_empty() {
            None
        } else {
            Some(text(factory, body, &t.body, &t.font_family, width, 2)?)
        };
        initial.round_for_dpi(scale);
        header.round_for_dpi(scale);
        for text in [&mut title, &mut body, &mut pill, &mut time]
            .into_iter()
            .flatten()
        {
            text.round_for_dpi(scale);
        }
        let header_top = (t.padding - HEADER_TOP_INSET).max(0.);
        let lines_top = header_top + HEADER_BAND_HEIGHT + t.line_gap;
        let mut bottom = header_top + HEADER_BAND_HEIGHT;
        for line in [&title, &body].into_iter().flatten() {
            bottom += t.line_gap + line.height;
        }
        let copy = CopyButton::layout(factory, n, t, scale, (x, bottom, width))?;
        if copy.is_some() {
            bottom += CopyButton::height_dip();
        }
        let height = (bottom.max(t.padding + t.icon_size) + t.padding).ceil();
        Ok(Self {
            initial,
            header,
            title,
            body,
            pill,
            time,
            copy,
            time_width,
            height,
            x,
            header_top,
            lines_top,
        })
    }
    pub fn paint_static(
        &self,
        dc: &ID2D1DeviceContext,
        t: &ResolvedTheme,
        scale: f64,
        pixels: Option<&Pixels>,
        picture: bool,
    ) -> Result<()> {
        self.paint_layers(dc, t, scale, pixels, picture, true)
    }
    pub fn paint_messages(
        &self,
        dc: &ID2D1DeviceContext,
        t: &ResolvedTheme,
        scale: f64,
    ) -> Result<()> {
        self.paint_layers(dc, t, scale, None, false, false)
    }
    fn paint_layers(
        &self,
        dc: &ID2D1DeviceContext,
        t: &ResolvedTheme,
        scale: f64,
        pixels: Option<&Pixels>,
        picture: bool,
        static_ink: bool,
    ) -> Result<()> {
        unsafe {
            let mut old = Matrix3x2::identity();
            dc.GetTransform(&mut old);
            dc.SetTransform(&Matrix3x2 {
                M11: scale as f32,
                M22: scale as f32,
                ..old
            });
            let result = (|| -> Result<()> {
                let draw = |text: &Text, x: f64, y: f64, c: Rgba| draw_text(dc, text, x, y, c);
                if !static_ink {
                    let mut y = self.lines_top;
                    if let Some(title) = &self.title {
                        draw(title, self.x, y, t.title.color)?;
                        y += title.height + t.line_gap;
                    }
                    if let Some(body) = &self.body {
                        draw(body, self.x, y, t.body.color)?;
                    }
                }
                if !static_ink {
                    return Ok(());
                }
                draw(
                    &self.header,
                    self.x,
                    self.header_top + (HEADER_BAND_HEIGHT - self.header.height) / 2.,
                    t.header.color,
                )?;
                // The header reserves a fixed time_width so the name never reflows as the label
                // changes; the label itself sits flush with the card's right padding.
                if let Some(time) = &self.time {
                    draw(
                        time,
                        t.width - t.padding - time.width,
                        self.header_top + (HEADER_BAND_HEIGHT - time.height) / 2.,
                        t.header.color,
                    )?;
                }
                if let Some(pill) = &self.pill {
                    let x = self.x
                        + self.header.width.min(
                            t.width
                                - self.x
                                - t.padding
                                - self.time_width
                                - pill.width
                                - 2. * PILL_PADDING
                                - PILL_GAP,
                        )
                        + PILL_GAP;
                    let y = self.header_top + (HEADER_BAND_HEIGHT - PILL_HEIGHT) / 2.;
                    let width = pill.width + 2. * PILL_PADDING;
                    dc.FillRoundedRectangle(
                        &D2D1_ROUNDED_RECT {
                            rect: D2D_RECT_F {
                                left: x as f32,
                                top: y as f32,
                                right: (x + width) as f32,
                                bottom: (y + PILL_HEIGHT) as f32,
                            },
                            radiusX: PILL_RADIUS as f32,
                            radiusY: PILL_RADIUS as f32,
                        },
                        &dc.CreateSolidColorBrush(
                            &color(t.title.color.with_opacity(PILL_FILL)),
                            None,
                        )?,
                    );
                    draw(
                        pill,
                        x + PILL_PADDING,
                        y + (PILL_HEIGHT - pill.height) / 2.,
                        t.title.color.with_opacity(PILL_INK),
                    )?;
                }
                let p = t.padding as f32;
                let size = t.icon_size as f32;
                let rect = D2D_RECT_F {
                    left: p,
                    top: p,
                    right: p + size,
                    bottom: p + size,
                };
                if t.icon_treatment == IconTreatment::Squircle && !picture {
                    let px = (t.icon_size * scale).round_ties_even() as u32;
                    bitmap(
                        dc,
                        &Pixels {
                            width: px,
                            height: px,
                            bgra: themes::render_tile(px as usize, &t.tile),
                        },
                        &rect,
                        false,
                    )?;
                }
                if let Some(pixels) = pixels {
                    let target = if picture || t.icon_treatment != IconTreatment::Squircle {
                        rect
                    } else {
                        let inset = (t.icon_size
                            - (t.icon_size * TILE_LOGO_SIZE_SHARE).round_ties_even())
                            as f32
                            / 2.;
                        D2D_RECT_F {
                            left: p + inset,
                            top: p + inset,
                            right: p + size - inset,
                            bottom: p + size - inset,
                        }
                    };
                    if picture {
                        let factory = dc.GetFactory()?;
                        let ellipse = factory.CreateEllipseGeometry(&D2D1_ELLIPSE {
                            point: Vector2 {
                                X: p + size / 2.,
                                Y: p + size / 2.,
                            },
                            radiusX: size / 2.,
                            radiusY: size / 2.,
                        })?;
                        let layer = dc.CreateLayer(None)?;
                        let rt: ID2D1RenderTarget = dc.cast()?;
                        rt.PushLayer(
                            &D2D1_LAYER_PARAMETERS {
                                contentBounds: rect,
                                geometricMask: std::mem::ManuallyDrop::new(Some(ellipse.cast()?)),
                                maskAntialiasMode: D2D1_ANTIALIAS_MODE_PER_PRIMITIVE,
                                maskTransform: Matrix3x2::identity(),
                                opacity: 1.,
                                ..Default::default()
                            },
                            &layer,
                        );
                        let painted = bitmap(dc, pixels, &target, true);
                        rt.PopLayer();
                        painted?;
                    } else {
                        bitmap(dc, pixels, &target, false)?;
                    }
                } else {
                    draw(
                        &self.initial,
                        t.padding + (t.icon_size - self.initial.width) / 2.,
                        t.padding + (t.icon_size - self.initial.height) / 2.,
                        t.title.color,
                    )?;
                }
                Ok(())
            })();
            dc.SetTransform(&old);
            result
        }
    }
}
/// # Safety
/// `dc` must be drawing on its owning thread, and `pixels.bgra` must contain width × height × 4 bytes.
pub unsafe fn bitmap(
    dc: &ID2D1DeviceContext,
    pixels: &Pixels,
    rect: &D2D_RECT_F,
    fill: bool,
) -> Result<()> {
    unsafe {
        let props = D2D1_BITMAP_PROPERTIES {
            pixelFormat: D2D1_PIXEL_FORMAT {
                format: DXGI_FORMAT_B8G8R8A8_UNORM,
                alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED,
            },
            dpiX: banners::placement::LOGICAL_DPI as f32,
            dpiY: banners::placement::LOGICAL_DPI as f32,
        };
        let rt: ID2D1RenderTarget = dc.cast()?;
        let image = rt.CreateBitmap(
            D2D_SIZE_U {
                width: pixels.width,
                height: pixels.height,
            },
            Some(pixels.bgra.as_ptr().cast()),
            pixels.width * 4,
            &props,
        )?;
        let image_ratio = pixels.width as f32 / pixels.height as f32;
        let target_ratio = (rect.right - rect.left) / (rect.bottom - rect.top);
        let src = if !fill {
            D2D_RECT_F {
                left: 0.,
                top: 0.,
                right: pixels.width as f32,
                bottom: pixels.height as f32,
            }
        } else if image_ratio > target_ratio {
            let width = pixels.height as f32 * target_ratio;
            let left = (pixels.width as f32 - width) / 2.;
            D2D_RECT_F {
                left,
                top: 0.,
                right: left + width,
                bottom: pixels.height as f32,
            }
        } else {
            let height = pixels.width as f32 / target_ratio;
            let top = (pixels.height as f32 - height) / 2.;
            D2D_RECT_F {
                left: 0.,
                top,
                right: pixels.width as f32,
                bottom: top + height,
            }
        };
        let mut destination = *rect;
        if !fill {
            if image_ratio > target_ratio {
                let h = (rect.right - rect.left) / image_ratio;
                let pad = (rect.bottom - rect.top - h) / 2.;
                destination.top += pad;
                destination.bottom -= pad;
            } else {
                let w = (rect.bottom - rect.top) * image_ratio;
                let pad = (rect.right - rect.left - w) / 2.;
                destination.left += pad;
                destination.right -= pad;
            }
        }
        rt.DrawBitmap(
            &image,
            Some(&destination),
            1.,
            D2D1_BITMAP_INTERPOLATION_MODE_LINEAR,
            Some(&src),
        );
        Ok(())
    }
}
