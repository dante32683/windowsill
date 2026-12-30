//! Host input and Content interface for the PDF viewer. Sizes the host passes are the whole content area; while the
//! Contents list is pinned beside the pages, the pages' own code gets the room right of it and points moved into it
//! (`Pdf::split`), and the list's code the whole area.
use super::*;
impl Content for Pdf {
    fn fit(&self, room: Size, _scale: f32) -> Size {
        let mut fit = fit_size(self.aspects[0], room);
        if strip::shown((fit.w + style::PDF_STRIP_W).min(room.w), self.aspects.len()) {
            fit.w = (fit.w + style::PDF_STRIP_W).min(room.w);
        }
        // A pinned list adds its width at the left, where the room allows it beside the pages.
        let wanted = self.contents.dock_wanted();
        let wide = (fit.w + wanted).min(room.w);
        if wanted > 0.0 && contents::dock_fits(wide) {
            fit.w = wide;
        }
        fit
    }

    fn dock(&self, size: Size) -> f32 {
        self.split(size).0
    }

    fn take_dock(&mut self) -> Option<f32> {
        self.contents.take_dock()
    }

    fn tip(&self, size: Size, keys: bool) -> Option<([f32; 4], &'static str)> {
        self.contents_tip(size, keys)
    }

    fn kind(&self) -> Kind {
        Kind::Pdf
    }

    fn facts(&self) -> Option<String> {
        Some(crate::facts::count(self.aspects.len(), "page", "pages"))
    }

    fn placements(&self, size: Size) -> Vec<crate::Placement> {
        let (dock, pages) = self.split(size);
        let mut placed = self.frame(pages).placements(&self.aspects, self.scroll, pages.h);
        for placement in &mut placed {
            placement.rect[0] += dock;
            placement.rect[2] += dock;
        }
        placed
    }

    fn view_state(&self) -> Option<ViewState> {
        Some(ViewState { scroll: self.scroll, at_end: false })
    }

    fn restore_view(&mut self, state: ViewState) {
        // `draw` holds the scroll to the document, whatever it measures this time.
        self.scroll = state.scroll;
    }

    fn draw(&mut self, gfx: &Gfx, dc: &ID2D1DeviceContext, size: Size) -> Result<()> {
        self.draw_view(gfx, dc, size)
    }

    fn slide(&self) -> Option<crate::Slide> {
        self.wheel_slide()
    }

    fn draw_page(&mut self, gfx: &Gfx, dc: &ID2D1DeviceContext, size: Size, span: crate::Span) -> Result<bool> {
        self.draw_page_span(gfx, dc, size, span)
    }

    fn draw_overlay(&mut self, gfx: &Gfx, dc: &ID2D1DeviceContext, size: Size) -> Result<()> {
        self.draw_over_page(gfx, dc, size)
    }

    fn wheel(&mut self, notches: f32, size: Size) -> bool {
        if self.contents_area(size).is_some() && self.pointer_over_contents(size) {
            return self.contents_wheel(notches, size);
        }
        let size = self.split(size).1;
        if self.over_strip(size) {
            return self.strip.wheel(notches, size, self.aspects.len());
        }
        if keys::ctrl_held() {
            let anchor = self.pointer.unwrap_or((self.main_size(size).w / 2.0, size.h / 2.0));
            let target = zoomed(self.zoom.target(), notches, style::PDF_ZOOM_MIN, style::PDF_ZOOM_MAX);
            return self.zoom_to(target, anchor, size);
        }
        let distance = crate::wheel::distance(notches, style::PDF_LINE_H, size.h);
        if keys::shift_held() {
            return self.scroll_sideways(self.hscroll - distance, size);
        }
        let (at, max) = (f64::from(self.scroll), f64::from(self.column_layout(size).max_scroll(size.h)));
        match self.glide.turn(at, (self.glide.target(at) - f64::from(distance)).clamp(0.0, max)) {
            crate::wheel::Turn::Still => false,
            crate::wheel::Turn::Jump(to) => self.scroll_to(to as f32, size),
            crate::wheel::Turn::Glide => true,
        }
    }

    fn key(&mut self, key: NavKey, size: Size) -> bool {
        let size = self.split(size).1;
        let zoom_target = match key {
            NavKey::ZoomIn => Some(zoomed(self.zoom.target(), 1.0, style::PDF_ZOOM_MIN, style::PDF_ZOOM_MAX)),
            NavKey::ZoomOut => Some(zoomed(self.zoom.target(), -1.0, style::PDF_ZOOM_MIN, style::PDF_ZOOM_MAX)),
            NavKey::ZoomFit => Some(1.0),
            _ => None,
        };
        if let Some(target) = zoom_target {
            return self.zoom_to(target, (self.main_size(size).w / 2.0, size.h / 2.0), size);
        }
        match key {
            NavKey::PageUp => self.scroll_to(self.scroll - size.h, size),
            NavKey::PageDown => self.scroll_to(self.scroll + size.h, size),
            NavKey::Home => self.jump_to(0.0, size),
            NavKey::End => self.jump_to(f32::MAX, size),
            _ => false,
        }
    }

    fn type_char(&mut self, ch: char, size: Size) -> Option<bool> {
        // Control chords keep their host meaning. WM_CHAR delivers only actual unmodified digits here.
        if keys::ctrl_held() {
            return None;
        }
        // A Contents list with the keys owns the digits (`contents_key`), so no page number starts under it.
        if self.list_has_keys(size) && ch.is_ascii_digit() {
            return Some(false);
        }
        self.jump.push(ch, Instant::now()).then_some(true)
    }

    fn handle_key(&mut self, key: crate::Key, size: Size) -> Option<bool> {
        self.jump.expire(Instant::now());
        // The list's keys come first while it has them: its Enter and Esc beat a page number's.
        if self.list_has_keys(size)
            && let Some(used) = self.contents_key(key, size)
        {
            return Some(used);
        }
        let pages = self.split(size).1;
        if !key.ctrl
            && self.jump.text().is_some()
            && let Some(used) = self.typing_key(key.vk, pages)
        {
            return Some(used);
        }
        if let Some(used) = self.contents_key(key, size) {
            return Some(used);
        }
        self.view_key(key, pages)
    }

    fn pointer_down(&mut self, x: f32, y: f32, size: Size) -> bool {
        if self.contents_press(x, y, size) {
            return true;
        }
        let (dock, size) = self.split(size);
        let x = x - dock;
        self.strip.pressed = self.strip.hit(x, y, size, self.aspects.len());
        if self.strip.pressed.is_some() {
            return true;
        }
        if self.pannable(size) && x < self.main_size(size).w {
            self.panner.press((x, y));
            self.pan_origin = (self.hscroll, self.scroll);
        }
        false
    }

    fn pointer_up(&mut self, x: f32, y: f32, size: Size) -> crate::Click {
        if let Some(click) = self.contents_release(x, y, size) {
            return click;
        }
        let (dock, pages) = self.split(size);
        if let Some(page) = self.strip.pressed.take() {
            if self.strip.hit(x - dock, y, pages, self.aspects.len()) == Some(page) {
                self.jump_page(page, pages);
            }
            return crate::Click::Redraw;
        }
        self.panner.release();
        self.show_cursor(size);
        crate::Click::None
    }

    fn cancel_pointer(&mut self) -> bool {
        self.panner.release();
        let strip = self.strip.pressed.take().is_some();
        self.cancel_contents_press() | strip
    }

    fn double_click(&self, x: f32, y: f32, size: Size) -> bool {
        // Thumbnails and the Contents button and list keep their navigation meaning; double-clicking paper still
        // toggles full screen.
        let (dock, pages) = self.split(size);
        let on_pages = x >= dock && x - dock < self.main_size(pages).w;
        on_pages && !self.over_contents(x, y, size) && !self.contents.just_picked()
    }

    fn hover(&mut self, at: Option<(f32, f32)>, whole: Size) -> bool {
        let (dock, size) = self.split(whole);
        let before = self.list_pointer(whole);
        let previous = self.pointer.and_then(|(x, y)| self.strip.hit(x, y, size, self.aspects.len()));
        self.pointer = at.map(|(x, y)| (x - dock, y));
        let next = self.pointer.and_then(|(x, y)| self.strip.hit(x, y, size, self.aspects.len()));
        let contents = self.contents_hover(before, whole);
        let Some(at) = self.pointer else { return previous.is_some() | contents };
        let bar = if self.over_strip(size) {
            self.strip.poke()
        } else {
            // The list pokes its own scroll thumb (`contents_hover`).
            !self.pointer_over_contents(whole) && self.bar.poke()
        };
        let mut redraw = (previous != next) | contents | bar;
        if let Some(drag) = self.panner.moved(at, self.scale) {
            let sideways = self.scroll_sideways(self.pan_origin.0 - drag.delta.0, size);
            redraw |= self.scroll_to(self.pan_origin.1 - drag.delta.1, size) | sideways;
        }
        self.show_cursor(whole);
        redraw
    }

    fn due(&self) -> Option<Instant> {
        let measuring = self.measurer.as_ref().map(|m| {
            let now = Instant::now();
            if m.has_news() { now } else { now + Duration::from_millis(style::PDF_MEASURE_POLL_MS) }
        });
        let zooming = self.zoom.moving().then(Instant::now);
        // Like the measurer: a finished page is due now; otherwise the host wakes after the poll interval
        // (it redraws only for a `due` that has passed when it wakes, so the has-news check is what counts).
        let rendering = (!self.rendering.is_empty() || self.strip_rendering()).then(|| {
            let now = Instant::now();
            if self.renderer.has_news() { now } else { now + Duration::from_millis(style::PDF_RENDER_POLL_MS) }
        });
        [
            self.pending.then(Instant::now),
            zooming,
            measuring,
            rendering,
            self.retry_at,
            self.bar.due(),
            self.glide.due(),
            self.strip.due(),
            self.contents.due(),
            self.jump.due(),
        ]
        .into_iter()
        .flatten()
        .min()
    }

    fn take_log(&mut self) -> Vec<String> {
        std::mem::take(&mut self.notes)
    }
}

impl Pdf {
    /// A key while a page number is being typed (Backspace edits it, Enter goes, Esc cancels). None for any other key.
    fn typing_key(&mut self, vk: u16, size: Size) -> Option<bool> {
        use windows::Win32::UI::Input::KeyboardAndMouse::{VK_BACK, VK_ESCAPE, VK_RETURN};
        match vk {
            k if k == VK_ESCAPE.0 => {
                self.jump.clear();
                Some(true)
            }
            k if k == VK_BACK.0 => {
                self.jump.backspace(Instant::now());
                Some(true)
            }
            k if k == VK_RETURN.0 => {
                let page = self.jump.take(self.aspects.len());
                self.jump_page(page, size);
                Some(true)
            }
            _ => None,
        }
    }

    /// The PDF's own keys, offered before the host's key map: Backspace and Shift+Backspace walk the jump history,
    /// Ctrl+PgDn and Ctrl+PgUp snap to the next and previous page (steps, so not in the history), and plain `-` and
    /// `=` zoom like Ctrl+- and Ctrl+=. Digits stay page numbers. None for any other key.
    fn view_key(&mut self, key: crate::Key, size: Size) -> Option<bool> {
        use windows::Win32::UI::Input::KeyboardAndMouse::{VK_BACK, VK_NEXT, VK_OEM_MINUS, VK_OEM_PLUS, VK_PRIOR};
        match key.vk {
            k if k == VK_BACK.0 && !key.ctrl => Some(self.walk_history(key.shift, size)),
            k if (k == VK_NEXT.0 || k == VK_PRIOR.0) && key.ctrl => {
                let target = self.column_layout(size).page_step(self.scroll, k == VK_NEXT.0, size.h);
                self.glide = crate::wheel::Glide::default();
                Some(self.scroll_to(target, size))
            }
            k if (k == VK_OEM_PLUS.0 || k == VK_OEM_MINUS.0) && !key.ctrl => {
                let zoom = if k == VK_OEM_PLUS.0 { NavKey::ZoomIn } else { NavKey::ZoomOut };
                Some(self.key(zoom, size))
            }
            _ => None,
        }
    }
}
