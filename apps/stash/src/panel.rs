//! The panel: a borderless glass window at the text cursor with the search box and the history list.
//! It draws everything into one composition surface, and shows only after the compositor has the first frame.

use crate::app::{self, Event, Input};
use crate::filecheck;
use crate::keys;
use crate::rows::{self, *};
use crate::search;
use crate::spring;
use crate::store::{Body, Entry, History};
use crate::style::{self, ICON_FONT, Palette, TEXT_FONT};
use crate::surface::{graphics_device, solid, sprite};
use peep_viewer::Scrollbar;
use sill::chips::{self, ChipField as Field};
use sill::motion::Spring;
use sill::palette::Rgba;
use std::{
    collections::{HashMap, HashSet},
    ops::Range,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};
use windows::{
    Foundation::Size,
    Graphics::DirectX::{DirectXAlphaMode, DirectXPixelFormat},
    UI::Composition::{
        CompositionDrawingSurface, CompositionGraphicsDevice, CompositionStretch, Compositor, ContainerVisual,
        Desktop::DesktopWindowTarget,
    },
    Win32::{
        Foundation::{HMODULE, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM},
        Graphics::{
            Direct2D::{
                Common::{D2D_RECT_F, D2D_SIZE_U, D2D1_ALPHA_MODE_PREMULTIPLIED, D2D1_COLOR_F, D2D1_PIXEL_FORMAT},
                D2D1_ANTIALIAS_MODE_PER_PRIMITIVE, D2D1_BITMAP_BRUSH_PROPERTIES1, D2D1_BITMAP_OPTIONS_NONE,
                D2D1_BITMAP_PROPERTIES1, D2D1_DRAW_TEXT_OPTIONS_CLIP, D2D1_DRAW_TEXT_OPTIONS_ENABLE_COLOR_FONT,
                D2D1_DRAW_TEXT_OPTIONS_NONE, D2D1_EXTEND_MODE_CLAMP, D2D1_INTERPOLATION_MODE_HIGH_QUALITY_CUBIC,
                D2D1_INTERPOLATION_MODE_LINEAR, D2D1_ROUNDED_RECT, ID2D1Bitmap1, ID2D1DeviceContext,
            },
            DirectWrite::*,
            Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM,
            Gdi::{GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromPoint, ScreenToClient},
        },
        System::{
            LibraryLoader::GetModuleHandleW,
            WinRT::Composition::{ICompositionDrawingSurfaceInterop, ICompositorDesktopInterop},
        },
        UI::{
            HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI},
            Input::KeyboardAndMouse::{
                GetKeyState, ReleaseCapture, SetCapture, TME_LEAVE, TRACKMOUSEEVENT, TrackMouseEvent, VK_BACK, VK_CONTROL,
                VK_DELETE, VK_DOWN, VK_END, VK_ESCAPE, VK_HOME, VK_LEFT, VK_NEXT, VK_PRIOR, VK_RETURN, VK_RIGHT, VK_SHIFT,
                VK_TAB, VK_UP,
            },
            WindowsAndMessaging::*,
        },
    },
    core::{Interface, PCWSTR, Result, w},
};
use windows_numerics::{Matrix3x2, Vector2};

mod graphics;
mod input;
pub mod loader;

pub(crate) mod native;
mod paint;
mod phase;
mod text;
pub(crate) mod timed;
mod window;
use graphics::PanelGraphics;
use text::Text;
use window::{BODY_PX, ROOM, SCALE, body_dip, create_window};

/// The panel commit callback posts its reveal token to the host; App rejects stale tokens.
pub const WM_REVEAL: u32 = WM_APP + 10;
/// Match Peep's 20-second spare-device grace: repeated opens stay warm. The isolated laptop
/// D3D11 experiment measured 37–66 ms to create a device, before drawing or a compositor commit.
const IDLE_GRAPHICS_GRACE: Duration = Duration::from_secs(20);
// Segoe Fluent Icons code points from Microsoft's icon font catalog.
const GLYPH_SEARCH: &str = "\u{E721}";
const GLYPH_MORE: &str = "\u{E712}";
const GLYPH_PINNED: &str = "\u{E840}";
const GLYPH_KEY: &str = "\u{E8D7}";
const GLYPH_IMAGE: &str = "\u{EB9F}";
const GLYPH_ALERT: &str = "\u{E783}";
const MORE_W: f32 = 36.0;
// Existing panel construction and typography values; keep its placement and appearance unchanged.
const HIDDEN_COORDINATE: i32 = -32000;
const DIPS_PER_INCH: u32 = 96;
const BODY_BASELINE_FRACTION: f32 = 0.76;
// Existing velocity filter: sample at most once per nominal 60 Hz frame, forget after a second,
// and blend successive steps only inside the 0.3 s prefetch horizon.
const MIN_SCROLL_SAMPLE_S: f64 = 1.0 / 60.0;
const MAX_SCROLL_SAMPLE_S: f64 = 1.0;
const SCROLL_SAMPLE_WEIGHT: f64 = 0.6;
/// DirectWrite lays out the single-line query beyond its clipped viewport.
const QUERY_LAYOUT_WIDTH: f32 = 4000.0;
const MORE_CONTROL_ID: usize = 1;
/// SPI_GETWHEELSCROLLLINES uses three lines in the Windows default mouse configuration.
const WINDOWS_DEFAULT_WHEEL_LINES: u32 = 3;
/// Predictive loading (cohesion rule 14): thumbnails load ahead by the rows the list covers in
/// `LOOKAHEAD_S` at its current speed, at least `AHEAD_MIN` and at most `AHEAD_MAX` rows.
const LOOKAHEAD_S: f64 = 0.3;
const AHEAD_MIN: usize = 2;
const AHEAD_MAX: usize = 40;

/// What the app should do after an input.
#[derive(Debug, PartialEq)]
pub enum Action {
    None,
    /// Enter, a click, or Ctrl+1 to Ctrl+9; Ctrl+Enter sets `plain` (a rich entry without its formatting, a file
    /// entry's paths as text).
    Paste {
        id: u64,
        plain: bool,
    },
    /// Shift+Enter or Shift+click: the Paste as menu, at the selected row or the pointer (screen point).
    PasteAs(u64, i32, i32),
    Hide,
    ClosePreview,
    Expand(u64),
    Delete(u64),
    TogglePin(u64),
    /// The ⋯ button, with the screen point to open the menu at.
    More(i32, i32),
    /// Right-click on a row.
    RowMenu(u64, i32, i32),
    /// Ctrl+V in the search box.
    PasteIntoSearch,
}

/// Plain Delete belongs to the search field at every caret position, including an empty field.
fn delete_key(field: &mut Field, ctrl: bool, selected: Option<u64>) -> Action {
    if ctrl {
        selected.map_or(Action::None, Action::Delete)
    } else {
        field.delete(false);
        Action::None
    }
}

struct Row {
    id: u64,
    y: f32,
    h: f32,
    motion: Spring,
}

/// The row to retry loading after the selection moved from `previous` to `now`: the new one, if it changed.
fn selection_retry(previous: Option<u64>, now: Option<u64>) -> Option<u64> {
    if now == previous { None } else { now }
}

/// Target positions are sorted; moving rows can cross when a pin or insertion reorders history.
fn visible_rows(rows: &[Row], at: f64, height: f64) -> Range<usize> {
    let first = rows.partition_point(|row| f64::from(row.y + row.h) <= at);
    let end = rows.partition_point(|row| f64::from(row.y) < at + height);
    first..end.max(first)
}

fn hit_row(rows: &[Row], at: f32, moving: bool) -> Option<usize> {
    let contains = |row: &Row| at >= row.motion.value as f32 && at < row.motion.value as f32 + row.h;
    if moving {
        return rows.iter().position(contains);
    }
    let index = rows.partition_point(|row| row.motion.value as f32 + row.h <= at);
    rows.get(index).filter(|row| contains(row)).map(|_| index)
}

/// Top-left, in panel DIPs, of the app icon on a row at list position `row_y` when the list is scrolled to
/// `scroll`; None unless the whole icon sits inside the list view.
fn row_icon_origin(row_y: f32, scroll: f32) -> Option<(f32, f32)> {
    let top = LIST_TOP + row_y - scroll + ROW_PAD_Y;
    (top >= LIST_TOP && top + APP_ICON <= LIST_BOTTOM).then_some((PAD + ROW_PAD_X, top))
}

struct ExitingRow {
    entry: Entry,
    y: f32,
    h: f32,
    elapsed_ms: f64,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum PressTarget {
    More,
    Row(u64),
}

fn retained_selection(mut ids: impl Iterator<Item = u64>, keep: Option<u64>, previous: usize, len: usize) -> usize {
    keep.and_then(|id| ids.position(|candidate| candidate == id)).unwrap_or(previous.min(len.saturating_sub(1)))
}

/// Scaling the entire fixed layout preserves all hit targets and avoids clipped controls on small work areas.
fn fitted_scale(scale: f32, width: i32, height: i32) -> f32 {
    scale.min(width.max(1) as f32 / PANEL_W).min(height.max(1) as f32 / PANEL_H)
}

fn wheel_distance(notches: f32, lines: u32) -> f64 {
    let distance = if lines == u32::MAX { list_height() } else { lines as f32 * LINE };
    f64::from(notches) * f64::from(distance)
}

fn byte_at_utf16(text: &str, position: u32) -> usize {
    let mut units = 0;
    for (byte, ch) in text.char_indices() {
        if units >= position {
            return byte;
        }
        units += ch.len_utf16() as u32;
    }
    text.len()
}

/// Reports whether the search's chip or text changed. Searching doesn't resolve paste, save, or settings errors,
/// so the panel's notice stays.
fn edit_field(field: &mut Field, change: impl FnOnce(&mut Field)) -> bool {
    let before = field.clone();
    change(field);
    field.content() != before.content()
}

/// A text row's built layout, kept only for rows near the view (see `cache_window`).
struct TextCache {
    fingerprint: u64,
    layout: IDWriteTextLayout,
}

/// How many lines a text row's preview takes, which fixes the row's height. It is a few bytes per entry, so it
/// outlives the layouts and the graphics: opening cold sizes every row from these without building a layout.
#[derive(Clone, Copy)]
struct LineCount {
    fingerprint: u64,
    lines: u32,
}

/// Icon caches are keyed by program or file path, not by row, so they get a size cap instead of a window.
const ICON_CACHE_MAX: usize = 128;
const CACHE_MARGIN_ROWS: usize = 1;

/// The rows whose layouts and thumbnails stay cached: the view as targeted, as drawn, and the lookahead, plus one
/// row of margin each side. Everything outside is dropped and rebuilt on demand when it scrolls near.
fn cache_window(shown: &Range<usize>, drawn: &Range<usize>, ahead: &Range<usize>, len: usize) -> Range<usize> {
    let lo = shown.start.min(drawn.start).min(ahead.start).saturating_sub(CACHE_MARGIN_ROWS);
    let hi = (shown.end.max(drawn.end).max(ahead.end) + CACHE_MARGIN_ROWS).min(len);
    lo..hi.max(lo)
}

#[derive(Clone, Copy, PartialEq)]
enum Phase {
    Hidden,
    Revealing,
    Shown,
    Leaving(f64),
}

pub fn color(c: Rgba) -> D2D1_COLOR_F {
    D2D1_COLOR_F {
        r: f32::from(c.r) / f32::from(u8::MAX),
        g: f32::from(c.g) / f32::from(u8::MAX),
        b: f32::from(c.b) / f32::from(u8::MAX),
        a: c.a as f32,
    }
}

fn rect(l: f32, t: f32, r: f32, b: f32) -> D2D_RECT_F {
    D2D_RECT_F { left: l, top: t, right: r, bottom: b }
}

fn rounded(r: D2D_RECT_F, radius: f32) -> D2D1_ROUNDED_RECT {
    D2D1_ROUNDED_RECT { rect: r, radiusX: radius, radiusY: radius }
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().collect()
}

/// Windows' "Animation effects" setting. Defaults to on if the query fails.
pub fn animations_enabled() -> bool {
    let mut on = windows::core::BOOL(1);
    let read = unsafe {
        SystemParametersInfoW(SPI_GETCLIENTAREAANIMATION, 0, Some(&raw mut on as *mut _), SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0))
    };
    read.is_err() || on.as_bool()
}

pub fn work_area_at(pt: POINT) -> (RECT, f32) {
    unsafe {
        let monitor = MonitorFromPoint(pt, MONITOR_DEFAULTTONEAREST);
        let mut info = MONITORINFO { cbSize: size_of::<MONITORINFO>() as u32, ..Default::default() };
        if !GetMonitorInfoW(monitor, &mut info).as_bool() {
            // A failed monitor query must not leave a zero-sized work area. The primary screen is the safe fallback.
            info.rcWork = RECT {
                left: 0,
                top: 0,
                right: GetSystemMetrics(SM_CXSCREEN).max(1),
                bottom: GetSystemMetrics(SM_CYSCREEN).max(1),
            };
        }
        let (mut dx, mut dy) = (DIPS_PER_INCH, DIPS_PER_INCH);
        // 96 DPI remains a usable scale when Windows cannot report this monitor's DPI.
        if GetDpiForMonitor(monitor, MDT_EFFECTIVE_DPI, &mut dx, &mut dy).is_err() {
            dx = DIPS_PER_INCH;
        }
        (info.rcWork, dx as f32 / DIPS_PER_INCH as f32)
    }
}

pub struct Panel {
    pub hwnd: HWND,
    host: HWND,
    more_control: native::MoreControl,
    graphics: Option<PanelGraphics>,
    hidden_at: Option<Instant>,
    /// Held from the open to the hide (`sill::priority`).
    raised: Option<sill::priority::Raised>,
    surface_px: (i32, i32),
    palette: Palette,
    text: Text,
    scale: f32,

    pub field: Field,
    rows: Vec<Row>,
    rows_moving: bool,
    exiting: Vec<ExitingRow>,
    selected: usize,
    hover: Option<usize>,
    hover_more: bool,
    /// More's "More (Ctrl+M)" tooltip, shown on Windows' hover message over the button (`sill::tip::Hover`).
    more_tip: sill::tip::Hover,
    pressed: Option<PressTarget>,
    scroll: Spring,
    /// Scroll speed in rows per second (negative is up), estimated from recent scroll steps.
    scroll_speed: f64,
    scrolled_at: Instant,
    bar: Scrollbar,
    /// True while thumbnails near the view still need decoding, one per frame.
    highlight: Spring,
    highlight_h: f32,
    notice: Option<String>,
    /// The notice confirms something rather than reporting a failure, so it skips the alert style.
    notice_info: bool,
    /// File entries with files missing, from the background check (see `filecheck`).
    missing: filecheck::Missing,
    /// The row that was just selected and gets one fresh load attempt the next time it is drawn (a thumbnail that
    /// failed earlier, a file that was missing); cleared by that attempt.
    retry: Option<u64>,

    texts: HashMap<u64, TextCache>,
    line_counts: HashMap<u64, LineCount>,
    /// Thumbnails by hash; None is a load that failed. A hash that isn't here is loading or not yet asked for.
    thumbs: HashMap<u64, Option<ID2D1Bitmap1>>,
    /// Shell thumbnails of copied picture files by `loader::file_key`; None is a load that failed (the row shows the
    /// file's icon). Kept to the same window of rows as `thumbs`.
    file_thumbs: HashMap<String, Option<ID2D1Bitmap1>>,
    /// Shell icons by lowercased path, for both the program column and file rows; None is a failed lookup.
    icons: HashMap<String, Option<ID2D1Bitmap1>>,
    /// Reads thumbnails and asks the shell for icons off this thread (`loader.rs`).
    loader: loader::Loader,
    data_dir: std::path::PathBuf,

    phase: Phase,
    revealing: Arc<AtomicU64>,
    /// The panel's resting place at the caret, in screen pixels, before any move aside for the preview card.
    x: i32,
    y: i32,
    slide: Spring,
    slide_from: f64,
    /// Sideways offset from `x` in pixels: the panel moves aside while a preview card is open beside it.
    shift: Spring,
    /// A preview card (shown or still closing) is on screen beside the panel. The app keeps this current; moves
    /// then keep the panel's place in the z-order, since the card grows out of a row and must stay above the panel
    /// as it slides aside and back (Scout's popup follows the same rule).
    pub card_on_screen: bool,
    animate: bool,
    clock: sill::motion::FrameClock,
    /// The pacing of the open's slide or the close's fade under way, logged as it ends (`sill::latency::Motion`).
    motion: Option<sill::latency::Motion>,
    dirty: bool,
}

impl Panel {
    /// The text after the chip.
    fn query_layout(&self) -> Result<IDWriteTextLayout> {
        self.text.layout(&self.field.text, &self.text.search, QUERY_LAYOUT_WIDTH, SEARCH_H)
    }

    /// The chip's label, laid out like the query text so the two share a baseline.
    fn chip_label(&self) -> Result<Option<IDWriteTextLayout>> {
        let Some(word) = &self.field.chip else { return Ok(None) };
        self.text.layout(word, &self.text.search, QUERY_LAYOUT_WIDTH, SEARCH_H).map(Some)
    }

    /// Where the query text starts, in DIPs from the search box's left edge: after the chip and its gap, or 0.
    fn query_origin(&self) -> Result<f32> {
        match self.chip_label()? {
            Some(label) => Ok(chips::text_origin(chips::label_width(&label)?)),
            None => Ok(0.0),
        }
    }

    fn query_shift(&self, layout: &IDWriteTextLayout, origin: f32) -> Result<f32> {
        let (mut x, mut y) = (0.0, 0.0);
        let mut metrics = DWRITE_HIT_TEST_METRICS::default();
        // SAFETY: layout is live; DirectWrite writes only to these stack outputs.
        unsafe { layout.HitTestTextPosition(self.field.caret_utf16(), false, &mut x, &mut y, &mut metrics)? };
        let area = native::query_rect();
        Ok((origin + x - (area.right - area.left) + QUERY_CARET_ROOM).max(0.0))
    }

    pub fn new(host: HWND, data_dir: std::path::PathBuf) -> Result<Panel> {
        unsafe {
            let hwnd = create_window()?;
            let graphics = PanelGraphics::new(hwnd)?;
            let more_control = native::MoreControl::new(hwnd)?;
            let palette = Palette::from(&sill::palette::read_accent_ladder()?);
            let mut panel = Panel {
                hwnd,
                host,
                more_control,
                graphics: Some(graphics),
                hidden_at: Some(Instant::now()),
                raised: None,
                surface_px: (0, 0),
                palette,
                text: Text::new()?,
                scale: 0.0,
                field: Field::new(search::is_label),
                rows: Vec::new(),
                rows_moving: false,
                exiting: Vec::new(),
                selected: 0,
                hover: None,
                hover_more: false,
                more_tip: sill::tip::Hover::new(w!("StashMoreTip")),
                pressed: None,
                scroll: Spring::new(spring::SNAP_Y, 0.0),
                scroll_speed: 0.0,
                scrolled_at: Instant::now(),
                bar: Scrollbar::default(),
                highlight: Spring::new(spring::SNAP_Y, 0.0),
                highlight_h: 0.0,
                notice: None,
                notice_info: false,
                missing: filecheck::Missing::default(),
                retry: None,
                texts: HashMap::new(),
                line_counts: HashMap::new(),
                thumbs: HashMap::new(),
                file_thumbs: HashMap::new(),
                icons: HashMap::new(),
                loader: loader::Loader::new(loader::wake(host)),
                data_dir,
                phase: Phase::Hidden,
                revealing: Arc::new(AtomicU64::new(0)),
                x: 0,
                y: 0,
                slide: Spring::new(spring::FRAME, 0.0),
                slide_from: 0.0,
                shift: Spring::new(spring::MAKE_ROOM, 0.0),
                card_on_screen: false,
                animate: true,
                clock: sill::motion::FrameClock::default(),
                motion: None,
                dirty: true,
            };
            // Start at the scale of the monitor the pointer is on, the likeliest place for the first open.
            let mut pointer = POINT::default();
            // This is only the warm-up monitor; open() chooses the actual anchor's scale again.
            let _ = GetCursorPos(&mut pointer);
            panel.set_scale(work_area_at(pointer).1.max(1.0))?;
            Ok(panel)
        }
    }

    /// Builds the visual tree for a monitor's scale: the glass, then the drawn content on top.
    fn set_scale(&mut self, scale: f32) -> Result<()> {
        if (scale - self.scale).abs() < f32::EPSILON {
            return Ok(());
        }
        let graphics = self.graphics.as_mut().expect("graphics exist while preparing or showing the panel");
        self.scale = scale;
        SCALE.set(scale);
        let (w, h) = ((PANEL_W * scale).round(), (PANEL_H * scale).round());
        self.surface_px = (w as i32, h as i32);
        graphics.root.Children()?.RemoveAll()?;
        // The panel's body over WinUI's flyout shadow, at the radius DWM's `DWMWCP_ROUND` gave it (`docs/design.md`,
        // Frame). The glass samples the host backdrop only inside the body's rounded clip.
        let body = sill::shadow::Body::new(
            &graphics.compositor,
            &graphics.root,
            sill::shadow::FLYOUT,
            sill::shape::WINDOW_RADIUS * scale,
            scale,
        )?;
        body.resize(Vector2 { X: w, Y: h })?;
        ROOM.set(body.room);
        BODY_PX.set(self.surface_px);
        self.more_control.resize(scale, body.room)?;
        let tint = solid(&graphics.compositor, self.palette.tint)?;
        let back = sill::glass::glass_brush(&graphics.compositor, &tint)?;
        sprite(&graphics.compositor, &body.visual, &back, f64::from(w), f64::from(h))?;
        graphics.surface = graphics.device.CreateDrawingSurface(
            Size { Width: w, Height: h },
            DirectXPixelFormat::B8G8R8A8UIntNormalized,
            DirectXAlphaMode::Premultiplied,
        )?;
        let brush = graphics.compositor.CreateSurfaceBrushWithSurface(&graphics.surface)?;
        brush.SetStretch(CompositionStretch::Fill)?;
        sprite(&graphics.compositor, &body.visual, &brush.cast()?, f64::from(w), f64::from(h))?;
        graphics.body = Some(body);
        self.dirty = true;
        Ok(())
    }

    fn graphics(&self) -> &PanelGraphics {
        self.graphics.as_ref().expect("graphics exist while preparing or showing the panel")
    }

    pub fn idle_due(&self) -> Option<Instant> {
        self.hidden_at.filter(|_| self.graphics.is_some()).map(|at| at + IDLE_GRAPHICS_GRACE)
    }

    /// Called on the window thread after the hide animation has finished.
    pub fn release_idle_graphics(&mut self) -> bool {
        if self.phase != Phase::Hidden || !self.idle_due().is_some_and(|due| due <= Instant::now()) {
            return false;
        }
        self.drop_graphics();
        crate::app::log("released idle panel graphics, thumbnails, icons, and text layouts");
        true
    }

    fn drop_graphics(&mut self) {
        // Bitmap caches retain the D2D device independently of the composition surface.
        self.thumbs = HashMap::new();
        self.file_thumbs = HashMap::new();
        self.icons = HashMap::new();
        self.loader.clear();
        self.texts = HashMap::new();
        // line_counts stays: it is plain numbers, and it is what lets the next cold open skip measuring every row.
        self.rows = Vec::new();
        self.exiting.clear();
        self.missing.clear();
        // PanelGraphics::drop closes the target and composition tree explicitly; the tooltip drew on them.
        self.more_tip.hide();
        self.graphics = None;
        self.hidden_at = None;
        self.scale = 0.0;
    }

    pub fn is_open(&self) -> bool {
        matches!(self.phase, Phase::Revealing | Phase::Shown)
    }

    pub fn is_shown(&self) -> bool {
        self.phase == Phase::Shown
    }

    pub fn is_visible(&self) -> bool {
        self.phase != Phase::Hidden
    }

    pub fn selected_id(&self) -> Option<u64> {
        self.rows.get(self.selected).map(|r| r.id)
    }

    /// Screen rectangle of the source-app icon on row `id`, where the list is heading (the scroll target and the
    /// panel's resting place, so a sliding panel or a scrolling list still gives the final spot). None when the
    /// row is gone or its icon isn't fully inside the list view: the preview then falls back to its unanchored motion.
    pub fn icon_rect(&self, id: u64) -> Option<RECT> {
        let row = self.rows.iter().find(|row| row.id == id)?;
        let (left, top) = row_icon_origin(row.y, self.scroll.target as f32)?;
        let rest = self.rect();
        let (x, y) = (rest.left + (left * self.scale).round() as i32, rest.top + (top * self.scale).round() as i32);
        let size = (APP_ICON * self.scale).round() as i32;
        Some(RECT { left: x, top: y, right: x + size, bottom: y + size })
    }

    /// The panel where it rests before any move aside, in screen pixels: the panel itself, not its window, which is
    /// larger by the shadow's room (`window_at`).
    pub fn home_rect(&self) -> RECT {
        let (w, h) = self.surface_px;
        RECT { left: self.x, top: self.y, right: self.x + w, bottom: self.y + h }
    }

    /// The panel where it is heading: its resting place moved aside by the `shift` spring's target, so a
    /// card opens at its final place while the panel is still moving.
    pub fn rect(&self) -> RECT {
        let home = self.home_rect();
        let shift = self.shift.target.round() as i32;
        RECT { left: home.left + shift, right: home.right + shift, ..home }
    }

    /// Moves the panel `shift` pixels sideways from its resting place (to make room for the preview card, or back
    /// with 0): springs there, or jumps with animations off.
    pub fn move_aside(&mut self, shift: i32) {
        self.shift.target = f64::from(shift);
        if !self.animate {
            self.shift.value = self.shift.target;
            self.shift.velocity = 0.0;
        }
        if self.is_visible()
            && let Err(error) = self.move_window()
        {
            crate::app::log(&format!("preview: couldn't move the panel: {error}"));
        }
    }

    /// Puts the window where its springs have it now. Each move also raises the panel over other topmost windows,
    /// except while a preview card or the shortcut card is on screen, either of which must stay above it.
    fn move_window(&self) -> Result<()> {
        let (x, y, _, _) = self.window_at(self.y + self.slide.value.round() as i32);
        let stay_below = self.card_on_screen || sill::shortcuts::showing();
        let (above, keep_order) = if stay_below { (None, SWP_NOZORDER) } else { (Some(HWND_TOPMOST), SET_WINDOW_POS_FLAGS(0)) };
        // SAFETY: the panel's own window, on its thread.
        unsafe { SetWindowPos(self.hwnd, above, x, y, 0, 0, SWP_NOACTIVATE | SWP_NOSIZE | keep_order) }
    }

    /// The window `(x, y, w, h)` with the panel at its home's left moved by the `shift` spring and at `top`: the panel
    /// grown by its shadow's room (`sill::shadow::Room`).
    fn window_at(&self, top: i32) -> (i32, i32, i32, i32) {
        ROOM.get().window((self.x + self.shift.value.round() as i32, top), self.surface_px)
    }

    pub fn set_notice(&mut self, notice: Option<String>) {
        self.notice = notice;
        self.notice_info = false;
        self.dirty = true;
    }

    /// A confirmation in the notice slot, drawn in secondary text without the alert glyph.
    pub fn set_info(&mut self, text: String) {
        self.notice = Some(text);
        self.notice_info = true;
        self.dirty = true;
    }

    /// Takes a background file check's answer, redrawing when it applies to this open.
    pub fn files_checked(&mut self, checked: &filecheck::Checked) {
        if self.missing.apply(checked) {
            self.dirty = true;
        }
    }

    /// Forgets cached drawing for an entry that changed or went away.
    pub fn forget(&mut self, id: u64) {
        self.texts.remove(&id);
        self.line_counts.remove(&id);
    }

    /// Keep only the removed object for its short exit; it no longer participates in selection or hit testing.
    pub fn removed(&mut self, entry: Entry) {
        if self.is_shown() && self.animate {
            if let Some(row) = self.rows.iter().find(|row| row.id == entry.id) {
                self.exiting.push(ExitingRow { entry, y: row.motion.value as f32, h: row.h, elapsed_ms: 0.0 });
            }
        } else {
            self.forget(entry.id);
        }
    }

    /// The preview's layout, sized to the row's text area; shared by measuring and drawing.
    fn build_text_layout(&self, text: &str) -> Result<IDWriteTextLayout> {
        self.text.layout(&rows::preview(text), &self.text.body, content_width(), LINE * MAX_LINES as f32)
    }

    /// The number of lines `e` shows, measured once and remembered; a layout is built only the first time.
    fn text_lines(&mut self, e: &Entry) -> u32 {
        let Body::Text { text, .. } = &e.body else { return 1 };
        if e.secret {
            return 1;
        }
        if let Some(c) = self.line_counts.get(&e.id)
            && c.fingerprint == e.fingerprint
        {
            return c.lines;
        }
        let measured = (|| -> Result<u32> {
            let layout = self.build_text_layout(text)?;
            let mut metrics = DWRITE_TEXT_METRICS::default();
            // SAFETY: layout is live; DirectWrite writes only to this stack output.
            unsafe { layout.GetMetrics(&mut metrics)? };
            Ok(metrics.lineCount.clamp(1, MAX_LINES))
        })();
        match measured {
            Ok(lines) => {
                self.line_counts.insert(e.id, LineCount { fingerprint: e.fingerprint, lines });
                lines
            }
            Err(_) => 1,
        }
    }

    /// The drawn layout of a text row, built on first draw and dropped again once the row is far from the view.
    fn text_layout(&mut self, e: &Entry) -> Option<IDWriteTextLayout> {
        let text = e.text()?;
        if let Some(c) = self.texts.get(&e.id)
            && c.fingerprint == e.fingerprint
        {
            return Some(c.layout.clone());
        }
        let layout = self.build_text_layout(text).ok()?;
        self.texts.insert(e.id, TextCache { fingerprint: e.fingerprint, layout: layout.clone() });
        Some(layout)
    }

    /// Prepares row geometry and draws one hidden frame to warm the visible fonts, icons, and thumbnails.
    pub fn warm(&mut self, history: &History) {
        self.refresh(history);
        if let Err(e) = self.draw(history) {
            crate::app::log(&format!("warm-up draw failed: {e}"));
        }
    }

    /// Rebuilds the visible rows from the history and the search. The selection stays on the same entry when it can.
    pub fn refresh(&mut self, history: &History) {
        let keep = self.selected_id();
        let query = search::parse(&self.field.query());
        let mut y = 0.0;
        let mut list = Vec::new();
        let live: HashSet<u64> =
            history.entries().iter().map(|e| e.id).chain(self.exiting.iter().map(|row| row.entry.id)).collect();
        self.line_counts.retain(|id, _| live.contains(id));
        let mut motions: HashMap<_, _> = self.rows.iter().map(|row| (row.id, row.motion.clone())).collect();
        for e in history.entries() {
            if !search::matches(&query, e) {
                continue;
            }
            let lines = self.text_lines(e);
            let h = rows::height(e, lines);
            let mut motion = motions.remove(&e.id).unwrap_or_else(|| Spring::new(spring::SNAP_Y, f64::from(y)));
            motion.target = f64::from(y);
            if !self.is_shown() || !self.animate {
                motion.snap(motion.target);
            }
            list.push(Row { id: e.id, y, h, motion });
            y += h + ROW_GAP;
        }
        self.selected = retained_selection(list.iter().map(|row| row.id), keep, self.selected, list.len());
        self.rows_moving = list.iter().any(|row| !row.motion.is_settled());
        self.rows = list;
        self.hover = None;
        self.clamp_scroll();
        self.pressed = None;
        self.follow_selection(self.is_shown());
        self.dirty = true;
    }

    fn content_height(&self) -> f32 {
        self.rows.last().map_or(0.0, |r| r.y + r.h)
    }

    fn max_scroll(&self) -> f64 {
        f64::from((self.content_height() - list_height()).max(0.0))
    }

    fn clamp_scroll(&mut self) {
        let max = self.max_scroll();
        self.scroll.target = self.scroll.target.clamp(0.0, max);
        if !self.is_visible() {
            self.scroll.value = self.scroll.target;
        }
    }

    /// Scrolls so the selected row is in view, and moves the highlight to it.
    fn follow_selection(&mut self, animate: bool) {
        let Some(row) = self.rows.get(self.selected) else { return };
        let (top, bottom) = (f64::from(row.y), f64::from(row.y + row.h));
        let view = f64::from(list_height());
        if top < self.scroll.target {
            self.scroll_to(top);
        } else if bottom > self.scroll.target + view {
            self.scroll_to(bottom - view);
        }
        self.move_highlight(animate);
        if !animate || !self.animate {
            self.scroll.value = self.scroll.target;
            self.scroll.velocity = 0.0;
        }
    }

    /// Scrolls the list to `target`. The speed comes from this step and the last, so a held key or a flick of
    /// the wheel reads as fast and a single step after a pause reads as slow.
    fn scroll_to(&mut self, target: f64) {
        let target = target.clamp(0.0, self.max_scroll());
        let mean_row = f64::from(self.content_height()) / self.rows.len().max(1) as f64;
        let moved = (target - self.scroll.target) / mean_row.max(1.0);
        if moved == 0.0 {
            return;
        }
        let dt = self.scrolled_at.elapsed().as_secs_f64();
        self.scrolled_at = Instant::now();
        let step = moved / dt.clamp(MIN_SCROLL_SAMPLE_S, MAX_SCROLL_SAMPLE_S);
        self.scroll_speed = if dt < LOOKAHEAD_S && step.signum() == self.scroll_speed.signum() {
            SCROLL_SAMPLE_WEIGHT * step + (1.0 - SCROLL_SAMPLE_WEIGHT) * self.scroll_speed
        } else {
            step
        };
        self.scroll.target = target;
        self.bar.poke();
    }

    /// The rows that overlap the view when it is scrolled to `at`.
    fn rows_at(&self, at: f64) -> Range<usize> {
        visible_rows(&self.rows, at, f64::from(list_height()))
    }

    fn paint_rows(&self, at: f32) -> Range<usize> {
        if self.rows_moving {
            return 0..self.rows.len();
        }
        // Settled springs differ from their targets by less than 0.5 DIP, below the 2-DIP row gap,
        // so their actual positions stay sorted. Keep touching edges for the drawing clip.
        let first = self.rows.partition_point(|row| row.motion.value as f32 + row.h < at);
        let end = self.rows.partition_point(|row| row.motion.value as f32 <= at + list_height());
        first..end.max(first)
    }

    /// True while the scroll indicator is fading.
    fn bar_fading(&self) -> bool {
        self.bar.due().is_some_and(|d| d <= Instant::now())
    }

    /// When the scroll indicator next needs a frame, if it is showing.
    pub fn bar_due(&self) -> Option<Instant> {
        self.bar.due().filter(|_| self.is_shown())
    }

    fn select(&mut self, index: usize) {
        if self.rows.is_empty() {
            return;
        }
        let previous = self.selected_id();
        self.selected = index.min(self.rows.len() - 1);
        self.note_selection(previous);
        self.follow_selection(true);
        self.dirty = true;
    }

    /// Queues the retry for a newly selected row. Selecting the row that is already selected doesn't retry.
    fn note_selection(&mut self, previous: Option<u64>) {
        self.retry = selection_retry(previous, self.selected_id()).or(self.retry);
    }

    /// Opens at the caret. The panel draws while hidden and shows once the compositor has the frame.
    pub fn open(&mut self, history: &History, anchor: RECT) -> Result<()> {
        self.raised.get_or_insert_with(sill::priority::Raised::new);
        sill::prefetch::popup_code();
        if self.graphics.is_none() {
            let started = Instant::now();
            self.graphics = Some(PanelGraphics::new(self.hwnd)?);
            // Force the complete visual tree to be rebuilt even on the same monitor.
            self.scale = 0.0;
            crate::app::log(&format!("cold panel graphics: {} ms", started.elapsed().as_millis()));
        }
        self.hidden_at = Some(Instant::now());
        let center = POINT { x: anchor.left, y: anchor.top };
        let (work, scale) = work_area_at(center);
        match sill::palette::read_accent_ladder() {
            Ok(ladder) => {
                let palette = Palette::from(&ladder);
                if palette.tint != self.palette.tint || palette.rim != self.palette.rim || palette.accent != self.palette.accent {
                    self.palette = palette;
                    self.scale = 0.0; // Rebuild the glass as well as repainting the accent chip.
                }
            }
            Err(error) => {
                crate::app::log(&format!("open: couldn't refresh the Windows accent, retaining the last palette: {error}"))
            }
        }
        let scale = fitted_scale(scale, work.right - work.left, work.bottom - work.top);
        self.set_scale(scale)?;
        let (w, h) = self.surface_px;
        let (x, y) = crate::caret::place(anchor, (w, h), work, (CARET_PANEL_GAP * scale).round() as i32);
        // It unfolds away from the caret, like a menu.
        let below = y >= anchor.bottom;
        self.animate = animations_enabled();
        let slide = f64::from((spring::ENTRY_SLIDE_DIP as f32 * scale).round());
        self.slide_from = if below { -slide } else { slide };
        self.slide = Spring::new(spring::FRAME, if self.animate { self.slide_from } else { 0.0 });
        self.slide.target = 0.0;
        self.shift = Spring::new(spring::MAKE_ROOM, 0.0);
        self.x = x;
        self.y = y;
        self.field.clear();
        // Every open starts on the newest entry, so refresh must not carry the last open's selection over.
        self.selected = 0;
        self.rows.clear();
        self.exiting.clear();
        self.pressed = None;
        self.scroll = Spring::new(spring::SNAP_Y, 0.0);
        self.scroll_speed = 0.0;
        // File rows count as present until the worker says otherwise: the first frame never touches the file system.
        let open = self.missing.begin_open();
        let files = history
            .entries()
            .iter()
            .filter_map(|e| match &e.body {
                Body::Files { paths } => Some((e.id, paths.clone())),
                _ => None,
            })
            .collect();
        filecheck::check_later(self.host, open, files, false);
        let refreshing = Instant::now();
        self.refresh(history);
        let refresh_ms = refreshing.elapsed().as_millis();
        self.note_selection(None);
        self.phase = Phase::Revealing;
        crate::hook::set_panel_keys(true);
        self.hidden_at = None;
        // Solid from the first frame; only the slide animates (spring.rs, ENTRY_SLIDE_DIP).
        self.graphics().root.SetOpacity(1.0)?;
        let (x, y, w, h) = self.window_at(y + self.slide.value.round() as i32);
        unsafe {
            SetWindowPos(self.hwnd, Some(HWND_TOPMOST), x, y, w, h, SWP_NOACTIVATE)?;
        }
        let drawing = Instant::now();
        self.draw(history)?;
        crate::app::log(&format!(
            "open: laid out {} rows in {refresh_ms} ms, first draw {} ms",
            self.rows.len(),
            drawing.elapsed().as_millis()
        ));
        self.reveal();
        Ok(())
    }
}

impl Drop for Panel {
    fn drop(&mut self) {
        unsafe {
            // Final cleanup has no caller to recover; the process also releases any remaining HWND.
            let _ = DestroyWindow(self.hwnd);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_row_retries_once_per_selection() {
        assert_eq!(selection_retry(Some(1), Some(2)), Some(2));
        assert_eq!(selection_retry(None, Some(2)), Some(2));
        // The same row selected again, or nothing selected, retries nothing.
        assert_eq!(selection_retry(Some(2), Some(2)), None);
        assert_eq!(selection_retry(Some(2), None), None);
    }

    #[test]
    fn row_icons_are_only_anchors_while_fully_in_the_list_view() {
        assert_eq!(row_icon_origin(0.0, 0.0), Some((PAD + ROW_PAD_X, LIST_TOP + ROW_PAD_Y)));
        // Scrolled so the row's top edge is above the view: its icon is cut off or gone.
        assert_eq!(row_icon_origin(0.0, ROW_PAD_Y + 1.0), None);
        assert_eq!(row_icon_origin(list_height(), 0.0), None);
        assert!(row_icon_origin(list_height() - ROW_PAD_Y - APP_ICON, 0.0).is_some());
    }

    fn row(id: u64, y: f32, h: f32) -> Row {
        Row { id, y, h, motion: Spring::new(spring::SNAP_Y, f64::from(y)) }
    }

    #[test]
    fn visible_ranges_and_hits_keep_gaps_and_half_open_boundaries() {
        let rows = vec![row(1, 0.0, 10.0), row(2, 12.0, 30.0), row(3, 44.0, 5.0)];
        assert_eq!(visible_rows(&[], 0.0, 20.0), 0..0);
        assert_eq!(visible_rows(&rows, -20.0, 20.0), 0..0);
        assert_eq!(visible_rows(&rows, -1.0, 2.0), 0..1);
        assert_eq!(visible_rows(&rows, 10.0, 2.0), 1..1);
        assert_eq!(visible_rows(&rows, 41.0, 4.0), 1..3);
        assert_eq!(visible_rows(&rows, 49.0, 10.0), 3..3);
        for (at, expected) in [
            (-1.0, None),
            (0.0, Some(0)),
            (9.0, Some(0)),
            (10.0, None),
            (11.0, None),
            (12.0, Some(1)),
            (48.0, Some(2)),
            (49.0, None),
        ] {
            assert_eq!(hit_row(&rows, at, false), expected);
        }
    }

    #[test]
    fn cache_window_covers_view_drawn_and_lookahead_with_a_margin_and_stays_in_range() {
        // Resting at the top of a long list: the view, the lookahead below it, and one row of margin.
        assert_eq!(cache_window(&(0..5), &(0..5), &(5..7), 229), 0..8);
        // Scrolled to the middle while the drawn position still lags above: the window spans both.
        assert_eq!(cache_window(&(100..105), &(98..103), &(105..107), 229), 97..108);
        // Scrolling up, the lookahead is above the view.
        assert_eq!(cache_window(&(100..105), &(100..105), &(95..100), 229), 94..106);
        // The ends clamp, and an empty list has an empty window.
        assert_eq!(cache_window(&(225..229), &(225..229), &(229..229), 229), 224..229);
        assert_eq!(cache_window(&(0..0), &(0..0), &(0..0), 0), 0..0);
    }

    #[test]
    fn a_long_list_needs_a_window_far_smaller_than_the_list() {
        // 229 text rows of three lines, as in a real history: the view holds a handful, never the whole list.
        let mut top = 0.0;
        let rows: Vec<Row> = (0..229)
            .map(|id| {
                let row = row(id, top, text_row(3));
                top += text_row(3) + ROW_GAP;
                row
            })
            .collect();
        let view = visible_rows(&rows, 0.0, f64::from(list_height()));
        let window = cache_window(&view, &view, &(view.end..view.end + AHEAD_MIN), rows.len());
        assert!(window.len() <= view.len() + AHEAD_MIN + 2 * CACHE_MARGIN_ROWS);
        assert!(window.len() < rows.len() / 10);
    }

    #[test]
    fn row_reordering_hits_current_positions_until_motion_settles() {
        let mut rows = vec![row(2, 0.0, 10.0), row(1, 12.0, 10.0)];
        rows[0].motion.value = 12.0;
        rows[1].motion.value = 0.0;
        assert_eq!(hit_row(&rows, 1.0, true), Some(1));
        assert_eq!(hit_row(&rows, 13.0, true), Some(0));
        assert_eq!(hit_row(&rows, 11.0, true), None);
    }

    #[test]
    fn large_variable_height_list_visibility_matches_the_linear_reference() {
        let mut top = 0.0;
        let rows: Vec<Row> = (0..600)
            .map(|id| {
                let height = if id % 3 == 0 { 95.0 } else { 54.0 };
                let row = row(id, top, height);
                top += height + ROW_GAP;
                row
            })
            .collect();
        for at in [-500.0, 0.0, 53.0, 1000.0, f64::from(top - 1.0), f64::from(top + 1.0)] {
            let expected: Vec<usize> = rows
                .iter()
                .enumerate()
                .filter(|(_, row)| f64::from(row.y + row.h) > at && f64::from(row.y) < at + f64::from(list_height()))
                .map(|(index, _)| index)
                .collect();
            assert_eq!(visible_rows(&rows, at, f64::from(list_height())).collect::<Vec<_>>(), expected);
        }
    }

    #[test]
    fn deleting_selected_row_keeps_its_neighbour_and_clamps_at_the_end() {
        assert_eq!(retained_selection([10, 30, 40].into_iter(), Some(20), 1, 3), 1);
        assert_eq!(retained_selection([10, 20].into_iter(), Some(30), 2, 2), 1);
        assert_eq!(retained_selection([30, 20, 10].into_iter(), Some(20), 0, 3), 1);
        assert_eq!(retained_selection([].into_iter(), Some(20), 1, 0), 0);
    }

    #[test]
    fn wheel_obeys_zero_lines_page_mode_and_fractional_deltas() {
        assert_eq!(wheel_distance(1.0, 0), 0.0);
        assert_eq!(wheel_distance(1.0, u32::MAX), f64::from(list_height()));
        assert_eq!(wheel_distance(-1.0, 5), -100.0);
        let fractions: f64 = (0..8).map(|_| wheel_distance(0.125, WINDOWS_DEFAULT_WHEEL_LINES)).sum();
        assert_eq!(fractions, wheel_distance(1.0, WINDOWS_DEFAULT_WHEEL_LINES));
    }

    #[test]
    fn panel_fits_short_narrow_and_high_dpi_work_areas() {
        for (scale, width, height) in [(1.0, 300, 900), (1.0, 900, 300), (2.0, 800, 900), (1.0, 1, 1)] {
            let fitted = fitted_scale(scale, width, height);
            assert!((PANEL_W * fitted).round() as i32 <= width);
            assert!((PANEL_H * fitted).round() as i32 <= height);
        }
        assert_eq!(fitted_scale(1.5, 1920, 1080), 1.5);
    }

    #[test]
    fn caret_hit_indices_remain_utf8_boundaries_after_non_bmp_text() {
        let text = "a😀éz";
        for (position, byte) in [(0, 0), (1, 1), (3, 5), (4, 7), (5, 8), (99, 8)] {
            assert_eq!(byte_at_utf16(text, position), byte);
            assert!(text.is_char_boundary(byte));
        }
    }

    #[test]
    fn only_search_text_changes_count_as_edits() {
        let mut field = Field::with_text(search::is_label, "abc");
        assert!(!edit_field(&mut field, Field::home));
        assert!(!edit_field(&mut field, |field| field.backspace(false)));
        assert!(!edit_field(&mut field, Field::select_all));
        assert!(edit_field(&mut field, |field| field.insert("new")));
        assert_eq!(field.text, "new");
        // Typing a filter word and a space changes the content by making a chip.
        let mut field = Field::with_text(search::is_label, "img");
        assert!(edit_field(&mut field, |field| field.insert(" ")));
        assert_eq!(field.chip.as_deref(), Some("img"));
    }

    /// Exercises the real hidden rendering path without a Stash instance, clipboard access,
    /// hotkey registration, settings writes, or a visible window. Run alone with --ignored.
    #[test]
    #[ignore = "creates hidden Windows composition resources for memory/timing measurements"]
    fn hidden_graphics_release_and_recreate() -> Result<()> {
        use windows::Win32::System::{
            Ole::{OleInitialize, OleUninitialize},
            ProcessStatus::{GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS, PROCESS_MEMORY_COUNTERS_EX},
            Threading::GetCurrentProcess,
            WinRT::{CreateDispatcherQueueController, DQTAT_COM_NONE, DQTYPE_THREAD_CURRENT, DispatcherQueueOptions},
        };
        use windows_future::AsyncActionCompletedHandler as Completed;
        fn private_bytes() -> Result<usize> {
            let mut counters = PROCESS_MEMORY_COUNTERS_EX::default();
            unsafe {
                GetProcessMemoryInfo(
                    GetCurrentProcess(),
                    (&raw mut counters).cast::<PROCESS_MEMORY_COUNTERS>(),
                    size_of_val(&counters) as u32,
                )?;
            }
            Ok(counters.PrivateUsage)
        }
        fn commit(graphics: &PanelGraphics) -> Result<()> {
            let ready = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let completed = ready.clone();
            graphics.compositor.RequestCommitAsync()?.SetCompleted(&Completed::new(move |_, _| {
                completed.store(true, Ordering::Release);
                Ok(())
            }))?;
            let started = Instant::now();
            while !ready.load(Ordering::Acquire) {
                assert!(started.elapsed() < crate::UNHURRIED, "hidden compositor commit timed out");
                let mut msg = MSG::default();
                unsafe {
                    while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                        DispatchMessageW(&msg);
                    }
                }
                std::thread::yield_now();
            }
            Ok(())
        }
        unsafe { OleInitialize(None)? };
        struct Ole;
        impl Drop for Ole {
            fn drop(&mut self) {
                unsafe { OleUninitialize() };
            }
        }
        let _ole = Ole;
        let _queue = unsafe {
            CreateDispatcherQueueController(DispatcherQueueOptions {
                dwSize: size_of::<DispatcherQueueOptions>() as u32,
                threadType: DQTYPE_THREAD_CURRENT,
                apartmentType: DQTAT_COM_NONE,
            })?
        };
        println!("before_panel_private={}", private_bytes()?);
        let history = History::new(0, 0);
        let started = Instant::now();
        let mut panel = Panel::new(HWND::default(), std::path::PathBuf::new())?;
        panel.refresh(&history);
        panel.draw(&history)?;
        commit(panel.graphics())?;
        println!("initial_hidden_commit_ms={:.3} private={}", started.elapsed().as_secs_f64() * 1000.0, private_bytes()?);
        // Three cycles exercise repeated reuse of the same HWND and device-bound state.
        const REOPEN_CYCLES: usize = 3;
        for cycle in 0..REOPEN_CYCLES {
            let started = Instant::now();
            panel.draw(&history)?;
            commit(panel.graphics())?;
            println!("cycle={cycle} warm_hidden_commit_ms={:.3}", started.elapsed().as_secs_f64() * 1000.0);
            panel.discard_failed_graphics();
            sill::memory::trim_working_set();
            println!("cycle={cycle} released_private={}", private_bytes()?);
            let started = Instant::now();
            panel.graphics = Some(PanelGraphics::new(panel.hwnd)?);
            panel.set_scale(1.0)?;
            panel.draw(&history)?;
            commit(panel.graphics())?;
            println!(
                "cycle={cycle} recreate_to_hidden_commit_ms={:.3} private={}",
                started.elapsed().as_secs_f64() * 1000.0,
                private_bytes()?
            );
        }
        Ok(())
    }

    /// Times the cold open of a 229-row history (the size of a real one): the graphics are gone, so the
    /// layouts and bitmaps are rebuilt, while the plain-number line counts survive as they do in the app.
    /// Run alone with --ignored --nocapture.
    #[test]
    #[ignore = "creates hidden Windows composition resources for timing"]
    fn cold_open_of_a_long_history_is_timed() -> Result<()> {
        use windows::Win32::System::{
            Ole::{OleInitialize, OleUninitialize},
            WinRT::{CreateDispatcherQueueController, DQTAT_COM_NONE, DQTYPE_THREAD_CURRENT, DispatcherQueueOptions},
        };
        const ENTRIES: u64 = 229;
        const COLD_OPENS: usize = 5;
        unsafe { OleInitialize(None)? };
        struct Ole;
        impl Drop for Ole {
            fn drop(&mut self) {
                unsafe { OleUninitialize() };
            }
        }
        let _ole = Ole;
        let _queue = unsafe {
            CreateDispatcherQueueController(DispatcherQueueOptions {
                dwSize: size_of::<DispatcherQueueOptions>() as u32,
                threadType: DQTYPE_THREAD_CURRENT,
                apartmentType: DQTAT_COM_NONE,
            })?
        };
        let mut history = History::new(ENTRIES as usize + 1, 0);
        for i in 0..ENTRIES {
            // Mixed lengths so some rows wrap to two or three lines.
            let text = format!("entry {i} {}", "lorem ipsum dolor sit amet ".repeat((i % 7) as usize * 3));
            history.add(Body::Text { text, html: None, rtf: None }, String::new(), i, false);
        }
        let mut panel = Panel::new(HWND::default(), std::path::PathBuf::new())?;
        let ms = |since: Instant| since.elapsed().as_secs_f64() * 1000.0;
        let started = Instant::now();
        panel.warm(&history);
        println!("startup_warm_ms={:.3}", ms(started));
        for open in 0..COLD_OPENS {
            panel.discard_failed_graphics();
            panel.graphics = Some(PanelGraphics::new(panel.hwnd)?);
            panel.set_scale(1.0)?;
            let started = Instant::now();
            panel.refresh(&history);
            let refreshed = ms(started);
            panel.draw(&history)?;
            println!("cold_open={open} refresh_ms={refreshed:.3} refresh_and_draw_ms={:.3}", ms(started));
        }
        println!("text_layouts_cached_after_cold_draw={} rows={}", panel.texts.len(), panel.rows.len());
        Ok(())
    }

    /// What building every row's layout at open costs against building only the visible ones. DirectWrite needs
    /// no window, so this runs on a machine with no desktop session. Run alone with --ignored --nocapture.
    #[test]
    #[ignore = "timing measurement"]
    fn text_layout_cost_for_all_rows_versus_the_visible_ones() -> Result<()> {
        const ENTRIES: usize = 229;
        const VISIBLE_ROWS: usize = 8;
        const RUNS: usize = 5;
        let text = Text::new()?;
        let samples: Vec<String> =
            (0..ENTRIES).map(|i| format!("entry {i} {}", "lorem ipsum dolor sit amet ".repeat((i % 7) * 3))).collect();
        let measure = |count: usize| -> Result<f64> {
            let started = Instant::now();
            for sample in &samples[..count] {
                let layout = text.layout(&rows::preview(sample), &text.body, content_width(), LINE * MAX_LINES as f32)?;
                let mut metrics = DWRITE_TEXT_METRICS::default();
                unsafe { layout.GetMetrics(&mut metrics)? };
            }
            Ok(started.elapsed().as_secs_f64() * 1000.0)
        };
        for run in 0..RUNS {
            println!(
                "run={run} all_{ENTRIES}_rows_ms={:.3} visible_{VISIBLE_ROWS}_rows_ms={:.3}",
                measure(ENTRIES)?,
                measure(VISIBLE_ROWS)?
            );
        }
        Ok(())
    }

    #[test]
    fn plain_delete_only_edits_search_at_every_caret_position() {
        for (caret, expected) in [(0, "bc"), (1, "ac"), (2, "ab"), (3, "abc")] {
            let mut field = Field::with_text(search::is_label, "abc");
            field.caret = caret;
            assert_eq!(delete_key(&mut field, false, Some(7)), Action::None);
            assert_eq!(field.text, expected);
        }
        let mut empty = Field::new(search::is_label);
        assert_eq!(delete_key(&mut empty, false, Some(7)), Action::None);
        let mut selected = Field::with_text(search::is_label, "abc");
        selected.select_all();
        assert_eq!(delete_key(&mut selected, false, Some(7)), Action::None);
        assert!(selected.text.is_empty());
    }

    #[test]
    fn ctrl_delete_targets_history_without_editing_search() {
        for caret in 0..=3 {
            let mut field = Field::with_text(search::is_label, "abc");
            field.select_all();
            field.caret = caret;
            assert_eq!(delete_key(&mut field, true, Some(7)), Action::Delete(7));
            assert_eq!(field.text, "abc");
            assert_eq!(delete_key(&mut field, true, None), Action::None);
        }
    }
}
