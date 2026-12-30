//! The PDF view's drawing: the pages (which scroll) apart from what stays put over them (the scroll thumb and the
//! page counter), so the host can slide one drawing of the pages through a wheel glide (`Content::slide`). While the
//! Contents list is pinned beside the pages, they draw moved right by its width (`Pdf::split`), and the list draws
//! over whatever of a zoomed page reaches under it.
use super::{Layout, MAX_SIDE, Pdf, layout, millis};
use crate::{
    Gfx, Size, Slide, Span,
    gfx::rect,
    pdf_place::{max_hscroll, page_left, page_width},
    style,
};
use std::time::Instant;
use windows::{
    Win32::Graphics::{
        Direct2D::{D2D1_INTERPOLATION_MODE_LINEAR, ID2D1DeviceContext},
        DirectWrite::DWRITE_FONT_WEIGHT_NORMAL,
    },
    core::Result,
};
use windows_numerics::Matrix3x2;

/// Where the pages are for one draw: their layout down the column, their width, and their left edge in the view.
pub(super) struct Frame {
    lay: Layout,
    page_w: f32,
    left: f32,
}

impl Frame {
    /// `Content::placements` for this frame (`super::page_placements`).
    pub(super) fn placements(&self, aspects: &crate::pdf_sizes::Aspects, scroll: f32, view_h: f32) -> Vec<crate::Placement> {
        super::page_placements(aspects, &self.lay, self.page_w, self.left, scroll, view_h)
    }
}

impl Pdf {
    /// The pages' places at the zoom and sideways scroll now.
    pub(super) fn frame(&self, size: Size) -> Frame {
        let size = self.main_size(size);
        let page_w = page_width(size.w, self.zoom.value());
        let lay = layout(&self.aspects, page_w + 2.0 * style::PAGE_GAP);
        Frame { lay, page_w, left: page_left(size.w, page_w, self.hscroll) }
    }

    /// What every draw starts with: takes in rendered pages and measured sizes, advances the zoom and the wheel's
    /// glide by a frame, holds the scroll to the document, and starts rendering the pages in view and ahead.
    pub(super) fn begin_frame(&mut self, dc: &ID2D1DeviceContext, size: Size) -> Frame {
        let frame_started = Instant::now();
        let (mut dpi, mut _y) = (style::DIPS_PER_INCH, style::DIPS_PER_INCH);
        // SAFETY: reads the DPI of the open drawing session's device context.
        unsafe { dc.GetDpi(&mut dpi, &mut _y) };
        let scale = dpi / style::DIPS_PER_INCH;
        self.scale = scale;
        self.collect_rendered(dc);
        self.jump.expire(Instant::now());
        let main = self.main_size(size);
        let (before, after) = self.zoom.step();
        self.rezoom(main.w, before, after);
        let page_w = page_width(main.w, self.zoom.value());
        let column_w = page_w + 2.0 * style::PAGE_GAP;
        self.apply_measured(column_w);
        if let Some(gliding) = self.glide.step(self.scroll.into()) {
            self.scroll_to(gliding as f32, size);
        }
        let lay = layout(&self.aspects, column_w);
        self.scroll = self.scroll.clamp(0.0, lay.max_scroll(size.h));
        self.hscroll = self.hscroll.clamp(0.0, max_hscroll(main.w, page_w));
        let visible = lay.visible(self.scroll, size.h);
        // Each visible page receives an equal share, so even a view of many tiny pages stays bounded.
        let page_budget = super::PAGE_CACHE_BYTES / visible.len().max(1) as u64;
        let want = ((page_w * scale).round() as u32).clamp(1, MAX_SIDE);
        let ahead = self.ahead(&visible);
        self.evict(&visible, &ahead);

        // Rendering waits for the zoom to settle: until then the pages are drawn from what is cached, and a page
        // rendered at an older size is drawn enlarged or shrunk (a page never blanks to wait for its new bitmap).
        let settled = !self.zoom.moving();
        for i in visible.clone().filter(|_| settled) {
            // A page that can't start rendering shows its failure label and retries after `PAGE_RETRY_DELAY`.
            let _ = self.ensure(i, page_w, scale, page_budget, &visible);
        }
        // Pages the view is heading toward start rendering one at a time, nearest first, once the pages in view
        // have theirs, so a first frame or a long jump stays fast.
        if settled
            && self.drawn
            && self.rendering.is_empty()
            && let Some(i) = self.next_ahead(&ahead, want, page_budget)
        {
            // Failed pages retain their placeholder and retry deadline; other pages still render.
            let _ = self.ensure(i, page_w, scale, page_budget, &visible);
        }
        if !self.drawn {
            self.wait_for_page(visible.start, frame_started, dc);
        }
        self.evict(&visible, &ahead);
        // Pages on the worker wake the host through `due`; only an idle worker with look-ahead left asks for a frame.
        self.pending = settled && self.rendering.is_empty() && self.next_ahead(&ahead, want, page_budget).is_some();
        self.retry_at = self.failures.iter().flatten().copied().filter(|at| *at > frame_started).min();
        self.drawn = true;
        self.prepare_strip(size, &lay);
        if !self.first_frame_noted && self.pages.contains_key(&0) {
            self.first_frame_noted = true;
            let note = format!("pdf: first page content ready {:.0} ms after open", millis(self.opened_at, Instant::now()));
            self.notes.push(note);
        }
        Frame { left: page_left(main.w, page_w, self.hscroll), lay, page_w }
    }

    /// Draws the pages inside `span` (the part that scrolls) from the bitmaps cached now; a page with none yet is
    /// blank paper.
    fn draw_pages(&self, gfx: &Gfx, dc: &ID2D1DeviceContext, frame: &Frame, span: Span) -> Result<()> {
        let Frame { lay, page_w, left } = frame;
        for i in lay.visible(span.top as f32, span.height) {
            let y = span.y_of(lay.tops[i].into());
            let area = rect(*left, y, left + page_w, y + lay.heights[i]);
            match self.pages.get(&i) {
                // SAFETY: a draw call on the open drawing session's device context, with a live bitmap.
                Some(c) => unsafe { dc.DrawBitmap(&c.bitmap, Some(&area), 1.0, D2D1_INTERPOLATION_MODE_LINEAR, None, None) },
                None => {
                    // SAFETY: as above.
                    unsafe { dc.FillRectangle(&area, &crate::brush(dc, style::PAPER)?) };
                    if self.failures[i].is_some() {
                        let format = gfx.format(style::UI_FONT, style::SMALL_SIZE, DWRITE_FONT_WEIGHT_NORMAL)?;
                        let label =
                            rect(area.left + style::TEXT_PAD, area.top.max(0.0) + style::TEXT_PAD, area.right, area.bottom);
                        crate::draw_text(dc, "Couldn't render page", &format, label, style::TEXT_DIM)?;
                    }
                }
            }
        }
        Ok(())
    }

    /// What stays put over the pages (`size`, the room right of a pinned list): the strip, the scroll thumb, and the
    /// page counter.
    fn draw_fixed(&mut self, gfx: &Gfx, dc: &ID2D1DeviceContext, size: Size, frame: &Frame) -> Result<()> {
        self.draw_strip(gfx, dc, size, &frame.lay)?;
        let main = self.main_size(size);
        self.bar.draw(dc, rect(0.0, 0.0, main.w, main.h), main.h, frame.lay.total, self.scroll)?;
        if self.aspects.len() > 1 || self.jump.text().is_some() {
            self.counter(gfx, dc, main, frame.lay.current(self.scroll, size.h))?;
        }
        Ok(())
    }

    /// Runs `draw` with the device context moved right by `dock` DIPs, where the pages start beside a pinned list.
    fn beside_dock(&mut self, dc: &ID2D1DeviceContext, dock: f32, draw: impl FnOnce(&mut Self) -> Result<()>) -> Result<()> {
        if dock == 0.0 {
            return draw(self);
        }
        let mut outer = Matrix3x2::default();
        // SAFETY: reads and sets the transform of the open drawing session's device context.
        unsafe {
            dc.GetTransform(&mut outer);
            dc.SetTransform(&(Matrix3x2::translation(dock, 0.0) * outer));
        }
        let result = draw(self);
        // SAFETY: as above.
        unsafe { dc.SetTransform(&outer) };
        result
    }

    /// Everything a frame shows over the pages for the whole content area `whole`: what stays put beside them, then
    /// the Contents button and list, the layer on top. `draw_pages` runs inside `beside`, with the pages' frame.
    fn draw_around(
        &mut self,
        gfx: &Gfx,
        dc: &ID2D1DeviceContext,
        whole: Size,
        beside: impl FnOnce(&mut Self, &Frame) -> Result<()>,
    ) -> Result<()> {
        // The outline's answer can change whether the list is pinned beside the pages, so it is in before they lay out.
        self.prepare_contents(whole);
        let (dock, size) = self.split(whole);
        let frame = self.begin_frame(dc, size);
        let current = frame.lay.current(self.scroll, size.h);
        self.follow_contents(whole, current);
        self.beside_dock(dc, dock, |pdf| {
            beside(pdf, &frame)?;
            pdf.draw_fixed(gfx, dc, size, &frame)
        })?;
        self.draw_contents(gfx, dc, whole, current)
    }

    /// `Content::draw`: the whole view.
    pub(super) fn draw_view(&mut self, gfx: &Gfx, dc: &ID2D1DeviceContext, size: Size) -> Result<()> {
        let height = self.split(size).1.h;
        self.draw_around(gfx, dc, size, |pdf, frame| pdf.draw_pages(gfx, dc, frame, Span { top: pdf.scroll.into(), height }))
    }

    /// `Content::slide`. Not while the zoom is moving (every frame is a new layout). `page_revision` has the host
    /// draw the page again when a rendered page arrives or the pages move sideways under the slide.
    pub(super) fn wheel_slide(&self) -> Option<Slide> {
        if self.zoom.moving() || !self.drawn {
            return None;
        }
        self.glide.slide(self.scroll.into(), 0.0, 0.0).map(|slide| Slide { revision: self.page_revision, ..slide })
    }

    /// `Content::draw_page`.
    pub(super) fn draw_page_span(&mut self, gfx: &Gfx, dc: &ID2D1DeviceContext, size: Size, span: Span) -> Result<bool> {
        let (dock, size) = self.split(size);
        let frame = self.frame(size);
        self.beside_dock(dc, dock, |pdf| pdf.draw_pages(gfx, dc, &frame, span)).map(|()| true)
    }

    /// `Content::draw_overlay`.
    pub(super) fn draw_over_page(&mut self, gfx: &Gfx, dc: &ID2D1DeviceContext, size: Size) -> Result<()> {
        self.draw_around(gfx, dc, size, |_, _| Ok(()))
    }
}
