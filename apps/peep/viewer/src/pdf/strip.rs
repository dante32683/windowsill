//! Fixed thumbnail rows, lazy native rendering, and pointer navigation. No document or graphics worker of its own.
use super::strip_cache::Cache;
use super::*;
use crate::wheel::{Glide, Turn};
use windows::Win32::Graphics::{
    Direct2D::{Common::D2D_RECT_F, D2D1_ANTIALIAS_MODE_PER_PRIMITIVE, D2D1_INTERPOLATION_MODE_LINEAR},
    DirectWrite::DWRITE_TEXT_ALIGNMENT_CENTER,
};

pub(super) fn shown(width: f32, count: usize) -> bool {
    count > 1 && width >= style::PDF_STRIP_MIN_CONTENT_W
}

pub(super) fn main_width(width: f32, count: usize) -> f32 {
    if shown(width, count) { width - style::PDF_STRIP_W } else { width }
}

/// The strip's whole height: its rows with `PDF_STRIP_TOP` above and below them.
fn strip_height(count: usize) -> f32 {
    count as f32 * style::PDF_THUMB_ROW_H + 2.0 * style::PDF_STRIP_TOP
}

/// Where row `page` starts, in DIPs from the top of the unscrolled strip.
fn row_top(page: usize) -> f32 {
    style::PDF_STRIP_TOP + page as f32 * style::PDF_THUMB_ROW_H
}

fn max_scroll(count: usize, height: f32) -> f32 {
    (strip_height(count) - height).max(0.0)
}

fn rows(scroll: f32, height: f32, count: usize, margin: usize) -> Range<usize> {
    let first = ((scroll - style::PDF_STRIP_TOP).max(0.0) / style::PDF_THUMB_ROW_H).floor() as usize;
    let end = ((scroll + height - style::PDF_STRIP_TOP).max(0.0) / style::PDF_THUMB_ROW_H).ceil() as usize;
    first.saturating_sub(margin).min(count)..end.saturating_add(margin).min(count)
}

fn keep_visible(scroll: f32, page: usize, height: f32, count: usize) -> f32 {
    let top = row_top(page);
    let bottom = top + style::PDF_THUMB_ROW_H;
    let next = if top < scroll {
        top
    } else if bottom > scroll + height {
        bottom - height
    } else {
        scroll
    };
    next.clamp(0.0, max_scroll(count, height))
}

/// The one page the strip rings: the page the counter shows, even when the view straddles two pages (as Explorer's
/// and macOS Quick Look's sidebars do).
fn ringed(lay: &Layout, scroll: f32, view_h: f32) -> usize {
    lay.current(scroll, view_h)
}

/// The current page's ring around a thumbnail's `paper` at `scale` device pixels per DIP, with the stroke width to
/// draw it at: the stroke runs `PDF_THUMB_RING_GAP` outside the paper with small rounded corners, so it hugs the
/// page image rather than the whole tile. Its outer edges and width are whole device pixels, so all four sides are
/// equally crisp (a centered paper often sits on a half pixel).
fn ring(paper: D2D_RECT_F, scale: f32) -> (D2D1_ROUNDED_RECT, f32) {
    let snap = |dips: f32| (dips * scale).round() / scale;
    let width = (style::PDF_THUMB_RING_W * scale).round().max(1.0) / scale;
    let out = style::PDF_THUMB_RING_OUT;
    let half = width / 2.0;
    let radius = style::PDF_THUMB_RING_RADIUS;
    let rounded = D2D1_ROUNDED_RECT {
        rect: rect(
            snap(paper.left - out) + half,
            snap(paper.top - out) + half,
            snap(paper.right + out) - half,
            snap(paper.bottom + out) - half,
        ),
        radiusX: radius,
        radiusY: radius,
    };
    (rounded, width)
}

/// A thumbnail's paper size in DIPs: the page's `aspect` (height over width) fit in the thumbnail box.
fn paper_size(aspect: f32) -> (f32, f32) {
    let w = style::PDF_THUMB_W.min(style::PDF_THUMB_H / aspect);
    (w, w * aspect)
}

/// Where a row's paper starts, in DIPs from the row's top, for paper `h` DIPs tall: the paper, its ring's room, and
/// the page number under them are one group centered in the row, so the number stays with its own page.
fn paper_top(h: f32) -> f32 {
    let group = 2.0 * style::PDF_THUMB_RING_OUT + h + style::PDF_THUMB_LABEL_H;
    (style::PDF_THUMB_ROW_H - group) / 2.0 + style::PDF_THUMB_RING_OUT
}

fn thumb_size(aspect: f32, scale: f32, budget: u64) -> (u32, u32) {
    let (width, _) = paper_size(aspect);
    let (w, h) = render_size((width * scale).round().max(1.0) as u32, aspect, budget).unwrap_or((1, 1));
    // A subpixel short side rounds up to one pixel; keep its long side inside the thumbnail box too.
    (w.min((style::PDF_THUMB_W * scale).max(1.0) as u32), h.min((style::PDF_THUMB_H * scale).max(1.0) as u32))
}

pub(super) struct Strip {
    cache: Cache<Cached>,
    rendering: Option<(usize, Rendering)>,
    failures: HashMap<usize, Instant>,
    scroll: f32,
    glide: Glide,
    bar: Scrollbar,
    /// Current page, viewport height, and main scroll: manual strip browsing lasts until the main view moves.
    followed: Option<(usize, u32, u32)>,
    pub pressed: Option<usize>,
}

impl Default for Strip {
    fn default() -> Self {
        Self {
            cache: Cache::new(style::PDF_THUMB_CACHE_BYTES),
            rendering: None,
            failures: HashMap::new(),
            scroll: 0.0,
            glide: Glide::default(),
            bar: Scrollbar::default(),
            followed: None,
            pressed: None,
        }
    }
}

impl Strip {
    pub fn cancel(&mut self) {
        self.rendering = None;
        self.pressed = None;
    }

    pub fn poke(&mut self) -> bool {
        self.bar.poke()
    }

    pub fn collect(&mut self, done: crate::pdf_render::Finished, dc: &ID2D1DeviceContext) {
        let wanted = self
            .rendering
            .as_ref()
            .is_some_and(|(page, r)| *page == done.page && (r.width, r.height) == (done.width, done.height));
        if !wanted {
            return;
        }
        let Some((_, r)) = self.rendering.take() else { return };
        match done.image.and_then(|image| bitmap_from(dc, &image)) {
            Ok(bitmap) => {
                self.cache.insert(done.page, r.bytes, Cached { bitmap, width: r.width, height: r.height, bytes: r.bytes });
                self.failures.remove(&done.page);
            }
            Err(_) => {
                self.failures.insert(done.page, Instant::now() + PAGE_RETRY_DELAY);
            }
        }
    }

    pub fn due(&self) -> Option<Instant> {
        let retry = self.rendering.is_none().then(|| self.failures.values().copied().min()).flatten();
        [self.glide.due(), self.bar.due(), retry].into_iter().flatten().min()
    }

    pub fn wheel(&mut self, notches: f32, size: Size, count: usize) -> bool {
        let distance = crate::wheel::distance(notches, style::PDF_THUMB_ROW_H / 3.0, size.h);
        let at = self.scroll as f64;
        let target = (self.glide.target(at) - distance as f64).clamp(0.0, max_scroll(count, size.h) as f64);
        self.bar.poke();
        match self.glide.turn(at, target) {
            Turn::Jump(to) => {
                self.scroll = to as f32;
                true
            }
            Turn::Glide => true,
            Turn::Still => false,
        }
    }

    pub fn hit(&self, x: f32, y: f32, size: Size, count: usize) -> Option<usize> {
        if !shown(size.w, count) || x < main_width(size.w, count) || x >= size.w || y < 0.0 || y >= size.h {
            return None;
        }
        let along = y + self.scroll - style::PDF_STRIP_TOP;
        if along < 0.0 {
            return None;
        }
        let page = (along / style::PDF_THUMB_ROW_H) as usize;
        (page < count).then_some(page)
    }
}

impl Pdf {
    pub(super) fn strip_rendering(&self) -> bool {
        self.strip.rendering.is_some()
    }

    /// Goes to the top of `page` (a typed number or a thumbnail click): a jump, so Backspace comes back.
    pub(super) fn jump_page(&mut self, page: usize, size: Size) {
        self.glide = Glide::default();
        let lay = self.column_layout(size);
        self.jump_to(lay.page_top(page), size);
        // Clicking a thumbnail that is already in view still restores strip following.
        self.strip.followed = None;
    }

    /// Scrolls to `y` as a jump: the view it leaves goes in the history. Home, End, and page jumps come here;
    /// wheel, arrows, PgUp, and PgDn scroll with `scroll_to` and leave no trace.
    pub(super) fn jump_to(&mut self, y: f32, size: Size) -> bool {
        let from = self.view();
        let moved = self.scroll_to(y, size);
        if moved {
            self.history.record(from);
        }
        moved
    }

    fn view(&self) -> history::View {
        history::View { scroll: self.scroll, hscroll: self.hscroll, zoom: self.zoom.value() }
    }

    /// Backspace (`forward` false) or Shift+Backspace: returns to the view the history holds, zoom and sideways pan
    /// included, with no easing. True when the view changed.
    pub(super) fn walk_history(&mut self, forward: bool, size: Size) -> bool {
        let now = self.view();
        let to = if forward { self.history.forward(now) } else { self.history.back(now) };
        let Some(to) = to else { return false };
        self.glide = Glide::default();
        self.zoom.snap(to.zoom);
        self.hscroll = to.hscroll;
        self.scroll = to.scroll.clamp(0.0, self.column_layout(size).max_scroll(size.h));
        self.bar.poke();
        true
    }

    pub(super) fn main_size(&self, size: Size) -> Size {
        Size { w: main_width(size.w, self.aspects.len()), h: size.h }
    }

    pub(super) fn over_strip(&self, size: Size) -> bool {
        shown(size.w, self.aspects.len()) && self.pointer.is_some_and(|(x, _)| x >= self.main_size(size).w)
    }

    pub(super) fn prepare_strip(&mut self, size: Size, lay: &Layout) {
        if !shown(size.w, self.aspects.len()) {
            self.strip.cancel();
            self.strip.failures.clear();
            self.strip.followed = None;
            self.strip.glide = Glide::default();
            self.strip.bar = Scrollbar::default();
            return;
        }
        let current = lay.current(self.scroll, size.h);
        let followed = (current, size.h.to_bits(), self.scroll.to_bits());
        if self.strip.followed != Some(followed) {
            self.strip.scroll = keep_visible(self.strip.scroll, current, size.h, self.aspects.len());
            self.strip.glide = Glide::default();
            self.strip.followed = Some(followed);
        }
        if let Some(to) = self.strip.glide.step(self.strip.scroll as f64) {
            self.strip.scroll = to as f32;
        }
        self.strip.scroll = self.strip.scroll.clamp(0.0, max_scroll(self.aspects.len(), size.h));
        let wanted = rows(self.strip.scroll, size.h, self.aspects.len(), style::PDF_THUMB_MARGIN);
        // Leave a replacement slot too. Even a tall, high-DPI view can hold all its wanted rows without thrashing.
        let budget = style::PDF_THUMB_CACHE_BYTES / (wanted.len() + 1).max(1) as u64;
        if self.strip.rendering.as_ref().is_some_and(|(page, _)| !wanted.contains(page)) {
            self.strip.rendering = None;
        }
        self.strip.failures.retain(|page, _| wanted.contains(page));
        if self.strip.rendering.is_some() {
            return;
        }
        // Visible rows first, then the small margin. Full pages were queued before reaching here.
        let visible = rows(self.strip.scroll, size.h, self.aspects.len(), 0);
        let order = visible.clone().chain(wanted.clone().filter(|page| !visible.contains(page)));
        for page in order {
            if !self.aspects.is_measured(page) || self.strip.failures.get(&page).is_some_and(|at| *at > Instant::now()) {
                continue;
            }
            let (width, height) = thumb_size(self.aspects[page], self.scale, budget);
            if self.strip.cache.get(page).is_some_and(|c| (c.width, c.height) == (width, height)) {
                self.strip.failures.remove(&page);
                continue;
            }
            let bytes = bitmap_bytes(width, height);
            if !self.strip.cache.room(bytes) {
                break;
            }
            let cancelled = Arc::new(AtomicBool::new(false));
            let request = Request { thumbnail: true, page, width, height, cancelled: Arc::clone(&cancelled), page_colors: false };
            if self.renderer.request(request) {
                self.strip.failures.remove(&page);
                self.strip.rendering = Some((page, Rendering { cancelled, width, height, bytes }));
            } else {
                self.strip.failures.insert(page, Instant::now() + PAGE_RETRY_DELAY);
            }
            break;
        }
    }

    pub(super) fn draw_strip(&mut self, gfx: &Gfx, dc: &ID2D1DeviceContext, size: Size, lay: &Layout) -> Result<()> {
        if !shown(size.w, self.aspects.len()) {
            return Ok(());
        }
        let left = self.main_size(size).w;
        let area = rect(left, 0.0, size.w, size.h);
        let current = ringed(lay, self.scroll, size.h);
        let format = gfx.format(style::UI_FONT, style::SMALL_SIZE, DWRITE_FONT_WEIGHT_NORMAL)?;
        // The page number and "Couldn't render" center under and on the paper.
        // SAFETY: a plain configuration call on the format just made.
        unsafe { format.SetTextAlignment(DWRITE_TEXT_ALIGNMENT_CENTER)? };
        // SAFETY: calls use the current drawing session; the clip confines partial rows to the strip.
        unsafe {
            dc.PushAxisAlignedClip(&area, D2D1_ANTIALIAS_MODE_PER_PRIMITIVE);
        }
        let result = (|| -> Result<()> {
            unsafe {
                dc.FillRectangle(&area, &crate::brush(dc, style::CARD)?);
                dc.FillRectangle(
                    &rect(left, 0.0, left + style::PDF_STRIP_DIVIDER_W, size.h),
                    &crate::brush(dc, style::HAIRLINE)?,
                );
            }
            for page in rows(self.strip.scroll, size.h, self.aspects.len(), 0) {
                let top = row_top(page) - self.strip.scroll;
                let tile = rect(
                    left + style::PDF_THUMB_PAD,
                    top + style::PDF_THUMB_TILE_GAP,
                    size.w - style::PDF_THUMB_PAD,
                    top + style::PDF_THUMB_ROW_H - style::PDF_THUMB_TILE_GAP,
                );
                let rounded =
                    D2D1_ROUNDED_RECT { rect: tile, radiusX: sill::shape::CONTROL_RADIUS, radiusY: sill::shape::CONTROL_RADIUS };
                if self.strip.pressed == Some(page)
                    || self.pointer.and_then(|(x, y)| self.strip.hit(x, y, size, self.aspects.len())) == Some(page)
                {
                    let color = if self.strip.pressed == Some(page) { style::RAISED_PRESSED } else { style::RAISED_HOVER };
                    unsafe { dc.FillRoundedRectangle(&rounded, &crate::brush(dc, color)?) };
                }
                let (w, h) = paper_size(self.aspects[page]);
                let x = left + (style::PDF_STRIP_W - w) / 2.0;
                let y = top + paper_top(h);
                let paper = rect(x, y, x + w, y + h);
                unsafe { dc.FillRectangle(&paper, &crate::brush(dc, style::PAPER)?) };
                if let Some(c) = self.strip.cache.get(page) {
                    unsafe { dc.DrawBitmap(&c.bitmap, Some(&paper), 1.0, D2D1_INTERPOLATION_MODE_LINEAR, None, None) };
                } else if self.strip.failures.contains_key(&page) {
                    crate::draw_text(dc, "Couldn't render", &format, paper, style::CARD)?;
                }
                if page == current {
                    let (ring, width) = ring(paper, self.scale);
                    let ink = crate::brush(dc, style::accent())?;
                    unsafe { dc.DrawRoundedRectangle(&ring, &ink, width, None) };
                }
                let label = (page + 1).to_string();
                let label_top = y + h + style::PDF_THUMB_RING_OUT;
                let label_box = rect(tile.left, label_top, tile.right, label_top + style::PDF_THUMB_LABEL_H);
                crate::draw_text(dc, &label, &format, label_box, style::TEXT_DIM)?;
            }
            self.strip.bar.draw(dc, area, size.h, strip_height(self.aspects.len()), self.strip.scroll)
        })();
        unsafe { dc.PopAxisAlignedClip() };
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn narrow_and_single_page_layouts_leave_all_room_for_paper() {
        assert!(!shown(style::PDF_STRIP_MIN_CONTENT_W - 1.0, 2));
        assert!(!shown(900.0, 1));
        assert_eq!(main_width(900.0, 1), 900.0);
        assert_eq!(main_width(900.0, 2), 900.0 - style::PDF_STRIP_W);
        assert!(shown(style::PDF_STRIP_MIN_CONTENT_W, 2));
    }
    #[test]
    fn each_page_number_sits_under_its_own_paper_inside_the_hover_tile() {
        let tile_top = style::PDF_THUMB_TILE_GAP;
        let tile_bottom = style::PDF_THUMB_ROW_H - style::PDF_THUMB_TILE_GAP;
        // Portrait (full height), US Letter landscape, and a wide banner page.
        for aspect in [1.3, 612.0 / 792.0, 0.2] {
            let (_, h) = paper_size(aspect);
            let top = paper_top(h);
            let label_bottom = top + h + style::PDF_THUMB_RING_OUT + style::PDF_THUMB_LABEL_H;
            assert!(top - style::PDF_THUMB_RING_OUT >= tile_top, "ring above the tile at aspect {aspect}");
            assert!(label_bottom <= tile_bottom, "number below the tile at aspect {aspect}");
            // Centered: as much room above the ring as below the number.
            assert!(((top - style::PDF_THUMB_RING_OUT) - (style::PDF_THUMB_ROW_H - label_bottom)).abs() < 0.01);
        }
    }
    #[test]
    fn wanted_rows_are_bounded_with_a_margin_and_partial_rows() {
        let row = style::PDF_THUMB_ROW_H;
        let top = style::PDF_STRIP_TOP;
        assert_eq!(rows(0.0, row * 2.0, 100, 1), 0..3);
        assert_eq!(rows(top + row * 5.0 + 1.0, row * 2.0, 100, 1), 4..9);
        assert_eq!(rows(top + row * 99.0, row * 2.0, 100, 1), 98..100);
        assert_eq!(rows(0.0, row, 0, 1), 0..0);
    }
    #[test]
    fn following_and_hit_testing_use_the_independent_strip_scroll() {
        let row = style::PDF_THUMB_ROW_H;
        assert_eq!(keep_visible(0.0, 5, row * 2.0, 10), row_top(6) - row * 2.0);
        assert_eq!(keep_visible(row_top(4), 4, row * 2.0, 10), row_top(4));
        assert_eq!(keep_visible(row_top(4), 1, row * 2.0, 10), row_top(1));
        let strip = Strip { scroll: row_top(4), ..Strip::default() };
        let size = Size { w: 700.0, h: 500.0 };
        assert_eq!(strip.hit(650.0, 1.0, size, 10), Some(4));
        assert_eq!(strip.hit(20.0, 1.0, size, 10), None);
        // The space above the first row, if any, picks nothing.
        assert_eq!(Strip::default().hit(650.0, style::PDF_STRIP_TOP - 0.5, size, 10), None);
    }
    #[test]
    fn only_the_counters_page_is_ringed_when_two_pages_show() {
        let lay = super::super::layout(&[1.3; 6], 600.0);
        // Scrolled so the end of page 1 and the start of page 2 share the view, page 2 past the middle.
        let view_h = 600.0;
        let scroll = lay.tops[1] - view_h * 0.4;
        assert_eq!(lay.visible(scroll, view_h), 0..2);
        assert_eq!(ringed(&lay, scroll, view_h), 1);
        assert_eq!(ringed(&lay, scroll, view_h), lay.current(scroll, view_h));
    }

    #[test]
    fn the_ring_hugs_the_paper_inside_its_row_and_above_the_number() {
        // The tallest thumbnail fills the box; any other paper sits inside it.
        let top = paper_top(style::PDF_THUMB_H);
        let paper = rect(16.0, top, 96.0, top + style::PDF_THUMB_H);
        let label_top = paper.bottom + style::PDF_THUMB_RING_OUT;
        let (r, width) = ring(paper, 1.0);
        let outer = width / 2.0;
        // The stroke's inner edge is the gap away from the paper.
        assert!((paper.left - (r.rect.left + outer) - style::PDF_THUMB_RING_GAP).abs() < 1e-4);
        assert!(r.rect.top - outer >= 0.0, "the ring stays inside its row");
        assert!(r.rect.bottom + outer <= label_top + 1e-4, "the number sits below the ring");
        assert!(label_top + style::PDF_THUMB_LABEL_H <= style::PDF_THUMB_ROW_H, "the number fits in its row");
        assert!(r.rect.right + outer <= style::PDF_STRIP_W, "the ring fits the strip");
    }

    #[test]
    fn the_ring_lands_on_whole_device_pixels() {
        // A centered 77-DIP paper sits on a half DIP.
        let paper = rect(17.5, 12.0, 94.5, 112.0);
        for scale in [1.0, 1.25, 1.5, 2.0] {
            let (r, width) = ring(paper, scale);
            let whole = |dips: f32| ((dips * scale) - (dips * scale).round()).abs() < 1e-3;
            assert!(whole(width), "the stroke is whole pixels at {scale}");
            let half = width / 2.0;
            for edge in [r.rect.left - half, r.rect.top - half, r.rect.right + half, r.rect.bottom + half] {
                assert!(whole(edge), "an outer edge sits on a pixel boundary at {scale}");
            }
        }
    }

    #[test]
    fn the_first_full_height_page_lines_up_with_the_main_page_and_its_ring_clears_the_row() {
        let paper_top = row_top(0) + paper_top(style::PDF_THUMB_H);
        assert_eq!(paper_top, style::PAGE_GAP);
        let (r, width) = ring(rect(16.0, paper_top, 96.0, paper_top + style::PDF_THUMB_H), 1.0);
        assert!(r.rect.top - width / 2.0 >= style::PDF_STRIP_TOP, "the ring starts below the strip's top space");
    }

    #[test]
    fn thumbnails_fit_both_axes_even_for_extreme_pages() {
        for aspect in [0.001, 0.5, 1.5, 1000.0] {
            let (w, h) = thumb_size(aspect, 2.0, style::PDF_THUMB_CACHE_BYTES);
            assert!(w <= (style::PDF_THUMB_W * 2.0) as u32);
            assert!(h <= (style::PDF_THUMB_H * 2.0) as u32);
        }
    }

    #[test]
    fn retry_deadline_remains_due_after_expiring_but_does_not_spin_during_a_render() {
        let mut strip = Strip::default();
        let past = Instant::now() - Duration::from_secs(1);
        strip.failures.insert(3, past);
        assert_eq!(strip.due(), Some(past));
        strip.rendering = Some((4, Rendering { cancelled: Arc::new(AtomicBool::new(false)), width: 1, height: 1, bytes: 4 }));
        assert!(strip.due().is_none());
    }
}
