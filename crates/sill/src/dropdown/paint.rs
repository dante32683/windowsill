//! The menu's drawing: its text formats and the rows' text, check marks, separators, and rim, painted once per
//! menu into the surface `window` shows.

use super::{CHECK_W, FONT, INSET, MAX_W, Plan, ROW_H, Row, SEPARATOR_H, TEXT_PAD};
use crate::{palette::Rgba, shape::WINDOW_RADIUS, tip::INK};
use windows::{
    Win32::Graphics::{
        Direct2D::{
            Common::{D2D_RECT_F, D2D1_COLOR_F, D2D1_FIGURE_BEGIN_HOLLOW, D2D1_FIGURE_END_OPEN},
            D2D1_CAP_STYLE_ROUND, D2D1_DRAW_TEXT_OPTIONS_CLIP, D2D1_LINE_JOIN_ROUND,
            D2D1_ROUNDED_RECT, D2D1_STROKE_STYLE_PROPERTIES, ID2D1DeviceContext,
        },
        DirectWrite::{
            DWRITE_FACTORY_TYPE_SHARED, DWRITE_FONT_STRETCH_NORMAL, DWRITE_FONT_STYLE_NORMAL,
            DWRITE_FONT_WEIGHT_NORMAL, DWRITE_MEASURING_MODE_NATURAL,
            DWRITE_PARAGRAPH_ALIGNMENT_CENTER, DWRITE_TEXT_ALIGNMENT_LEADING,
            DWRITE_TEXT_ALIGNMENT_TRAILING, DWRITE_TEXT_METRICS, DWRITE_WORD_WRAPPING_NO_WRAP,
            DWriteCreateFactory, IDWriteFactory, IDWriteTextFormat,
        },
    },
    core::{Result, w},
};
use windows_numerics::Vector2;

/// The text face of Windows 11's own menus, and of Scout's and Stash's rows.
const TEXT_FONT: windows::core::PCWSTR = w!("Segoe UI Variable Text");
/// A disabled row's text and every row's keys, as white at these opacities: disabled is the suite's disabled-text
/// opacity (WinUI's `TextFillColorDisabled`, `button`; `docs/design.md`, Button states), and the keys keep 0.60, as
/// the shortcut card's footer does.
const DISABLED_INK: f32 = crate::button::TEXT_FILL_DISABLED_OPACITY as f32;
const KEYS_INK: f32 = 0.60;
/// A separator's hairline, white at this opacity.
const SEPARATOR_INK: f32 = 0.10;
/// The check mark's three points around its center and its stroke, in DIPs (the shape of Segoe Fluent's CheckMark).
const CHECK_POINTS: [(f32, f32); 3] = [(-4.5, 0.0), (-1.5, 3.0), (4.5, -3.5)];
const CHECK_STROKE: f32 = 1.5;

/// The text formats the menu draws with, at `scale`.
pub(super) struct Text {
    factory: IDWriteFactory,
    pub(super) label: IDWriteTextFormat,
    pub(super) keys: IDWriteTextFormat,
}

impl Text {
    pub(super) fn new(scale: f32) -> Result<Text> {
        // SAFETY: plain DirectWrite factory and format creation.
        unsafe {
            let factory: IDWriteFactory = DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED)?;
            let format = || -> Result<IDWriteTextFormat> {
                let format = factory.CreateTextFormat(
                    TEXT_FONT,
                    None,
                    DWRITE_FONT_WEIGHT_NORMAL,
                    DWRITE_FONT_STYLE_NORMAL,
                    DWRITE_FONT_STRETCH_NORMAL,
                    FONT * scale,
                    w!("en-us"),
                )?;
                format.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_CENTER)?;
                format.SetWordWrapping(DWRITE_WORD_WRAPPING_NO_WRAP)?;
                Ok(format)
            };
            let label = format()?;
            label.SetTextAlignment(DWRITE_TEXT_ALIGNMENT_LEADING)?;
            let keys = format()?;
            keys.SetTextAlignment(DWRITE_TEXT_ALIGNMENT_TRAILING)?;
            Ok(Text {
                factory,
                label,
                keys,
            })
        }
    }

    /// The width of `words` in `format`, in pixels; zero for none.
    pub(super) fn width(&self, format: &IDWriteTextFormat, words: &str) -> Result<f32> {
        if words.is_empty() {
            return Ok(0.0);
        }
        let units: Vec<u16> = words.encode_utf16().collect();
        let mut metrics = DWRITE_TEXT_METRICS::default();
        // SAFETY: DirectWrite copies the text; `metrics` is the struct GetMetrics fills.
        unsafe {
            let layout =
                self.factory
                    .CreateTextLayout(&units, format, MAX_W * 4.0 * FONT, ROW_H * 4.0)?;
            layout.GetMetrics(&mut metrics)?;
        }
        Ok(metrics.widthIncludingTrailingWhitespace.ceil())
    }
}

fn color(rgb: Rgba, alpha: f32) -> D2D1_COLOR_F {
    D2D1_COLOR_F {
        r: f32::from(rgb.r) / 255.0,
        g: f32::from(rgb.g) / 255.0,
        b: f32::from(rgb.b) / 255.0,
        a: alpha,
    }
}

fn ink(alpha: f32) -> D2D1_COLOR_F {
    D2D1_COLOR_F { a: alpha, ..INK }
}

/// Paints the rows' text, check marks, separators, and the rim, in pixels at `scale`.
pub(super) fn draw(
    dc: &ID2D1DeviceContext,
    text: &Text,
    plan: &Plan,
    rows: &[Row],
    scale: f32,
    rim: Rgba,
) -> Result<()> {
    let (w, h) = ((plan.w * scale).round(), (plan.h * scale).round());
    let left = (INSET + CHECK_W) * scale;
    let right = w - (INSET + TEXT_PAD) * scale;
    // SAFETY: draw calls on the open drawing session `painted_brush` hands over; every brush, geometry, and string
    // lives through the call that uses it.
    unsafe {
        let factory = dc.GetFactory()?;
        let check_style = factory.CreateStrokeStyle(
            &D2D1_STROKE_STYLE_PROPERTIES {
                startCap: D2D1_CAP_STYLE_ROUND,
                endCap: D2D1_CAP_STYLE_ROUND,
                lineJoin: D2D1_LINE_JOIN_ROUND,
                ..Default::default()
            },
            None,
        )?;
        for (row, &top) in rows.iter().zip(&plan.tops) {
            let top = (top * scale).round();
            match row {
                Row::Separator => {
                    let y = top + (SEPARATOR_H * scale / 2.0).floor() + 0.5;
                    let line = dc.CreateSolidColorBrush(&ink(SEPARATOR_INK), None)?;
                    dc.DrawLine(
                        windows_numerics::Vector2 {
                            X: INSET * scale,
                            Y: y,
                        },
                        windows_numerics::Vector2 {
                            X: w - INSET * scale,
                            Y: y,
                        },
                        &line,
                        1.0,
                        None,
                    );
                }
                Row::Item(item) => {
                    let bottom = top + (ROW_H * scale).round();
                    let label_ink = dc.CreateSolidColorBrush(
                        &ink(if item.enabled { 1.0 } else { DISABLED_INK }),
                        None,
                    )?;
                    let words: Vec<u16> = item.label.encode_utf16().collect();
                    let area = D2D_RECT_F {
                        left,
                        top,
                        right,
                        bottom,
                    };
                    dc.DrawText(
                        &words,
                        &text.label,
                        &area,
                        &label_ink,
                        D2D1_DRAW_TEXT_OPTIONS_CLIP,
                        DWRITE_MEASURING_MODE_NATURAL,
                    );
                    if !item.keys.is_empty() {
                        let keys_ink = dc.CreateSolidColorBrush(
                            &ink(if item.enabled { KEYS_INK } else { DISABLED_INK }),
                            None,
                        )?;
                        let keys: Vec<u16> = item.keys.encode_utf16().collect();
                        dc.DrawText(
                            &keys,
                            &text.keys,
                            &area,
                            &keys_ink,
                            D2D1_DRAW_TEXT_OPTIONS_CLIP,
                            DWRITE_MEASURING_MODE_NATURAL,
                        );
                    }
                    if item.checked {
                        let (cx, cy) = ((INSET + CHECK_W / 2.0) * scale, (top + bottom) / 2.0);
                        let path = factory.CreatePathGeometry()?;
                        let sink = path.Open()?;
                        let at = |(x, y): (f32, f32)| Vector2 {
                            X: cx + x * scale,
                            Y: cy + y * scale,
                        };
                        sink.BeginFigure(at(CHECK_POINTS[0]), D2D1_FIGURE_BEGIN_HOLLOW);
                        sink.AddLine(at(CHECK_POINTS[1]));
                        sink.AddLine(at(CHECK_POINTS[2]));
                        sink.EndFigure(D2D1_FIGURE_END_OPEN);
                        sink.Close()?;
                        dc.DrawGeometry(&path, &label_ink, CHECK_STROKE * scale, &check_style);
                    }
                }
            }
        }
        let half = 0.5 * scale;
        let edge = D2D1_ROUNDED_RECT {
            rect: D2D_RECT_F {
                left: half,
                top: half,
                right: w - half,
                bottom: h - half,
            },
            radiusX: WINDOW_RADIUS * scale - half,
            radiusY: WINDOW_RADIUS * scale - half,
        };
        dc.DrawRoundedRectangle(
            &edge,
            &dc.CreateSolidColorBrush(&color(rim, rim.a as f32), None)?,
            scale,
            None,
        );
    }
    Ok(())
}
