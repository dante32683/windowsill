//! A bounded, read-only tree of archive members. Opening members is deliberately left to the archive's app.

mod external;
mod listing;
pub(crate) mod package;

use crate::{Content, Gfx, NavKey, Scrollbar, Size, Slide, Span, gfx, style, wheel};
use external::{Job, Outcome, Poll};
use listing::Listing;
pub(crate) use listing::READ_TIME;
use std::{
    path::Path,
    time::{Duration, Instant},
};
use windows::{
    Win32::Graphics::{
        Direct2D::{D2D1_ANTIALIAS_MODE_PER_PRIMITIVE, ID2D1DeviceContext},
        DirectWrite::{
            DWRITE_FONT_WEIGHT_NORMAL, DWRITE_PARAGRAPH_ALIGNMENT_CENTER, DWRITE_TEXT_ALIGNMENT_TRAILING, DWRITE_TRIMMING,
            DWRITE_TRIMMING_GRANULARITY_CHARACTER, DWRITE_WORD_WRAPPING_NO_WRAP, IDWriteTextFormat,
        },
    },
    core::Result,
};

pub struct Archive {
    listing: Listing,
    /// A 7z or RAR listing that tar.exe is still producing. Dropping the archive kills the process.
    job: Option<Job>,
    next_poll: Instant,
    scroll: f32,
    glide: wheel::Glide,
    scrollbar: Scrollbar,
    format: IDWriteTextFormat,
    detail: IDWriteTextFormat,
    number: IDWriteTextFormat,
    icon: IDWriteTextFormat,
    notice_format: IDWriteTextFormat,
}

impl Archive {
    /// None means the file has no listing to show (7z or RAR that tar.exe couldn't read), so the caller shows the
    /// plain icon card without an error.
    pub fn open(gfx: &Gfx, path: &Path) -> Result<Option<Self>> {
        if !external::handles(path) {
            return Self::with(gfx, listing::read(path, READ_TIME)?, None).map(Some);
        }
        let Some(job) = Job::start(path) else { return Ok(None) };
        // Like the in-process readers, wait only the archive time budget. A slower tar.exe run keeps going in the
        // background and fills the list in when it finishes (or is killed at its own limit).
        match job.poll(READ_TIME) {
            Poll::Done(Outcome::Nothing) => Ok(None),
            Poll::Done(Outcome::Listing(listing)) => Self::with(gfx, listing, None).map(Some),
            Poll::Running => Self::with(gfx, Listing::default(), Some(job)).map(Some),
        }
    }

    fn with(gfx: &Gfx, listing: Listing, job: Option<Job>) -> Result<Self> {
        let format = gfx.format(style::UI_FONT, style::BODY_SIZE, DWRITE_FONT_WEIGHT_NORMAL)?;
        let detail = gfx.format(style::UI_FONT, style::SMALL_SIZE, DWRITE_FONT_WEIGHT_NORMAL)?;
        let number = gfx.format(style::UI_FONT, style::SMALL_SIZE, DWRITE_FONT_WEIGHT_NORMAL)?;
        let icon = gfx.format(style::ICON_FONT, style::SMALL_SIZE, DWRITE_FONT_WEIGHT_NORMAL)?;
        let notice_format = gfx.format(style::UI_FONT, style::SMALL_SIZE, DWRITE_FONT_WEIGHT_NORMAL)?;
        unsafe {
            let ellipsis = gfx.dwrite.CreateEllipsisTrimmingSign(&format)?;
            format.SetTrimming(
                &DWRITE_TRIMMING { granularity: DWRITE_TRIMMING_GRANULARITY_CHARACTER, delimiter: 0, delimiterCount: 0 },
                &ellipsis,
            )?;
            for item in [&format, &detail, &number, &icon] {
                item.SetWordWrapping(DWRITE_WORD_WRAPPING_NO_WRAP)?;
                item.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_CENTER)?;
            }
            number.SetTextAlignment(DWRITE_TEXT_ALIGNMENT_TRAILING)?;
        }
        let next_poll = Instant::now() + Duration::from_millis(style::LOAD_POLL_MS);
        Ok(Self {
            listing,
            job,
            next_poll,
            scroll: 0.0,
            glide: wheel::Glide::default(),
            scrollbar: Scrollbar::default(),
            format,
            detail,
            number,
            icon,
            notice_format,
        })
    }

    /// Takes the finished tar.exe listing, if it has arrived.
    fn poll(&mut self) {
        let Some(job) = &self.job else { return };
        self.next_poll = Instant::now() + Duration::from_millis(style::LOAD_POLL_MS);
        let Poll::Done(outcome) = job.poll(Duration::ZERO) else { return };
        // The card is already showing, so "nothing readable" can't fall back to the icon card any more.
        self.listing = match outcome {
            Outcome::Listing(listing) => listing,
            Outcome::Nothing => Listing::unreadable(),
        };
        self.job = None;
    }

    /// Height of everything but the rows: padding, the column header, and the notice line (always reserved).
    const CHROME_H: f32 = style::TEXT_PAD * 2.0 + style::ARCHIVE_HEADER_H + style::ARCHIVE_NOTICE_H;

    fn view(size: Size) -> f32 {
        (size.h - Self::CHROME_H).max(0.0)
    }

    /// Where the rows begin in the view, under the padding and the column header. Row `i` starts
    /// `ROWS_TOP + i * ARCHIVE_ROW_H` DIPs down the content.
    const ROWS_TOP: f32 = style::TEXT_PAD + style::ARCHIVE_HEADER_H;

    /// The columns' left edges and where the name column ends: (size, date, name end).
    fn columns(size: Size) -> (f32, f32, f32) {
        let date_x = size.w - style::TEXT_PAD - style::ARCHIVE_DATE_W;
        let size_x = date_x - style::ARCHIVE_SIZE_W - style::ARCHIVE_COLUMN_GAP;
        (size_x, date_x, size_x - style::ARCHIVE_COLUMN_GAP)
    }

    /// What every draw starts with: takes in the finished listing, advances the wheel's glide by a frame, and
    /// holds the scroll to the list.
    fn begin_frame(&mut self, size: Size) {
        self.poll();
        if let Some(gliding) = self.glide.step(self.scroll.into()) {
            self.move_to(gliding as f32, size);
        }
        self.scroll = self.scroll.min((self.total() - Self::view(size)).max(0.0));
    }

    /// Draws the rows of `span` (the page, which scrolls).
    fn draw_rows(&self, dc: &ID2D1DeviceContext, size: Size, span: Span) -> Result<()> {
        let (pad, top, row_h) = (style::TEXT_PAD, Self::ROWS_TOP, style::ARCHIVE_ROW_H);
        let (size_x, date_x, name_end) = Self::columns(size);
        let right = size.w - pad;
        if self.listing.entries.is_empty() {
            let empty = if self.job.is_some() {
                "Reading archive…"
            } else if self.listing.notice.is_some() {
                "No entries could be read"
            } else {
                "This archive is empty"
            };
            gfx::text(dc, empty, &self.format, gfx::rect(pad, top, right, top + row_h), style::TEXT_DIM)?;
        }
        let first = ((span.top / f64::from(row_h)).floor().max(0.0)) as usize;
        let count = (span.height / row_h).ceil() as usize + 1;
        for (index, entry) in self.listing.entries.iter().enumerate().skip(first).take(count) {
            let y = span.y_of(f64::from(top) + index as f64 * f64::from(row_h));
            // Keep deeply nested names readable in a narrow card; names still trim with an ellipsis.
            let indent = (entry.depth as f32 * style::ARCHIVE_INDENT).min((name_end - pad) * style::ARCHIVE_MAX_INDENT_SHARE);
            let x = pad + indent;
            let band = |left: f32, right: f32| gfx::rect(left, y, right, y + row_h);
            let glyph = if entry.directory { style::LIST_FOLDER_GLYPH } else { style::LIST_FILE_GLYPH };
            gfx::text(dc, glyph, &self.icon, band(x, x + style::LIST_ICON_W), style::TEXT_DIM)?;
            let name = entry.path.rsplit('/').find(|p| !p.is_empty()).unwrap_or(&entry.path);
            gfx::text(dc, name, &self.format, band(x + style::LIST_ICON_W, name_end), style::TEXT)?;
            let bytes = match entry.size {
                Some(size) if !entry.directory => gfx::bytes(size),
                _ => style::UNKNOWN_VALUE.into(),
            };
            let date = if entry.date.is_empty() { style::UNKNOWN_VALUE } else { &entry.date };
            gfx::text(dc, &bytes, &self.number, band(size_x, date_x - style::ARCHIVE_COLUMN_GAP), style::TEXT_DIM)?;
            gfx::text(dc, date, &self.number, band(date_x, right), style::TEXT_DIM)?;
        }
        Ok(())
    }

    /// What stays put around the rows: the column header, the notice line, and the scroll thumb.
    fn draw_fixed(&mut self, dc: &ID2D1DeviceContext, size: Size) -> Result<()> {
        let (pad, top, view) = (style::TEXT_PAD, Self::ROWS_TOP, Self::view(size));
        let (size_x, date_x, name_end) = Self::columns(size);
        let (right, bottom) = (size.w - pad, top + view);
        gfx::text(dc, "Name", &self.detail, gfx::rect(pad, pad, name_end, top), style::TEXT_DIM)?;
        gfx::text(dc, "Size", &self.number, gfx::rect(size_x, pad, date_x - style::ARCHIVE_COLUMN_GAP, top), style::TEXT_DIM)?;
        gfx::text(dc, "Modified", &self.number, gfx::rect(date_x, pad, right, top), style::TEXT_DIM)?;
        if let Some(notice) = self.listing.note() {
            gfx::text(dc, &notice, &self.notice_format, gfx::rect(pad, bottom, right, size.h - pad), style::TEXT_DIM)?;
        }
        self.scrollbar.draw(dc, gfx::rect(0.0, top, size.w, bottom), view, self.total(), self.scroll)
    }

    fn total(&self) -> f32 {
        self.listing.entries.len() as f32 * style::ARCHIVE_ROW_H
    }

    fn move_to(&mut self, target: f32, size: Size) -> bool {
        let old = self.scroll;
        self.scroll = target.clamp(0.0, (self.total() - Self::view(size)).max(0.0));
        if self.scroll == old {
            false
        } else {
            self.scrollbar.poke();
            true
        }
    }
}

impl Content for Archive {
    fn kind(&self) -> crate::Kind {
        crate::Kind::Archive
    }
    fn fit(&self, room: Size, _scale: f32) -> Size {
        // A list still being read gets the full height, since the card doesn't resize when it arrives.
        let h = if self.job.is_some() {
            style::ARCHIVE_H
        } else {
            (Self::CHROME_H + self.total()).clamp(style::LIST_CARD_MIN_H, style::ARCHIVE_H)
        };
        Size { w: style::ARCHIVE_W.min(room.w), h: h.min(room.h) }
    }

    fn draw(&mut self, _gfx: &Gfx, dc: &ID2D1DeviceContext, size: Size) -> Result<()> {
        self.begin_frame(size);
        let (pad, top) = (style::TEXT_PAD, Self::ROWS_TOP);
        let (right, bottom) = (size.w - pad, top + Self::view(size));
        // SAFETY: the clip is popped below before any error leaves.
        unsafe { dc.PushAxisAlignedClip(&gfx::rect(pad, top, right, bottom), D2D1_ANTIALIAS_MODE_PER_PRIMITIVE) };
        let painted = self.draw_rows(dc, size, Span { top: self.scroll.into(), height: size.h });
        unsafe { dc.PopAxisAlignedClip() };
        painted?;
        self.draw_fixed(dc, size)
    }

    fn slide(&self) -> Option<Slide> {
        // A listing still arriving would change the rows under the slide.
        if self.job.is_some() {
            return None;
        }
        self.glide.slide(self.scroll.into(), Self::ROWS_TOP, style::TEXT_PAD + style::ARCHIVE_NOTICE_H)
    }

    fn draw_page(&mut self, _gfx: &Gfx, dc: &ID2D1DeviceContext, size: Size, span: Span) -> Result<bool> {
        self.draw_rows(dc, size, span).map(|()| true)
    }

    fn draw_overlay(&mut self, _gfx: &Gfx, dc: &ID2D1DeviceContext, size: Size) -> Result<()> {
        self.begin_frame(size);
        self.draw_fixed(dc, size)
    }

    fn wheel(&mut self, notches: f32, size: Size) -> bool {
        let (at, max) = (f64::from(self.scroll), f64::from((self.total() - Self::view(size)).max(0.0)));
        let turned = self.glide.target(at) - f64::from(wheel::distance(notches, style::ARCHIVE_ROW_H, Self::view(size)));
        match self.glide.turn(at, turned.clamp(0.0, max)) {
            wheel::Turn::Still => false,
            wheel::Turn::Jump(to) => self.move_to(to as f32, size),
            wheel::Turn::Glide => true,
        }
    }

    fn key(&mut self, key: NavKey, size: Size) -> bool {
        let target = match key {
            NavKey::PageUp => self.scroll - Self::view(size),
            NavKey::PageDown => self.scroll + Self::view(size),
            NavKey::Home => 0.0,
            NavKey::End => self.total(),
            _ => return false,
        };
        self.move_to(target, size)
    }

    fn hover(&mut self, at: Option<(f32, f32)>, size: Size) -> bool {
        at.is_some() && self.total() > Self::view(size) && self.scrollbar.poke()
    }

    fn due(&self) -> Option<Instant> {
        [self.job.as_ref().map(|_| self.next_poll), self.scrollbar.due(), self.glide.due()].into_iter().flatten().min()
    }

    fn facts(&self) -> Option<String> {
        if self.job.is_some() {
            return None;
        }
        let listing = &self.listing;
        let partial = if listing.partial() { "at least " } else { "" };
        let files = if listing.files == 1 { "file" } else { "files" };
        Some(format!("{partial}{} {files}, {}", listing.files, gfx::bytes(listing.unpacked)))
    }
}
