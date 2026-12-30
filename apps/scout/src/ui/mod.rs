//! Scout's warmed, single-instance Windows popup. The library stays headless.
mod action_worker;
mod actions;
mod browse;
mod content;
mod content_text;
mod exists_check;
mod explorer_scope;
mod geometry;
mod graphics;
mod helper;
mod host;
mod hotkey;
mod icon_loader;
mod icons;
mod input;
mod kept;
mod popup;
mod preview;
mod preview_control;
mod render;
mod results;
mod scroll;
mod shortcuts;
mod slow_hint;
mod spring;
pub mod startup;
mod style;
mod surface;

/// The interactions Scout times (`sill::latency`; `docs/performance.md`, Interaction latency).
mod timed {
    use sill::latency::Kind;
    /// The hotkey to the popup's first visible frame.
    pub(super) const HOTKEY: Kind = Kind::open("scout.hotkey");
    /// A row or More press to the frame that shows it pressed.
    pub(super) const PRESS: Kind = Kind::press("scout.press");
    /// A move onto another row (or off one) to the frame that lights it.
    pub(super) const HOVER: Kind = Kind::hover("scout.hover");
    /// A key (arrows, Enter, Esc) to its frame.
    pub(super) const KEY: Kind = Kind::press("scout.key");
    /// A typed character to the frame that shows it in the box.
    pub(super) const TYPE: Kind = Kind::rapid("scout.type");
    /// A content search's keystroke to the frame with its first results, the debounce marked apart.
    pub(super) const CONTENT: Kind = Kind::search("scout.content");
}

use actions::Action;
use anyhow::{Context, Result, ensure};
use geometry::*;
use host::{Event, bring_forward, procedure, signal};
pub use host::{debug_query, log, log_path, quit};
use scout::index::{IndexFailure, Note, Problem, Switch};
use scout::names;
use scout::search::is_label;
use scout::{Engine, Ranked, history::History, worker::QueryWorker};
use sill::chips::{self, ChipField as Field, ChipPlacement};
use sill::motion::Spring;
use sill::shadow::Room;
use sill::shape::{CONTROL_RADIUS, WINDOW_RADIUS};
use sill::single::Claim;
use std::{
    cell::{Cell, RefCell},
    collections::{HashMap, VecDeque},
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant},
};
use windows::{
    Foundation::Size,
    Graphics::DirectX::{DirectXAlphaMode, DirectXPixelFormat},
    UI::{
        Composition::{
            CompositionDrawingSurface, CompositionGraphicsDevice, Compositor, ContainerVisual,
            Desktop::DesktopWindowTarget,
        },
        ViewManagement::UISettings,
    },
    Win32::{
        Foundation::{
            CloseHandle, ERROR_ALREADY_EXISTS, GetLastError, HANDLE, HWND, LPARAM, LRESULT, POINT,
            RECT, WPARAM,
        },
        Graphics::{
            Direct2D::{
                Common::{
                    D2D_RECT_F, D2D_SIZE_U, D2D1_ALPHA_MODE_PREMULTIPLIED, D2D1_COLOR_F,
                    D2D1_PIXEL_FORMAT,
                },
                D2D1_ANTIALIAS_MODE_PER_PRIMITIVE, D2D1_BITMAP_OPTIONS_NONE,
                D2D1_BITMAP_PROPERTIES1, D2D1_DRAW_TEXT_OPTIONS_CLIP,
                D2D1_INTERPOLATION_MODE_HIGH_QUALITY_CUBIC, D2D1_ROUNDED_RECT, ID2D1Bitmap1,
                ID2D1DeviceContext,
            },
            DirectWrite::*,
            Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM,
            Gdi::{
                GetMonitorInfoW, HMONITOR, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromPoint,
                MonitorFromWindow, ScreenToClient,
            },
        },
        System::{
            DataExchange::COPYDATASTRUCT,
            LibraryLoader::GetModuleHandleW,
            Ole::{OleInitialize, OleUninitialize},
            Threading::{AttachThreadInput, CreateMutexW, GetCurrentThreadId},
            WinRT::{
                Composition::{ICompositionDrawingSurfaceInterop, ICompositorDesktopInterop},
                CreateDispatcherQueueController, DQTAT_COM_NONE, DQTYPE_THREAD_CURRENT,
                DispatcherQueueOptions,
            },
        },
        UI::{
            HiDpi::{
                DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, GetDpiForMonitor, MDT_EFFECTIVE_DPI,
                SetProcessDpiAwarenessContext,
            },
            Input::KeyboardAndMouse::{
                GetCapture, GetKeyState, ReleaseCapture, SetCapture, SetFocus, TME_LEAVE,
                TRACKMOUSEEVENT, TrackMouseEvent, VK_CONTROL, VK_SHIFT, VK_SPACE,
            },
            WindowsAndMessaging::*,
        },
    },
    core::{Interface, PCWSTR, w},
};
use windows_future::AsyncActionCompletedHandler;
use windows_numerics::{Matrix3x2, Vector2};

const CLASS: PCWSTR = w!("ScoutPopup");
const SINGLE_INSTANCE: PCWSTR = w!("Local\\ScoutSingleInstance");
const WM_SHOW: u32 = WM_APP + 1;
const WM_REVEAL: u32 = WM_APP + 2;
const WM_READY: u32 = WM_APP + 3;
const WM_DRAIN: u32 = WM_APP + 4;
// Posted by the preview card once its first frame has committed.
const WM_PREVIEW_REVEAL: u32 = WM_APP + 5;
// Original Scout layout, in DIPs: 680-wide bar, 60-high input, and 8-DIP list gap.
const WIDTH: f32 = 680.0;
const SEARCH: f32 = 60.0;
const TOP: f32 = 68.0;
const ROW: f32 = 54.0;
/// Result rows visible at once.
const ROWS: usize = 8;
/// Ranked results kept per query; the list scrolls through them. Ranking already scores
/// every candidate, so keeping more than ROWS costs nothing measurable.
const RESULTS: usize = 100;
/// Height of the visible result list.
const LIST: f32 = ROW * ROWS as f32;
/// How far ahead icons load: the rows the list will cover in this many seconds at its
/// current speed, at least ICON_AHEAD_MIN rows past the visible ones.
// Cohesion rule 14 specifies 0.3 seconds and at least two rows.
const ICON_LOOKAHEAD_S: f64 = 0.3;
const ICON_AHEAD_MIN: usize = 2;
// Existing prefetch cap bounds shell work to forty result icons.
const ICON_AHEAD_MAX: usize = 40;
/// One-shot timers. SEARCHING_TIMER wakes the popup to show "Searching" (300 ms) and then
/// "Waiting for Everything" (3 s) while a query is out; INDICATOR_TIMER wakes it when the
/// scroll indicator starts to fade. Window timers repeat until killed, so WM_TIMER kills each.
const SEARCHING_TIMER: usize = 2;
const INDICATOR_TIMER: usize = 3;
const IDLE_TIMER: usize = 4;
/// Wakes the popup for the preview card's next animated frame or the end of its close motion.
const PREVIEW_TIMER: usize = 5;
/// Wakes the popup once, `SEARCH_NOTICE_DELAY` after a file action starts, to say "Opening" if it's still running.
const ACTION_TIMER: usize = 6;
/// Wakes the popup when a content search's debounce ends (`content::DEBOUNCE`).
const CONTENT_TIMER: usize = 7;
/// Match Peep's 20-second device grace: quick reopen stays warm, longer idle releases graphics.
const IDLE_GRAPHICS_DELAY: Duration = Duration::from_secs(20);
// Original reserved status slot below the rows.
const STATUS_HEIGHT: f32 = 30.0;
const BOTTOM: f32 = TOP + ROW * ROWS as f32 + STATUS_HEIGHT;
// Scout diagnostic WM_COPYDATA tag (ASCII SCQ), shared with diagnostic scripts.
const DEBUG_QUERY: usize = 0x534351;

/// Result geometry uses the animated offset, so pointer actions match drawing.
struct VisibleRows {
    scroll: f32,
}

impl VisibleRows {
    fn top(&self, index: usize) -> f32 {
        TOP + index as f32 * ROW - self.scroll
    }

    fn row_at(&self, x: f32, y: f32, count: usize) -> Option<usize> {
        if !(ROW_INSET..WIDTH - ROW_INSET).contains(&x) || !(TOP..TOP + LIST).contains(&y) {
            return None;
        }
        let index = ((y - TOP + self.scroll) / ROW).floor();
        (index >= 0.0 && index < count as f32).then_some(index as usize)
    }
}

// Preserve the original text measurement budget, in DIPs. This is a layout
// width rather than a limit on query length; long text scrolls under the clip.
const TEXT_MEASURE_WIDTH: f32 = 32_768.0;
const TEXT_MEASURE_HEIGHT: f32 = 24.0;
fn rect(l: f32, t: f32, r: f32, b: f32) -> D2D_RECT_F {
    D2D_RECT_F {
        left: l,
        top: t,
        right: r,
        bottom: b,
    }
}
fn rounded(r: D2D_RECT_F, radius: f32) -> D2D1_ROUNDED_RECT {
    D2D1_ROUNDED_RECT {
        rect: r,
        radiusX: radius,
        radiusY: radius,
    }
}
fn color(c: sill::palette::Rgba) -> D2D1_COLOR_F {
    D2D1_COLOR_F {
        r: f32::from(c.r) / f32::from(u8::MAX),
        g: f32::from(c.g) / f32::from(u8::MAX),
        b: f32::from(c.b) / f32::from(u8::MAX),
        a: c.a as f32,
    }
}
fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().collect()
}
fn format(factory: &IDWriteFactory, font: PCWSTR, size: f32) -> Result<IDWriteTextFormat> {
    unsafe {
        let f = factory.CreateTextFormat(
            font,
            None,
            DWRITE_FONT_WEIGHT_NORMAL,
            DWRITE_FONT_STYLE_NORMAL,
            DWRITE_FONT_STRETCH_NORMAL,
            size,
            w!("en-us"),
        )?;
        f.SetWordWrapping(DWRITE_WORD_WRAPPING_NO_WRAP)?;
        f.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_CENTER)?;
        Ok(f)
    }
}
struct Text {
    factory: IDWriteFactory,
    body: IDWriteTextFormat,
    small: IDWriteTextFormat,
    /// `small` with an ellipsis where a line is cut: a content row's matching line.
    snippet: IDWriteTextFormat,
    glyph: IDWriteTextFormat,
}
impl Text {
    fn new() -> Result<Self> {
        unsafe {
            let factory = DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED)?;
            let body = format(&factory, style::TEXT_FONT, style::BODY_SIZE)?;
            let sign = factory.CreateEllipsisTrimmingSign(&body)?;
            body.SetTrimming(
                &DWRITE_TRIMMING {
                    granularity: DWRITE_TRIMMING_GRANULARITY_CHARACTER,
                    ..Default::default()
                },
                &sign,
            )?;
            let small = format(&factory, style::TEXT_FONT, style::SMALL_SIZE)?;
            let snippet = format(&factory, style::TEXT_FONT, style::SMALL_SIZE)?;
            let snippet_sign = factory.CreateEllipsisTrimmingSign(&snippet)?;
            snippet.SetTrimming(
                &DWRITE_TRIMMING {
                    granularity: DWRITE_TRIMMING_GRANULARITY_CHARACTER,
                    ..Default::default()
                },
                &snippet_sign,
            )?;
            let glyph = format(&factory, style::ICON_FONT, style::GLYPH_SIZE)?;
            glyph.SetTextAlignment(DWRITE_TEXT_ALIGNMENT_CENTER)?;
            Ok(Self {
                factory,
                body,
                small,
                snippet,
                glyph,
            })
        }
    }
    fn layout(
        &self,
        text: &str,
        f: &IDWriteTextFormat,
        width: f32,
        height: f32,
    ) -> Result<IDWriteTextLayout> {
        Ok(unsafe {
            self.factory
                .CreateTextLayout(&wide(text), f, width, height)?
        })
    }
    fn measure(&self, text: &str, f: &IDWriteTextFormat) -> Result<f32> {
        let layout = self.layout(text, f, TEXT_MEASURE_WIDTH, TEXT_MEASURE_HEIGHT)?;
        let mut m = DWRITE_TEXT_METRICS::default();
        unsafe {
            layout.GetMetrics(&mut m)?;
        }
        Ok(m.widthIncludingTrailingWhitespace)
    }
    fn middle(&self, text: &str, width: f32) -> Result<String> {
        if self.measure(text, &self.small)? <= width {
            return Ok(text.to_owned());
        }
        let chars: Vec<char> = text.chars().collect();
        let candidate = |keep: usize| {
            let left = keep / 2;
            let right = keep - left;
            format!(
                "{}…{}",
                chars[..left].iter().collect::<String>(),
                chars[chars.len() - right..].iter().collect::<String>()
            )
        };
        let mut low = 0;
        let mut high = chars.len();
        while low < high {
            let keep = (low + high).div_ceil(2);
            if self.measure(&candidate(keep), &self.small)? <= width {
                low = keep
            } else {
                high = keep - 1
            }
        }
        Ok(candidate(low))
    }
}

struct Popup {
    host: Box<host::WindowState>,
    wake_endpoint: host::UiWake,
    hwnd: HWND,
    graphics: Option<graphics::Graphics>,
    idle_deadline: Option<Instant>,
    cold_open: bool,
    palette: style::Palette,
    scale: f32,
    worker: QueryWorker,
    history: History,
    field: Field,
    browse: browse::Browse,
    restore_position: Option<browse::Position>,
    generation: u64,
    painted_generation: u64,
    rows: Vec<Ranked>,
    selected: usize,
    hover: Option<usize>,
    more_hover: bool,
    /// More's "More (Ctrl+M)" tooltip, as Stash's More has (`sill::tip::Hover`).
    more_tip: sill::tip::Hover,
    pressed: Option<usize>,
    more_pressed: bool,
    notice: String,
    error: bool,
    /// A problem with the hotkey found at start, shown in the status line the first time a reply leaves it free.
    startup_notice: Option<String>,
    /// Which of `render::PLACEHOLDERS` the empty box shows; the next one on each show.
    hint: usize,
    /// The backend the engine searches through; set from settings.json each time the popup opens.
    index: Arc<Switch>,
    /// The last index caveat or failure logged (`Popup::log_index`).
    index_logged: Option<String>,
    pending: Option<Instant>,
    search_phase: results::SearchPhase,
    /// The search inside files (`content.rs`): its debounce, helper process, and rows.
    content: content::ContentSearch,
    /// settings.json's `defenderExclusionForSearch`, read each open; only the slow-search hint uses it.
    defender_exclusion: bool,
    /// Work area of the monitor the popup opened on, in pixels; the preview card is placed inside it.
    work: RECT,
    /// That monitor's bounds; the preview card's render window covers it.
    monitor: RECT,
    /// Where the open card goes beside the popup (`place::Beside::avoiding`), kept while it stays open.
    preview_choice: Option<preview_card::place::Choice>,
    /// The phrase the card's find box gets once the card is shown (`fill_card_find`): a content row's.
    card_find: Option<String>,
    /// The preview card on the selected row (`Deck::current`: one for the whole preview; its content changes as
    /// the selection steps), the cards kept on top (`kept.rs`, each with its own input id), and those playing their
    /// close motion. Each owns its viewer graphics, which go when the card does. Kept cards outlive the popup's hide
    /// and idle release; the current card and its close motion don't (`drop_previews`).
    deck: preview_card::Deck<PathBuf>,
    /// settings.json's `keepSearchSeconds` as of the last open, so the idle test (`idle_for_recycle`) can tell
    /// whether a hidden search is still kept.
    keep_search_seconds: i64,
    last_closed: Option<Instant>,
    result_paint: Option<(u64, Instant)>,
    icons: icon_loader::Cache<Option<ID2D1Bitmap1>>,
    pending_icons: HashMap<String, Option<icons::Icon>>,
    icon_loader: icon_loader::IconLoader,
    /// Runs Open, Reveal, and the checks of the copy actions off the window thread.
    action_worker: action_worker::ActionWorker,
    /// Checks off the window thread that a file is still there before its card opens (`show_preview`).
    exists_check: exists_check::ExistsCheck,
    visible: bool,
    revealing: bool,
    reveal_token: u64,
    show_start: Instant,
    /// When the show's first frame was drawn, before it waited for the compositor (`open_motion_ms`'s `drawn`).
    drawn_at: Instant,
    /// Held from the hotkey to the hide (`sill::priority`).
    raised: Option<sill::priority::Raised>,
    show_origin: (i32, i32),
    animation: bool,
    slide: Spring,
    /// Sideways offset from `show_origin` in pixels: the popup moves aside while a preview card is open.
    shift: Spring,
    selection: Spring,
    /// List scroll offset in DIPs.
    scroll: Spring,
    /// Scroll speed in rows per second, signed, from recent scroll steps.
    scroll_speed: f64,
    scroll_at: Instant,
    /// Panning indicator state; shown after a scroll or pointer movement over the list.
    indicator: sill::scroll::PanningIndicator,
    mouse: (f32, f32),
    exit: Option<f64>,
    /// Timing of the open's slide, the close's fade, and the "make room" shift, logged as each ends
    /// (`sill::latency::Motion`).
    open_trace: Option<sill::latency::Motion>,
    exit_trace: Option<sill::latency::Motion>,
    shift_trace: Option<sill::latency::Motion>,
    clock: sill::motion::FrameClock,
    dirty: bool,
    /// The open card's find box has the typing (`preview_has_text_field`), so the search box draws no caret.
    caret_lent: bool,
    menu: bool,
    timer: bool,
    /// When the preview card's next turn runs: once per display refresh while its content is moving (a wheel glide,
    /// a zoom, a video; `frames`), as the message loop paces the popup's own frames, else on `PREVIEW_TIMER`.
    pacer: preview_card::Pacer,
}
impl Drop for Popup {
    fn drop(&mut self) {
        // The cards' windows send input to `host`, which drops before them as a field.
        self.drop_previews();
        self.deck.clear();
        self.wake_endpoint.close();
        self.worker.stop();
        unsafe {
            // Teardown must continue if the native window was already destroyed.
            let _ = DestroyWindow(self.hwnd);
        }
    }
}

/// Owns the single-instance handle across startup failures and message-loop exits.
pub struct InstanceMutex(HANDLE);
impl Drop for InstanceMutex {
    fn drop(&mut self) {
        // This guard owns the handle returned by CreateMutexW and closes it once.
        // There is no useful recovery if native teardown itself fails.
        unsafe {
            // Final cleanup cannot return an error, and the handle is never reused.
            let _ = CloseHandle(self.0);
        }
    }
}

struct OleApartment;
impl OleApartment {
    fn initialize() -> Result<Self> {
        unsafe { OleInitialize(None)? };
        Ok(Self)
    }
}
impl Drop for OleApartment {
    fn drop(&mut self) {
        // OleInitialize succeeded on this thread, including an S_FALSE result.
        unsafe { OleUninitialize() };
    }
}

/// Whether a Scout resident is running: its single-instance mutex exists and a window of Scout's popup class
/// belongs to Scout's exe (`sill::single`), without creating the mutex.
pub fn resident_running() -> bool {
    matches!(
        Claim::decide(SINGLE_INSTANCE, CLASS, log),
        Claim::Running(..)
    )
}

/// Claims the single-instance mutex for a resident: the guard to hold while this process (or the supervisor over
/// it) is Scout, or None when another Scout is already running, which `show_now` asks to show itself. A supervised
/// child never calls this: its supervisor holds the guard for its whole life, so a start during a crash or recycle
/// restart finds Scout running instead of starting a second copy.
pub fn claim_single(show_now: bool) -> Result<Option<InstanceMutex>> {
    let single = unsafe { CreateMutexW(None, false, SINGLE_INSTANCE)? };
    let name_taken = unsafe { GetLastError() } == ERROR_ALREADY_EXISTS;
    let guard = InstanceMutex(single);
    // A name already taken is another start racing this one, or a squatter; `decide` tells which, and waits for a
    // starting resident's window.
    if name_taken
        && matches!(
            Claim::decide(SINGLE_INSTANCE, CLASS, log),
            Claim::Running(..)
        )
    {
        if show_now {
            ensure!(
                signal(WM_SHOW)?,
                "Scout is starting, but its window did not become ready"
            );
        }
        return Ok(None);
    }
    Ok(Some(guard))
}

/// What a resident is started as.
#[derive(Clone, Copy, Debug)]
pub enum Start {
    /// `scout.exe` and `scout show`: the popup at once, without the global key.
    Popup,
    /// `scout daemon`: takes the global key and prepares a hidden window, opened at once when `open` (`--show`, the
    /// Start menu shortcut).
    Daemon { open: bool },
}

/// Runs the popup's message loop. The caller holds the single-instance claim (`claim_single`), or is the supervised
/// child whose supervisor does.
/// A subsequent invocation toggles the focused window, or raises a covered one.
pub fn run(start: Start, history: Option<PathBuf>) -> Result<()> {
    // The executable may already have selected awareness before entering the UI.
    // Windows rejects a repeated selection; that does not prevent popup startup.
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }
    let _ole = OleApartment::initialize()?;
    preview_card::start_upkeep(log);
    let _queue = unsafe {
        CreateDispatcherQueueController(DispatcherQueueOptions {
            dwSize: size_of::<DispatcherQueueOptions>() as u32,
            threadType: DQTYPE_THREAD_CURRENT,
            apartmentType: DQTAT_COM_NONE,
        })?
    };
    let mut engine = Engine::local()?;
    if let Some(path) = history {
        engine.history.path = path;
    }
    let settings = crate::config::load();
    if let Some(folders) = &settings.preferred_folders {
        engine.ranker.set_preferred(folders);
    }
    let index = Arc::new(Switch::new(settings.index));
    engine.index = index.clone();
    // sill's own lines go to Scout's log in every mode; measuring (below) only in the daemon.
    sill::log::set_app_log(log);
    let mut popup = Popup::new(engine, index)?;
    // The key is read now and not again, and the popup shows any problem with it the first time it opens.
    if matches!(start, Start::Daemon { .. }) {
        sill::latency::init(log);
        popup.startup_notice = hotkey::start(popup.hwnd, settings.hotkey, settings.hotkey_problem);
        shortcuts::remember(settings.hotkey);
        shortcuts::arm_first_use();
    }
    log("resident ready");
    sill::update::start(sill::update::App {
        name: "Scout",
        enabled: input::updates_on,
        log,
    });
    if matches!(start, Start::Popup | Start::Daemon { open: true }) {
        if let Err(error) = popup.open() {
            popup.recover_graphics_error(&error);
        }
    } else {
        popup.schedule_idle_release();
    }
    let mut message = MSG::default();
    let mut recycle = sill::recycle::Recycle::new();
    loop {
        let animating = popup.timer || popup.pacer.frames();
        let look_again = match recycle.poll(Instant::now(), !animating && popup.idle_for_recycle())
        {
            sill::recycle::Poll::Never => popup.kept_search_ends(),
            sill::recycle::Poll::At(at) => Some(at),
            sill::recycle::Poll::Due => {
                sill::recycle::start(log);
                return Ok(());
            }
        };
        if animating {
            // Animating: handle what's waiting, then draw one frame per display refresh (the wait is at the end).
            let mut quit = false;
            while unsafe { PeekMessageW(&mut message, None, 0, 0, PM_REMOVE).as_bool() } {
                if message.message == WM_QUIT {
                    quit = true;
                    break;
                }
                unsafe {
                    // TranslateMessage reports whether it posted a character;
                    // messages without a translation still need dispatch.
                    let _ = TranslateMessage(&message);
                    DispatchMessageW(&message);
                }
            }
            if quit {
                return Ok(());
            }
            if popup.timer {
                popup.host.push(Event::Tick);
            }
            if popup.pacer.frames() {
                popup.host.push(Event::PreviewTick);
            }
        } else if let Some(at) = look_again {
            // Woken by a message, the restart's time, or a kept search running out; the next turn polls again.
            let wait = at
                .saturating_duration_since(Instant::now())
                .as_millis()
                .min(u128::from(u32::MAX - 1)) as u32;
            unsafe {
                let _ = MsgWaitForMultipleObjectsEx(None, wait, QS_ALLINPUT, MWMO_INPUTAVAILABLE);
                while PeekMessageW(&mut message, None, 0, 0, PM_REMOVE).as_bool() {
                    if message.message == WM_QUIT {
                        return Ok(());
                    }
                    let _ = TranslateMessage(&message);
                    DispatchMessageW(&message);
                }
            }
        } else {
            let got = unsafe { GetMessageW(&mut message, None, 0, 0).0 };
            if got == 0 {
                return Ok(());
            }
            if got == -1 {
                return Err(anyhow::anyhow!("Windows message loop failed"));
            }
            unsafe {
                // No character translation is an ordinary result for many messages.
                let _ = TranslateMessage(&message);
                DispatchMessageW(&message);
            }
        }
        while let Some(event) = popup.host.next() {
            let name = event.name();
            let started = Instant::now();
            let handled = popup.event(event);
            popup.note_work(name, started);
            match handled {
                Ok(true) => {}
                Ok(false) => return Ok(()),
                Err(error) => popup.recover_graphics_error(&error),
            }
        }
        if popup.timer || popup.pacer.frames() {
            let started = Instant::now();
            sill::motion::wait_for_refresh(); // right after the frame
            popup.note_work("RefreshWait", started);
        }
    }
}

#[cfg(test)]
mod queue_tests {
    use super::*;
    use std::sync::mpsc;

    #[test]
    fn hit_testing_follows_animated_rows_in_both_scroll_directions() {
        for target in [0.0, f64::from(ROW * 6.0)] {
            let mut scroll = Spring::new(spring::SNAP_Y, 0.0);
            scroll.value = f64::from(ROW * 2.5);
            scroll.target = target;
            let geometry = VisibleRows {
                scroll: scroll.value as f32,
            };
            // Row 2 is partially visible, regardless of where the spring is heading.
            assert_eq!(geometry.row_at(20.0, TOP, RESULTS), Some(2));
            for index in 3..10 {
                let y = geometry.top(index) + ROW / 2.0;
                assert_eq!(geometry.row_at(20.0, y, RESULTS), Some(index));
            }
        }
    }

    #[test]
    fn hit_testing_respects_list_and_result_bounds() {
        let geometry = VisibleRows { scroll: ROW / 2.0 };
        for (x, y) in [
            (7.0, TOP),
            (WIDTH - 8.0, TOP),
            (20.0, TOP - 1.0),
            (20.0, TOP + LIST),
        ] {
            assert_eq!(geometry.row_at(x, y, RESULTS), None);
        }
        assert_eq!(geometry.row_at(20.0, TOP, 0), None);
        assert_eq!(geometry.row_at(20.0, geometry.top(2), 2), None);
        assert_eq!(geometry.row_at(20.0, geometry.top(1), 2), Some(1));
    }

    #[test]
    fn sent_activation_wakes_an_idle_message_loop() {
        let (ready_tx, ready_rx) = mpsc::channel();
        let (done_tx, done_rx) = mpsc::channel();
        let owner = std::thread::spawn(move || unsafe {
            let module = GetModuleHandleW(None).unwrap();
            let class = w!("ScoutQueueWakeTest");
            assert_ne!(
                RegisterClassW(&WNDCLASSW {
                    lpfnWndProc: Some(procedure),
                    hInstance: module.into(),
                    lpszClassName: class,
                    ..Default::default()
                }),
                0
            );
            let state = Box::new(host::WindowState::new());
            let window = CreateWindowExW(
                WINDOW_EX_STYLE::default(),
                class,
                w!(""),
                WS_POPUP,
                0,
                0,
                1,
                1,
                None,
                None,
                Some(module.into()),
                Some((&*state as *const host::WindowState).cast()),
            )
            .unwrap();
            while state.next().is_some() {}
            ready_tx.send(window.0 as isize).unwrap();
            // GetMessage dispatches the sent activation internally. It must then
            // return a posted wake instead of sleeping with our event unhandled.
            let mut message = MSG::default();
            let received = GetMessageW(&mut message, None, 0, 0).0;
            let woke = received > 0
                && message.message == WM_DRAIN
                && matches!(state.next(), Some(Event::Deactivated));
            // Test cleanup continues if the window was already destroyed.
            let _ = DestroyWindow(window);
            // Test cleanup is best effort after the test window is gone.
            let _ = UnregisterClassW(class, Some(module.into()));
            done_tx.send(woke).unwrap();
        });
        let window = HWND(ready_rx.recv_timeout(crate::UNHURRIED).unwrap() as *mut _);
        unsafe {
            let mut result = 0;
            assert_ne!(
                SendMessageTimeoutW(
                    window,
                    WM_ACTIVATE,
                    WPARAM(WA_INACTIVE as usize),
                    LPARAM(0),
                    SMTO_ABORTIFHUNG,
                    crate::UNHURRIED.as_millis() as u32,
                    Some(&mut result),
                )
                .0,
                0
            );
        }
        let woke = done_rx.recv_timeout(crate::UNHURRIED);
        if woke.is_err() {
            // Let the pre-fix implementation leave GetMessage so the regression
            // fails cleanly instead of leaving a blocked owner thread behind.
            unsafe {
                // The test sender may race window destruction; it owns no payload.
                let _ = PostMessageW(Some(window), WM_NULL, WPARAM(0), LPARAM(0));
            }
        }
        owner.join().unwrap();
        assert_eq!(
            woke.ok(),
            Some(true),
            "a sent event remained queued while idle"
        );
    }
}
