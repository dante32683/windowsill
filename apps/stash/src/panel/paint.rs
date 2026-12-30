use super::*;
use sill::chips::{self, ChipPlacement};
use sill::{button::State, shape};

/// A row thumbnail's state in the cache.
pub(super) enum Thumb {
    Ready(ID2D1Bitmap1, f32, f32),
    /// Not loaded yet: the row draws its placeholder and the loader's answer redraws it.
    Loading,
    Failed,
}

impl Panel {
    pub(super) fn bitmap(dc: &ID2D1DeviceContext, w: u32, h: u32, bgra: &[u8]) -> Option<ID2D1Bitmap1> {
        let properties = D2D1_BITMAP_PROPERTIES1 {
            pixelFormat: D2D1_PIXEL_FORMAT { format: DXGI_FORMAT_B8G8R8A8_UNORM, alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED },
            dpiX: DIPS_PER_INCH as f32,
            dpiY: DIPS_PER_INCH as f32,
            bitmapOptions: D2D1_BITMAP_OPTIONS_NONE,
            ..Default::default()
        };
        unsafe { dc.CreateBitmap(D2D_SIZE_U { width: w, height: h }, Some(bgra.as_ptr() as *const _), w * 4, &properties).ok() }
    }

    /// The cached thumbnail, which the loader fills (`prefetch` asks for it); nothing here touches the disk.
    pub(super) fn thumb(&self, hash: u64) -> Thumb {
        Thumb::from_cache(self.thumbs.get(&hash))
    }

    /// The cached shell thumbnail of a file row's first file, by `loader::file_key` (`prefetch` asks for it).
    fn file_thumb(&self, key: &str) -> Thumb {
        Thumb::from_cache(self.file_thumbs.get(key))
    }

    /// The cache key of a file row's picture, when it shows one.
    fn file_thumb_key(&self, e: &Entry, paths: &[std::path::PathBuf]) -> Option<String> {
        rows::shows_thumbnail(paths).then(|| loader::file_key(&paths[0], e.time, self.file_thumb_px().0))
    }

    /// The cached icon for `path`, or None while it loads (the loader is asked once) or when the shell had none.
    fn icon(
        cache: &HashMap<String, Option<ID2D1Bitmap1>>,
        loader: &loader::Loader,
        path: &str,
        exists: bool,
    ) -> Option<ID2D1Bitmap1> {
        if path.is_empty() {
            return None;
        }
        match cache.get(&path.to_lowercase()) {
            Some(icon) => icon.clone(),
            None => {
                loader.want_icon(path, exists);
                None
            }
        }
    }

    pub(super) fn draw(&mut self, history: &History) -> Result<()> {
        self.dirty = false;
        let scale = self.scale;
        let surface = self.graphics().surface.clone();
        unsafe {
            let interop: ICompositionDrawingSurfaceInterop = surface.cast()?;
            let mut offset = POINT::default();
            let dc: ID2D1DeviceContext = interop.BeginDraw(None, &mut offset)?;
            dc.SetDpi(DIPS_PER_INCH as f32, DIPS_PER_INCH as f32);
            dc.SetTransform(&Matrix3x2 {
                M11: scale,
                M12: 0.0,
                M21: 0.0,
                M22: scale,
                M31: offset.x as f32,
                M32: offset.y as f32,
            });
            dc.Clear(Some(&D2D1_COLOR_F { r: 0.0, g: 0.0, b: 0.0, a: 0.0 }));
            let drawn = self.paint(&dc, history);
            let ended = interop.EndDraw();
            drawn?;
            ended?;
        }
        sill::latency::frame();
        Ok(())
    }

    fn paint(&mut self, dc: &ID2D1DeviceContext, history: &History) -> Result<()> {
        self.absorb(dc);
        // SAFETY: dc and all brushes/layouts below are live COM objects on the panel's window thread.
        // DrawText receives UTF-16 slices, and all native output structures remain stack-owned for each call.
        unsafe {
            let primary = dc.CreateSolidColorBrush(&color(style::PRIMARY), None)?;
            let body = dc.CreateSolidColorBrush(&color(style::BODY), None)?;
            let secondary = dc.CreateSolidColorBrush(&color(style::SECONDARY), None)?;
            let fill = dc.CreateSolidColorBrush(&color(style::HOVER), None)?;
            let search_fill = dc.CreateSolidColorBrush(&color(style::SEARCH_FILL), None)?;
            let press = dc.CreateSolidColorBrush(&color(style::PRESS), None)?;
            let critical = dc.CreateSolidColorBrush(&color(style::CRITICAL), None)?;

            // The search box.
            let search = rect(PAD, PAD, PANEL_W - PAD, PAD + SEARCH_H);
            dc.FillRoundedRectangle(&rounded(search, shape::CONTROL_RADIUS), &search_fill);
            let glyph_box = rect(PAD + SEARCH_ICON_INSET, PAD, PAD + SEARCH_ICON_RIGHT, PAD + SEARCH_H);
            dc.DrawText(
                &wide(GLYPH_SEARCH),
                &self.text.glyph,
                &glyph_box,
                &secondary,
                D2D1_DRAW_TEXT_OPTIONS_NONE,
                DWRITE_MEASURING_MODE_NATURAL,
            );
            // A press shows until its release, even with the pointer moved off (`sill::button::State::of`).
            match State::of(self.hover_more, self.pressed == Some(PressTarget::More), true) {
                State::Pressed => dc.FillRoundedRectangle(&rounded(self.more_rect(), shape::CONTROL_RADIUS), &press),
                State::Hover => dc.FillRoundedRectangle(&rounded(self.more_rect(), shape::CONTROL_RADIUS), &fill),
                State::Rest | State::Disabled => {}
            }
            dc.DrawText(
                &wide(GLYPH_MORE),
                &self.text.glyph,
                &self.more_rect(),
                &primary,
                D2D1_DRAW_TEXT_OPTIONS_NONE,
                DWRITE_MEASURING_MODE_NATURAL,
            );
            let text_box = native::query_rect();
            let (text_left, text_right) = (text_box.left, text_box.right);
            if self.field.is_empty() {
                let layout = self.text.layout("Search", &self.text.small, text_right - text_left, SEARCH_H)?;
                dc.DrawTextLayout(Vector2 { X: text_left, Y: PAD }, &layout, &secondary, D2D1_DRAW_TEXT_OPTIONS_CLIP);
                // The caret sits at the start of an empty box.
                dc.FillRectangle(
                    &rect(text_left, PAD + CARET_VERTICAL_INSET, text_left + CARET_WIDTH, PAD + SEARCH_H - CARET_VERTICAL_INSET),
                    &primary,
                );
            } else {
                self.paint_query(dc, text_box, &primary)?;
            }

            // The list.
            let list = rect(PAD, LIST_TOP, PANEL_W - PAD, LIST_BOTTOM);
            dc.PushAxisAlignedClip(&list, D2D1_ANTIALIAS_MODE_PER_PRIMITIVE);
            let scroll = self.scroll.value as f32;
            if self.rows.is_empty() {
                let line = if history.entries().is_empty() { "Nothing copied yet" } else { "No matches" };
                let r = rect(PAD, LIST_TOP + EMPTY_TOP, PANEL_W - PAD, LIST_TOP + EMPTY_TOP + EMPTY_HEIGHT);
                dc.DrawText(
                    &wide(line),
                    &self.text.center,
                    &r,
                    &secondary,
                    D2D1_DRAW_TEXT_OPTIONS_NONE,
                    DWRITE_MEASURING_MODE_NATURAL,
                );
            } else {
                let hy = LIST_TOP + self.highlight.value as f32 - scroll;
                dc.FillRoundedRectangle(
                    &rounded(rect(PAD, hy, PANEL_W - PAD, hy + self.highlight_h), shape::CONTROL_RADIUS),
                    &press,
                );
            }
            let view = list_height();
            for i in self.paint_rows(scroll) {
                let (id, ry, rh) = (self.rows[i].id, self.rows[i].motion.value as f32, self.rows[i].h);
                if ry + rh < scroll || ry > scroll + view {
                    continue;
                }
                let Some(e) = history.get(id) else { continue };
                let top = LIST_TOP + ry - scroll;
                let row = rect(PAD, top, PANEL_W - PAD, top + rh);
                // The selected row's highlight stands for its hover; a press shows on any row until its release.
                let hovered = self.hover == Some(i) && i != self.selected;
                match State::of(hovered, self.pressed == Some(PressTarget::Row(id)), true) {
                    State::Pressed => dc.FillRoundedRectangle(&rounded(row, shape::CONTROL_RADIUS), &press),
                    State::Hover => dc.FillRoundedRectangle(&rounded(row, shape::CONTROL_RADIUS), &fill),
                    State::Rest | State::Disabled => {}
                }
                self.paint_row(dc, e, row, &body, &secondary)?;
            }
            // Removed objects briefly fade toward the panel's entry edge while their neighbours reflow.
            // Move the small list out while drawing, since paint_row may populate device-bound caches.
            let exiting = std::mem::take(&mut self.exiting);
            let exited = (|| -> Result<()> {
                for row in &exiting {
                    let progress = (row.elapsed_ms / spring::EXIT_FADE_MS).clamp(0.0, 1.0);
                    let direction = self.slide_from.signum();
                    let top = LIST_TOP + row.y - scroll + (direction * spring::ENTRY_SLIDE_DIP * progress) as f32;
                    let area = rect(PAD, top, PANEL_W - PAD, top + row.h);
                    let layer = windows::Win32::Graphics::Direct2D::D2D1_LAYER_PARAMETERS1 {
                        contentBounds: list,
                        maskTransform: Matrix3x2 { M11: 1.0, M22: 1.0, ..Default::default() },
                        opacity: spring::exit_opacity(row.elapsed_ms) as f32,
                        ..Default::default()
                    };
                    dc.PushLayer(&layer, None);
                    let painted = self.paint_row(dc, &row.entry, area, &body, &secondary);
                    dc.PopLayer();
                    painted?;
                }
                Ok(())
            })();
            self.exiting = exiting;
            exited?;
            self.bar.draw(dc, list, view, self.content_height(), scroll)?;
            self.prefetch(history);
            dc.PopAxisAlignedClip();

            if let Some(notice) = &self.notice {
                let brush = if self.notice_info { &secondary } else { &critical };
                if !self.notice_info {
                    let glyph = rect(PAD + NOTICE_ICON_INSET, LIST_BOTTOM, PAD + NOTICE_ICON_RIGHT, PANEL_H - PAD);
                    dc.DrawText(
                        &wide(GLYPH_ALERT),
                        &self.text.glyph_small,
                        &glyph,
                        brush,
                        D2D1_DRAW_TEXT_OPTIONS_CLIP,
                        DWRITE_MEASURING_MODE_NATURAL,
                    );
                }
                let layout = self.text.layout(notice, &self.text.small, PANEL_W - 2.0 * PAD - NOTICE_TEXT_INSET, NOTICE_H)?;
                dc.DrawTextLayout(
                    Vector2 { X: PAD + NOTICE_TEXT_INSET, Y: LIST_BOTTOM },
                    &layout,
                    brush,
                    D2D1_DRAW_TEXT_OPTIONS_CLIP,
                );
            }

            // The rim, on top of everything.
            let brush = dc.CreateSolidColorBrush(&color(self.palette.rim), None)?;
            let half = RIM_WIDTH / 2.0;
            let edge = rect(half, half, PANEL_W - half, PANEL_H - half);
            dc.DrawRoundedRectangle(&rounded(edge, shape::WINDOW_RADIUS - half), &brush, RIM_WIDTH, None);
        }
        Ok(())
    }

    /// The typed search: the chip, if any, then the text from the chip's right edge plus its gap, and the caret.
    fn paint_query(
        &self,
        dc: &ID2D1DeviceContext,
        area: D2D_RECT_F,
        primary: &windows::Win32::Graphics::Direct2D::ID2D1SolidColorBrush,
    ) -> Result<()> {
        unsafe {
            let layout = self.query_layout()?;
            let caret_x = |index: u32| -> Result<f32> {
                let (mut x, mut y) = (0.0f32, 0.0f32);
                let mut m = DWRITE_HIT_TEST_METRICS::default();
                layout.HitTestTextPosition(index, false, &mut x, &mut y, &mut m)?;
                Ok(x)
            };
            let origin = self.query_origin()?;
            let caret = origin + caret_x(self.field.caret_utf16())?;
            let shift = self.query_shift(&layout, origin)?;
            dc.PushAxisAlignedClip(&area, D2D1_ANTIALIAS_MODE_PER_PRIMITIVE);
            if let Some(label) = self.chip_label()? {
                let fill = dc.CreateSolidColorBrush(&color(self.palette.accent), None)?;
                let ink = dc.CreateSolidColorBrush(&color(style::ON_ACCENT), None)?;
                let place = ChipPlacement {
                    left: area.left - shift,
                    top: area.top + QUERY_HIGHLIGHT_INSET,
                    bottom: area.bottom - QUERY_HIGHLIGHT_INSET,
                    label_top: area.top,
                };
                chips::draw_chip(dc, &place, &label, &fill, &ink)?;
            }
            if self.field.all {
                let sel = dc.CreateSolidColorBrush(&color(self.palette.accent.with_alpha(style::SELECTION_ALPHA)), None)?;
                let end = origin + caret_x(self.field.text.encode_utf16().count() as u32)?;
                dc.FillRectangle(
                    &rect(
                        area.left - shift,
                        area.top + QUERY_HIGHLIGHT_INSET,
                        area.left + end - shift,
                        area.bottom - QUERY_HIGHLIGHT_INSET,
                    ),
                    &sel,
                );
            }
            dc.DrawTextLayout(
                Vector2 { X: area.left + origin - shift, Y: area.top },
                &layout,
                primary,
                D2D1_DRAW_TEXT_OPTIONS_ENABLE_COLOR_FONT,
            );
            let cx = area.left + caret - shift;
            dc.FillRectangle(
                &rect(cx, area.top + CARET_VERTICAL_INSET, cx + CARET_WIDTH, area.bottom - CARET_VERTICAL_INSET),
                primary,
            );
            dc.PopAxisAlignedClip();
        }
        Ok(())
    }

    /// Gives the just-selected row its one fresh load attempt: a thumbnail that failed is dropped from the cache so
    /// drawing reads it again, and a file row checks whether its files exist now.
    fn retry_load(&mut self, e: &Entry) {
        if self.retry != Some(e.id) {
            return;
        }
        self.retry = None;
        match &e.body {
            Body::Image { hash, .. } => {
                // Removed, it reads as loading, and the next prefetch asks the loader again.
                if matches!(self.thumbs.get(hash), Some(None)) {
                    self.thumbs.remove(hash);
                }
            }
            Body::Files { paths } => {
                if let Some(key) = self.file_thumb_key(e, paths)
                    && matches!(self.file_thumbs.get(&key), Some(None))
                {
                    self.file_thumbs.remove(&key);
                }
                // The answer arrives through `files_checked`; the row keeps its look until then.
                filecheck::check_later(self.host, self.missing.open(), vec![(e.id, paths.clone())], true);
            }
            Body::Text { .. } => {}
        }
    }

    /// Draws one row. Takes `&mut self` because it fills the text, icon, and thumbnail caches on first draw.
    fn paint_row(
        &mut self,
        dc: &ID2D1DeviceContext,
        e: &Entry,
        row: D2D_RECT_F,
        body: &windows::Win32::Graphics::Direct2D::ID2D1SolidColorBrush,
        secondary: &windows::Win32::Graphics::Direct2D::ID2D1SolidColorBrush,
    ) -> Result<()> {
        self.retry_load(e);
        // An image row whose thumbnail can't load draws dimmed, like a file row whose file is gone.
        let unloadable = match &e.body {
            Body::Image { hash, .. } => matches!(self.thumb(*hash), Thumb::Failed),
            _ => false,
        };
        unsafe {
            let left = row.left + CONTENT_X;
            let right = row.right - PIN_ROOM;
            if let Some(icon) = Self::icon(&self.icons, &self.loader, &e.app, true) {
                let r = rect(
                    row.left + ROW_PAD_X,
                    row.top + ROW_PAD_Y,
                    row.left + ROW_PAD_X + APP_ICON,
                    row.top + ROW_PAD_Y + APP_ICON,
                );
                let alpha = if unloadable { style::MISSING_ICON_ALPHA } else { 1.0 };
                dc.DrawBitmap(&icon, Some(&r), alpha, D2D1_INTERPOLATION_MODE_HIGH_QUALITY_CUBIC, None, None);
            }
            if e.pinned {
                let r = rect(right, row.top + PIN_TOP, row.right - PIN_RIGHT_INSET, row.top + PIN_TOP + PIN_HEIGHT);
                dc.DrawText(
                    &wide(GLYPH_PINNED),
                    &self.text.glyph_small,
                    &r,
                    secondary,
                    D2D1_DRAW_TEXT_OPTIONS_NONE,
                    DWRITE_MEASURING_MODE_NATURAL,
                );
            }
            match &e.body {
                Body::Text { text, .. } if e.secret => {
                    let g = rect(left, row.top, left + KEY_ICON_WIDTH, row.bottom);
                    dc.DrawText(
                        &wide(GLYPH_KEY),
                        &self.text.glyph_small,
                        &g,
                        secondary,
                        D2D1_DRAW_TEXT_OPTIONS_NONE,
                        DWRITE_MEASURING_MODE_NATURAL,
                    );
                    let label = keys::mask(text);
                    let layout =
                        self.text.layout(&label, &self.text.small, right - left - KEY_TEXT_INSET, row.bottom - row.top)?;
                    dc.DrawTextLayout(
                        Vector2 { X: left + KEY_TEXT_INSET, Y: row.top },
                        &layout,
                        body,
                        D2D1_DRAW_TEXT_OPTIONS_CLIP,
                    );
                }
                Body::Text { .. } => {
                    if let Some(layout) = self.text_layout(e) {
                        dc.DrawTextLayout(
                            Vector2 { X: left, Y: row.top + ROW_PAD_Y },
                            &layout,
                            body,
                            D2D1_DRAW_TEXT_OPTIONS_ENABLE_COLOR_FONT | D2D1_DRAW_TEXT_OPTIONS_CLIP,
                        );
                    }
                }
                Body::Image { hash, .. } => {
                    let slot = rect(left, row.top + IMAGE_PAD, right, row.top + IMAGE_PAD + picture_height());
                    match self.thumb(*hash) {
                        Thumb::Ready(bitmap, w, h) => self.paint_picture(dc, &bitmap, w, h, slot)?,
                        // While loading: the same dimmed glyph, without the failure line.
                        ref thumb @ (Thumb::Loading | Thumb::Failed) => {
                            self.paint_image_glyph(dc, left, row, secondary);
                            if matches!(thumb, Thumb::Failed) {
                                // The line sits inside the fixed row height, so nothing moves when a load fails.
                                let tx = left + IMAGE_GLYPH_WIDTH + FILE_TEXT_GAP;
                                let mid = row.top + IMAGE_ROW / 2.0;
                                let line =
                                    self.text.layout(rows::COULDNT_LOAD, &self.text.small, right - tx, FILE_DETAIL_HEIGHT)?;
                                dc.DrawTextLayout(
                                    Vector2 { X: tx, Y: mid - FILE_DETAIL_HEIGHT / 2.0 },
                                    &line,
                                    secondary,
                                    D2D1_DRAW_TEXT_OPTIONS_CLIP,
                                );
                            }
                        }
                    }
                }
                Body::Files { paths } => {
                    let missing = self.missing.count(e.id).min(paths.len());
                    let first = paths.first().map(|p| p.to_string_lossy().into_owned()).unwrap_or_default();
                    // A picture file's row: the picture in a slot at the left, or while it loads the dimmed image
                    // glyph, or the file's icon when it has none (a network path, which is never read, or a
                    // thumbnail that failed). A row whose file is gone shows the dimmed icon.
                    let thumb =
                        self.file_thumb_key(e, paths).map(|key| if missing == 0 { self.file_thumb(&key) } else { Thumb::Failed });
                    let (row_h, tx) = match thumb {
                        Some(_) => (IMAGE_ROW, left + FILE_THUMB_W + FILE_TEXT_GAP),
                        None => (FILE_ROW, left + FILE_ICON + FILE_TEXT_GAP),
                    };
                    match thumb {
                        Some(Thumb::Ready(bitmap, w, h)) => {
                            let slot =
                                rect(left, row.top + IMAGE_PAD, left + FILE_THUMB_W, row.top + IMAGE_PAD + picture_height());
                            self.paint_picture(dc, &bitmap, w, h, slot)?;
                        }
                        Some(Thumb::Loading) => self.paint_image_glyph(dc, left, row, secondary),
                        Some(Thumb::Failed) | None => {
                            let icon_top = row.top + (row_h - FILE_ICON) / 2.0;
                            if let Some(icon) = Self::icon(&self.icons, &self.loader, &first, missing == 0) {
                                let r = rect(left, icon_top, left + FILE_ICON, icon_top + FILE_ICON);
                                dc.DrawBitmap(
                                    &icon,
                                    Some(&r),
                                    if missing == 0 { 1.0 } else { style::MISSING_ICON_ALPHA },
                                    D2D1_INTERPOLATION_MODE_HIGH_QUALITY_CUBIC,
                                    None,
                                    None,
                                );
                            }
                        }
                    }
                    let (title, detail) = rows::file_lines(paths, missing);
                    let mid = row.top + row_h / 2.0;
                    let t = self.text.layout(&title, &self.text.title, right - tx, FILE_TITLE_HEIGHT)?;
                    dc.DrawTextLayout(Vector2 { X: tx, Y: mid - FILE_TITLE_ABOVE_MID }, &t, body, D2D1_DRAW_TEXT_OPTIONS_CLIP);
                    let d = self.text.layout(&detail, &self.text.small, right - tx, FILE_DETAIL_HEIGHT)?;
                    dc.DrawTextLayout(
                        Vector2 { X: tx, Y: mid + FILE_DETAIL_BELOW_MID },
                        &d,
                        secondary,
                        D2D1_DRAW_TEXT_OPTIONS_CLIP,
                    );
                }
            }
        }
        Ok(())
    }

    /// Draws a loaded picture in `slot`: fitted and vertically centered at the slot's left edge, never enlarged past
    /// `MAX_IMAGE_ZOOM` times its real size, with rounded corners and an edge line.
    fn paint_picture(&self, dc: &ID2D1DeviceContext, bitmap: &ID2D1Bitmap1, w: f32, h: f32, slot: D2D_RECT_F) -> Result<()> {
        let (area_w, area_h) = (slot.right - slot.left, slot.bottom - slot.top);
        let fit = (area_w / w).min(area_h / h).min(MAX_IMAGE_ZOOM / self.scale);
        let (dw, dh) = (w * fit, h * fit);
        let x = slot.left;
        let y = slot.top + (area_h - dh) / 2.0;
        let dest = rect(x, y, x + dw, y + dh);
        // SAFETY: dc, the bitmap, and the brushes are live COM objects on the panel's window thread.
        unsafe {
            let brush = dc.CreateBitmapBrush(
                bitmap,
                Some(&D2D1_BITMAP_BRUSH_PROPERTIES1 {
                    extendModeX: D2D1_EXTEND_MODE_CLAMP,
                    extendModeY: D2D1_EXTEND_MODE_CLAMP,
                    interpolationMode: D2D1_INTERPOLATION_MODE_LINEAR,
                }),
                None,
            )?;
            brush.SetTransform(&Matrix3x2 { M11: fit, M12: 0.0, M21: 0.0, M22: fit, M31: x, M32: y });
            dc.FillRoundedRectangle(&rounded(dest, shape::CONTROL_RADIUS), &brush);
            let edge = dc.CreateSolidColorBrush(&color(style::EDGE), None)?;
            dc.DrawRoundedRectangle(&rounded(dest, shape::CONTROL_RADIUS), &edge, 1.0, None);
        }
        Ok(())
    }

    /// The dimmed image glyph a picture row shows while its picture loads (and an image row when it can't).
    fn paint_image_glyph(
        &self,
        dc: &ID2D1DeviceContext,
        left: f32,
        row: D2D_RECT_F,
        secondary: &windows::Win32::Graphics::Direct2D::ID2D1SolidColorBrush,
    ) {
        let g = rect(left, row.top, left + IMAGE_GLYPH_WIDTH, row.bottom);
        // SAFETY: dc and the brush are live COM objects on the panel's window thread.
        unsafe {
            let opacity = secondary.GetOpacity();
            secondary.SetOpacity(opacity * style::MISSING_ICON_ALPHA);
            dc.DrawText(
                &wide(GLYPH_IMAGE),
                &self.text.glyph,
                &g,
                secondary,
                D2D1_DRAW_TEXT_OPTIONS_NONE,
                DWRITE_MEASURING_MODE_NATURAL,
            );
            secondary.SetOpacity(opacity);
        }
    }
}

impl Thumb {
    /// A cache slot's state: absent is still loading, None a load that failed.
    fn from_cache(slot: Option<&Option<ID2D1Bitmap1>>) -> Thumb {
        match slot {
            Some(Some(b)) => {
                // SAFETY: a live bitmap from the panel's cache.
                let size = unsafe { b.GetPixelSize() };
                Thumb::Ready(b.clone(), size.width as f32, size.height as f32)
            }
            Some(None) => Thumb::Failed,
            None => Thumb::Loading,
        }
    }
}
