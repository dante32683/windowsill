//! The panel's text formats (DirectWrite), made once per panel.

use super::*;

pub(super) struct Text {
    pub(super) factory: IDWriteFactory,
    pub(super) body: IDWriteTextFormat,
    pub(super) title: IDWriteTextFormat,
    pub(super) small: IDWriteTextFormat,
    pub(super) search: IDWriteTextFormat,
    pub(super) glyph: IDWriteTextFormat,
    pub(super) glyph_small: IDWriteTextFormat,
    pub(super) center: IDWriteTextFormat,
}

fn format(factory: &IDWriteFactory, family: PCWSTR, size: f32, weight: DWRITE_FONT_WEIGHT) -> Result<IDWriteTextFormat> {
    unsafe {
        let f = factory.CreateTextFormat(
            family,
            None,
            weight,
            DWRITE_FONT_STYLE_NORMAL,
            DWRITE_FONT_STRETCH_NORMAL,
            size,
            w!("en-us"),
        )?;
        f.SetWordWrapping(DWRITE_WORD_WRAPPING_NO_WRAP)?;
        f.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_CENTER)?;
        Ok(f)
    }
}

fn ellipsis(factory: &IDWriteFactory, f: &IDWriteTextFormat) -> Result<()> {
    unsafe {
        let sign = factory.CreateEllipsisTrimmingSign(f)?;
        let trimming = DWRITE_TRIMMING { granularity: DWRITE_TRIMMING_GRANULARITY_CHARACTER, delimiter: 0, delimiterCount: 0 };
        f.SetTrimming(&trimming, &sign)
    }
}

impl Text {
    pub(super) fn new() -> Result<Text> {
        unsafe {
            let factory: IDWriteFactory = DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED)?;
            let body = factory.CreateTextFormat(
                TEXT_FONT,
                None,
                DWRITE_FONT_WEIGHT_NORMAL,
                DWRITE_FONT_STYLE_NORMAL,
                DWRITE_FONT_STRETCH_NORMAL,
                style::BODY_SIZE,
                w!("en-us"),
            )?;
            body.SetWordWrapping(DWRITE_WORD_WRAPPING_EMERGENCY_BREAK)?;
            body.SetLineSpacing(DWRITE_LINE_SPACING_METHOD_UNIFORM, LINE, LINE * BODY_BASELINE_FRACTION)?;
            ellipsis(&factory, &body)?;
            let title = format(&factory, TEXT_FONT, style::BODY_SIZE, DWRITE_FONT_WEIGHT_SEMI_BOLD)?;
            ellipsis(&factory, &title)?;
            let small = format(&factory, TEXT_FONT, style::SMALL_SIZE, DWRITE_FONT_WEIGHT_NORMAL)?;
            ellipsis(&factory, &small)?;
            let search = format(&factory, TEXT_FONT, style::SEARCH_SIZE, DWRITE_FONT_WEIGHT_NORMAL)?;
            let glyph = format(&factory, ICON_FONT, style::GLYPH_SIZE, DWRITE_FONT_WEIGHT_NORMAL)?;
            glyph.SetTextAlignment(DWRITE_TEXT_ALIGNMENT_CENTER)?;
            let glyph_small = format(&factory, ICON_FONT, style::GLYPH_SMALL_SIZE, DWRITE_FONT_WEIGHT_NORMAL)?;
            glyph_small.SetTextAlignment(DWRITE_TEXT_ALIGNMENT_CENTER)?;
            let center = format(&factory, TEXT_FONT, style::BODY_SIZE, DWRITE_FONT_WEIGHT_NORMAL)?;
            center.SetTextAlignment(DWRITE_TEXT_ALIGNMENT_CENTER)?;
            Ok(Text { factory, body, title, small, search, glyph, glyph_small, center })
        }
    }

    pub(super) fn layout(&self, s: &str, f: &IDWriteTextFormat, w: f32, h: f32) -> Result<IDWriteTextLayout> {
        unsafe { self.factory.CreateTextLayout(&wide(s), f, w, h) }
    }
}
