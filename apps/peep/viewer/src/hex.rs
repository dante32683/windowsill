//! Hex view: the offset, 16 bytes in hex, and the same bytes as ASCII, for files with no better viewer.
//!
//! The whole file can be scrolled, however large: only the bytes around the view are read (seek and read, never
//! the file), so a 50 GB file opens at once and memory stays flat. Positions are `u64` rows, not DIPs, because a
//! row count of a huge file does not fit the precision of an `f32` scroll offset.

use crate::{Content, Gfx, Kind, NavKey, Scrollbar, Size, Slide, Span, ViewState, gfx, style, wheel};
use std::{fs::File, io, os::windows::fs::FileExt, path::Path};
use windows::{
    Win32::Graphics::{
        Direct2D::{D2D1_ANTIALIAS_MODE_PER_PRIMITIVE, ID2D1DeviceContext},
        DirectWrite::{
            DWRITE_FONT_WEIGHT_NORMAL, DWRITE_PARAGRAPH_ALIGNMENT_CENTER, DWRITE_TEXT_METRICS, DWRITE_WORD_WRAPPING_NO_WRAP,
            IDWriteTextFormat, IDWriteTextLayout,
        },
    },
    core::{Interface, Result},
};

/// Bytes in one row (the convention of every hex dump).
pub(crate) const ROW_BYTES: usize = 16;
/// A gap in the hex column after this many bytes, so the eye can count.
const GROUP_BYTES: usize = 8;
/// Rows kept in memory above and below what is on screen, so a wheel notch or a page key never waits for the disk.
const WINDOW_MARGIN_ROWS: u64 = 256;
/// The most rows held at once (64 KiB), whatever the card's height.
pub(crate) const MAX_WINDOW_ROWS: u64 = 4096;
/// Offsets are at least this many hex digits; a file over 4 GiB needs more.
const MIN_OFFSET_DIGITS: usize = 8;
/// Characters in the hex column: three per byte ("7F "), one extra for the group gap, without the trailing space.
const HEX_COLUMN_CHARS: usize = ROW_BYTES * 3 + (ROW_BYTES / GROUP_BYTES - 1) - 1;
/// What a byte that isn't printable ASCII shows as in the text column.
const NON_PRINTABLE: char = '.';
/// The card is sized to the file up to this many rows (a short file gets a short card).
const FIT_ROWS_CAP: u64 = 1 << 16;
const NOTICE_EMPTY: &str = "This file is empty";
const NOTICE_UNREADABLE: &str = "Couldn't read this part of the file";

/// Hex digits in the widest offset of a file `len` bytes long.
fn offset_digits(len: u64) -> usize {
    format!("{:X}", len.saturating_sub(1)).len().max(MIN_OFFSET_DIGITS)
}

/// `7F 45 4C 46 02 01 01 00  00 00 00 00 00 00 00 00`, padded with spaces when the row is short.
fn hex_text(bytes: &[u8]) -> String {
    let mut text = String::with_capacity(HEX_COLUMN_CHARS);
    for i in 0..ROW_BYTES {
        if i > 0 {
            text.push(' ');
            if i % GROUP_BYTES == 0 {
                text.push(' ');
            }
        }
        match bytes.get(i) {
            Some(byte) => text.push_str(&format!("{byte:02X}")),
            None => text.push_str("  "),
        }
    }
    text
}

fn ascii_text(bytes: &[u8]) -> String {
    bytes.iter().map(|&b| if (b' '..=b'~').contains(&b) { b as char } else { NON_PRINTABLE }).collect()
}

/// Reads up to `count` bytes at `start`, fewer at the end of the file.
fn read_at(file: &File, start: u64, count: usize) -> io::Result<Vec<u8>> {
    let mut bytes = vec![0; count];
    let mut got = 0;
    while got < count {
        let n = file.seek_read(&mut bytes[got..], start + got as u64)?;
        if n == 0 {
            break;
        }
        got += n;
    }
    bytes.truncate(got);
    Ok(bytes)
}

/// The bytes around the view, read on demand from the file.
struct Window {
    file: File,
    len: u64,
    /// The bytes held start at byte `start` of the file.
    start: u64,
    bytes: Vec<u8>,
    unreadable: bool,
}

impl Window {
    fn new(file: File, len: u64) -> Window {
        Window { file, len, start: 0, bytes: Vec::new(), unreadable: false }
    }

    fn rows(&self) -> u64 {
        self.len.div_ceil(ROW_BYTES as u64)
    }

    /// Makes sure the bytes of rows `top..top + rows` are held, reading a window around them when they are not.
    fn ensure(&mut self, top: u64, rows: u64) {
        let need_start = top.saturating_mul(ROW_BYTES as u64);
        let need_end = top.saturating_add(rows).saturating_mul(ROW_BYTES as u64).min(self.len);
        let held_end = self.start + self.bytes.len() as u64;
        if !self.unreadable && need_start >= self.start && need_end <= held_end {
            return;
        }
        let start_row = top.saturating_sub(WINDOW_MARGIN_ROWS);
        let window_rows = (rows + 2 * WINDOW_MARGIN_ROWS).min(MAX_WINDOW_ROWS);
        self.start = start_row * ROW_BYTES as u64;
        let count = (window_rows * ROW_BYTES as u64).min(self.len.saturating_sub(self.start)) as usize;
        match read_at(&self.file, self.start, count) {
            Ok(bytes) => {
                self.bytes = bytes;
                self.unreadable = false;
            }
            Err(_) => {
                self.bytes = Vec::new();
                self.unreadable = true;
            }
        }
    }

    /// The bytes of row `row`, if they are held.
    fn row(&self, row: u64) -> &[u8] {
        let from = (row * ROW_BYTES as u64).checked_sub(self.start).filter(|&f| f < self.bytes.len() as u64);
        let Some(from) = from else { return &[] };
        let from = from as usize;
        &self.bytes[from..(from + ROW_BYTES).min(self.bytes.len())]
    }
}

pub(crate) struct Hex {
    window: Window,
    /// First row on screen.
    top: u64,
    /// How far the top row is scrolled off the top, in DIPs: under a row, and nonzero only while the wheel glides.
    slide: f32,
    glide: wheel::Glide,
    wheel_remainder: f32,
    scrollbar: Scrollbar,
    /// The most the view could scroll when last drawn, in rows.
    max_top: u64,
    adv: f32,
    format: IDWriteTextFormat,
    notice: IDWriteTextFormat,
}

impl Hex {
    pub fn open(gfx: &Gfx, path: &Path) -> Result<Hex> {
        let file = File::open(path)?;
        let len = file.metadata()?.len();
        let format = gfx.format(style::MONO_FONT, style::CODE_SIZE, DWRITE_FONT_WEIGHT_NORMAL)?;
        let notice = gfx.format(style::UI_FONT, style::BODY_SIZE, DWRITE_FONT_WEIGHT_NORMAL)?;
        // SAFETY: the formats are valid COM objects owned by this card.
        unsafe {
            for item in [&format, &notice] {
                item.SetWordWrapping(DWRITE_WORD_WRAPPING_NO_WRAP)?;
                item.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_CENTER)?;
            }
        }
        let probe = gfx.layout("M", &format, 1000.0, 1000.0)?;
        let mut metrics = DWRITE_TEXT_METRICS::default();
        // SAFETY: DirectWrite writes into initialized metrics storage.
        unsafe { probe.cast::<IDWriteTextLayout>()?.GetMetrics(&mut metrics)? };
        let mut hex = Hex {
            window: Window::new(file, len),
            top: 0,
            slide: 0.0,
            glide: wheel::Glide::default(),
            wheel_remainder: 0.0,
            scrollbar: Scrollbar::default(),
            max_top: 0,
            adv: metrics.widthIncludingTrailingWhitespace.max(1.0),
            format,
            notice,
        };
        // The first screen is read now, so the card never opens empty and then fills in.
        hex.window.ensure(0, WINDOW_MARGIN_ROWS);
        Ok(hex)
    }

    fn total_rows(&self) -> u64 {
        self.window.rows()
    }

    fn view_rows(size: Size) -> u64 {
        (((size.h - 2.0 * style::TEXT_PAD) / style::HEX_ROW_H).floor() as u64).max(1)
    }

    fn move_to(&mut self, target: u64, size: Size) -> bool {
        let old = self.top;
        self.max_top = self.total_rows().saturating_sub(Self::view_rows(size));
        self.top = target.min(self.max_top);
        if self.top == old {
            return false;
        }
        // A move lands on a whole row, which also ends any wheel glide (`Glide::step`).
        self.slide = 0.0;
        self.scrollbar.poke();
        true
    }

    /// How far the view is scrolled, in DIPs from the top of the file.
    fn offset(&self) -> f64 {
        self.top as f64 * f64::from(style::HEX_ROW_H) + f64::from(self.slide)
    }

    /// Shows the view scrolled `offset` DIPs, between rows: one frame of the wheel's glide.
    fn slide_to(&mut self, offset: f64) {
        let row_h = f64::from(style::HEX_ROW_H);
        let row = (offset / row_h).floor().max(0.0);
        let top = (row as u64).min(self.max_top);
        // Past the last row there is nothing further to slide into.
        self.slide = if top < self.max_top { (offset - row * row_h) as f32 } else { 0.0 };
        if top != self.top {
            self.top = top;
            self.scrollbar.poke();
        }
    }

    /// What every draw starts with: holds the view to the file and advances the wheel's glide by a frame.
    fn begin_frame(&mut self, size: Size) {
        self.move_to(self.top, size);
        if let Some(gliding) = self.glide.step(self.offset()) {
            self.slide_to(gliding);
        }
        if self.top >= self.max_top {
            self.slide = 0.0;
        }
    }

    /// Draws the rows of `span` (the page, which scrolls), leaving out rows that would end at or above `skip_above`
    /// in the drawing. Row `r` starts `TEXT_PAD + r * HEX_ROW_H` DIPs down the content. False when the file
    /// couldn't be read.
    fn draw_rows(&mut self, dc: &ID2D1DeviceContext, size: Size, span: Span, skip_above: f32) -> Result<bool> {
        let (pad, row_h) = (style::TEXT_PAD, f64::from(style::HEX_ROW_H));
        let first = ((span.top + f64::from(skip_above - pad)) / row_h).floor().max(0.0) as u64;
        // Every row that starts above the drawing's bottom edge.
        let end = ((span.top + f64::from(span.height - pad)) / row_h).ceil().max(0.0) as u64;
        let end = end.min(self.total_rows());
        self.window.ensure(first, end.saturating_sub(first));
        if self.window.unreadable {
            return Ok(false);
        }
        let digits = offset_digits(self.window.len);
        let (hex_x, ascii_x) = (self.hex_x(), self.ascii_x());
        for row in first..end {
            let y = span.y_of(f64::from(pad) + row as f64 * row_h);
            let bytes = self.window.row(row);
            let band = |left: f32, right: f32| gfx::rect(left, y, right, y + style::HEX_ROW_H);
            let offset = format!("{:0digits$X}", row * ROW_BYTES as u64);
            gfx::text(dc, &offset, &self.format, band(pad, hex_x), style::TEXT_DIM)?;
            gfx::text(dc, &hex_text(bytes), &self.format, band(hex_x, ascii_x), style::TEXT)?;
            gfx::text(dc, &ascii_text(bytes), &self.format, band(ascii_x, size.w - pad), style::TEXT_DIM)?;
        }
        Ok(true)
    }

    /// The scroll thumb, which stays put over the rows.
    fn draw_thumb(&mut self, dc: &ID2D1DeviceContext, size: Size) -> Result<()> {
        let pad = style::TEXT_PAD;
        // Rows are the unit; at 3 billion rows an f32 still places the thumb to the pixel.
        let track = gfx::rect(0.0, pad, size.w, size.h - pad);
        let scrolled_rows = self.top as f32 + self.slide / style::HEX_ROW_H;
        let view = Self::view_rows(size) as f32;
        self.scrollbar.draw(dc, track, view, self.total_rows() as f32, scrolled_rows)
    }

    fn offset_width(&self) -> f32 {
        offset_digits(self.window.len) as f32 * self.adv
    }

    fn hex_x(&self) -> f32 {
        style::TEXT_PAD + self.offset_width() + style::HEX_COLUMN_GAP_CHARS as f32 * self.adv
    }

    fn ascii_x(&self) -> f32 {
        self.hex_x() + (HEX_COLUMN_CHARS + style::HEX_COLUMN_GAP_CHARS) as f32 * self.adv
    }
}

impl Content for Hex {
    fn kind(&self) -> Kind {
        Kind::Hex
    }

    fn fit(&self, room: Size, _scale: f32) -> Size {
        let w = self.ascii_x() + ROW_BYTES as f32 * self.adv + style::TEXT_PAD;
        let rows = self.total_rows().min(FIT_ROWS_CAP) as f32;
        let h = (style::TEXT_PAD * 2.0 + rows * style::HEX_ROW_H).clamp(style::LIST_CARD_MIN_H, style::ARCHIVE_H);
        Size { w: w.min(room.w), h: h.min(room.h) }
    }

    fn draw(&mut self, _gfx: &Gfx, dc: &ID2D1DeviceContext, size: Size) -> Result<()> {
        let pad = style::TEXT_PAD;
        self.begin_frame(size);
        if self.window.len == 0 {
            let row = gfx::rect(pad, pad, size.w - pad, pad + style::HEX_ROW_H);
            return gfx::text(dc, NOTICE_EMPTY, &self.notice, row, style::TEXT_DIM);
        }
        // Resting rows stay out of the padding above and below; gliding rows cross it (`Glide::closed`).
        let closed = self.glide.closed(self.offset(), pad);
        let area = gfx::rect(pad, closed, size.w - pad, size.h - closed);
        // SAFETY: the clip is popped below before any error leaves.
        unsafe { dc.PushAxisAlignedClip(&area, D2D1_ANTIALIAS_MODE_PER_PRIMITIVE) };
        // Rows that end in the closed padding above the first one are clipped away whole, so they are left out.
        let painted = self.draw_rows(dc, size, Span { top: self.offset(), height: size.h }, closed);
        unsafe { dc.PopAxisAlignedClip() };
        if !painted? {
            let row = gfx::rect(pad, pad, size.w - pad, pad + style::HEX_ROW_H);
            return gfx::text(dc, NOTICE_UNREADABLE, &self.notice, row, style::TEXT_DIM);
        }
        self.draw_thumb(dc, size)
    }

    fn slide(&self) -> Option<Slide> {
        let closed = self.glide.closed(self.offset(), style::TEXT_PAD);
        self.glide.slide(self.offset(), closed, closed)
    }

    fn draw_page(&mut self, _gfx: &Gfx, dc: &ID2D1DeviceContext, size: Size, span: Span) -> Result<bool> {
        self.draw_rows(dc, size, span, 0.0)
    }

    fn draw_overlay(&mut self, _gfx: &Gfx, dc: &ID2D1DeviceContext, size: Size) -> Result<()> {
        self.begin_frame(size);
        self.draw_thumb(dc, size)
    }

    fn wheel(&mut self, notches: f32, size: Size) -> bool {
        let distance = wheel::distance(notches, 1.0, Self::view_rows(size) as f32);
        let step = wheel::rows(&mut self.wheel_remainder, distance) as i64;
        if step == 0 {
            return false;
        }
        // The glide runs in DIPs and always rests on a whole row.
        self.move_to(self.top, size);
        let row_h = f64::from(style::HEX_ROW_H);
        let (at, max) = (self.offset(), self.max_top as f64 * row_h);
        match self.glide.turn(at, (self.glide.target(at) - step as f64 * row_h).clamp(0.0, max)) {
            wheel::Turn::Still => false,
            wheel::Turn::Jump(to) => self.move_to((to / row_h).round() as u64, size),
            wheel::Turn::Glide => {
                self.scrollbar.poke();
                true
            }
        }
    }

    fn key(&mut self, key: NavKey, size: Size) -> bool {
        let page = Self::view_rows(size).saturating_sub(1).max(1);
        let target = match key {
            NavKey::PageUp => self.top.saturating_sub(page),
            NavKey::PageDown => self.top.saturating_add(page),
            NavKey::Home => 0,
            NavKey::End => u64::MAX,
            _ => return false,
        };
        self.move_to(target, size)
    }

    fn hover(&mut self, at: Option<(f32, f32)>, size: Size) -> bool {
        at.is_some() && self.total_rows() > Self::view_rows(size) && self.scrollbar.poke()
    }

    fn due(&self) -> Option<std::time::Instant> {
        [self.scrollbar.due(), self.glide.due()].into_iter().flatten().min()
    }

    fn facts(&self) -> Option<String> {
        Some(gfx::bytes(self.window.len))
    }

    fn view_state(&self) -> Option<ViewState> {
        // Past 16 million rows (256 MB) an f32 rounds the row, so a reload of a huge file can land a few rows off.
        Some(ViewState { scroll: self.top as f32, at_end: self.max_top > 0 && self.top >= self.max_top })
    }

    fn restore_view(&mut self, state: ViewState) {
        // `draw` holds the row to the file, whatever it measures this time.
        self.top = if state.at_end { u64::MAX } else { state.scroll as u64 };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_full_row_groups_bytes_in_eights() {
        let bytes: Vec<u8> = (0..16).collect();
        let text = hex_text(&bytes);
        assert_eq!(text, "00 01 02 03 04 05 06 07  08 09 0A 0B 0C 0D 0E 0F");
        assert_eq!(text.len(), HEX_COLUMN_CHARS);
    }

    #[test]
    fn a_short_row_keeps_the_columns_aligned() {
        let text = hex_text(&[0x7F, 0x45]);
        assert_eq!(text.len(), HEX_COLUMN_CHARS);
        assert!(text.starts_with("7F 45 "));
        assert_eq!(hex_text(&[]).len(), HEX_COLUMN_CHARS);
    }

    #[test]
    fn only_printable_ascii_shows_as_itself() {
        assert_eq!(ascii_text(b"ELF\x7f\x00 ~\xff\n"), "ELF.. ~..");
        assert_eq!(ascii_text(&[]), "");
    }

    #[test]
    fn offsets_widen_past_four_gibibytes() {
        assert_eq!(offset_digits(0), 8);
        assert_eq!(offset_digits(1), 8);
        assert_eq!(offset_digits(1 << 32), 8);
        assert_eq!(offset_digits((1 << 32) + 1), 9);
        assert_eq!(offset_digits(50 * 1024 * 1024 * 1024), 9);
        assert_eq!(offset_digits(u64::MAX), 16);
    }

    /// A file in its own folder, which goes when the first value is dropped.
    fn temp(name: &str, bytes: &[u8]) -> (tempfile::TempDir, std::path::PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(name);
        std::fs::write(&path, bytes).unwrap();
        (dir, path)
    }

    #[test]
    fn reads_stop_at_the_end_and_start_anywhere() {
        let bytes: Vec<u8> = (0..100u8).collect();
        let (_dir, path) = temp("range.bin", &bytes);
        let file = File::open(&path).unwrap();
        assert_eq!(read_at(&file, 0, 4).unwrap(), [0, 1, 2, 3]);
        assert_eq!(read_at(&file, 98, 10).unwrap(), [98, 99]);
        assert_eq!(read_at(&file, 100, 10).unwrap(), Vec::<u8>::new());
        assert_eq!(read_at(&file, u64::from(u32::MAX) * 4, 10).unwrap(), Vec::<u8>::new());
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn a_window_holds_the_rows_around_the_view_and_no_more() {
        let bytes: Vec<u8> = (0..255u8).cycle().take(1_000_003).collect();
        let (_dir, path) = temp("window.bin", &bytes);
        let mut window = Window::new(File::open(&path).unwrap(), bytes.len() as u64);
        window.ensure(1000, 30);
        assert!(window.bytes.len() as u64 <= MAX_WINDOW_ROWS * ROW_BYTES as u64);
        assert_eq!(window.row(1000), &bytes[16_000..16_016]);
        assert_eq!(window.row(1029), &bytes[16_464..16_480]);
        // A row outside the window is empty until the next `ensure`, never wrong bytes.
        assert!(window.row(0).is_empty());
        window.ensure(0, 30);
        assert_eq!(window.row(0), &bytes[..16]);
        // The last row is short.
        let last = window.rows() - 1;
        window.ensure(last, 1);
        assert_eq!(window.row(last), &bytes[1_000_000..]);
        assert_eq!(window.row(last).len(), 3);
        assert!(window.row(last + 1).is_empty());
        std::fs::remove_file(path).unwrap();
    }

    /// A file of 6 GiB (past 32 bits) is windowed like any other: one window of at most 64 KiB is read, wherever
    /// the view is. The file is never written to, so it costs no disk time.
    #[test]
    fn a_huge_file_reads_only_a_window() {
        let (_dir, path) = temp("huge.bin", b"");
        let file = std::fs::OpenOptions::new().read(true).write(true).open(&path).unwrap();
        let len = 6 * 1024 * 1024 * 1024;
        file.set_len(len).unwrap();
        let mut window = Window::new(file, len);
        let last = window.rows() - 1;
        window.ensure(last, 30);
        assert!(window.bytes.len() as u64 <= MAX_WINDOW_ROWS * ROW_BYTES as u64);
        assert_eq!(window.row(last), &[0u8; ROW_BYTES][..]);
        window.ensure(window.rows() / 2, 30);
        assert!(window.bytes.len() as u64 <= MAX_WINDOW_ROWS * ROW_BYTES as u64);
        assert!(!window.unreadable);
        std::fs::remove_file(path).unwrap();
    }
}
