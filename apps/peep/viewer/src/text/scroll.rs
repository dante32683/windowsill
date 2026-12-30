//! The text view's scrolling and drawing: whole rows for keys and find, the wheel's glide between rows, and the rows
//! drawn apart from what stays put over them.
use super::{GUTTER_PAD, HL_BUDGET, LinkRow, MAX_BYTES, Text, fill, locate, max_top};
use crate::{Gfx, Size, Slide, Span as PageSpan, gfx, style, wheel};
use std::time::Instant;
use windows::{
    Win32::Graphics::Direct2D::{D2D1_ANTIALIAS_MODE_ALIASED, D2D1_DRAW_TEXT_OPTIONS_NONE, ID2D1DeviceContext},
    core::Result,
};
use windows_numerics::Vector2;

impl Text {
    /// The furthest row the view can scroll to at this size, measuring the wrapped rows if the width changed.
    fn measure_max_top(&mut self, size: Size) -> usize {
        let cols = self.cols_for(size.w);
        self.ensure_cum(cols);
        let total_rows = self.cum.last().copied().unwrap_or(0) as usize + usize::from(self.truncated);
        self.last_max_top = max_top(total_rows, self.view_rows(size.h));
        self.last_max_top
    }

    /// Puts row `top` at the top of the view, on a whole row (which ends any wheel glide: `Glide::step`).
    pub(super) fn scroll_to(&mut self, top: usize, size: Size) -> bool {
        let top = top.min(self.measure_max_top(size));
        let changed = top != self.top || self.slide != 0.0;
        self.top = top;
        self.slide = 0.0;
        if changed {
            self.bar.poke();
        }
        changed
    }

    /// How far the view is scrolled, in DIPs from the top of the text.
    fn offset(&self) -> f64 {
        self.top as f64 * f64::from(self.lh) + f64::from(self.slide)
    }

    /// The wheel turned the view `rows` whole rows up (negative: down). The glide runs in DIPs and rests on a whole
    /// row. True when the view needs drawing.
    pub(super) fn wheel_rows(&mut self, rows: isize, size: Size) -> bool {
        let lh = f64::from(self.lh);
        let max = self.measure_max_top(size) as f64 * lh;
        let at = self.offset();
        match self.glide.turn(at, (self.glide.target(at) - rows as f64 * lh).clamp(0.0, max)) {
            wheel::Turn::Still => false,
            wheel::Turn::Jump(to) => self.scroll_to((to / lh).round() as usize, size),
            wheel::Turn::Glide => {
                self.bar.poke();
                true
            }
        }
    }

    /// One frame of the wheel's glide, at the top of a draw (after `last_max_top` is current): puts the view
    /// between rows where the glide has it.
    pub(super) fn glide_frame(&mut self) {
        if let Some(offset) = self.glide.step(self.offset()) {
            let lh = f64::from(self.lh);
            let row = (offset / lh).floor().max(0.0);
            let top = (row as usize).min(self.last_max_top);
            self.slide = (offset - row * lh) as f32;
            if top != self.top {
                self.top = top;
                self.bar.poke();
            }
        }
        // Past the last row there is nothing further to slide into.
        if self.top >= self.last_max_top {
            self.slide = 0.0;
        }
    }
}

/// Drawing: the rows (the page, which scrolls) apart from what stays put over them (the scroll thumb and the find
/// box), so the host can slide one drawing of the page through a wheel glide (`Content::slide`).
impl Text {
    /// What every draw starts with: takes in finished background work, measures the rows for this size, and
    /// advances the wheel's glide by a frame. Returns the rows the view holds and the rows there are.
    fn begin_frame(&mut self, size: Size) -> (usize, usize) {
        self.poll_loader();
        self.adopt();
        self.work_find(size);
        let cols = self.cols_for(size.w);
        self.ensure_cum(cols);
        let total = *self.cum.last().unwrap_or(&0) as usize + usize::from(self.truncated);
        let view = self.view_rows(size.h);
        self.last_max_top = max_top(total, view);
        self.top = self.top.min(self.last_max_top);
        self.glide_frame();
        (view, total)
    }

    /// The line-number gutter's background, `height` DIPs down from the top of the drawing.
    fn fill_gutter(&self, dc: &ID2D1DeviceContext, height: f32) -> Result<()> {
        let gutter = self.gutter_w();
        if gutter > 0.0 {
            fill(dc, gfx::rect(0.0, 0.0, gutter, height), style::RAISED)?;
        }
        Ok(())
    }

    /// Draws what sits under the text of the rows in `span` (line numbers, find's shading, the truncation note) and
    /// returns their layouts with where each goes, for `draw_text`. Rows that would end at or above `skip_above` in
    /// the drawing are left out. Sets `hl_pending` when a row's colors weren't ready in time.
    fn lay_rows(
        &mut self,
        gfx: &Gfx,
        dc: &ID2D1DeviceContext,
        size: Size,
        span: PageSpan,
        skip_above: f32,
    ) -> Result<Vec<LinkRow>> {
        let cols = self.cols_for(size.w);
        let text_rows = *self.cum.last().unwrap_or(&0) as usize;
        let total = text_rows + usize::from(self.truncated);
        let (gutter, text_x) = (self.gutter_w(), self.text_x());
        let (pad, row_h) = (f64::from(self.pad_v()), f64::from(self.lh));
        let deadline = Instant::now() + HL_BUDGET;
        self.hl_pending.set(false);
        // Row `r` starts `pad + r * row_h` DIPs down the content.
        let mut row = ((span.top + f64::from(skip_above) - pad) / row_h).floor().max(0.0) as usize;
        let mut rows = Vec::new();
        while row < total {
            let y = span.y_of(pad + row as f64 * row_h);
            if y >= span.height {
                break;
            }
            if row >= text_rows {
                let note = crate::truncation_note(MAX_BYTES);
                let area = gfx::rect(text_x, y, size.w - 12.0, y + self.lh);
                gfx::text(dc, &note, &self.note_format, area, style::TEXT_DIM)?;
                break;
            }
            let (line, sub) = locate(&self.cum, row);
            let done = match self.hl.as_mut() {
                Some(hl) => hl.ensure(&self.lines, line, deadline),
                None => true,
            };
            if !done {
                self.hl_pending.set(true);
            }
            let layout = self.row_layout(gfx, dc, line, sub, cols, done)?;
            rows.push(self.link_row(layout, line, sub, cols, y));
            self.shade_matches(dc, line, sub, cols, y)?;
            if let Some(number) = self.line_number(line).filter(|_| sub == 0 && !self.clip) {
                let number = number.to_string();
                let area = gfx::rect(0.0, y, gutter - GUTTER_PAD, y + self.lh);
                gfx::text(dc, &number, &self.num_format, area, style::TEXT_DIM)?;
            }
            row += 1;
        }
        Ok(rows)
    }

    /// Draws the text of `rows`, underlining the link under the pointer.
    fn draw_text(&self, dc: &ID2D1DeviceContext, rows: &[LinkRow]) -> Result<()> {
        let ink = gfx::brush(dc, style::TEXT)?;
        let text_x = self.text_x();
        for row in rows {
            for &(range, index) in &row.links {
                // Reuse Markdown's DirectWrite underline treatment, preserving source syntax colors.
                // SAFETY: a setter on this row's own live layout.
                unsafe { row.layout.SetUnderline(self.hovered == Some((row.line, index)), range)? };
            }
            // SAFETY: a draw call on the open drawing session's device context.
            unsafe { dc.DrawTextLayout(Vector2 { X: text_x, Y: row.y }, &row.layout, &ink, D2D1_DRAW_TEXT_OPTIONS_NONE) };
        }
        Ok(())
    }

    /// What stays put over the rows: the scroll thumb and the find box.
    fn draw_fixed(&mut self, gfx: &Gfx, dc: &ID2D1DeviceContext, size: Size, view: usize, total: usize) -> Result<()> {
        let scrolled_rows = self.top as f32 + self.slide / self.lh;
        self.bar.draw(dc, gfx::rect(0.0, 0.0, size.w, size.h), view as f32, total as f32, scrolled_rows)?;
        if let Some(find) = &self.find {
            find.draw(gfx, dc, size)?;
        }
        Ok(())
    }

    /// `Content::draw`: the whole view.
    pub(super) fn draw_view(&mut self, gfx: &Gfx, dc: &ID2D1DeviceContext, size: Size) -> Result<()> {
        let (view, total) = self.begin_frame(size);
        self.fill_gutter(dc, size.h)?;
        // Resting rows stay out of the padding above the first one; gliding rows cross it (`Glide::closed`).
        let pad = self.glide.closed(self.offset(), self.pad_v());
        // SAFETY: a clip pushed and popped around this view's rows, on the open drawing session.
        unsafe { dc.PushAxisAlignedClip(&gfx::rect(0.0, pad, size.w, size.h), D2D1_ANTIALIAS_MODE_ALIASED) };
        let laid = self.lay_rows(gfx, dc, size, PageSpan { top: self.offset(), height: size.h }, pad);
        let drawn = laid.and_then(|rows| {
            self.visible = rows;
            self.update_hover(self.ctrl);
            self.draw_text(dc, &self.visible)
        });
        // SAFETY: pops the clip pushed above.
        unsafe { dc.PopAxisAlignedClip() };
        drawn?;
        self.draw_fixed(gfx, dc, size, view, total)
    }

    /// `Content::slide`. The page is only slid while nothing else is changing it: an open find box shades matches
    /// as it finds them, and the syntax definitions recolor every row when they arrive.
    pub(super) fn wheel_slide(&self) -> Option<Slide> {
        if self.find.is_some() || self.loader.is_some() || self.arrived.borrow().is_some() {
            return None;
        }
        self.glide.slide(self.offset(), self.glide.closed(self.offset(), self.pad_v()), 0.0)
    }

    /// `Content::draw_page`. False when some rows' colors weren't ready, so the page would slide half colored.
    pub(super) fn draw_page_rows(&mut self, gfx: &Gfx, dc: &ID2D1DeviceContext, size: Size, span: PageSpan) -> Result<bool> {
        self.fill_gutter(dc, span.height)?;
        let rows = self.lay_rows(gfx, dc, size, span, 0.0)?;
        self.draw_text(dc, &rows)?;
        Ok(!self.hl_pending.get())
    }

    /// `Content::draw_overlay`. The rows are in the host's sliding page, so links take no hover until the glide ends.
    pub(super) fn draw_over_page(&mut self, gfx: &Gfx, dc: &ID2D1DeviceContext, size: Size) -> Result<()> {
        let (view, total) = self.begin_frame(size);
        // The gutter's top end, in what is closed of the padding the page slides under.
        self.fill_gutter(dc, self.glide.closed(self.offset(), self.pad_v()))?;
        self.visible.clear();
        self.draw_fixed(gfx, dc, size, view, total)
    }
}
