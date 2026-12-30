//! Drawing the Contents button, and the list with its header and pin (`super`).
use super::{Press, contains, current_entry, list_height, pin_area, row_top, rows};
use crate::{Gfx, Size, gfx::rect, pdf::Pdf, style};
use windows::{
    Win32::Graphics::{
        Direct2D::{Common::D2D_RECT_F, D2D1_ANTIALIAS_MODE_PER_PRIMITIVE, D2D1_ROUNDED_RECT, ID2D1DeviceContext},
        DirectWrite::{
            DWRITE_FONT_WEIGHT_NORMAL, DWRITE_PARAGRAPH_ALIGNMENT_CENTER, DWRITE_TEXT_ALIGNMENT_CENTER,
            DWRITE_TEXT_ALIGNMENT_TRAILING, DWRITE_TEXT_METRICS, DWRITE_TRIMMING, DWRITE_TRIMMING_GRANULARITY_CHARACTER,
            DWRITE_WORD_WRAPPING_NO_WRAP, IDWriteTextFormat,
        },
    },
    core::Result,
};

impl Pdf {
    /// Draws the button (on a PDF with an outline, while the list isn't pinned beside the pages) and the list while
    /// it shows, over the pages or beside them. `size` is the whole content area, and `current_page` the counter's.
    pub(in crate::pdf) fn draw_contents(
        &mut self,
        gfx: &Gfx,
        dc: &ID2D1DeviceContext,
        size: Size,
        current_page: usize,
    ) -> Result<()> {
        let label_format = gfx.format(style::UI_FONT, style::SMALL_SIZE, DWRITE_FONT_WEIGHT_NORMAL)?;
        self.contents.button = if self.contents.shows_button() && !self.docked(size) {
            Some(contents_button_area(gfx, &label_format, size)?)
        } else {
            None
        };
        if let Some(area) = self.contents_area(size) {
            self.draw_contents_list(gfx, dc, area, size, current_page)?;
        }
        let Some(button) = self.contents.button else { return Ok(()) };
        let pointer = self.list_pointer(size);
        let fill = match self.contents.pressed {
            Some(Press::Button) => style::RAISED_PRESSED,
            _ if pointer.is_some_and(|(x, y)| self.over_button(x, y)) => style::RAISED_HOVER,
            _ => style::HEADER,
        };
        let radius = (button.bottom - button.top) / 2.0;
        let pill = D2D1_ROUNDED_RECT { rect: button, radiusX: radius, radiusY: radius };
        // SAFETY: a draw call on the open drawing session's device context.
        unsafe { dc.FillRoundedRectangle(&pill, &crate::brush(dc, fill)?) };
        // The label takes the accent color while the list is open, as the grid button's glyph does while the index
        // sheet shows.
        let ink = if self.contents.open { style::link() } else { style::TEXT };
        crate::draw_text(dc, style::PDF_CONTENTS_LABEL, &label_format, super::super::area_inset(button), ink)
    }

    fn draw_contents_list(
        &mut self,
        gfx: &Gfx,
        dc: &ID2D1DeviceContext,
        area: D2D_RECT_F,
        size: Size,
        current_page: usize,
    ) -> Result<()> {
        let title = gfx.format(style::UI_FONT, style::TITLE_SIZE, DWRITE_FONT_WEIGHT_NORMAL)?;
        let number = gfx.format(style::UI_FONT, style::SMALL_SIZE, DWRITE_FONT_WEIGHT_NORMAL)?;
        // SAFETY: plain configuration calls on the formats just made.
        unsafe {
            let ellipsis = gfx.dwrite.CreateEllipsisTrimmingSign(&title)?;
            title.SetTrimming(
                &DWRITE_TRIMMING { granularity: DWRITE_TRIMMING_GRANULARITY_CHARACTER, delimiter: 0, delimiterCount: 0 },
                &ellipsis,
            )?;
            for format in [&title, &number] {
                format.SetWordWrapping(DWRITE_WORD_WRAPPING_NO_WRAP)?;
                format.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_CENTER)?;
            }
            number.SetTextAlignment(DWRITE_TEXT_ALIGNMENT_TRAILING)?;
        }
        let (top, bottom) = (style::PDF_CONTENTS_HEADER_H, self.rows_bottom(size));
        let view_h = bottom - top;
        let current = current_entry(&self.contents.entries, current_page);
        let pointer = self.list_pointer(size);
        let pointed = pointer.and_then(|(x, y)| self.contents_row(x, y, size));
        // Over the pages the highlight always shows, as in a menu. Pinned beside them it shows only while the list has
        // the keys or the pointer is on a row, so a list the user is only reading from shows just its accent bar.
        let highlight = !self.docked(size) || self.contents.focus || pointed.is_some();
        // SAFETY: calls on the open drawing session.
        unsafe {
            dc.FillRectangle(&area, &crate::brush(dc, style::CARD)?);
            let divider = rect(area.right - style::PDF_STRIP_DIVIDER_W, 0.0, area.right, size.h);
            dc.FillRectangle(&divider, &crate::brush(dc, style::HAIRLINE)?);
        }
        self.draw_contents_header(gfx, dc, area, size, &number)?;
        // SAFETY: the clip keeps partial rows between the header and the rows' bottom.
        unsafe { dc.PushAxisAlignedClip(&rect(area.left, top, area.right, bottom), D2D1_ANTIALIAS_MODE_PER_PRIMITIVE) };
        let result = (|| -> Result<()> {
            let c = &self.contents;
            for i in rows(c.scroll, view_h, c.entries.len()) {
                let entry = &c.entries[i];
                let row_y = top + row_top(i) - c.scroll;
                let row = rect(
                    area.left + style::PDF_CONTENTS_INSET,
                    row_y,
                    area.right - style::PDF_STRIP_DIVIDER_W - style::PDF_CONTENTS_INSET,
                    row_y + style::PDF_CONTENTS_ROW_H,
                );
                let fill = match c.pressed {
                    Some(Press::Row(p)) if p == i => Some(style::RAISED_PRESSED),
                    _ if c.selected == i && highlight => Some(style::RAISED_HOVER),
                    _ => None,
                };
                if let Some(fill) = fill {
                    let r = sill::shape::CONTROL_RADIUS;
                    // SAFETY: as above.
                    unsafe {
                        dc.FillRoundedRectangle(
                            &D2D1_ROUNDED_RECT { rect: row, radiusX: r, radiusY: r },
                            &crate::brush(dc, fill)?,
                        )
                    };
                }
                if current == Some(i) {
                    // Windows' navigation list marks the current item with a short accent bar at its left edge.
                    let mid = (row.top + row.bottom) / 2.0;
                    let half = style::PDF_CONTENTS_MARK_H / 2.0;
                    let mark = rect(row.left, mid - half, row.left + style::PDF_CONTENTS_MARK_W, mid + half);
                    let r = style::PDF_CONTENTS_MARK_W / 2.0;
                    // SAFETY: as above.
                    unsafe {
                        dc.FillRoundedRectangle(
                            &D2D1_ROUNDED_RECT { rect: mark, radiusX: r, radiusY: r },
                            &crate::brush(dc, style::accent())?,
                        )
                    };
                }
                let indent = f32::from(entry.depth.min(style::PDF_CONTENTS_MAX_INDENT_LEVELS)) * style::PDF_CONTENTS_INDENT;
                let number_left = row.right - style::PDF_CONTENTS_PAD_X - style::PDF_CONTENTS_PAGE_W;
                let text_area = rect(
                    row.left + style::PDF_CONTENTS_PAD_X + indent,
                    row.top,
                    number_left - style::PDF_CONTENTS_PAD_X,
                    row.bottom,
                );
                crate::draw_text(dc, &entry.title, &title, text_area, style::TEXT)?;
                let number_area = rect(number_left, row.top, row.right - style::PDF_CONTENTS_PAD_X, row.bottom);
                crate::draw_text(dc, &(entry.page + 1).to_string(), &number, number_area, style::TEXT_DIM)?;
            }
            // Until the entries arrive, the first row says why there are none yet, dimmed as the folder list's
            // "Reading folder…" row is.
            if let Some(words) = c.waiting_row() {
                let left = area.left + style::PDF_CONTENTS_INSET + style::PDF_CONTENTS_PAD_X;
                let right = area.right - style::PDF_STRIP_DIVIDER_W - style::PDF_CONTENTS_INSET - style::PDF_CONTENTS_PAD_X;
                let row_y = top + row_top(0) - c.scroll;
                crate::draw_text(
                    dc,
                    words,
                    &title,
                    rect(left, row_y, right, row_y + style::PDF_CONTENTS_ROW_H),
                    style::TEXT_DIM,
                )?;
            }
            Ok(())
        })();
        // SAFETY: pops the clip pushed above.
        unsafe { dc.PopAxisAlignedClip() };
        result?;
        let list = rect(area.left, top, area.right - style::PDF_STRIP_DIVIDER_W, bottom);
        self.contents.bar.draw(dc, list, view_h, list_height(self.contents.entries.len()), self.contents.scroll)
    }

    /// The header: the list's name at the left and its pin at the right, drawn as Keep on top's pin in the title row
    /// is (its hover and pressed fills, and the accent color while on).
    fn draw_contents_header(
        &self,
        gfx: &Gfx,
        dc: &ID2D1DeviceContext,
        area: D2D_RECT_F,
        size: Size,
        label: &IDWriteTextFormat,
    ) -> Result<()> {
        let pin = pin_area(area);
        let name_left = area.left + style::PDF_CONTENTS_INSET + style::PDF_CONTENTS_PAD_X;
        let name = rect(name_left, 0.0, pin.left, style::PDF_CONTENTS_HEADER_H);
        crate::draw_text(dc, style::PDF_CONTENTS_LABEL, label, name, style::TEXT_DIM)?;
        let hovered = self.list_pointer(size).is_some_and(|(x, y)| contains(pin, x, y));
        let pressed = self.contents.pressed == Some(Press::Pin);
        if hovered || pressed {
            let fill = style::rgba(0xFFFFFF, if pressed { style::ACTION_PRESSED_FILL } else { style::ACTION_HOVER_FILL });
            let r = sill::shape::CONTROL_RADIUS;
            // SAFETY: a plain fill on the open drawing session's context.
            unsafe {
                dc.FillRoundedRectangle(&D2D1_ROUNDED_RECT { rect: pin, radiusX: r, radiusY: r }, &crate::brush(dc, fill)?)
            };
        }
        let ink = if self.contents.pinned {
            style::accent()
        } else if hovered || pressed {
            style::TEXT
        } else {
            style::TEXT_DIM
        };
        let glyphs = gfx.format(style::ICON_FONT, style::ACTION_GLYPH_SIZE, DWRITE_FONT_WEIGHT_NORMAL)?;
        // SAFETY: plain configuration of a format just made.
        unsafe {
            glyphs.SetTextAlignment(DWRITE_TEXT_ALIGNMENT_CENTER)?;
            glyphs.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_CENTER)?;
        }
        crate::draw_text(dc, style::PIN_GLYPH, &glyphs, pin, ink)
    }
}

/// The button's pill at the content's bottom left, sized to its label as the page counter is to its own.
fn contents_button_area(gfx: &Gfx, format: &IDWriteTextFormat, size: Size) -> Result<D2D_RECT_F> {
    let text = gfx.layout(style::PDF_CONTENTS_LABEL, format, super::super::COUNTER_MEASURE_W, super::super::COUNTER_MEASURE_H)?;
    let mut m = DWRITE_TEXT_METRICS::default();
    // SAFETY: fills the metrics of the layout just made.
    unsafe { text.GetMetrics(&mut m)? };
    let (w, h) = (m.widthIncludingTrailingWhitespace.ceil() + 2.0 * style::PILL_PAD_X, m.height.ceil() + 2.0 * style::PILL_PAD_Y);
    let (left, bottom) = (style::PILL_MARGIN, size.h - style::PILL_MARGIN);
    Ok(rect(left, bottom - h, left + w, bottom))
}
