//! Direct2D result painting and icon upload.
use super::*;
use sill::button::State;
use windows::Win32::Graphics::Direct2D::ID2D1SolidColorBrush;

// Segoe Fluent Icons code points, as used by Scout's original search and row UI.
const GLYPH_SEARCH: &str = "\u{E721}";
const GLYPH_MORE: &str = "\u{E712}";
const GLYPH_FOLDER: &str = "\u{E8B7}";
const GLYPH_FILE: &str = "\u{E8A5}";

// Preserve Scout's existing painted DIP layout; these are layout
// choices, not Windows metrics. Row positions are relative to the row's top.
const EDGE_INSET: f32 = 12.0;
const BAR_GLYPH_FAR_EDGE: f32 = 44.0;
const CARET_TOP: f32 = 20.0;
const CARET_WIDTH: f32 = 1.0;
// The caret starts one DIP below a selection chip's top so it sits inside the chip.
const CHIP_CARET_INSET: f32 = 1.0;
const SELECTION_TOP: f32 = 18.0;
const ROW_ICON_LEFT: f32 = 20.0;
const ROW_ICON_RIGHT: f32 = 50.0;
const ROW_ICON_TOP: f32 = 11.0;
const ROW_ICON_BOTTOM: f32 = 41.0;

/// The icon of result `index` as popup DIPs `(left, top, right, bottom)` when the list is scrolled to `scroll`;
/// None unless the whole icon sits inside the list view.
pub(super) fn row_icon(index: usize, scroll: f32) -> Option<(f32, f32, f32, f32)> {
    let row_top = TOP + index as f32 * ROW - scroll;
    let (top, bottom) = (row_top + ROW_ICON_TOP, row_top + ROW_ICON_BOTTOM);
    (top >= TOP && bottom <= TOP + LIST).then_some((ROW_ICON_LEFT, top, ROW_ICON_RIGHT, bottom))
}
const ROW_GLYPH_TOP: f32 = 10.0;
const ROW_GLYPH_BOTTOM: f32 = 42.0;
const ROW_TEXT_LEFT: f32 = 62.0;
const ROW_TEXT_RIGHT_INSET: f32 = 24.0;
const ROW_NAME_TOP: f32 = 7.0;
const ROW_NAME_BOTTOM: f32 = 27.0;
const ROW_PATH_BOTTOM: f32 = 45.0;
const STATUS_INSET: f32 = 16.0;
const STATUS_TOP_FROM_BOTTOM: f32 = 29.0;
const STATUS_BOTTOM_INSET: f32 = 7.0;
// A one-DIP rim is centered half its width inside the window's bounds.
const RIM_WIDTH: f32 = 1.0;
const RIM_INSET: f32 = RIM_WIDTH / 2.0;

impl Popup {
    pub(super) fn add_icon(
        &mut self,
        dc: &ID2D1DeviceContext,
        path: String,
        pixels: Option<icons::Icon>,
    ) {
        let bitmap = if let Some(icon) = pixels {
            unsafe {
                dc.CreateBitmap(
                    D2D_SIZE_U {
                        width: icons::SIZE,
                        height: icons::SIZE,
                    },
                    Some(icon.bgra.as_ptr().cast()),
                    icons::SIZE * icons::BYTES_PER_PIXEL,
                    &D2D1_BITMAP_PROPERTIES1 {
                        pixelFormat: D2D1_PIXEL_FORMAT {
                            format: DXGI_FORMAT_B8G8R8A8_UNORM,
                            alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED,
                        },
                        dpiX: LOGICAL_DPI,
                        dpiY: LOGICAL_DPI,
                        bitmapOptions: D2D1_BITMAP_OPTIONS_NONE,
                        colorContext: std::mem::ManuallyDrop::new(None),
                    },
                )
            }
            .ok()
        } else {
            None
        };
        self.icons.insert(path, bitmap);
    }
    pub(super) fn draw(&mut self) -> Result<()> {
        // Keep the previous display while the new query runs. selected_path rejects
        // actions until a reply for the current generation has been painted.
        let interop: ICompositionDrawingSurfaceInterop = self.graphics()?.surface.cast()?;
        let mut offset = POINT::default();
        let dc: ID2D1DeviceContext = unsafe { interop.BeginDraw(None, &mut offset)? };
        for (path, pixels) in std::mem::take(&mut self.pending_icons) {
            self.add_icon(&dc, path, pixels);
        }
        let thumb = self.indicator.thumb(
            Instant::now(),
            TOP,
            LIST,
            LIST,
            ROW * self.rows.len() as f32,
            self.scroll.value as f32,
        );
        let result = self.paint(&dc, offset, thumb);
        let end = unsafe { interop.EndDraw() };
        result?;
        end?;
        sill::latency::frame();
        self.dirty = false;
        if let Some((generation, started)) = self.result_paint.take() {
            let count = self.rows.len();
            self.graphics()?
                .compositor
                .RequestCommitAsync()?
                .SetCompleted(&AsyncActionCompletedHandler::new(move |_, _| {
                    log(&format!(
                        "input_to_paint_ms={:.3} generation={generation} rows={count}",
                        started.elapsed().as_secs_f64() * 1000.0
                    ));
                    Ok(())
                }))?;
        }
        Ok(())
    }
    pub(super) fn paint(
        &self,
        dc: &ID2D1DeviceContext,
        offset: POINT,
        thumb: Option<sill::scroll::Thumb>,
    ) -> Result<()> {
        let text = &self.graphics()?.text;
        // This block issues only native drawing commands. The device context is
        // owned by BeginDraw/EndDraw in draw(), and all brush/layout borrows stay live.
        unsafe {
            dc.SetDpi(LOGICAL_DPI, LOGICAL_DPI);
            dc.SetTransform(&Matrix3x2 {
                M11: self.scale,
                M12: 0.0,
                M21: 0.0,
                M22: self.scale,
                M31: offset.x as f32,
                M32: offset.y as f32,
            });
            dc.Clear(Some(&D2D1_COLOR_F {
                r: 0.0,
                g: 0.0,
                b: 0.0,
                a: 0.0,
            }));
            let primary = dc.CreateSolidColorBrush(&color(style::PRIMARY), None)?;
            let secondary = dc.CreateSolidColorBrush(&color(style::SECONDARY), None)?;
            let hover = dc.CreateSolidColorBrush(&color(style::HOVER), None)?;
            let press = dc.CreateSolidColorBrush(&color(style::PRESS), None)?;
            let critical = dc.CreateSolidColorBrush(&color(style::CRITICAL), None)?;
            dc.DrawText(
                &wide(GLYPH_SEARCH),
                &text.glyph,
                &rect(EDGE_INSET, 0.0, BAR_GLYPH_FAR_EDGE, SEARCH),
                &secondary,
                D2D1_DRAW_TEXT_OPTIONS_CLIP,
                DWRITE_MEASURING_MODE_NATURAL,
            );
            match State::of(self.more_hover, self.more_pressed, true) {
                State::Pressed => {
                    dc.FillRoundedRectangle(&rounded(more_fill(), CONTROL_RADIUS), &press)
                }
                State::Hover => {
                    dc.FillRoundedRectangle(&rounded(more_fill(), CONTROL_RADIUS), &hover)
                }
                State::Rest | State::Disabled => {}
            }
            dc.DrawText(
                &wide(GLYPH_MORE),
                &text.glyph,
                &rect(WIDTH - BAR_GLYPH_FAR_EDGE, 0.0, WIDTH - EDGE_INSET, SEARCH),
                &primary,
                D2D1_DRAW_TEXT_OPTIONS_CLIP,
                DWRITE_MEASURING_MODE_NATURAL,
            );
            let input = rect(INPUT_LEFT, 0.0, INPUT_RIGHT, SEARCH);
            dc.PushAxisAlignedClip(&input, D2D1_ANTIALIAS_MODE_PER_PRIMITIVE);
            if self.field.is_empty() {
                dc.DrawText(
                    &wide(PLACEHOLDERS[self.hint % PLACEHOLDERS.len()]),
                    &text.body,
                    &input,
                    &secondary,
                    D2D1_DRAW_TEXT_OPTIONS_CLIP,
                    DWRITE_MEASURING_MODE_NATURAL,
                );
                // Only the control that has the keyboard draws a caret: none while the card's find box has it.
                if !self.caret_lent {
                    dc.FillRectangle(
                        &rect(
                            INPUT_LEFT,
                            CARET_TOP,
                            INPUT_LEFT + CARET_WIDTH,
                            SEARCH - CARET_TOP,
                        ),
                        &primary,
                    );
                }
            } else {
                let (layout, origin, shift) = self.query_layout()?;
                let (mut cx, mut cy) = (0.0, 0.0);
                let mut metrics = DWRITE_HIT_TEST_METRICS::default();
                layout.HitTestTextPosition(
                    self.field.caret_utf16(),
                    false,
                    &mut cx,
                    &mut cy,
                    &mut metrics,
                )?;
                // Stash's chip geometry, centered in Scout's taller search bar.
                // Each filter word is its own chip (`pdf`, `today`), laid one after another with the chip gap.
                let labels = self.chip_labels()?;
                let chip = labels.first();
                let chip_top = (SEARCH - style::CHIP_FIELD_HEIGHT) / 2.0 + style::CHIP_INSET_Y;
                if !labels.is_empty() {
                    let fill = dc.CreateSolidColorBrush(&color(self.palette.accent), None)?;
                    let ink = dc.CreateSolidColorBrush(&color(style::ON_ACCENT), None)?;
                    let mut left = INPUT_LEFT - shift;
                    for label in &labels {
                        let place = ChipPlacement {
                            left,
                            top: chip_top,
                            bottom: SEARCH - chip_top,
                            label_top: 0.0,
                        };
                        left += chips::draw_chip(dc, &place, label, &fill, &ink)? + chips::CHIP_GAP;
                    }
                }
                if self.field.all {
                    let width = text.measure(&self.field.text, &text.body)?;
                    let fill = dc.CreateSolidColorBrush(
                        &color(self.palette.accent.with_alpha(style::SELECTION_ALPHA)),
                        None,
                    )?;
                    let top = if chip.is_some() {
                        chip_top
                    } else {
                        SELECTION_TOP
                    };
                    dc.FillRectangle(
                        &rect(
                            INPUT_LEFT - shift,
                            top,
                            INPUT_LEFT + origin + width - shift,
                            SEARCH - top,
                        ),
                        &fill,
                    );
                }
                dc.DrawTextLayout(
                    Vector2 {
                        X: INPUT_LEFT + origin - shift,
                        Y: 0.0,
                    },
                    &layout,
                    &primary,
                    D2D1_DRAW_TEXT_OPTIONS_CLIP,
                );
                let cx = INPUT_LEFT + origin + cx - shift;
                let top = if chip.is_some() {
                    chip_top + CHIP_CARET_INSET
                } else {
                    CARET_TOP
                };
                if !self.caret_lent {
                    dc.FillRectangle(&rect(cx, top, cx + CARET_WIDTH, SEARCH - top), &primary);
                }
            }
            dc.PopAxisAlignedClip();
            if self.expanded() {
                dc.DrawLine(
                    Vector2 {
                        X: EDGE_INSET,
                        Y: SEARCH,
                    },
                    Vector2 {
                        X: WIDTH - EDGE_INSET,
                        Y: SEARCH,
                    },
                    &hover,
                    1.0,
                    None,
                );
                let scroll = self.scroll.value as f32;
                let geometry = VisibleRows { scroll };
                dc.PushAxisAlignedClip(
                    &rect(0.0, TOP, WIDTH, TOP + LIST),
                    D2D1_ANTIALIAS_MODE_PER_PRIMITIVE,
                );
                if !self.rows.is_empty() {
                    let y = TOP + self.selection.value as f32 - scroll;
                    dc.FillRoundedRectangle(&rounded(row_fill(y), CONTROL_RADIUS), &press);
                }
                for (i, row) in self.rows.iter().enumerate() {
                    let y = geometry.top(i);
                    if y + ROW <= TOP || y >= TOP + LIST {
                        continue;
                    }
                    // The selected row's highlight stands for its hover; a press shows until its release.
                    let hovered = self.hover == Some(i) && i != self.selected;
                    match State::of(hovered, self.pressed == Some(i), true) {
                        State::Pressed => {
                            dc.FillRoundedRectangle(&rounded(row_fill(y), CONTROL_RADIUS), &press)
                        }
                        State::Hover => {
                            dc.FillRoundedRectangle(&rounded(row_fill(y), CONTROL_RADIUS), &hover)
                        }
                        State::Rest | State::Disabled => {}
                    }
                    if let Some(Some(icon)) = self.icons.get(&row.file.path) {
                        dc.DrawBitmap(
                            icon,
                            Some(&rect(
                                ROW_ICON_LEFT,
                                y + ROW_ICON_TOP,
                                ROW_ICON_RIGHT,
                                y + ROW_ICON_BOTTOM,
                            )),
                            1.0,
                            D2D1_INTERPOLATION_MODE_HIGH_QUALITY_CUBIC,
                            None,
                            None,
                        );
                    } else {
                        let glyph = if row.file.attributes & scout::DIRECTORY_ATTRIBUTE != 0 {
                            GLYPH_FOLDER
                        } else {
                            GLYPH_FILE
                        };
                        dc.DrawText(
                            &wide(glyph),
                            &text.glyph,
                            &rect(
                                ROW_ICON_LEFT,
                                y + ROW_GLYPH_TOP,
                                ROW_ICON_RIGHT,
                                y + ROW_GLYPH_BOTTOM,
                            ),
                            &secondary,
                            D2D1_DRAW_TEXT_OPTIONS_CLIP,
                            DWRITE_MEASURING_MODE_NATURAL,
                        );
                    }
                    let name = match &row.line {
                        Some(line) => content_text::row_name(&row.file.name, line.number),
                        None => row.file.name.clone(),
                    };
                    dc.DrawText(
                        &wide(&name),
                        &text.body,
                        &rect(
                            ROW_TEXT_LEFT,
                            y + ROW_NAME_TOP,
                            WIDTH - ROW_TEXT_RIGHT_INSET,
                            y + ROW_NAME_BOTTOM,
                        ),
                        &primary,
                        D2D1_DRAW_TEXT_OPTIONS_CLIP,
                        DWRITE_MEASURING_MODE_NATURAL,
                    );
                    // A content row shows its matching line where the folder goes.
                    match &row.line {
                        Some(line) => self.draw_snippet(dc, line, y, &secondary)?,
                        None => draw_folder(dc, text, &row.file.path, y, &secondary)?,
                    }
                }
                if let Some(offer) = self.content_offer() {
                    self.draw_offer(dc, &offer, geometry.top(0), &press, &primary, &secondary)?;
                    // The offer stands where row 0 would and is always drawn selected; a press on it lays the
                    // press over that, as on a selected row.
                    if self.pressed == Some(0) {
                        dc.FillRoundedRectangle(
                            &rounded(row_fill(geometry.top(0)), CONTROL_RADIUS),
                            &press,
                        );
                    }
                }
                dc.PopAxisAlignedClip();
                // Scroll indicator (cohesion rule 14): WinUI 3's panning indicator values.
                if let Some(thumb) = thumb {
                    let brush = dc.CreateSolidColorBrush(
                        &D2D1_COLOR_F {
                            r: 1.0,
                            g: 1.0,
                            b: 1.0,
                            a: sill::scroll::THUMB_ALPHA * thumb.opacity,
                        },
                        None,
                    )?;
                    dc.FillRoundedRectangle(
                        &rounded(
                            rect(
                                WIDTH - sill::scroll::INSET_X - sill::scroll::WIDTH,
                                thumb.top,
                                WIDTH - sill::scroll::INSET_X,
                                thumb.top + thumb.length,
                            ),
                            sill::scroll::WIDTH / 2.0,
                        ),
                        &brush,
                    );
                }
                let status = if self.notice.is_empty() {
                    self.browse
                        .path
                        .as_deref()
                        .and_then(Path::to_str)
                        .unwrap_or("Tab previews · Ctrl+M opens More")
                } else {
                    &self.notice
                };
                let notice = text.middle(status, WIDTH - 2.0 * STATUS_INSET)?;
                dc.DrawText(
                    &wide(&notice),
                    &text.small,
                    &rect(
                        STATUS_INSET,
                        BOTTOM - STATUS_TOP_FROM_BOTTOM,
                        WIDTH - STATUS_INSET,
                        BOTTOM - STATUS_BOTTOM_INSET,
                    ),
                    if self.error { &critical } else { &secondary },
                    D2D1_DRAW_TEXT_OPTIONS_CLIP,
                    DWRITE_MEASURING_MODE_NATURAL,
                );
            }
            let rim = dc.CreateSolidColorBrush(&color(self.palette.rim), None)?;
            dc.DrawRoundedRectangle(
                &rounded(
                    rect(
                        RIM_INSET,
                        RIM_INSET,
                        WIDTH - RIM_INSET,
                        self.height() - RIM_INSET,
                    ),
                    WINDOW_RADIUS - RIM_INSET,
                ),
                &rim,
                RIM_WIDTH,
                None,
            );
            Ok(())
        }
    }
}

/// The search box's hint while it's empty, one per show in turn, so the query syntax can be found without a help
/// page (chosen 2026-11-15). Each fits the box at the popup's width.
pub(super) const PLACEHOLDERS: [&str; 6] = [
    "Search files and folders, or > text inside them",
    "Try *.rs: a wildcard matches the whole name",
    "Try today pdf for PDFs changed today",
    "Try -word to leave a folder or word out",
    "Try \"two words\" to search a phrase",
    "Add a folder's name first, like photos beach",
];

/// A name row's second line: its folder, cut in the middle to fit.
fn draw_folder(
    dc: &ID2D1DeviceContext,
    text: &Text,
    path: &str,
    y: f32,
    brush: &ID2D1SolidColorBrush,
) -> Result<()> {
    let parent = Path::new(path)
        .parent()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_default();
    let folder = text.middle(&parent, WIDTH - ROW_TEXT_LEFT - ROW_TEXT_RIGHT_INSET)?;
    // SAFETY: a drawing call between draw()'s BeginDraw and EndDraw; the strings outlive it.
    unsafe {
        dc.DrawText(
            &wide(&folder),
            &text.small,
            &rect(
                ROW_TEXT_LEFT,
                y + ROW_NAME_BOTTOM,
                WIDTH - ROW_TEXT_RIGHT_INSET,
                y + ROW_PATH_BOTTOM,
            ),
            brush,
            D2D1_DRAW_TEXT_OPTIONS_CLIP,
            DWRITE_MEASURING_MODE_NATURAL,
        );
    }
    Ok(())
}

impl Popup {
    /// A content row's second line: the matching line, the match in the accent color (`content_text::snippet`).
    fn draw_snippet(
        &self,
        dc: &ID2D1DeviceContext,
        line: &scout::ContentLine,
        y: f32,
        brush: &ID2D1SolidColorBrush,
    ) -> Result<()> {
        let text = &self.graphics()?.text;
        let snippet = content_text::snippet(&line.text, line.found);
        let layout = text.layout(
            &snippet.text,
            &text.snippet,
            WIDTH - ROW_TEXT_LEFT - ROW_TEXT_RIGHT_INSET,
            ROW_PATH_BOTTOM - ROW_NAME_BOTTOM,
        )?;
        // SAFETY: drawing calls between draw()'s BeginDraw and EndDraw; the brush and layout outlive them.
        unsafe {
            if let Some((start, length)) = snippet.accent {
                let accent = dc.CreateSolidColorBrush(&color(self.palette.accent), None)?;
                layout.SetDrawingEffect(
                    &accent.cast::<windows::core::IUnknown>()?,
                    DWRITE_TEXT_RANGE {
                        startPosition: start,
                        length,
                    },
                )?;
            }
            dc.DrawTextLayout(
                Vector2 {
                    X: ROW_TEXT_LEFT,
                    Y: y + ROW_NAME_BOTTOM,
                },
                &layout,
                brush,
                D2D1_DRAW_TEXT_OPTIONS_CLIP,
            );
        }
        Ok(())
    }

    /// The offer a name search with no results makes, drawn as the selected first row: the search glyph, the
    /// offer, and the box text it would become.
    fn draw_offer(
        &self,
        dc: &ID2D1DeviceContext,
        offer: &str,
        y: f32,
        fill: &ID2D1SolidColorBrush,
        primary: &ID2D1SolidColorBrush,
        secondary: &ID2D1SolidColorBrush,
    ) -> Result<()> {
        let text = &self.graphics()?.text;
        let becomes = format!(
            "{} {}",
            scout::content::CONTENT_MARKER,
            self.field.text.trim()
        );
        let right = WIDTH - ROW_TEXT_RIGHT_INSET;
        // SAFETY: drawing calls between draw()'s BeginDraw and EndDraw; the strings and brushes outlive them.
        unsafe {
            dc.FillRoundedRectangle(&rounded(row_fill(y), CONTROL_RADIUS), fill);
            dc.DrawText(
                &wide(GLYPH_SEARCH),
                &text.glyph,
                &rect(
                    ROW_ICON_LEFT,
                    y + ROW_GLYPH_TOP,
                    ROW_ICON_RIGHT,
                    y + ROW_GLYPH_BOTTOM,
                ),
                secondary,
                D2D1_DRAW_TEXT_OPTIONS_CLIP,
                DWRITE_MEASURING_MODE_NATURAL,
            );
            dc.DrawText(
                &wide(offer),
                &text.body,
                &rect(ROW_TEXT_LEFT, y + ROW_NAME_TOP, right, y + ROW_NAME_BOTTOM),
                primary,
                D2D1_DRAW_TEXT_OPTIONS_CLIP,
                DWRITE_MEASURING_MODE_NATURAL,
            );
            dc.DrawText(
                &wide(&becomes),
                &text.small,
                &rect(
                    ROW_TEXT_LEFT,
                    y + ROW_NAME_BOTTOM,
                    right,
                    y + ROW_PATH_BOTTOM,
                ),
                secondary,
                D2D1_DRAW_TEXT_OPTIONS_CLIP,
                DWRITE_MEASURING_MODE_NATURAL,
            );
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn row_icons_are_anchors_only_while_fully_inside_the_list_view() {
        assert_eq!(
            row_icon(0, 0.0),
            Some((
                ROW_ICON_LEFT,
                TOP + ROW_ICON_TOP,
                ROW_ICON_RIGHT,
                TOP + ROW_ICON_BOTTOM
            ))
        );
        // Scrolled so the icon's top edge is above the list.
        assert_eq!(row_icon(0, ROW_ICON_TOP + 1.0), None);
        // A row below the last visible one.
        assert_eq!(row_icon(ROWS, 0.0), None);
        assert!(row_icon(ROWS - 1, 0.0).is_some());
        assert!(row_icon(ROWS + 3, ROW * 4.0).is_some());
    }
}
