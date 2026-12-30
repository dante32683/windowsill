//! The shared details card: a few label and value facts at the top, then lists under them, drawn in the archive
//! viewer's look (same fonts, row heights, column header, and scroll indicator). Windows programs, ELF and Mach-O
//! files, MSIX packages, and Intel HEX files each build a [`Report`] and show it with [`Details`]; the format's own
//! parsing lives in its module, and nothing here reads a file.
//!
//! The facts and the lists scroll together as one column, so a small card still reaches everything.

use crate::{
    Click, Content, Gfx, Key, Kind, NavKey, Scrollbar, Size, Slide, Span, ViewState, facts, find::Handled, gfx,
    list_find::Finder, signature::Ticket, style, wheel,
};
use std::{
    sync::mpsc,
    time::{Duration, Instant},
};
use windows::{
    Win32::{
        Graphics::{
            Direct2D::{
                Common::D2D1_COLOR_F, D2D1_ANTIALIAS_MODE_PER_PRIMITIVE, D2D1_DRAW_TEXT_OPTIONS_CLIP, ID2D1DeviceContext,
                ID2D1SolidColorBrush,
            },
            DirectWrite::{
                DWRITE_FONT_WEIGHT_NORMAL, DWRITE_PARAGRAPH_ALIGNMENT_CENTER, DWRITE_TEXT_ALIGNMENT_TRAILING, DWRITE_TEXT_RANGE,
                DWRITE_TRIMMING, DWRITE_TRIMMING_GRANULARITY_CHARACTER, DWRITE_WORD_WRAPPING_NO_WRAP, IDWriteTextFormat,
            },
        },
        UI::Input::KeyboardAndMouse::VK_F,
    },
    core::Result,
};
use windows_numerics::Vector2;

/// Rows a report may hold across all its lists. Each format applies its own, tighter caps first and says "First N of
/// M"; this one is the backstop for the card's memory.
pub(crate) const MAX_ROWS: usize = 50_000;
/// Longest text kept for one name or value, in characters. An Intel HEX record can be 521 characters, and cutting
/// one would also stop it from being colored (`intel_hex.rs` checks it fits).
pub(crate) const MAX_TEXT_CHARS: usize = 1024;
/// One screen row of a mono section (Intel HEX records): colored byte ranges in the row's own text.
pub(crate) type Colored = (usize, usize, D2D1_COLOR_F);

/// A label and its value. A missing value is shown as a dash, so the row keeps its place.
pub(crate) struct Fact {
    pub label: &'static str,
    pub value: String,
}

impl Fact {
    pub fn new(label: &'static str, value: impl Into<String>) -> Fact {
        Fact { label, value: value.into() }
    }

    pub fn or_dash(label: &'static str, value: Option<String>) -> Fact {
        Fact { label, value: value.filter(|v| !v.is_empty()).unwrap_or_else(|| style::UNKNOWN_VALUE.to_owned()) }
    }
}

/// One list row: a name, indented `depth` steps, and up to two right-aligned values.
pub(crate) struct Row {
    pub depth: u8,
    pub name: String,
    pub cols: [String; 2],
}

impl Row {
    pub fn new(name: impl Into<String>) -> Row {
        Row { depth: 0, name: name.into(), cols: Default::default() }
    }

    pub fn nested(mut self, depth: u8) -> Row {
        self.depth = depth;
        self
    }

    pub fn cols(mut self, first: impl Into<String>, second: impl Into<String>) -> Row {
        self.cols = [first.into(), second.into()];
        self
    }
}

/// A titled list. A column exists when its header is not empty; they sit at the right edge, the last one outermost.
pub(crate) struct Section {
    pub title: String,
    pub columns: [&'static str; 2],
    pub rows: Vec<Row>,
    /// "First 4,000 of 12,345 imports", or whatever else the reader should know about the list.
    pub note: Option<String>,
    /// What to say when there are no rows and no note.
    pub empty: &'static str,
    /// Draws the rows in the monospace font with these colored ranges (Intel HEX records).
    pub coloring: Option<fn(&str) -> Vec<Colored>>,
}

impl Section {
    pub fn new(title: impl Into<String>, empty: &'static str) -> Section {
        Section { title: title.into(), columns: ["", ""], rows: Vec::new(), note: None, empty, coloring: None }
    }

    fn footer(&self) -> Option<&str> {
        match (&self.note, self.rows.is_empty()) {
            (Some(note), _) => Some(note),
            (None, true) => Some(self.empty),
            (None, false) => None,
        }
    }
}

/// A fact that is computed in the background (a program's signature). It shows "Checking…" until the value arrives.
/// The ticket is held while the card wants the answer: dropping the card tells the worker to stop.
pub(crate) struct Late {
    pub fact: usize,
    pub ticket: Ticket,
}

/// Shown while a late fact is being worked out.
const CHECKING: &str = "Checking…";
/// Shown when the worker for a late fact ended without an answer.
pub(crate) const CHECK_FAILED: &str = "Couldn't check";
/// Said under each list when a read was refused (a size cap or the time budget), so a row that is missing is not
/// taken for one that doesn't exist.
const CUT_SHORT_NOTE: &str = "Reading stopped early";

pub(crate) struct Report {
    pub kind: Kind,
    /// The line of facts in the card's title (`Content::facts`).
    pub summary: Option<String>,
    pub facts: Vec<Fact>,
    pub sections: Vec<Section>,
    pub late: Option<Late>,
}

impl Report {
    /// Adds "Reading stopped early" to every list: the file was read only in part.
    pub fn note_cut_short(&mut self) {
        for section in &mut self.sections {
            section.note = Some(match section.note.take() {
                Some(note) => format!("{note} \u{00B7} {CUT_SHORT_NOTE}"),
                None => CUT_SHORT_NOTE.to_owned(),
            });
        }
    }
}

/// A list's note when it was cut: `First 4,000 of 12,345 imports`.
pub(crate) fn cut_note(shown: usize, total: usize, noun: &str) -> Option<String> {
    (shown < total).then(|| format!("First {} of {} {noun}", facts::group(shown as u64), facts::group(total as u64)))
}

/// Replaces control characters with spaces and keeps at most `MAX_TEXT_CHARS` characters, so a hostile name can
/// neither break a row apart nor be enormous.
pub(crate) fn clean(text: &str) -> String {
    let mut chars = text.chars().map(|c| if c.is_control() { ' ' } else { c });
    let mut out: String = chars.by_ref().take(MAX_TEXT_CHARS).collect();
    if chars.next().is_some() {
        out.push('…');
    }
    out
}

/// What one screen line of the card is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Line {
    Fact(u32),
    /// The hairline between the facts and the lists.
    Rule,
    Heading(u32),
    Row(u32, u32),
    /// A section's note, or its "none" text.
    Footer(u32),
}

impl Line {
    fn height(self) -> f32 {
        match self {
            Line::Fact(_) => style::DETAILS_FACT_H,
            Line::Rule => style::DETAILS_RULE_GAP * 2.0 + style::TABLE_RULE_W,
            Line::Heading(_) => style::ARCHIVE_HEADER_H,
            Line::Row(..) | Line::Footer(_) => style::ARCHIVE_ROW_H,
        }
    }
}

/// The lines in order, and where each starts (the last entry is the total height).
fn arrange(facts: usize, sections: &[Section]) -> (Vec<Line>, Vec<f32>) {
    let mut lines: Vec<Line> = (0..facts as u32).map(Line::Fact).collect();
    if facts > 0 && !sections.is_empty() {
        lines.push(Line::Rule);
    }
    for (s, section) in sections.iter().enumerate() {
        lines.push(Line::Heading(s as u32));
        lines.extend((0..section.rows.len() as u32).map(|r| Line::Row(s as u32, r)));
        if section.footer().is_some() {
            lines.push(Line::Footer(s as u32));
        }
    }
    let mut tops = Vec::with_capacity(lines.len() + 1);
    let mut y = 0.0;
    for line in &lines {
        tops.push(y);
        y += line.height();
    }
    tops.push(y);
    (lines, tops)
}

pub(crate) struct Details {
    kind: Kind,
    summary: Option<String>,
    facts: Vec<Fact>,
    sections: Vec<Section>,
    late: Option<Late>,
    lines: Vec<Line>,
    tops: Vec<f32>,
    scroll: f32,
    /// The farthest the view could scroll when last drawn.
    max_scroll: f32,
    glide: wheel::Glide,
    scrollbar: Scrollbar,
    finder: Option<Finder>,
    next_poll: Instant,
    format: IDWriteTextFormat,
    label: IDWriteTextFormat,
    number: IDWriteTextFormat,
    mono: IDWriteTextFormat,
}

impl Details {
    pub fn new(gfx: &Gfx, report: Report) -> Result<Details> {
        let Report { kind, summary, mut facts, mut sections, late } = report;
        for fact in &mut facts {
            fact.value = clean(&fact.value);
        }
        let mut budget = MAX_ROWS;
        for section in &mut sections {
            section.rows.truncate(budget);
            budget -= section.rows.len();
            for row in &mut section.rows {
                row.name = clean(&row.name);
                for col in &mut row.cols {
                    *col = clean(col);
                }
            }
        }
        let (lines, tops) = arrange(facts.len(), &sections);
        let format = gfx.format(style::UI_FONT, style::BODY_SIZE, DWRITE_FONT_WEIGHT_NORMAL)?;
        let label = gfx.format(style::UI_FONT, style::SMALL_SIZE, DWRITE_FONT_WEIGHT_NORMAL)?;
        let number = gfx.format(style::UI_FONT, style::SMALL_SIZE, DWRITE_FONT_WEIGHT_NORMAL)?;
        let mono = gfx.format(style::MONO_FONT, style::CODE_SIZE, DWRITE_FONT_WEIGHT_NORMAL)?;
        // SAFETY: the formats are valid COM objects owned by this card.
        unsafe {
            let ellipsis = gfx.dwrite.CreateEllipsisTrimmingSign(&format)?;
            format.SetTrimming(
                &DWRITE_TRIMMING { granularity: DWRITE_TRIMMING_GRANULARITY_CHARACTER, delimiter: 0, delimiterCount: 0 },
                &ellipsis,
            )?;
            for item in [&format, &label, &number, &mono] {
                item.SetWordWrapping(DWRITE_WORD_WRAPPING_NO_WRAP)?;
                item.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_CENTER)?;
            }
            number.SetTextAlignment(DWRITE_TEXT_ALIGNMENT_TRAILING)?;
        }
        let mut details = Details {
            kind,
            summary,
            facts,
            sections,
            late,
            lines,
            tops,
            scroll: 0.0,
            max_scroll: 0.0,
            glide: wheel::Glide::default(),
            scrollbar: Scrollbar::default(),
            finder: None,
            next_poll: Instant::now() + Duration::from_millis(style::LOAD_POLL_MS),
            format,
            label,
            number,
            mono,
        };
        if let Some(late) = &details.late {
            details.facts[late.fact].value = CHECKING.to_owned();
        }
        Ok(details)
    }

    fn total(&self) -> f32 {
        self.tops.last().copied().unwrap_or(0.0)
    }

    /// The whole column's height: the top and bottom padding and every line.
    fn content_h(&self) -> f32 {
        style::TEXT_PAD * 2.0 + self.total()
    }

    fn max_scroll(&self, size: Size) -> f32 {
        (self.content_h() - size.h).max(0.0)
    }

    fn move_to(&mut self, target: f32, size: Size) -> bool {
        let old = self.scroll;
        self.max_scroll = self.max_scroll(size);
        self.scroll = target.clamp(0.0, self.max_scroll);
        if self.scroll == old {
            return false;
        }
        self.scrollbar.poke();
        true
    }

    /// Takes the late fact's value once the worker has sent it.
    fn poll(&mut self) {
        let Some(late) = &self.late else { return };
        self.next_poll = Instant::now() + Duration::from_millis(style::LOAD_POLL_MS);
        let value = match late.ticket.answer.try_recv() {
            Ok(value) => clean(&value),
            Err(mpsc::TryRecvError::Empty) => return,
            Err(mpsc::TryRecvError::Disconnected) => CHECK_FAILED.to_owned(),
        };
        let fact = late.fact;
        self.facts[fact].value = value;
        self.late = None;
    }

    /// The row's text as the find box sees it: one line per screen line.
    fn line_text(&self, line: Line) -> String {
        match line {
            Line::Fact(i) => {
                let fact = &self.facts[i as usize];
                format!("{} {}", fact.label, fact.value)
            }
            Line::Rule => String::new(),
            Line::Heading(s) => self.sections[s as usize].title.clone(),
            Line::Row(s, r) => {
                let row = &self.sections[s as usize].rows[r as usize];
                format!("{} {} {}", row.name, row.cols[0], row.cols[1])
            }
            Line::Footer(s) => self.sections[s as usize].footer().unwrap_or_default().to_owned(),
        }
    }

    fn search_text(&self) -> String {
        let mut text = String::new();
        for (i, line) in self.lines.iter().enumerate() {
            if i > 0 {
                text.push('\n');
            }
            text.push_str(&self.line_text(*line));
        }
        text
    }

    /// The line at the top of the view.
    fn top_line(&self) -> usize {
        let at = (self.scroll - style::TEXT_PAD).max(0.0);
        self.tops.partition_point(|&t| t <= at).saturating_sub(1).min(self.lines.len().saturating_sub(1))
    }

    /// Scrolls so `line` is in view, leaving the view alone if it already is.
    fn reveal(&mut self, line: usize, size: Size) {
        let (top, bottom) = (style::TEXT_PAD + self.tops[line], style::TEXT_PAD + self.tops[line + 1]);
        if top < self.scroll || bottom > self.scroll + size.h {
            self.move_to(top - size.h / crate::find::REVEAL_DIVISOR as f32, size);
        }
    }

    /// Enter, F3, or an arrow: the next or previous matching row, wrapping.
    fn step_find(&mut self, forward: bool, size: Size) {
        let top = self.top_line();
        let Some(finder) = self.finder.as_mut() else { return };
        if let Some(line) = finder.step(forward, top) {
            self.reveal(line, size);
        }
    }

    fn work_find(&mut self, size: Size) {
        let top = self.top_line();
        let Some(finder) = self.finder.as_mut() else { return };
        finder.work();
        if let Some(line) = finder.settle(top) {
            self.reveal(line, size);
        }
    }

    fn draw_fact(&self, dc: &ID2D1DeviceContext, fact: usize, y: f32, right: f32) -> Result<()> {
        let pad = style::TEXT_PAD;
        let fact = &self.facts[fact];
        let h = style::DETAILS_FACT_H;
        let value_x = pad + style::DETAILS_LABEL_W;
        let color = if fact.value == CHECKING { style::TEXT_DIM } else { style::TEXT };
        gfx::text(dc, fact.label, &self.label, gfx::rect(pad, y, value_x, y + h), style::TEXT_DIM)?;
        gfx::text(dc, &fact.value, &self.format, gfx::rect(value_x, y, right, y + h), color)
    }

    fn draw_heading(&self, dc: &ID2D1DeviceContext, section: usize, y: f32, right: f32) -> Result<()> {
        let section = &self.sections[section];
        let pad = style::TEXT_PAD;
        let h = style::ARCHIVE_HEADER_H;
        let (columns, name_end) = column_edges(section, right);
        gfx::text(dc, &section.title, &self.label, gfx::rect(pad, y, name_end, y + h), style::TEXT_DIM)?;
        for (header, (left, edge)) in section.columns.iter().zip(columns) {
            gfx::text(dc, header, &self.number, gfx::rect(left, y, edge, y + h), style::TEXT_DIM)?;
        }
        Ok(())
    }

    fn draw_row(&self, gfx: &Gfx, dc: &ID2D1DeviceContext, inks: &mut Inks, at: (u32, u32), y: f32, right: f32) -> Result<()> {
        let section = &self.sections[at.0 as usize];
        let row = &section.rows[at.1 as usize];
        let pad = style::TEXT_PAD;
        let h = style::ARCHIVE_ROW_H;
        let (columns, name_end) = column_edges(section, right);
        let indent = (f32::from(row.depth) * style::ARCHIVE_INDENT).min((name_end - pad) * style::ARCHIVE_MAX_INDENT_SHARE);
        let x = pad + indent;
        match section.coloring {
            Some(coloring) => self.draw_colored(gfx, dc, inks, &row.name, coloring, gfx::rect(x, y, name_end, y + h))?,
            None => gfx::text(dc, &row.name, &self.format, gfx::rect(x, y, name_end, y + h), style::TEXT)?,
        }
        for (value, (left, edge)) in row.cols.iter().zip(columns) {
            if !value.is_empty() {
                gfx::text(dc, value, &self.number, gfx::rect(left, y, edge, y + h), style::TEXT_DIM)?;
            }
        }
        Ok(())
    }

    /// One line of monospace text with colored ranges, clipped to `area`.
    fn draw_colored(
        &self,
        gfx: &Gfx,
        dc: &ID2D1DeviceContext,
        inks: &mut Inks,
        text: &str,
        coloring: fn(&str) -> Vec<Colored>,
        area: windows::Win32::Graphics::Direct2D::Common::D2D_RECT_F,
    ) -> Result<()> {
        let layout =
            gfx.layout(text, &self.mono, (area.right - area.left).max(style::MIN_TEXT_LAYOUT_W), area.bottom - area.top)?;
        for (start, end, color) in coloring(text) {
            let brush = inks.get(dc, color)?;
            let range = DWRITE_TEXT_RANGE {
                startPosition: text[..start].encode_utf16().count() as u32,
                length: text[start..end].encode_utf16().count() as u32,
            };
            // SAFETY: the layout and brush are valid COM objects, and the range lies inside the layout's text.
            unsafe { layout.SetDrawingEffect(brush, range)? };
        }
        let ink = inks.get(dc, style::TEXT)?;
        // SAFETY: drawing happens inside the host's BeginDraw/EndDraw.
        unsafe { dc.DrawTextLayout(Vector2 { X: area.left, Y: area.top }, &layout, ink, D2D1_DRAW_TEXT_OPTIONS_CLIP) };
        Ok(())
    }

    /// What every draw starts with: takes in late facts, advances the wheel's glide by a frame, and lets an open
    /// find box search a little further.
    fn begin_frame(&mut self, size: Size) {
        self.poll();
        let gliding = self.glide.step(self.scroll.into());
        self.move_to(gliding.map_or(self.scroll, |y| y as f32), size);
        self.work_find(size);
    }

    /// What stays put over the lines: the scroll thumb and the find box.
    fn draw_fixed(&mut self, gfx: &Gfx, dc: &ID2D1DeviceContext, size: Size) -> Result<()> {
        self.scrollbar.draw(dc, gfx::rect(0.0, 0.0, size.w, size.h), size.h, self.content_h(), self.scroll)?;
        if let Some(finder) = &self.finder {
            finder.draw(gfx, dc, size)?;
        }
        Ok(())
    }

    /// Draws the lines of `span` (the page, which scrolls). Line `i` starts `TEXT_PAD + tops[i]` DIPs down the
    /// content.
    fn draw_lines(&self, gfx: &Gfx, dc: &ID2D1DeviceContext, size: Size, span: Span) -> Result<()> {
        let mut inks = Inks::default();
        let pad = style::TEXT_PAD;
        let right = size.w - pad;
        // The last line that starts at or above the span's top is the first one that shows in it.
        let first = self.tops.partition_point(|&top| f64::from(pad + top) <= span.top).saturating_sub(1);
        for index in first..self.lines.len() {
            let y = span.y_of(f64::from(pad + self.tops[index]));
            if y >= span.height {
                break;
            }
            let line = self.lines[index];
            if let Some(current) = self.finder.as_ref().and_then(|f| f.row_state(index)) {
                let color = style::accent_alpha(if current { style::FIND_CURRENT_ALPHA } else { style::FIND_MATCH_ALPHA });
                crate::text::fill(dc, gfx::rect(pad, y, right, y + line.height()), color)?;
            }
            match line {
                Line::Fact(i) => self.draw_fact(dc, i as usize, y, right)?,
                Line::Rule => {
                    let rule = y + style::DETAILS_RULE_GAP;
                    crate::text::fill(dc, gfx::rect(pad, rule, right, rule + style::TABLE_RULE_W), style::HAIRLINE)?;
                }
                Line::Heading(s) => self.draw_heading(dc, s as usize, y, right)?,
                Line::Row(s, r) => self.draw_row(gfx, dc, &mut inks, (s, r), y, right)?,
                Line::Footer(s) => {
                    let text = self.sections[s as usize].footer().unwrap_or_default();
                    gfx::text(dc, text, &self.label, gfx::rect(pad, y, right, y + line.height()), style::TEXT_DIM)?;
                }
            }
        }
        Ok(())
    }
}

/// The solid brushes made so far in one frame, by color. Colored rows repeat the same few colors (the code theme's
/// six and the text color), and a brush per colored range would be hundreds of D2D objects a frame while scrolling.
#[derive(Default)]
struct Inks(Vec<(D2D1_COLOR_F, ID2D1SolidColorBrush)>);

impl Inks {
    fn get(&mut self, dc: &ID2D1DeviceContext, color: D2D1_COLOR_F) -> Result<&ID2D1SolidColorBrush> {
        let at = match self.0.iter().position(|(made, _)| *made == color) {
            Some(at) => at,
            None => {
                self.0.push((color, gfx::brush(dc, color)?));
                self.0.len() - 1
            }
        };
        Ok(&self.0[at].1)
    }
}

/// The right-aligned columns' (left, right) edges, in header order, and where the name column ends.
fn column_edges(section: &Section, right: f32) -> ([(f32, f32); 2], f32) {
    let mut edges = [(0.0, 0.0); 2];
    let mut edge = right;
    for (i, header) in section.columns.iter().enumerate().rev() {
        if !header.is_empty() {
            edges[i] = (edge - style::DETAILS_COLUMN_W, edge);
            edge -= style::DETAILS_COLUMN_W + style::ARCHIVE_COLUMN_GAP;
        }
    }
    (edges, edge)
}

impl Content for Details {
    fn kind(&self) -> Kind {
        self.kind
    }

    fn fit(&self, room: Size, _scale: f32) -> Size {
        let h = self.content_h().clamp(style::LIST_CARD_MIN_H, style::DETAILS_H);
        Size { w: style::DETAILS_W.min(room.w), h: h.min(room.h) }
    }

    fn draw(&mut self, gfx: &Gfx, dc: &ID2D1DeviceContext, size: Size) -> Result<()> {
        self.begin_frame(size);
        // SAFETY: the clip is popped below before any error leaves.
        unsafe { dc.PushAxisAlignedClip(&gfx::rect(0.0, 0.0, size.w, size.h), D2D1_ANTIALIAS_MODE_PER_PRIMITIVE) };
        let drawn = self.draw_lines(gfx, dc, size, Span { top: self.scroll.into(), height: size.h });
        unsafe { dc.PopAxisAlignedClip() };
        drawn?;
        self.draw_fixed(gfx, dc, size)
    }

    fn slide(&self) -> Option<Slide> {
        // Facts still arriving add lines, and an open find box shades matches as it finds them.
        if self.late.is_some() || self.finder.is_some() {
            return None;
        }
        self.glide.slide(self.scroll.into(), 0.0, 0.0)
    }

    fn draw_page(&mut self, gfx: &Gfx, dc: &ID2D1DeviceContext, size: Size, span: Span) -> Result<bool> {
        self.draw_lines(gfx, dc, size, span).map(|()| true)
    }

    fn draw_overlay(&mut self, gfx: &Gfx, dc: &ID2D1DeviceContext, size: Size) -> Result<()> {
        self.begin_frame(size);
        self.draw_fixed(gfx, dc, size)
    }

    fn wheel(&mut self, notches: f32, size: Size) -> bool {
        let at = f64::from(self.scroll);
        let turned = self.glide.target(at) - f64::from(wheel::distance(notches, style::ARCHIVE_ROW_H, size.h));
        match self.glide.turn(at, turned.clamp(0.0, self.max_scroll(size).into())) {
            wheel::Turn::Still => false,
            wheel::Turn::Jump(to) => self.move_to(to as f32, size),
            wheel::Turn::Glide => true,
        }
    }

    fn key(&mut self, key: NavKey, size: Size) -> bool {
        let target = match key {
            NavKey::PageUp => self.scroll - size.h,
            NavKey::PageDown => self.scroll + size.h,
            NavKey::Home => 0.0,
            NavKey::End => self.content_h(),
            _ => return false,
        };
        self.move_to(target, size)
    }

    fn handle_key(&mut self, key: Key, size: Size) -> Option<bool> {
        if key.ctrl && key.vk == VK_F.0 {
            match self.finder.as_mut() {
                Some(finder) => finder.select_all(),
                None => self.finder = Some(Finder::new(self.search_text())),
            }
            return Some(true);
        }
        match self.finder.as_mut()?.handle_key(key) {
            Handled::Unused => None,
            Handled::Close => {
                self.finder = None;
                Some(true)
            }
            Handled::Used(redraw) => Some(redraw),
            Handled::Step(forward) => {
                self.step_find(forward, size);
                Some(true)
            }
        }
    }

    fn pointer_down(&mut self, x: f32, y: f32, size: Size) -> bool {
        self.finder.as_mut().is_some_and(|finder| finder.bar.press(size, x, y))
    }

    fn pointer_up(&mut self, x: f32, y: f32, size: Size) -> Click {
        match self.finder.as_mut().and_then(|finder| finder.bar.release(size, x, y)) {
            Some(forward) => {
                self.step_find(forward, size);
                Click::Redraw
            }
            None => Click::None,
        }
    }

    fn cancel_pointer(&mut self) -> bool {
        self.finder.as_mut().is_some_and(|finder| finder.bar.cancel_press())
    }

    fn double_click(&self, x: f32, y: f32, size: Size) -> bool {
        !self.finder.as_ref().is_some_and(|finder| finder.bar.contains(size, x, y))
    }

    fn type_char(&mut self, ch: char, _size: Size) -> Option<bool> {
        Some(self.finder.as_mut()?.type_char(ch))
    }

    fn has_text_field(&self) -> bool {
        self.finder.is_some()
    }

    fn tip(&self, size: Size, _keys: bool) -> Option<([f32; 4], &'static str)> {
        self.finder.as_ref()?.bar.tip(size)
    }

    fn hover(&mut self, at: Option<(f32, f32)>, size: Size) -> bool {
        let arrows = self.finder.as_mut().is_some_and(|finder| finder.bar.hover(size, at));
        (at.is_some() && self.content_h() > size.h && self.scrollbar.poke()) || arrows
    }

    fn due(&self) -> Option<Instant> {
        let now = Instant::now();
        let late = self.late.as_ref().map(|_| self.next_poll);
        let searching = self.finder.as_ref().is_some_and(Finder::searching).then_some(now);
        [late, searching, self.scrollbar.due(), self.glide.due()].into_iter().flatten().min()
    }

    fn facts(&self) -> Option<String> {
        self.summary.clone()
    }

    fn view_state(&self) -> Option<ViewState> {
        Some(ViewState { scroll: self.scroll, at_end: self.max_scroll > 0.0 && self.scroll >= self.max_scroll })
    }

    fn restore_view(&mut self, state: ViewState) {
        // `draw` holds the scroll to this file's own length.
        self.scroll = if state.at_end { f32::MAX } else { state.scroll };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn section(rows: usize) -> Section {
        let mut section = Section::new("Imports", "No imports");
        section.rows = (0..rows).map(|i| Row::new(format!("row {i}"))).collect();
        section
    }

    #[test]
    fn lines_run_facts_rule_then_each_section() {
        let (lines, tops) = arrange(2, &[section(2), section(0)]);
        assert_eq!(
            lines,
            [
                Line::Fact(0),
                Line::Fact(1),
                Line::Rule,
                Line::Heading(0),
                Line::Row(0, 0),
                Line::Row(0, 1),
                Line::Heading(1),
                // An empty section says so instead of showing nothing.
                Line::Footer(1),
            ]
        );
        assert_eq!(tops.len(), lines.len() + 1);
        assert!(tops.windows(2).all(|pair| pair[0] < pair[1]));
        let total: f32 = lines.iter().map(|line| line.height()).sum();
        assert_eq!(tops.last().copied(), Some(total));
    }

    #[test]
    fn no_rule_without_facts_or_lists() {
        assert!(!arrange(0, &[section(1)]).0.contains(&Line::Rule));
        assert!(!arrange(3, &[]).0.contains(&Line::Rule));
        assert_eq!(arrange(0, &[]).0, []);
    }

    #[test]
    fn a_note_replaces_the_empty_text() {
        let mut cut = section(1);
        cut.note = Some("First 1 of 5 imports".into());
        assert_eq!(cut.footer(), Some("First 1 of 5 imports"));
        assert_eq!(section(0).footer(), Some("No imports"));
        assert_eq!(section(3).footer(), None);
    }

    #[test]
    fn a_read_cut_short_is_said_under_every_list_after_any_other_note() {
        let mut report = Report {
            kind: Kind::Program,
            summary: None,
            facts: Vec::new(),
            sections: vec![section(1), section(0), section(2)],
            late: None,
        };
        report.sections[2].note = Some("First 2 of 9 imports".into());
        report.note_cut_short();
        assert_eq!(report.sections[0].footer(), Some(CUT_SHORT_NOTE));
        // Even an empty list: "No imports" would claim the file has none.
        assert_eq!(report.sections[1].footer(), Some(CUT_SHORT_NOTE));
        assert_eq!(report.sections[2].footer(), Some("First 2 of 9 imports \u{00B7} Reading stopped early"));
    }

    #[test]
    fn columns_sit_at_the_right_edge_last_one_outermost() {
        let mut both = section(1);
        both.columns = ["Address", "Size"];
        let (edges, name_end) = column_edges(&both, 800.0);
        assert_eq!(edges[1], (800.0 - style::DETAILS_COLUMN_W, 800.0));
        assert_eq!(edges[0].1, edges[1].0 - style::ARCHIVE_COLUMN_GAP);
        assert_eq!(name_end, edges[0].0 - style::ARCHIVE_COLUMN_GAP);
        let mut second = section(1);
        second.columns = ["", "Size"];
        let (edges, name_end) = column_edges(&second, 800.0);
        assert_eq!(edges[1], (800.0 - style::DETAILS_COLUMN_W, 800.0));
        assert_eq!(name_end, edges[1].0 - style::ARCHIVE_COLUMN_GAP);
        assert_eq!(column_edges(&section(1), 800.0).1, 800.0);
    }

    #[test]
    fn cut_lists_say_how_many_were_shown() {
        assert_eq!(cut_note(4000, 12_345, "imports").as_deref(), Some("First 4,000 of 12,345 imports"));
        assert_eq!(cut_note(5, 5, "imports"), None);
    }

    #[test]
    fn hostile_text_is_flattened_and_cut() {
        assert_eq!(clean("a\nb\tc\u{0}d"), "a b c d");
        let long = "x".repeat(MAX_TEXT_CHARS + 10);
        let cleaned = clean(&long);
        assert_eq!(cleaned.chars().count(), MAX_TEXT_CHARS + 1);
        assert!(cleaned.ends_with('…'));
        assert_eq!(clean(&"y".repeat(MAX_TEXT_CHARS)).chars().count(), MAX_TEXT_CHARS);
    }

    #[test]
    fn a_missing_value_is_a_dash() {
        assert_eq!(Fact::or_dash("Company", None).value, style::UNKNOWN_VALUE);
        assert_eq!(Fact::or_dash("Company", Some(String::new())).value, style::UNKNOWN_VALUE);
        assert_eq!(Fact::or_dash("Company", Some("Contoso".into())).value, "Contoso");
    }
}
