//! The index sheet: a grid of a multi-file selection's thumbnails, which Peep shows in its card on G. Arrows move
//! the highlight, the wheel scrolls, and Enter or a click picks a file: the sheet puts its index in `picked` and the
//! host shows that file. The highlight's place is shared too (`highlight`), so the host's G can show it. The grid is
//! one Tab stop beside the card's title-row buttons; its ring shows only while it holds the focus and the keyboard is
//! in use (`grid_focus`, set by the card: after an arrow, Tab into the grid, or G, never on a sheet opened by a
//! click), and the highlight's fill stays either way. Thumbnails come from the session's `SheetThumbs`
//! store (`store.rs`; the shell's pixels, loaded on its worker and kept for the session) for the rows in view and one
//! row either side; the sheet makes its own bitmaps from them, and cells further away drop theirs, so a long
//! selection holds only a few screens of bitmaps. A sheet is not ready to show (`Content::ready`) until its first
//! view's thumbnails are in the store, or `READY_AFTER` has passed, so it appears whole instead of filling in.

mod store;
mod thumbs;

pub use store::SheetThumbs;

use crate::{Click, Content, Gfx, Key, Kind, Scrollbar, Size, gfx, style, wheel};
use std::{
    cell::Cell,
    collections::HashMap,
    path::PathBuf,
    rc::Rc,
    time::{Duration, Instant},
};
use store::{Cells, Pixels};
use windows::{
    Win32::{
        Graphics::{
            Direct2D::{
                Common::{D2D_SIZE_U, D2D1_ALPHA_MODE_PREMULTIPLIED, D2D1_PIXEL_FORMAT},
                D2D1_BITMAP_OPTIONS_NONE, D2D1_BITMAP_PROPERTIES1, D2D1_INTERPOLATION_MODE_HIGH_QUALITY_CUBIC, D2D1_ROUNDED_RECT,
                ID2D1Bitmap1, ID2D1DeviceContext,
            },
            DirectWrite::{
                DWRITE_FONT_WEIGHT_NORMAL, DWRITE_PARAGRAPH_ALIGNMENT_CENTER, DWRITE_TEXT_ALIGNMENT_CENTER, DWRITE_TRIMMING,
                DWRITE_TRIMMING_GRANULARITY_CHARACTER, DWRITE_WORD_WRAPPING_NO_WRAP, IDWriteTextFormat,
            },
            Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM,
        },
        UI::Input::KeyboardAndMouse::{VK_DOWN, VK_END, VK_HOME, VK_LEFT, VK_NEXT, VK_PRIOR, VK_RETURN, VK_RIGHT, VK_UP},
    },
    core::Result,
};

/// The thumbnail's box, in DIPs: from about the size of Explorer's large icons (96) for a long selection up to
/// about its extra large ones (256) for a few files, so a short selection gets a compact card of big tiles instead
/// of a screen-sized card of small ones. The sheet takes the biggest size, in `THUMB_STEP` steps, at which every
/// file fits on the card's room (`Grid::new`); past that the grid scrolls at `THUMB_MIN`.
const THUMB_MIN: f32 = 112.0;
const THUMB_MAX: f32 = 224.0;
const THUMB_STEP: f32 = 8.0;
/// A cell is its thumbnail plus this much room: `CELL_SIDE` across, and down `PAD / 2` above the thumbnail,
/// `NAME_GAP` and `NAME_H` for the name under it, and `CELL_FOOT` below.
const CELL_SIDE: f32 = 20.0;
const CELL_FOOT: f32 = 10.0;
const NAME_H: f32 = 18.0;
/// Room around the grid and between the thumbnail and its name.
const PAD: f32 = 12.0;
const NAME_GAP: f32 = 4.0;
/// Slack when counting the columns that fit, so a room sized exactly to a grid (`fit`) holds all of them.
const FIT_SLACK: f32 = 0.5;
/// The highlight's corner radius: a tile in a panel takes the control radius, as Scout's and
/// Stash's rows do (`docs/design.md`, Corners; it was a literal 6 until the outlier review of 2026-11-24).
const RADIUS: f32 = sill::shape::CONTROL_RADIUS;
/// The highlight's fill: the accent at this opacity, and the white of a hovered and a pressed cell, a list row's
/// (`sill::button::ROW`).
const SELECTED_FILL: f32 = 0.22;
const HOVER_FILL: f32 = sill::button::ROW.hover as f32;
const PRESSED_FILL: f32 = sill::button::ROW.pressed as f32;
/// A cell without its thumbnail yet: a faint box.
const PLACEHOLDER_FILL: f32 = 0.05;
/// One wheel line, in DIPs: at Windows' default of three lines a notch, a notch scrolls 48 DIPs, about a third of a
/// row (the step the sheet always had); the system's lines-per-notch or page setting scales it (`wheel::distance`).
const WHEEL_LINE: f32 = 16.0;
/// Rows kept loaded beyond the ones in view, on each side; cells further away drop their bitmaps.
const MARGIN_ROWS: usize = 1;
const KEEP_ROWS: usize = 3;
/// While thumbnails are on their way, the card draws this often to collect them (about two frames at 60 Hz).
const COLLECT_EVERY: Duration = Duration::from_millis(33);
/// The longest a sheet waits to be ready for its first view's thumbnails: about what a cold HEIC or video thumbnail
/// takes the shell (hand check, 2026-11-16), after which the sheet shows with placeholders as it always did.
const READY_AFTER: Duration = Duration::from_millis(400);
/// Bytes in one premultiplied BGRA pixel.
const BGRA: u32 = 4;

/// The sheet for `items`, highlighting `current`, with thumbnails from `thumbs`. Its pick lands in `picked`, the
/// highlight's place in `highlight`, and `grid_focus` says whether the highlight shows the keyboard's focus ring (the
/// card's `IndexButton::grid_focus`, which only the card sets).
pub fn sheet(
    gfx: &Gfx,
    thumbs: SheetThumbs,
    items: Vec<PathBuf>,
    current: usize,
    picked: Rc<Cell<Option<usize>>>,
    highlight: Rc<Cell<usize>>,
    grid_focus: Rc<Cell<bool>>,
) -> Box<dyn Content> {
    let names = items
        .iter()
        .map(|path| path.file_name().map_or_else(|| path.display().to_string(), |n| n.to_string_lossy().into_owned()))
        .collect();
    let selected = current.min(items.len().saturating_sub(1));
    highlight.set(selected);
    Box::new(Sheet {
        selected,
        items,
        names,
        picked,
        highlight,
        grid_focus,
        scroll: 0.0,
        glide: wheel::Glide::default(),
        scrollbar: Scrollbar::default(),
        hover: None,
        pressed: None,
        scale: 1.0,
        thumbs: HashMap::new(),
        store: thumbs,
        waiting: false,
        first_view: None,
        name_format: name_format(gfx).ok(),
        collect_at: None,
        reveal: true,
        pixels: 0,
    })
}

struct Sheet {
    items: Vec<PathBuf>,
    names: Vec<String>,
    selected: usize,
    picked: Rc<Cell<Option<usize>>>,
    /// Where the highlight is, for the host (G shows that file).
    highlight: Rc<Cell<usize>>,
    /// The keyboard is on the grid, not a title-row button, and in use: the highlight gets its focus ring.
    grid_focus: Rc<Cell<bool>>,
    /// How far the grid is scrolled, in DIPs.
    scroll: f32,
    /// The wheel's glide on the suite's scroll spring, and the panning indicator, as every scrolling view has
    /// (cohesion rule 14).
    glide: wheel::Glide,
    scrollbar: Scrollbar,
    hover: Option<usize>,
    /// The cell a press began on; the pick happens when the release lands on the same one.
    pressed: Option<usize>,
    /// Physical pixels per DIP, read from the device context at each draw, so thumbnails are asked for at the
    /// screen's resolution.
    scale: f32,
    /// Each loaded cell's bitmap, made at draw time from the store's pixels (it needs the device context); None
    /// when the shell had no picture for it.
    thumbs: HashMap<usize, Option<ID2D1Bitmap1>>,
    store: SheetThumbs,
    /// Some cell of the rows kept loaded has no pixels yet: the card draws again soon to collect them.
    waiting: bool,
    /// What the card's first draw will show and when the wait for it began (`prepare`), for `ready`.
    first_view: Option<(FirstView, Instant)>,
    name_format: Option<IDWriteTextFormat>,
    /// When to draw next to collect thumbnails, set by each draw that leaves some pending. A fixed deadline: the
    /// card redraws only once `due` has passed, so a time recomputed on every ask would never arrive.
    collect_at: Option<Instant>,
    /// The highlighted cell should be scrolled into view at the next draw (it moved, or the sheet just opened).
    reveal: bool,
    /// The thumbnail size asked for, in physical pixels: the tiles' size at the screen's scale (`load_around`).
    pixels: i32,
}

/// The cells the sheet's first frame shows in a room, and the tile size they are drawn at.
#[derive(Clone, Copy, Debug, PartialEq)]
struct FirstView {
    pixels: i32,
    cells: Cells,
}

/// The first frame of a sheet of `count` files with `selected` highlighted in a content `room` at `scale`: the card
/// sizes itself to the grid (`Content::fit`), the grid is laid out in that size, and the first draw scrolls the
/// highlight into view (`Sheet::reveal_selected`).
fn first_view(room: Size, scale: f32, count: usize, selected: usize) -> FirstView {
    let size = fitted(room, count);
    let grid = Grid::new(size, count);
    let scroll = grid.revealed(0.0, selected, count, size);
    FirstView { pixels: grid.pixels(scale), cells: grid.cells(grid.rows_in_view(scroll, size, count), count) }
}

/// The grid's own size in `room`: a few files get a compact card of big tiles; a long selection takes the room and
/// scrolls.
fn fitted(room: Size, count: usize) -> Size {
    let extent = Grid::new(room, count).extent(count);
    Size { w: extent.w.min(room.w), h: extent.h.min(room.h) }
}

impl SheetThumbs {
    /// Starts loading the thumbnails the sheet of `items` shows first, with `current` highlighted, in a content
    /// `room` (DIPs, less the title row) at `scale`: Peep calls it when a preview of several files starts, so G finds
    /// them loaded.
    pub fn preload(&self, items: &[PathBuf], current: usize, room: Size, scale: f32) {
        let first = first_view(room, scale, items.len(), current.min(items.len().saturating_sub(1)));
        self.want(items, first.pixels, first.cells, first.cells);
    }
}

/// Where the grid puts its cells in a content area: how big they are, how many go across, and where the first one
/// starts.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Grid {
    /// The thumbnail's box and the cell around it, in DIPs.
    thumb: f32,
    cell_w: f32,
    cell_h: f32,
    columns: usize,
    /// The left edge of the first column: the grid is centered across.
    left: f32,
    /// The top of the first row: `PAD`, or lower so a grid that fits is centered down the room too.
    top: f32,
}

/// How many columns a grid of `count` files that all fit would rather have: about as many rows as columns, with
/// the extra going across (4 files are 2 by 2, 6 are 3 by 2, 12 are 4 by 3), so a short selection is a compact
/// block rather than one long row.
fn preferred_columns(count: usize) -> usize {
    let rows = (count.max(1) as f64).sqrt().floor().max(1.0) as usize;
    count.max(1).div_ceil(rows)
}

impl Grid {
    /// The grid for `count` files in a room `size`: the biggest thumbnails at which all of them fit, laid out in
    /// `preferred_columns`; when none fits, the smallest thumbnails in as many columns as the width holds, and the
    /// grid scrolls.
    fn new(size: Size, count: usize) -> Grid {
        let count = count.max(1);
        let mut thumb = THUMB_MAX;
        loop {
            let (cell_w, cell_h) = (thumb + CELL_SIDE, thumb + PAD / 2.0 + NAME_GAP + NAME_H + CELL_FOOT);
            let across = (((size.w - 2.0 * PAD + FIT_SLACK) / cell_w).floor() as usize).clamp(1, count);
            let columns = across.min(preferred_columns(count));
            let height = 2.0 * PAD + count.div_ceil(columns) as f32 * cell_h;
            let fits = height <= size.h + FIT_SLACK;
            if fits || thumb <= THUMB_MIN {
                let columns = if fits { columns } else { across };
                let left = ((size.w - columns as f32 * cell_w) / 2.0).max(0.0);
                let top = if fits { ((size.h - height) / 2.0).max(0.0) + PAD } else { PAD };
                return Grid { thumb, cell_w, cell_h, columns, left, top };
            }
            thumb = (thumb - THUMB_STEP).max(THUMB_MIN);
        }
    }

    fn rows(&self, count: usize) -> usize {
        count.div_ceil(self.columns)
    }

    /// The thumbnail's size in physical pixels at `scale`.
    fn pixels(&self, scale: f32) -> i32 {
        (self.thumb * scale).round() as i32
    }

    /// How far the grid can scroll in a content area `size`.
    fn max_scroll(&self, count: usize, size: Size) -> f32 {
        (self.height(count) - size.h).max(0.0)
    }

    /// `scroll` moved the least that shows cell `index` whole.
    fn revealed(&self, scroll: f32, index: usize, count: usize, size: Size) -> f32 {
        let (_, top) = self.origin(index);
        let scroll = if top - PAD < scroll {
            top - PAD
        } else if top + self.cell_h + PAD > scroll + size.h {
            top + self.cell_h + PAD - size.h
        } else {
            scroll
        };
        scroll.clamp(0.0, self.max_scroll(count, size))
    }

    /// The first and last row that show any of their height in `size` at `scroll`, as `draw` skips the others.
    fn rows_in_view(&self, scroll: f32, size: Size, count: usize) -> (usize, usize) {
        let first = ((scroll - self.top) / self.cell_h - 1.0).ceil().max(0.0) as usize;
        let last = ((scroll + size.h - self.top) / self.cell_h).floor().max(0.0) as usize;
        let last_row = self.rows(count).saturating_sub(1);
        (first.min(last_row), last.min(last_row))
    }

    /// The first and last cell index of the rows from `rows.0` to `rows.1`, clamped to the `count` cells.
    fn cells(&self, rows: (usize, usize), count: usize) -> Cells {
        (rows.0 * self.columns, ((rows.1 + 1) * self.columns).min(count).saturating_sub(1))
    }

    /// Cell `index`'s top-left corner, in DIPs from the top of the unscrolled grid.
    fn origin(&self, index: usize) -> (f32, f32) {
        let (row, column) = (index / self.columns, index % self.columns);
        (self.left + column as f32 * self.cell_w, self.top + row as f32 * self.cell_h)
    }

    /// The cell under (x, y) in the unscrolled grid, if any of `count` is there.
    fn at(&self, x: f32, y: f32, count: usize) -> Option<usize> {
        if x < self.left || y < self.top {
            return None;
        }
        let column = ((x - self.left) / self.cell_w) as usize;
        let row = ((y - self.top) / self.cell_h) as usize;
        let index = row * self.columns + column;
        (column < self.columns && index < count).then_some(index)
    }

    /// The grid's full height for `count` cells, with `PAD` above and below.
    fn height(&self, count: usize) -> f32 {
        2.0 * PAD + self.rows(count) as f32 * self.cell_h
    }

    /// The room the grid of `count` cells takes: its columns and rows with `PAD` around them.
    fn extent(&self, count: usize) -> Size {
        Size { w: 2.0 * PAD + self.columns as f32 * self.cell_w, h: self.height(count) }
    }
}

/// Where the highlight goes for a key, or None when the key isn't the sheet's. `page` is how many rows fit.
fn step(selected: usize, count: usize, columns: usize, page: usize, vk: u16) -> Option<usize> {
    let last = count.saturating_sub(1);
    let next = match vk {
        k if k == VK_LEFT.0 => selected.saturating_sub(1),
        k if k == VK_RIGHT.0 => (selected + 1).min(last),
        k if k == VK_UP.0 => selected.checked_sub(columns).unwrap_or(selected),
        k if k == VK_DOWN.0 => {
            if selected + columns <= last {
                selected + columns
            } else {
                selected
            }
        }
        k if k == VK_PRIOR.0 => selected.saturating_sub(columns * page.max(1)),
        k if k == VK_NEXT.0 => (selected + columns * page.max(1)).min(last),
        k if k == VK_HOME.0 => 0,
        k if k == VK_END.0 => last,
        _ => return None,
    };
    Some(next)
}

fn name_format(gfx: &Gfx) -> Result<IDWriteTextFormat> {
    let format = gfx.format(style::UI_FONT, style::SMALL_SIZE, DWRITE_FONT_WEIGHT_NORMAL)?;
    let trimming = DWRITE_TRIMMING { granularity: DWRITE_TRIMMING_GRANULARITY_CHARACTER, ..Default::default() };
    // SAFETY: plain setters on a format this function owns.
    unsafe {
        format.SetTextAlignment(DWRITE_TEXT_ALIGNMENT_CENTER)?;
        format.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_CENTER)?;
        format.SetWordWrapping(DWRITE_WORD_WRAPPING_NO_WRAP)?;
        let ellipsis = gfx.dwrite.CreateEllipsisTrimmingSign(&format)?;
        format.SetTrimming(&trimming, &ellipsis)?;
    }
    Ok(format)
}

impl Sheet {
    /// The grid for this selection in a content area `size`.
    fn grid(&self, size: Size) -> Grid {
        Grid::new(size, self.items.len())
    }

    fn max_scroll(&self, size: Size) -> f32 {
        self.grid(size).max_scroll(self.items.len(), size)
    }

    /// Scrolls the least that shows the highlighted cell whole.
    fn reveal_selected(&mut self, size: Size) {
        self.move_to(self.grid(size).revealed(self.scroll, self.selected, self.items.len(), size), size);
    }

    /// Scrolls to `target`, held to the grid's ends, and shows the indicator if the grid moved. Returns whether it
    /// moved.
    fn move_to(&mut self, target: f32, size: Size) -> bool {
        let old = self.scroll;
        self.scroll = target.clamp(0.0, self.max_scroll(size));
        if self.scroll == old {
            return false;
        }
        self.scrollbar.poke();
        true
    }

    /// Asks the store for the thumbnails of the rows in view and their margin, in view's order, and makes bitmaps
    /// of those it has; drops the bitmaps far outside the view. Tiles that changed size (the card was resized)
    /// drop every bitmap, which come again at the new size.
    fn load_around(&mut self, dc: &ID2D1DeviceContext, grid: Grid, size: Size) {
        let pixels = grid.pixels(self.scale);
        if pixels != self.pixels {
            self.pixels = pixels;
            self.thumbs.clear();
        }
        let count = self.items.len();
        let (first_row, last_row) = grid.rows_in_view(self.scroll, size, count);
        let view = grid.cells((first_row, last_row), count);
        let wanted = grid.cells((first_row.saturating_sub(MARGIN_ROWS), last_row + MARGIN_ROWS), count);
        self.store.want(&self.items, pixels, view, wanted);
        self.waiting = false;
        for index in wanted.0..=wanted.1.min(count.saturating_sub(1)) {
            if self.thumbs.contains_key(&index) {
                continue;
            }
            match self.store.get(&self.items[index], pixels) {
                Some(thumb) => {
                    let bitmap = if thumb.bgra.is_empty() { None } else { bitmap_from(dc, &thumb).ok() };
                    self.thumbs.insert(index, bitmap);
                }
                None => self.waiting = true,
            }
        }
        let keep = grid.cells((first_row.saturating_sub(KEEP_ROWS), last_row + KEEP_ROWS), count);
        self.thumbs.retain(|&index, _| index >= keep.0 && index <= keep.1);
    }

    fn select(&mut self, index: usize) -> bool {
        if index == self.selected {
            return false;
        }
        self.selected = index;
        self.highlight.set(index);
        self.reveal = true;
        true
    }
}

fn bitmap_from(dc: &ID2D1DeviceContext, thumb: &Pixels) -> Result<ID2D1Bitmap1> {
    let props = D2D1_BITMAP_PROPERTIES1 {
        pixelFormat: D2D1_PIXEL_FORMAT { format: DXGI_FORMAT_B8G8R8A8_UNORM, alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED },
        dpiX: style::DIPS_PER_INCH,
        dpiY: style::DIPS_PER_INCH,
        bitmapOptions: D2D1_BITMAP_OPTIONS_NONE,
        ..Default::default()
    };
    // SAFETY: `bgra` holds `height` rows of `width * 4` bytes (made by `thumbs::thumbnail`, held by the store) and outlives the call,
    // which copies it.
    unsafe {
        dc.CreateBitmap(
            D2D_SIZE_U { width: thumb.width, height: thumb.height },
            Some(thumb.bgra.as_ptr().cast()),
            thumb.width * BGRA,
            &props,
        )
    }
}

impl Content for Sheet {
    fn fit(&self, room: Size, _scale: f32) -> Size {
        fitted(room, self.items.len())
    }

    /// Ready once the first view's thumbnails are in the store (or the shell had none), or after `READY_AFTER`.
    fn ready(&self) -> bool {
        let Some((first, since)) = &self.first_view else { return true };
        since.elapsed() >= READY_AFTER || self.store.has_all(&self.items, first.pixels, first.cells)
    }

    /// Asks for the first view's thumbnails, so `ready` can turn true before the sheet is ever drawn.
    fn prepare(&mut self, room: Size, scale: f32) {
        let first = first_view(room, scale, self.items.len(), self.selected);
        self.store.want(&self.items, first.pixels, first.cells, first.cells);
        let since = self.first_view.map_or_else(Instant::now, |(_, since)| since);
        self.first_view = Some((first, since));
        self.collect_at = (!self.ready()).then(|| Instant::now() + COLLECT_EVERY);
    }

    fn draw(&mut self, _gfx: &Gfx, dc: &ID2D1DeviceContext, size: Size) -> Result<()> {
        let grid = self.grid(size);
        self.scale = gfx::scale(dc);
        if let Some(gliding) = self.glide.step(self.scroll.into()) {
            self.move_to(gliding as f32, size);
        }
        if std::mem::take(&mut self.reveal) {
            self.reveal_selected(size);
        }
        self.scroll = self.scroll.clamp(0.0, self.max_scroll(size));
        self.load_around(dc, grid, size);
        self.collect_at = self.waiting.then(|| Instant::now() + COLLECT_EVERY);
        let white = |alpha: f32| style::rgba(0xFFFFFF, alpha);
        for index in 0..self.items.len() {
            let (x, top) = grid.origin(index);
            let y = top - self.scroll;
            let (cell_w, cell_h, thumb) = (grid.cell_w, grid.cell_h, grid.thumb);
            if y + cell_h < 0.0 || y > size.h {
                continue;
            }
            // On whole pixels, so the fill's edges are crisp and its gap to the focus ring is even.
            let cell = gfx::snapped(dc, gfx::rect(x + 2.0, y, x + cell_w - 2.0, y + cell_h - 2.0));
            let rounded = D2D1_ROUNDED_RECT { rect: cell, radiusX: RADIUS, radiusY: RADIUS };
            // SAFETY: drawing calls on the card's open drawing session.
            unsafe {
                if index == self.selected {
                    dc.FillRoundedRectangle(&rounded, &gfx::brush(dc, style::accent_alpha(SELECTED_FILL))?);
                    if self.grid_focus.get() {
                        gfx::focus_ring(dc, cell, RADIUS, sill::shape::RingPlace::Outside)?;
                    }
                } else if self.hover == Some(index) && self.pressed.is_none() {
                    dc.FillRoundedRectangle(&rounded, &gfx::brush(dc, white(HOVER_FILL))?);
                }
                // A press shows at once, over the selection's accent too, until the release picks the cell.
                if self.pressed == Some(index) {
                    dc.FillRoundedRectangle(&rounded, &gfx::brush(dc, white(PRESSED_FILL))?);
                }
            }
            let (box_left, box_top) = (x + (cell_w - thumb) / 2.0, y + PAD / 2.0);
            match self.thumbs.get(&index) {
                Some(Some(bitmap)) => {
                    // SAFETY: as above; the bitmap belongs to this device.
                    let pixel = unsafe { bitmap.GetPixelSize() };
                    // The shell may hand back a bigger picture than asked for; shrink it into the box, never grow it.
                    let (w, h) = ((pixel.width.max(1) as f32) / self.scale, (pixel.height.max(1) as f32) / self.scale);
                    let fit = (thumb / w).min(thumb / h).min(1.0);
                    let (dw, dh) = (w * fit, h * fit);
                    // Centered across and sitting on the box's bottom, right above its name, as Explorer's icon
                    // views do; centered both ways, a wide photo floated far above its name.
                    let (left, top) = (box_left + (thumb - dw) / 2.0, box_top + thumb - dh);
                    let dest = gfx::rect(left, top, left + dw, top + dh);
                    // SAFETY: as above.
                    unsafe {
                        dc.DrawBitmap(bitmap, Some(&dest), 1.0, D2D1_INTERPOLATION_MODE_HIGH_QUALITY_CUBIC, None, None);
                    }
                }
                _ => {
                    let placeholder = D2D1_ROUNDED_RECT {
                        rect: gfx::rect(box_left, box_top, box_left + thumb, box_top + thumb),
                        radiusX: RADIUS,
                        radiusY: RADIUS,
                    };
                    // SAFETY: as above.
                    unsafe { dc.FillRoundedRectangle(&placeholder, &gfx::brush(dc, white(PLACEHOLDER_FILL))?) };
                }
            }
            if let Some(format) = &self.name_format {
                let name_top = box_top + thumb + NAME_GAP;
                let area = gfx::rect(x + 6.0, name_top, x + cell_w - 6.0, name_top + NAME_H);
                gfx::text(dc, &self.names[index], format, area, style::TEXT)?;
            }
        }
        let total = grid.height(self.items.len());
        self.scrollbar.draw(dc, gfx::rect(0.0, 0.0, size.w, size.h), size.h, total, self.scroll)
    }

    fn wheel(&mut self, notches: f32, size: Size) -> bool {
        let (at, max) = (f64::from(self.scroll), f64::from(self.max_scroll(size)));
        let turned = self.glide.target(at) - f64::from(wheel::distance(notches, WHEEL_LINE, size.h));
        match self.glide.turn(at, turned.clamp(0.0, max)) {
            wheel::Turn::Still => false,
            wheel::Turn::Jump(to) => self.move_to(to as f32, size),
            wheel::Turn::Glide => true,
        }
    }

    fn handle_key(&mut self, key: Key, size: Size) -> Option<bool> {
        if key.ctrl {
            return None;
        }
        if key.vk == VK_RETURN.0 {
            self.picked.set(Some(self.selected));
            return Some(false);
        }
        let grid = self.grid(size);
        let page = ((size.h / grid.cell_h).floor() as usize).max(1);
        let next = step(self.selected, self.items.len(), grid.columns, page, key.vk)?;
        Some(self.select(next))
    }

    fn pointer_down(&mut self, x: f32, y: f32, size: Size) -> bool {
        self.pressed = self.grid(size).at(x, y + self.scroll, self.items.len());
        self.pressed.is_some()
    }

    fn pointer_up(&mut self, x: f32, y: f32, size: Size) -> Click {
        let pressed = self.pressed.take();
        match self.grid(size).at(x, y + self.scroll, self.items.len()) {
            Some(index) if pressed == Some(index) => {
                self.selected = index;
                self.highlight.set(index);
                self.picked.set(Some(index));
                Click::Redraw
            }
            // Released elsewhere: the pressed look goes.
            _ if pressed.is_some() => Click::Redraw,
            _ => Click::None,
        }
    }

    fn cancel_pointer(&mut self) -> bool {
        self.pressed.take().is_some()
    }

    fn double_click(&self, _x: f32, _y: f32, _size: Size) -> bool {
        false
    }

    fn hover(&mut self, at: Option<(f32, f32)>, size: Size) -> bool {
        let hover = at.and_then(|(x, y)| self.grid(size).at(x, y + self.scroll, self.items.len()));
        let changed = hover != self.hover;
        self.hover = hover;
        // The pointer over a grid that scrolls shows where it is, as the other scrolling views do.
        let poked = at.is_some() && self.max_scroll(size) > 0.0 && self.scrollbar.poke();
        changed || poked
    }

    fn due(&self) -> Option<Instant> {
        [self.collect_at, self.scrollbar.due(), self.glide.due()].into_iter().flatten().min()
    }

    fn kind(&self) -> Kind {
        Kind::Other
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_long_selection_scrolls_at_the_smallest_tiles_and_finds_cells() {
        let small = THUMB_MIN + CELL_SIDE;
        let grid = Grid::new(Size { w: 2.0 * PAD + 4.0 * small + 10.0, h: 400.0 }, 100);
        assert_eq!((grid.thumb, grid.columns, grid.top), (THUMB_MIN, 4, PAD));
        assert_eq!(grid.left, PAD + 5.0);
        let cell_h = grid.cell_h;
        assert_eq!(grid.origin(5), (grid.left + small, PAD + cell_h));
        assert_eq!(grid.at(grid.left + small + 1.0, PAD + cell_h + 1.0, 10), Some(5));
        assert_eq!(grid.at(grid.left + 1.0, PAD + 2.0 * cell_h + 1.0, 9), Some(8));
        assert_eq!(grid.at(grid.left + small + 1.0, PAD + 2.0 * cell_h + 1.0, 9), None);
        assert_eq!(grid.rows(9), 3);
        // Too narrow for one cell still gets one column.
        assert_eq!(Grid::new(Size { w: 50.0, h: 50.0 }, 3).columns, 1);
    }

    #[test]
    fn a_few_files_get_big_tiles_in_a_compact_block() {
        let room = Size { w: 1600.0, h: 900.0 };
        let grid = Grid::new(room, 4);
        assert_eq!((grid.thumb, grid.columns), (THUMB_MAX, 2), "4 files are 2 by 2 at the biggest size");
        let extent = grid.extent(4);
        assert!(extent.w < room.w / 2.0 && extent.h < room.h, "the card asks for its grid, not the room");
        // A card sized to the grid lays it out the same way, from its corner.
        let fitted = Grid::new(extent, 4);
        assert_eq!((fitted.thumb, fitted.columns, fitted.left, fitted.top), (THUMB_MAX, 2, PAD, PAD));
        // A card wider than the grid (its minimum width) keeps the block centered.
        let wide = Grid::new(Size { w: extent.w + 200.0, h: extent.h + 40.0 }, 4);
        assert_eq!((wide.columns, wide.left, wide.top), (2, PAD + 100.0, PAD + 20.0));
    }

    #[test]
    fn tiles_shrink_until_everything_fits_then_the_grid_scrolls() {
        let room = Size { w: 1200.0, h: 700.0 };
        let few = Grid::new(room, 6).thumb;
        let more = Grid::new(room, 20).thumb;
        assert!(few >= more && more >= THUMB_MIN);
        let many = Grid::new(room, 500);
        assert_eq!(many.thumb, THUMB_MIN);
        assert!(many.height(500) > room.h);
    }

    #[test]
    fn preferred_columns_make_a_block_a_little_wider_than_tall() {
        let columns: Vec<usize> = [1, 2, 3, 4, 6, 9, 12, 20].into_iter().map(preferred_columns).collect();
        assert_eq!(columns, [1, 2, 3, 2, 3, 3, 4, 5]);
    }

    /// The cells `draw` paints in a content area `size` scrolled to `scroll`: those whose rows show any height.
    fn drawn(grid: &Grid, scroll: f32, size: Size, count: usize) -> Vec<usize> {
        (0..count)
            .filter(|&index| {
                let y = grid.origin(index).1 - scroll;
                !(y + grid.cell_h < 0.0 || y > size.h)
            })
            .collect()
    }

    /// What the first draw shows for `count` files, `selected` highlighted, in `room`: laid out in the card's fitted
    /// size and scrolled as `reveal_selected` does.
    fn first_frame(room: Size, count: usize, selected: usize) -> (Grid, Size, Vec<usize>) {
        let size = fitted(room, count);
        let grid = Grid::new(size, count);
        let scroll = grid.revealed(0.0, selected, count, size);
        (grid, size, drawn(&grid, scroll, size, count))
    }

    #[test]
    fn the_first_view_is_the_cells_the_first_draw_shows() {
        let scale = 1.25;
        for room in [Size { w: 1200.0, h: 700.0 }, Size { w: 700.0, h: 400.0 }, Size { w: 1800.0, h: 1000.0 }] {
            for (count, selected) in [(2, 1), (13, 0), (13, 12), (40, 0), (40, 25), (500, 0), (500, 499), (500, 250)] {
                let first = first_view(room, scale, count, selected);
                let (grid, size, shown) = first_frame(room, count, selected);
                let label = format!("{count} files, {selected} highlighted, room {room:?}");
                assert_eq!((first.cells.0, first.cells.1), (shown[0], *shown.last().unwrap()), "{label}");
                assert_eq!(first.cells.1 - first.cells.0 + 1, shown.len(), "{label}");
                assert_eq!(first.pixels, (grid.thumb * scale).round() as i32, "{label}");
                assert!((first.cells.0..=first.cells.1).contains(&selected), "the highlight is in view: {label}");
                // Few files fit whole: every one is in the first view and nothing scrolls.
                if grid.height(count) <= size.h + FIT_SLACK {
                    assert_eq!(first.cells, (0, count - 1), "{label}");
                }
            }
        }
    }

    #[test]
    fn thirteen_files_load_whole_and_a_long_selection_only_its_first_screen() {
        let room = Size { w: 1200.0, h: 700.0 };
        assert_eq!(first_view(room, 1.0, 13, 0).cells, (0, 12));
        let long = first_view(room, 1.0, 500, 0);
        assert_eq!(long.cells.0, 0);
        assert!(long.cells.1 < 40, "a few rows, not the 500: {long:?}");
        // Highlighting a file far down puts the first view there, and not at the top.
        let far = first_view(room, 1.0, 500, 400);
        assert!(far.cells.0 > 300 && far.cells.0 <= 400 && far.cells.1 >= 400, "{far:?}");
    }

    #[test]
    fn keys_move_the_highlight_within_the_items() {
        let (count, columns) = (10, 4);
        assert_eq!(step(0, count, columns, 2, VK_LEFT.0), Some(0));
        assert_eq!(step(0, count, columns, 2, VK_RIGHT.0), Some(1));
        assert_eq!(step(1, count, columns, 2, VK_DOWN.0), Some(5));
        // Down from the second row's end stays when the row below is short.
        assert_eq!(step(7, count, columns, 2, VK_DOWN.0), Some(7));
        assert_eq!(step(5, count, columns, 2, VK_UP.0), Some(1));
        assert_eq!(step(2, count, columns, 2, VK_UP.0), Some(2));
        assert_eq!(step(0, count, columns, 2, VK_NEXT.0), Some(8));
        assert_eq!(step(9, count, columns, 2, VK_PRIOR.0), Some(1));
        assert_eq!(step(4, count, columns, 2, VK_END.0), Some(9));
        assert_eq!(step(4, count, columns, 2, VK_HOME.0), Some(0));
        assert_eq!(step(4, count, columns, 2, VK_RETURN.0), None);
    }
}
