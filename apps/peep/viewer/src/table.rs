//! Bounded delimited text, with a stationary header and independently scrollable axes.
use crate::{Content, Gfx, NavKey, Scrollbar, Size, Slide, Span, gfx, style, wheel};
use std::{io::Read, path::Path, time::Instant};
use windows::{
    Win32::Graphics::{
        Direct2D::{D2D1_ANTIALIAS_MODE_PER_PRIMITIVE, ID2D1DeviceContext},
        DirectWrite::{
            DWRITE_FONT_WEIGHT_NORMAL, DWRITE_FONT_WEIGHT_SEMI_BOLD, DWRITE_TEXT_METRICS, DWRITE_TRIMMING,
            DWRITE_TRIMMING_GRANULARITY_CHARACTER, DWRITE_WORD_WRAPPING_NO_WRAP, IDWriteTextFormat,
        },
    },
    core::Result,
};

// Match the text viewer's input budget. Structural caps also bound String/Vec overhead for tiny cells.
pub(crate) const MAX_BYTES: usize = 4 * 1024 * 1024;
const MAX_CELLS: usize = 200_000;
const MAX_COLUMNS: usize = 256;
const MAX_ROWS: usize = 50_000;
const DETECT_ROWS: usize = 16;
const DETECT_BYTES: usize = 8192;
const MAX_CELL_CHARS: usize = 512;

struct Data {
    rows: Vec<Vec<String>>,
    columns: usize,
    cut_bytes: bool,
    cut_structure: bool,
}

fn delimiter(bytes: &[u8]) -> u8 {
    b",;\t"
        .iter()
        .copied()
        .max_by_key(|&d| {
            let mut reader = csv::ReaderBuilder::new()
                .has_headers(false)
                .flexible(true)
                .delimiter(d)
                .from_reader(&bytes[..bytes.len().min(DETECT_BYTES)]);
            let widths: Vec<_> = reader.byte_records().take(DETECT_ROWS).filter_map(|r| r.ok().map(|r| r.len())).collect();
            // Prefer a repeated multi-column shape, then the number of fields. Quoted delimiters don't count.
            widths.iter().filter(|&&w| w > 1).map(|&w| (widths.iter().filter(|&&v| v == w).count(), w)).max().unwrap_or_default()
        })
        .unwrap_or(b',')
}

fn shorten(cell: &str) -> String {
    let mut chars = cell.chars();
    let mut out: String = chars.by_ref().take(MAX_CELL_CHARS).collect();
    if chars.next().is_some() {
        out.push('…');
    }
    out
}

fn parse(bytes: &[u8], sep: u8, cut_bytes: bool) -> std::result::Result<Data, csv::Error> {
    let mut bytes = bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(bytes);
    if cut_bytes
        && let Err(error) = std::str::from_utf8(bytes)
        && error.error_len().is_none()
    {
        bytes = &bytes[..error.valid_up_to()];
    }
    // csv deliberately accepts unterminated quotes. Reject malformed complete inputs so they retain text fallback.
    if !valid_quotes(bytes, sep, cut_bytes) {
        return Err(std::io::Error::new(std::io::ErrorKind::InvalidData, "Invalid delimited text").into());
    }
    let mut reader = csv::ReaderBuilder::new().has_headers(false).flexible(true).delimiter(sep).from_reader(bytes);
    let mut data = Data { rows: Vec::new(), columns: 0, cut_bytes, cut_structure: false };
    let mut cells = 0;
    for record in reader.records() {
        let record = record?;
        if data.rows.len() == MAX_ROWS || cells + record.len() > MAX_CELLS {
            data.cut_structure = true;
            break;
        }
        let row: Vec<_> = record.iter().map(shorten).collect();
        cells += row.len();
        data.columns = data.columns.max(row.len());
        data.rows.push(row);
    }
    Ok(data)
}

fn valid_quotes(bytes: &[u8], sep: u8, cut: bool) -> bool {
    let mut quoted = false;
    let mut start = true;
    let mut closed = false;
    let mut i = 0;
    let mut columns = 1;
    while i < bytes.len() {
        let b = bytes[i];
        if quoted {
            if b == b'"' {
                if bytes.get(i + 1) == Some(&b'"') {
                    i += 1;
                } else {
                    quoted = false;
                    closed = true;
                }
            }
        } else if b == sep || b == b'\r' || b == b'\n' {
            if b == sep {
                columns += 1;
                // Check before csv allocates one field offset per delimiter in a hostile record.
                if columns > MAX_COLUMNS {
                    return false;
                }
            } else {
                columns = 1;
            }
            start = true;
            closed = false;
        } else if b == b'"' && start {
            quoted = true;
            start = false;
        } else {
            if closed || b == b'"' {
                return false;
            }
            start = false;
        }
        i += 1;
    }
    !quoted || cut
}

pub(crate) struct Table {
    data: Data,
    widths: Vec<f32>,
    format: IDWriteTextFormat,
    header: IDWriteTextFormat,
    top: f32,
    /// The wheel's vertical glide; sideways scrolling (Shift+wheel) steps at once.
    glide: wheel::Glide,
    left: f32,
    bar: Scrollbar,
    horizontal: sill::scroll::PanningIndicator,
}

impl Table {
    pub(crate) fn open(gfx: &Gfx, path: &Path) -> Result<Self> {
        let mut bytes = Vec::new();
        std::fs::File::open(path)?.take(MAX_BYTES as u64 + 1).read_to_end(&mut bytes)?;
        let cut = bytes.len() > MAX_BYTES;
        bytes.truncate(MAX_BYTES);
        // Decode as the text viewer does (UTF-16, UTF-8, else Windows-1252: Excel's CSV exports), then parse UTF-8.
        let bytes = crate::text::decode(&bytes, cut).into_bytes();
        let sep = if matches!(crate::extension(path).as_str(), "tsv" | "tab") { b'\t' } else { delimiter(&bytes) };
        let data = parse(&bytes, sep, cut).map_err(|_| windows::core::Error::from(windows::Win32::Foundation::E_FAIL))?;
        let format = gfx.format(style::MONO_FONT, style::CODE_SIZE, DWRITE_FONT_WEIGHT_NORMAL)?;
        let header = gfx.format(style::MONO_FONT, style::CODE_SIZE, DWRITE_FONT_WEIGHT_SEMI_BOLD)?;
        // SAFETY: both formats are valid COM objects owned by this preview.
        for text_format in [&format, &header] {
            unsafe {
                text_format.SetWordWrapping(DWRITE_WORD_WRAPPING_NO_WRAP)?;
                let ellipsis = gfx.dwrite.CreateEllipsisTrimmingSign(text_format)?;
                text_format.SetTrimming(
                    &DWRITE_TRIMMING { granularity: DWRITE_TRIMMING_GRANULARITY_CHARACTER, ..Default::default() },
                    &ellipsis,
                )?;
            }
        }
        let mut longest = vec![""; data.columns];
        for row in &data.rows {
            for (col, cell) in row.iter().enumerate() {
                if cell.chars().count() > longest[col].chars().count() {
                    longest[col] = cell;
                }
            }
        }
        let mut widths = Vec::with_capacity(data.columns);
        for cell in longest {
            let layout = gfx.layout(cell, &header, style::TABLE_MEASURE_W, style::TABLE_ROW_H)?;
            let mut metrics = DWRITE_TEXT_METRICS::default();
            // SAFETY: DirectWrite writes into initialized metrics storage.
            unsafe {
                layout.GetMetrics(&mut metrics)?;
            }
            widths.push(
                (metrics.widthIncludingTrailingWhitespace + style::TABLE_CELL_PAD_X * 2.0)
                    .clamp(style::TABLE_COLUMN_MIN_W, style::TABLE_COLUMN_MAX_W),
            );
        }
        Ok(Self {
            data,
            widths,
            format,
            header,
            top: 0.0,
            glide: wheel::Glide::default(),
            left: 0.0,
            bar: Scrollbar::default(),
            horizontal: Default::default(),
        })
    }

    fn total(&self) -> f32 {
        self.widths.iter().sum()
    }
    fn rows_height(&self) -> f32 {
        self.data.rows.len().saturating_sub(1) as f32 * style::TABLE_ROW_H
    }
    fn view_height(size: Size) -> f32 {
        (size.h - style::TEXT_PAD * 2.0 - style::TABLE_ROW_H).max(0.0)
    }
    fn scroll(&mut self, x: f32, y: f32, size: Size) -> bool {
        let old = (self.left, self.top);
        self.left = x.clamp(0.0, (self.total() - (size.w - style::TEXT_PAD * 2.0)).max(0.0));
        self.top = y.clamp(0.0, (self.rows_height() - Self::view_height(size)).max(0.0));
        if old == (self.left, self.top) {
            return false;
        }
        if old.0 != self.left {
            // Scrolling sideways ends a wheel glide where it is: a page the host is sliding was drawn for the old
            // columns (`Content::slide`).
            self.glide = wheel::Glide::default();
        }
        self.bar.poke();
        self.horizontal.poke(Instant::now());
        true
    }

    /// What every draw starts with: advances the wheel's glide by a frame and holds the scroll to the table.
    fn begin_frame(&mut self, size: Size) {
        let gliding = self.glide.step(self.top.into());
        self.scroll(self.left, gliding.map_or(self.top, |y| y as f32), size);
    }

    /// Where the rows under the header begin in the view. Row `i` of them starts `ROWS_TOP + i * TABLE_ROW_H` DIPs
    /// down the content.
    const ROWS_TOP: f32 = style::TEXT_PAD + style::TABLE_ROW_H;

    /// Draws the rows of `span` (the page, which scrolls), between the side padding.
    fn draw_rows(&self, dc: &ID2D1DeviceContext, size: Size, span: Span) -> Result<()> {
        let right = (size.w - style::TEXT_PAD).max(style::TEXT_PAD);
        let (top, row_h) = (Self::ROWS_TOP, style::TABLE_ROW_H);
        if self.data.rows.is_empty() {
            let area = gfx::rect(style::TEXT_PAD, span.y_of(top.into()), right, span.y_of(top.into()) + row_h);
            gfx::text(dc, "This table is empty", &self.format, area, style::TEXT_DIM)?;
        }
        let first = ((span.top - f64::from(top)) / f64::from(row_h)).floor().max(0.0) as usize;
        let visible = (span.height / row_h).ceil() as usize + 1;
        for i in first..(first + visible).min(self.data.rows.len().saturating_sub(1)) {
            self.row(dc, i + 1, span.y_of(f64::from(top) + i as f64 * f64::from(row_h)), right)?;
        }
        Ok(())
    }

    /// Draws `draw` clipped to the rectangle `clip`, popping the clip whatever it returns.
    fn clipped(
        dc: &ID2D1DeviceContext,
        clip: windows::Win32::Graphics::Direct2D::Common::D2D_RECT_F,
        draw: impl FnOnce() -> Result<()>,
    ) -> Result<()> {
        // SAFETY: a clip pushed and popped around `draw` on the open drawing session.
        unsafe { dc.PushAxisAlignedClip(&clip, D2D1_ANTIALIAS_MODE_PER_PRIMITIVE) };
        let drawn = draw();
        unsafe { dc.PopAxisAlignedClip() };
        drawn
    }

    /// What stays put around the rows: the header row and both scroll thumbs.
    fn draw_fixed(&mut self, dc: &ID2D1DeviceContext, size: Size) -> Result<()> {
        let right = (size.w - style::TEXT_PAD).max(style::TEXT_PAD);
        let bottom = (size.h - style::TEXT_PAD).max(style::TEXT_PAD);
        let header = gfx::rect(style::TEXT_PAD, style::TEXT_PAD, right, bottom.min(Self::ROWS_TOP));
        Self::clipped(dc, header, || self.row(dc, 0, style::TEXT_PAD, right))?;
        self.bar.draw(
            dc,
            gfx::rect(0.0, Self::ROWS_TOP, size.w, size.h),
            Self::view_height(size),
            self.rows_height(),
            self.top,
        )?;
        if let Some(thumb) = self.horizontal.thumb(
            Instant::now(),
            style::TEXT_PAD,
            right - style::TEXT_PAD,
            right - style::TEXT_PAD,
            self.total(),
            self.left,
        ) {
            let mut color = style::SCROLL_THUMB;
            color.a *= thumb.opacity;
            let brush = gfx::brush(dc, color)?;
            let width = sill::scroll::WIDTH;
            let y = size.h - sill::scroll::INSET_X - width;
            let r = windows::Win32::Graphics::Direct2D::D2D1_ROUNDED_RECT {
                rect: gfx::rect(thumb.top, y, thumb.top + thumb.length, y + width),
                radiusX: width / 2.0,
                radiusY: width / 2.0,
            };
            // SAFETY: a draw call on the open drawing session's device context.
            unsafe {
                dc.FillRoundedRectangle(&r, &brush);
            }
        }
        Ok(())
    }

    fn row(&self, dc: &ID2D1DeviceContext, row: usize, y: f32, right: f32) -> Result<()> {
        let Some(cells) = self.data.rows.get(row) else {
            return Ok(());
        };
        let format = if row == 0 { &self.header } else { &self.format };
        let mut x = style::TEXT_PAD - self.left;
        for (col, &width) in self.widths.iter().enumerate() {
            if x < right && x + width > style::TEXT_PAD {
                let cell = cells.get(col).map(String::as_str).unwrap_or("");
                let text = cell.replace(['\r', '\n', '\t'], " ");
                gfx::text(
                    dc,
                    &text,
                    format,
                    gfx::rect(
                        x + style::TABLE_CELL_PAD_X,
                        y + style::TABLE_CELL_PAD_Y,
                        x + width - style::TABLE_CELL_PAD_X,
                        y + style::TABLE_ROW_H,
                    ),
                    style::TEXT,
                )?;
                let line = gfx::brush(dc, style::HAIRLINE)?;
                // SAFETY: all coordinates are finite and the brush lives through this draw.
                unsafe {
                    dc.FillRectangle(&gfx::rect(x + width - style::TABLE_RULE_W, y, x + width, y + style::TABLE_ROW_H), &line);
                }
            }
            x += width;
        }
        let line = gfx::brush(dc, style::HAIRLINE)?;
        // SAFETY: drawing occurs inside the host's BeginDraw/EndDraw and our clip.
        unsafe {
            dc.FillRectangle(
                &gfx::rect(style::TEXT_PAD, y + style::TABLE_ROW_H - style::TABLE_RULE_W, right, y + style::TABLE_ROW_H),
                &line,
            );
        }
        Ok(())
    }
}

impl Content for Table {
    fn kind(&self) -> crate::Kind {
        crate::Kind::Table
    }
    fn fit(&self, room: Size, _scale: f32) -> Size {
        // The header row plus every other row; an empty table shows one message row under the header.
        let rows = self.data.rows.len().max(2) as f32;
        let h = (style::TEXT_PAD * 2.0 + rows * style::TABLE_ROW_H).clamp(style::LIST_CARD_MIN_H, style::TABLE_PREVIEW_H);
        Size { w: room.w.min(style::READING_W), h: h.min(room.h) }
    }
    fn draw(&mut self, _gfx: &Gfx, dc: &ID2D1DeviceContext, size: Size) -> Result<()> {
        self.begin_frame(size);
        let right = (size.w - style::TEXT_PAD).max(style::TEXT_PAD);
        let bottom = (size.h - style::TEXT_PAD).max(style::TEXT_PAD);
        let rows = gfx::rect(style::TEXT_PAD, Self::ROWS_TOP, right, bottom.max(Self::ROWS_TOP));
        Self::clipped(dc, rows, || self.draw_rows(dc, size, Span { top: self.top.into(), height: size.h }))?;
        self.draw_fixed(dc, size)
    }
    fn slide(&self) -> Option<Slide> {
        self.glide.slide(self.top.into(), Self::ROWS_TOP, style::TEXT_PAD)
    }
    fn draw_page(&mut self, _gfx: &Gfx, dc: &ID2D1DeviceContext, size: Size, span: Span) -> Result<bool> {
        let right = (size.w - style::TEXT_PAD).max(style::TEXT_PAD);
        let between_pads = gfx::rect(style::TEXT_PAD, 0.0, right, span.height);
        Self::clipped(dc, between_pads, || self.draw_rows(dc, size, span)).map(|()| true)
    }
    fn draw_overlay(&mut self, _gfx: &Gfx, dc: &ID2D1DeviceContext, size: Size) -> Result<()> {
        self.begin_frame(size);
        self.draw_fixed(dc, size)
    }
    fn wheel(&mut self, notches: f32, size: Size) -> bool {
        let horizontal = crate::keys::shift_held();
        let delta = wheel::distance(notches, style::TABLE_ROW_H, Self::view_height(size));
        if horizontal {
            return self.scroll(self.left - delta, self.top, size);
        }
        let (at, max) = (f64::from(self.top), f64::from((self.rows_height() - Self::view_height(size)).max(0.0)));
        match self.glide.turn(at, (self.glide.target(at) - f64::from(delta)).clamp(0.0, max)) {
            wheel::Turn::Still => false,
            wheel::Turn::Jump(to) => self.scroll(self.left, to as f32, size),
            wheel::Turn::Glide => true,
        }
    }
    fn key(&mut self, key: NavKey, size: Size) -> bool {
        let horizontal = crate::keys::shift_held();
        let current = if horizontal { self.left } else { self.top };
        let page = if horizontal { size.w - style::TEXT_PAD * 2.0 } else { Self::view_height(size) };
        let target = match key {
            NavKey::PageUp => current - page,
            NavKey::PageDown => current + page,
            NavKey::Home => 0.0,
            NavKey::End => f32::MAX,
            _ => return false,
        };
        if horizontal { self.scroll(target, self.top, size) } else { self.scroll(self.left, target, size) }
    }
    fn hover(&mut self, at: Option<(f32, f32)>, _: Size) -> bool {
        if at.is_none() {
            return false;
        }
        let a = self.bar.poke();
        let b = self.horizontal.poke(Instant::now());
        a || b
    }
    fn due(&self) -> Option<Instant> {
        [self.bar.due(), self.horizontal.due(Instant::now()), self.glide.due()].into_iter().flatten().min()
    }
    fn facts(&self) -> Option<String> {
        let mut facts = format!("{} rows × {} columns", self.data.rows.len().saturating_sub(1), self.data.columns);
        if self.data.cut_bytes {
            facts.push_str(" · first 4 MB");
        }
        if self.data.cut_structure {
            facts.push_str(" · first table section");
        }
        Some(facts)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn detects_delimiters_outside_quotes() {
        assert_eq!(delimiter(b"a,b\n1,2\n"), b',');
        assert_eq!(delimiter(b"a;b\n\"commas,,,\";2\n"), b';');
        assert_eq!(delimiter(b"a\tb\n1\t2\n"), b'\t');
    }
    #[test]
    fn quoting_ragged_rows_and_empty_input() {
        let data = parse(b"a,b\n\"one\ntwo\",\"escaped \"\"quote\"\"\"\nshort\nx,y,z", b',', false).unwrap();
        assert_eq!(data.columns, 3);
        assert_eq!(data.rows[1][0], "one\ntwo");
        assert_eq!(data.rows[1][1], "escaped \"quote\"");
        assert_eq!(data.rows[2].len(), 1);
        assert!(parse(b"", b',', false).unwrap().rows.is_empty());
        assert!(parse(b"a\n\xff", b',', false).is_err());
        assert!(parse(b"a,b\n\"unterminated", b',', false).is_err());
        assert!(parse(b"a,b\n\"unterminated", b',', true).is_ok());
        assert!(parse(b"a,b\n\"quoted\"trailing,x", b',', false).is_err());
        assert!(parse(b"a,b\nx,\xc3", b',', false).is_err());
        assert_eq!(parse(b"a,b\nx,\xc3", b',', true).unwrap().rows[1][1], "");
        assert_eq!(parse(b"\xef\xbb\xbf\"Name\",Value\nx,1", b',', false).unwrap().rows[0][0], "Name");
    }
    #[test]
    fn structural_and_cell_caps_bound_overhead() {
        let input = "x,".repeat(MAX_COLUMNS + 1);
        assert!(parse(input.as_bytes(), b',', true).is_err());
        let input = "x\n".repeat(MAX_ROWS + 1);
        let data = parse(input.as_bytes(), b',', false).unwrap();
        assert_eq!(data.rows.len(), MAX_ROWS);
        assert!(data.cut_structure);
        let row = "x,".repeat(MAX_COLUMNS - 1) + "x\n";
        let data = parse(row.repeat(MAX_CELLS / MAX_COLUMNS + 1).as_bytes(), b',', true).unwrap();
        assert_eq!(data.columns, MAX_COLUMNS);
        assert!(data.rows.iter().map(Vec::len).sum::<usize>() <= MAX_CELLS);
        assert!(data.cut_structure && data.cut_bytes);
        let input = "é".repeat(MAX_CELL_CHARS + 1);
        let short = shorten(&input);
        assert_eq!(short.chars().count(), MAX_CELL_CHARS + 1);
        assert!(short.ends_with('…'));
    }
}
