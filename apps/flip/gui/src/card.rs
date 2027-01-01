//! Glimpse's corner-card surface, motion, hover, and tooltip, with batch text in place of its thumbnail.
//! `view.rs` decides what the card shows and where; this file measures text, paints it, and animates it.

use crate::app::{self, Event};
use crate::capture::Rect;
use crate::paint::{
    BUTTON_FONT, ButtonPainter, DETAIL, ROW_DETAIL, ROW_NAME, TITLE, TRACK_HEIGHT_DIP,
    TRACK_RADIUS_DIP, accent_color, draw_text, draw_track, measure, one_line, paint_rim,
    text_format,
};
use crate::spring;
use crate::surface::{graphics_device, painted_brush, solid, sprite};
use crate::theme;
use crate::tip::Tip;
use crate::track_finish::{TrackFinish, TrackRect, bottom_track};
use crate::view::{
    self, Area, Hit, Label, Layout, Metrics, Progress, RowDetail, SWEEP_SEGMENT, Targets, View,
};
use sill::close_chip::{self, CloseChip};
use sill::glass::glass_brush;
use sill::motion::{FrameClock, Spring, Tier};
use sill::palette::{Rgba, read_accent_ladder};
use sill::smoke::SmokeTokens;
use sill::tip::hover_delay;
use std::{
    cell::{Cell, RefCell},
    time::{Duration, Instant},
};
use windows::{
    UI::Composition::{
        CompositionBrush, CompositionGraphicsDevice, Compositor, ContainerVisual,
        Desktop::DesktopWindowTarget, SpriteVisual,
    },
    Win32::{
        Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM},
        Graphics::{
            Direct2D::{Common::D2D_RECT_F, D2D1_ROUNDED_RECT},
            DirectWrite::{DWRITE_FACTORY_TYPE_SHARED, DWriteCreateFactory, IDWriteFactory},
            Dwm::DWMWCP_ROUND,
            Gdi::{GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromPoint},
        },
        System::WinRT::Composition::ICompositorDesktopInterop,
        UI::{
            HiDpi::GetDpiForWindow,
            Input::KeyboardAndMouse::{
                ReleaseCapture, SetCapture, TME_LEAVE, TRACKMOUSEEVENT, TrackMouseEvent,
            },
            WindowsAndMessaging::*,
        },
    },
    core::{Interface, Result, w},
};
use windows_numerics::{Vector2, Vector3};

#[path = "card_chip.rs"]
mod chip_glue;
#[path = "card_wait.rs"]
mod wait;
pub use wait::Wait;
use wait::rest_wait;

const HOVER_LIFT: f64 = 0.6;
// Glimpse's screenshot-card default (config.rs).
pub const LIFETIME: Duration = Duration::from_millis(3500);
/// Text measured to give every row the same height, whatever its words.
const SAMPLE_TEXT: &str = "Ag";
// Peep viewer/style.rs MEDIA_TRACK_H and TRACK; use Windows' accent for the fill.
// Glimpse exit integration caps a frame at 50 ms; idle accounting caps at 250 ms.
const MAX_EXIT_FRAME_MS: f64 = 50.0;
const MAX_IDLE_FRAME_SECONDS: f64 = 0.25;
// winuser.h; windows-rs otherwise gates this constant behind Win32_UI_Controls.
const WM_MOUSELEAVE: u32 = 0x02A3;
// Win32 LPARAM packs mouse coordinates into two signed 16-bit words.
const MOUSE_COORDINATE_BITS: u32 = 16;
// Windows logical coordinates use 96 DIPs per inch.
const LOGICAL_DPI: f64 = 96.0;
// SI milliseconds per second; spring dt is seconds and Glimpse's exit curve uses milliseconds.
const MILLIS_PER_SECOND: f64 = 1_000.0;
/// One button for the header and one per row; slots without a spec in a state stay invisible.
const BUTTON_SLOTS: usize = view::MAX_ROWS + 1;

thread_local! {
    static PRESS: Cell<Option<Hit>> = const { Cell::new(None) };
    static TARGETS: RefCell<Option<Targets>> = const { RefCell::new(None) };
}

fn hit_at(point: (i32, i32)) -> Option<Hit> {
    TARGETS.with_borrow(|targets| targets.as_ref().and_then(|t| t.hit(point)))
}

fn client_point(lparam: LPARAM) -> (i32, i32) {
    (
        i32::from(lparam.0 as i16),
        i32::from((lparam.0 >> MOUSE_COORDINATE_BITS) as i16),
    )
}

unsafe extern "system" fn proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    match msg {
        // The caption style is what earns DWM's corners and shadow; drop its frame from the client area.
        WM_NCCALCSIZE if wparam.0 != 0 => LRESULT(0),
        WM_CLOSE => {
            app::push(Event::Dismiss);
            LRESULT(0)
        }
        WM_NCHITTEST => LRESULT(HTCLIENT as isize),
        WM_MOUSEACTIVATE => LRESULT(MA_NOACTIVATE as isize),
        WM_MOUSEMOVE => {
            let mut tracking = TRACKMOUSEEVENT {
                cbSize: size_of::<TRACKMOUSEEVENT>() as u32,
                dwFlags: TME_LEAVE,
                hwndTrack: hwnd,
                ..Default::default()
            };
            unsafe {
                let _ = TrackMouseEvent(&mut tracking);
            }
            LRESULT(0)
        }
        WM_MOUSELEAVE => LRESULT(0),
        WM_LBUTTONDOWN => {
            PRESS.set(hit_at(client_point(lparam)));
            unsafe { SetCapture(hwnd) };
            LRESULT(0)
        }
        WM_LBUTTONUP => {
            // Take before ReleaseCapture, which synchronously sends WM_CAPTURECHANGED.
            let pressed = PRESS.take();
            unsafe {
                // Capture may already have moved; the local pressed target was cleared above.
                let _ = ReleaseCapture();
            }
            let released = hit_at(client_point(lparam));
            if let Some(hit) = released_target(pressed, released) {
                app::push(Event::CardClick(hit));
            }
            LRESULT(0)
        }
        WM_CAPTURECHANGED | WM_CANCELMODE => {
            PRESS.set(None);
            if msg == WM_CANCELMODE {
                unsafe {
                    // WM_CANCELMODE can arrive after capture was lost; PRESS is already cleared.
                    let _ = ReleaseCapture();
                }
            }
            LRESULT(0)
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

/// How far the card starts from its resting place: it settles in place when animations are off.
fn entry_offset(slide: f64, animate: bool) -> f64 {
    if animate { slide } else { 0.0 }
}

fn work_area_at_cursor() -> Result<RECT> {
    unsafe {
        let mut pt = POINT::default();
        GetCursorPos(&mut pt)?;
        let monitor = MonitorFromPoint(pt, MONITOR_DEFAULTTONEAREST);
        let mut info = MONITORINFO {
            cbSize: size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        GetMonitorInfoW(monitor, &mut info).ok()?;
        Ok(info.rcWork)
    }
}

fn released_target(pressed: Option<Hit>, released: Option<Hit>) -> Option<Hit> {
    pressed.filter(|hit| Some(*hit) == released)
}

fn press_is_actionable(hit: Hit, busy: bool) -> bool {
    !busy || matches!(hit, Hit::Undo | Hit::Cancel | Hit::Row(_))
}

// Clamp where work-area bounds are known. A valid i32 setting can still overflow
// subtraction on a monitor to the left of the primary display.
fn corner_axis(start: i32, end: i32, extent: i32, gap: i32) -> i32 {
    end.saturating_sub(gap).saturating_sub(extent).max(start)
}

/// One of the card's text buttons: the header's, or a row's.
struct ButtonSlot {
    visual: SpriteVisual,
    hover: Spring,
    /// What it shows now, or none when this slot is unused.
    spec: Option<view::ButtonSpec>,
}

pub struct Card {
    hwnd: HWND,
    _target: DesktopWindowTarget,
    root: ContainerVisual,
    glass: SpriteVisual,
    overlay: SpriteVisual,
    rim: SpriteVisual,
    rim_color: Rgba,
    accent: Rgba,
    /// The screen-edge gap from the banner settings, so a resized card stays anchored to the corner.
    gap: i32,
    buttons: Vec<ButtonSlot>,
    /// Painted button brushes by word and pixel width, kept so a state change doesn't repaint them.
    button_brushes: Vec<(Label, i32, CompositionBrush)>,
    /// The indeterminate bar: a segment sweeping inside a clipped track-sized container.
    sweep_clip: ContainerVisual,
    sweep: SpriteVisual,
    sweep_track_w: f64,
    sweeping: bool,
    sweep_clock: f64,
    /// What the track shows, so the next state knows whether a job just ended.
    progress: Progress,
    track_finish: TrackFinish,
    compositor: Compositor,
    device: CompositionGraphicsDevice,
    content: SpriteVisual,
    scale: f64,
    /// Where clicks land and where the tooltip anchors.
    targets: Targets,
    rest_x: i32,
    y: i32,
    w: i32,
    h: i32,
    slide: f64,
    rim_rest: f64,
    rim_hover: f64,
    x: Spring,
    hover: Spring,
    lifetime: Duration,
    remaining: Duration,
    exit: Option<spring::Exit>,
    last: Instant,
    shown: bool,
    ready: std::sync::Arc<std::sync::atomic::AtomicBool>,
    moving: bool,
    /// Whether the pointer was on the card at the last frame; the card has no mouse-leave tracking.
    over: bool,
    /// The longest idle wait `idle_wait` just asked for, so the next frame counts that sleep as real time
    /// instead of capping it like a stall.
    blocked_for: Duration,
    busy: bool,
    /// A failure card stays up until dismissed, since a timeout would hide the failure.
    sticky: bool,
    placed: Option<(i32, i32, i32, i32)>,
    clock: FrameClock,
    animate: bool,
    /// The work area the card sits in, so its tooltip stays on screen.
    work: Rect,
    /// The close chip over the card's top-right corner; none if its window couldn't be made.
    chip: Option<CloseChip>,
    /// Created with the card and dropped with it.
    tip: Option<Tip>,
    /// Which button the pointer rests on, since when, whether its tooltip is up, and which one a press spent.
    tip_rest: sill::tip::Rest<Hit>,
}

impl Drop for Card {
    fn drop(&mut self) {
        PRESS.set(None);
        TARGETS.set(None);
        unsafe {
            // Best-effort teardown: no live UI state depends on a window already being destroyed.
            let _ = DestroyWindow(self.hwnd);
        }
    }
}

impl Card {
    /// Construct and draw hidden; the first compositor commit releases the finished frame.
    pub fn new(owner: HWND, lifetime: Duration) -> Result<Card> {
        // SAFETY: this UI thread owns the HWND and COM objects; PendingPopup
        // destroys the HWND if construction fails before ownership transfers.
        let pending = crate::surface::PendingPopup(crate::surface::create_popup(
            w!("FlipCard"),
            Some(proc),
            DWMWCP_ROUND,
        )?);
        let hwnd = pending.0;
        let work = if owner.0.is_null() {
            work_area_at_cursor()?
        } else {
            let monitor = unsafe {
                windows::Win32::Graphics::Gdi::MonitorFromWindow(owner, MONITOR_DEFAULTTONEAREST)
            };
            let mut info = MONITORINFO {
                cbSize: size_of::<MONITORINFO>() as u32,
                ..Default::default()
            };
            unsafe { GetMonitorInfoW(monitor, &mut info) }.ok()?;
            info.rcWork
        };
        unsafe {
            SetWindowPos(
                hwnd,
                None,
                work.left,
                work.top,
                1,
                1,
                SWP_NOACTIVATE | SWP_NOZORDER,
            )
        }?;
        let scale = f64::from(unsafe { GetDpiForWindow(hwnd) }) / LOGICAL_DPI;
        // The first update sets the real size from its text, before the card is shown.
        let first = view::layout(&View::empty(), &Metrics::default(), scale);
        let (w, h) = (f64::from(first.w), f64::from(first.h));

        // The accent still marks the card's emphasis; the glass itself is neutral.
        let ladder = read_accent_ladder()?;
        let smoke = SmokeTokens::NEUTRAL;
        let gap = theme::edge_gap_px();
        let rest_x = corner_axis(work.left, work.right, w as i32, gap);
        let y = corner_axis(work.top, work.bottom, h as i32, gap);

        let compositor = Compositor::new()?;
        let target: DesktopWindowTarget = unsafe {
            compositor
                .cast::<ICompositorDesktopInterop>()?
                .CreateDesktopWindowTarget(hwnd, false)
        }?;
        let root = compositor.CreateContainerVisual()?;
        root.SetSize(Vector2 {
            X: w as f32,
            Y: h as f32,
        })?;
        target.SetRoot(&root)?;
        root.SetOpacity(0.0)?;
        unsafe {
            SetWindowPos(
                hwnd,
                Some(HWND_TOPMOST),
                rest_x,
                y,
                w as i32,
                h as i32,
                SWP_NOACTIVATE,
            )
        }?;
        let device = graphics_device(&compositor)?;

        let surface = glass_brush(&compositor, &solid(&compositor, smoke.tint)?)?;
        let glass = sprite(&compositor, &root, &surface, w, h)?;

        let content = sprite(
            &compositor,
            &root,
            &solid(
                &compositor,
                Rgba {
                    r: 0,
                    g: 0,
                    b: 0,
                    a: 0.0,
                },
            )?,
            w,
            h,
        )?;

        // The sweep clips to its container, which `update` sizes and places over the track.
        let sweep_clip = compositor.CreateContainerVisual()?;
        sweep_clip.SetClip(&compositor.CreateInsetClip()?)?;
        sweep_clip.SetIsVisible(false)?;
        root.Children()?.InsertAtTop(&sweep_clip)?;
        let sweep = compositor.CreateSpriteVisual()?;
        sweep_clip.Children()?.InsertAtTop(&sweep)?;
        let track_finish = TrackFinish::new(&compositor, &root)?;

        let white = Rgba {
            r: u8::MAX,
            g: u8::MAX,
            b: u8::MAX,
            a: 1.0,
        };
        let overlay = sprite(&compositor, &root, &solid(&compositor, white)?, w, h)?;
        overlay.SetOpacity(0.0)?;

        let rim_color = smoke.rim;
        let rim_rest = rim_color.a;
        let rim_hover = 1.0 - (1.0 - rim_rest) * (1.0 - HOVER_LIFT);
        let rim_brush = paint_rim(&compositor, &device, rim_color, w, h, scale)?;
        let rim = sprite(&compositor, &root, &rim_brush, w, h)?;
        rim.SetOpacity(rim_rest as f32)?;

        // Buttons are drawn above the hover overlay, so pressing the card never dims them.
        let mut buttons = Vec::new();
        for _ in 0..BUTTON_SLOTS {
            let visual = compositor.CreateSpriteVisual()?;
            visual.SetOpacity(0.0)?;
            root.Children()?.InsertAtTop(&visual)?;
            buttons.push(ButtonSlot {
                visual,
                hover: Spring::fraction(spring::HOVER, 0.0),
                spec: None,
            });
        }

        let slide = (spring::ENTRY_SLIDE_DIP * scale).round();
        let animate = sill::motion::animations_enabled();
        let mut x = Spring::new(spring::FRAME, entry_offset(slide, animate));
        x.target = 0.0;
        // Both popups share one D3D/D2D device; a second device only duplicates driver allocations.
        let tip = Tip::new(scale, &compositor, &device)
            .map_err(|e| crate::app::log(&format!("card tooltip: {e}")))
            .ok();
        let chip = CloseChip::new(smoke.tint, smoke.rim.a, spring::HOVER, &compositor, &device)
            .map_err(|e| crate::app::log(&format!("card close chip: {e}")))
            .ok();
        Ok(Card {
            hwnd: pending.release(),
            _target: target,
            compositor,
            device,
            content,
            scale,
            root,
            glass,
            overlay,
            rim,
            rim_color,
            accent: ladder.accent,
            gap,
            buttons,
            button_brushes: Vec::new(),
            sweep_clip,
            sweep,
            sweep_track_w: 0.0,
            sweeping: false,
            sweep_clock: 0.0,
            progress: Progress::None,
            track_finish,
            targets: Targets {
                body: Area {
                    x: 0,
                    y: 0,
                    w: 0,
                    h: 0,
                },
                buttons: Vec::new(),
            },
            rest_x,
            y,
            w: w as i32,
            h: h as i32,
            slide,
            rim_rest,
            rim_hover,
            x,
            hover: Spring::fraction(spring::HOVER, 0.0),
            lifetime,
            remaining: lifetime,
            exit: None,
            last: Instant::now(),
            shown: false,
            ready: Default::default(),
            moving: true,
            over: false,
            blocked_for: Duration::ZERO,
            busy: false,
            sticky: false,
            placed: None,
            clock: FrameClock::default(),
            animate,
            work: Rect {
                x: work.left,
                y: work.top,
                w: work.right - work.left,
                h: work.bottom - work.top,
            },
            chip,
            tip,
            tip_rest: sill::tip::Rest::default(),
        })
    }

    /// Resize the card to `w` by `h` pixels, keeping its bottom-right corner at Glimpse's screen-edge gap.
    fn resize(&mut self, w: i32, h: i32) -> Result<()> {
        if (w, h) == (self.w, self.h) {
            return Ok(());
        }
        let size = Vector2 {
            X: w as f32,
            Y: h as f32,
        };
        for visual in [&self.glass, &self.content, &self.overlay, &self.rim] {
            visual.SetSize(size)?;
        }
        self.root.SetSize(size)?;
        let rim = paint_rim(
            &self.compositor,
            &self.device,
            self.rim_color,
            f64::from(w),
            f64::from(h),
            self.scale,
        )?;
        self.rim.SetBrush(&rim)?;
        self.w = w;
        self.h = h;
        self.rest_x = corner_axis(self.work.x, self.work.x + self.work.w, w, self.gap);
        self.y = corner_axis(self.work.y, self.work.y + self.work.h, h, self.gap);
        if self.shown {
            // Move the window in the same frame as the new content, not at the next tick.
            unsafe {
                SetWindowPos(
                    self.hwnd,
                    None,
                    self.rest_x + self.x.value.round() as i32,
                    self.y,
                    w,
                    h,
                    SWP_NOACTIVATE | SWP_NOZORDER,
                )?;
            }
        }
        Ok(())
    }

    /// The painted brush for `label` at `width` pixels, painted once and reused.
    fn button_brush(&mut self, label: Label, width: i32) -> Result<CompositionBrush> {
        if let Some((_, _, brush)) = self
            .button_brushes
            .iter()
            .find(|(l, w, _)| *l == label && *w == width)
        {
            return Ok(brush.clone());
        }
        let painter = ButtonPainter {
            compositor: &self.compositor,
            device: &self.device,
            scale: self.scale,
        };
        let brush = painter.paint(BUTTON_FONT, label.text(), f64::from(width))?;
        self.button_brushes.push((label, width, brush.clone()));
        Ok(brush)
    }

    /// Place and paint each button the layout asks for, and hide the slots it doesn't use.
    fn apply_buttons(&mut self, layout: &Layout) -> Result<()> {
        for i in 0..self.buttons.len() {
            let spec = layout.buttons.get(i).copied();
            if let Some(spec) = spec {
                if self.buttons[i].spec.map(|s| (s.label, s.area.w))
                    != Some((spec.label, spec.area.w))
                {
                    let brush = self.button_brush(spec.label, spec.area.w)?;
                    self.buttons[i].visual.SetBrush(&brush)?;
                }
                let visual = &self.buttons[i].visual;
                visual.SetSize(Vector2 {
                    X: spec.area.w as f32,
                    Y: spec.area.h as f32,
                })?;
                visual.SetOffset(Vector3 {
                    X: spec.area.x as f32,
                    Y: spec.area.y as f32,
                    Z: 0.0,
                })?;
                visual.SetOpacity(spec.state.opacity(0.0))?;
            } else {
                self.buttons[i].visual.SetOpacity(0.0)?;
            }
            self.buttons[i].spec = spec;
        }
        Ok(())
    }

    /// Show or hide the indeterminate sweep over the card's own bottom track.
    fn apply_sweep(&mut self, on: bool, track: TrackRect) -> Result<()> {
        self.sweeping = on;
        self.sweep_clip.SetIsVisible(on)?;
        if !on {
            return Ok(());
        }
        let scale = self.scale as f32;
        let (track_w, track_h) = (f64::from(track.w), track.h);
        self.sweep_clip.SetOffset(Vector3 {
            X: track.x,
            Y: track.y,
            Z: 0.0,
        })?;
        self.sweep_clip.SetSize(Vector2 {
            X: track_w as f32,
            Y: track_h,
        })?;
        let segment = (track_w * SWEEP_SEGMENT).round();
        if (track_w, segment) != (self.sweep_track_w, self.sweep.Size()?.X.into()) {
            let accent = self.accent;
            let brush = painted_brush(
                &self.compositor,
                &self.device,
                segment,
                f64::from(track_h),
                |dc| unsafe {
                    let fill = dc.CreateSolidColorBrush(&accent_color(accent), None)?;
                    let radius = TRACK_RADIUS_DIP * scale;
                    dc.FillRoundedRectangle(
                        &D2D1_ROUNDED_RECT {
                            rect: D2D_RECT_F {
                                left: 0.0,
                                top: 0.0,
                                right: segment as f32,
                                bottom: track_h,
                            },
                            radiusX: radius,
                            radiusY: radius,
                        },
                        &fill,
                    );
                    Ok(())
                },
            )?;
            self.sweep.SetBrush(&brush)?;
            self.sweep.SetSize(Vector2 {
                X: segment as f32,
                Y: track_h,
            })?;
            self.sweep_track_w = track_w;
        }
        self.place_sweep(0.0)
    }

    fn place_sweep(&self, dt: f64) -> Result<()> {
        let segment = f64::from(self.sweep.Size()?.X);
        let x = if self.animate {
            view::sweep_offset(self.sweep_clock + dt, self.sweep_track_w, segment)
        } else {
            // Reduced motion: the segment rests in the middle instead of sweeping.
            (self.sweep_track_w - segment) / 2.0
        };
        self.sweep.SetOffset(Vector3 {
            X: x as f32,
            Y: 0.0,
            Z: 0.0,
        })
    }

    /// Measure `view`'s text: the header's lines, a row's constant line heights, and each row's widest line.
    fn measure(&self, factory: &IDWriteFactory, view: &View) -> Result<Metrics> {
        let scale = self.scale as f32;
        let fonts = |style| text_format(factory, style, scale);
        let (title_format, line_format) = (fonts(&TITLE)?, fonts(&DETAIL)?);
        let (name_format, detail_format) = (fonts(&ROW_NAME)?, fonts(&ROW_DETAIL)?);
        let (title_w, title_h) = measure(factory, &view.title, &title_format)?;
        // A finished card with only a title centers it. A working one keeps the line's slot, so the card doesn't grow
        // when its result fills it.
        let (line_w, line_h) = match (view.line.is_empty(), view.busy) {
            (true, true) => (0.0, measure(factory, SAMPLE_TEXT, &line_format)?.1),
            (true, false) => (0.0, 0.0),
            (false, _) => measure(factory, &one_line(&view.line), &line_format)?,
        };
        let mut m = Metrics {
            title_w,
            title_h,
            line_w,
            line_h,
            keep_w: if self.shown { self.w as f32 } else { 0.0 },
            ..Metrics::default()
        };
        if view.rows.is_empty() {
            return Ok(m);
        }
        m.name_h = measure(factory, SAMPLE_TEXT, &name_format)?.1;
        m.detail_h = measure(factory, SAMPLE_TEXT, &detail_format)?.1;
        for row in &view.rows {
            let name_w = measure(factory, &row.name, &name_format)?.0;
            let detail_w = match &row.detail {
                RowDetail::Text(text) => measure(factory, &one_line(text), &detail_format)?.0,
                _ => 0.0,
            };
            m.row_w.push(name_w.max(detail_w));
        }
        Ok(m)
    }

    /// Paint the next state. The card is sized to its text and buttons; the window keeps its bottom-right
    /// corner, so a state with more text grows toward the top and left. Once shown it never narrows
    /// (`Metrics::keep_w`).
    pub fn update(&mut self, view: &View) -> Result<()> {
        self.busy = view.busy;
        self.sticky = view.sticky;
        self.remaining = self.lifetime;
        let scale = self.scale as f32;
        let factory: IDWriteFactory = unsafe { DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED)? };
        let metrics = self.measure(&factory, view)?;
        let layout = view::layout(view, &metrics, self.scale);
        self.resize(layout.w, layout.h)?;
        self.apply_buttons(&layout)?;
        let track = bottom_track((layout.w, layout.h), layout.inset, scale);
        self.apply_sweep(view.progress == Progress::Indeterminate, track)?;
        let before = std::mem::replace(&mut self.progress, view.progress.clone());
        // Without animations, or before the card has shown, the track is just gone at the result.
        if self.animate && self.shown {
            let look = (&self.device, self.accent, scale);
            self.track_finish
                .follow((&before, &view.progress), track, look)?;
        }

        let targets = layout.targets();
        if self.targets != targets {
            // Anything pressed or hovered belonged to the old layout.
            PRESS.set(None);
            if let Some(tip) = &self.tip {
                tip.hide();
            }
            self.tip_rest.reset();
        }
        TARGETS.set(Some(targets.clone()));
        self.targets = targets;

        let (w, h) = (layout.w as f32, layout.h as f32);
        let inset = layout.inset;
        let accent = self.accent;
        let line = one_line(&view.line);
        let brush = painted_brush(
            &self.compositor,
            &self.device,
            f64::from(w),
            f64::from(h),
            |dc| {
                let header_right = layout.header_right;
                let mut top = layout.header_top;
                for (style, text, height) in [
                    (&TITLE, view.title.as_str(), metrics.title_h),
                    (&DETAIL, line.as_str(), metrics.line_h),
                ] {
                    let rect = D2D_RECT_F {
                        left: inset,
                        top,
                        right: header_right,
                        bottom: top + height,
                    };
                    top += height;
                    draw_text(dc, &factory, style, scale, text, &rect)?;
                }
                for (row, place) in view.rows.iter().zip(&layout.rows) {
                    let name_rect = D2D_RECT_F {
                        left: inset,
                        top: place.text_top,
                        right: place.text_right,
                        bottom: place.text_top + metrics.name_h,
                    };
                    draw_text(dc, &factory, &ROW_NAME, scale, &row.name, &name_rect)?;
                    let detail_top = place.text_top + metrics.name_h;
                    match &row.detail {
                        RowDetail::Blank => {}
                        RowDetail::Text(text) => {
                            let rect = D2D_RECT_F {
                                left: inset,
                                top: detail_top,
                                right: place.text_right,
                                bottom: detail_top + metrics.detail_h,
                            };
                            draw_text(dc, &factory, &ROW_DETAIL, scale, &one_line(text), &rect)?;
                        }
                        RowDetail::Progress(fraction) => {
                            // The bar sits in the detail line's own height, centered.
                            let top = detail_top
                                + ((metrics.detail_h - TRACK_HEIGHT_DIP * scale) / 2.0).round();
                            draw_track(
                                dc,
                                accent,
                                scale,
                                (inset, place.text_right, top),
                                Some(*fraction),
                            )?;
                        }
                    }
                }
                let bottom_track = (track.x, track.x + track.w, track.y);
                match view.progress {
                    Progress::None | Progress::Complete => {}
                    Progress::Indeterminate => draw_track(dc, accent, scale, bottom_track, None)?,
                    Progress::Measured(fraction) => {
                        draw_track(dc, accent, scale, bottom_track, Some(fraction))?;
                    }
                }
                Ok(())
            },
        )?;
        self.content.SetBrush(&brush)?;
        if !self.shown {
            let ready = self.ready.clone();
            // Bounded, so a completion that never comes can't keep the card hidden (`sill::commit`).
            sill::commit::after(&self.compositor, move |commit| {
                if let Some(line) = commit.note("card") {
                    app::log(&line);
                }
                ready.store(true, std::sync::atomic::Ordering::Release);
            });
        }
        Ok(())
    }

    /// Shows a button's tooltip once the pointer has rested on it for the system hover delay, and hides it
    /// when the pointer moves off or the card moves. `over` is the pointer's hit, or None off the card. A press on
    /// a button takes its tooltip away until the pointer leaves that button (`sill::tip::Rest`).
    fn update_tip(&mut self, over: Option<Hit>) {
        let target = over.filter(|hit| self.tip_words(*hit).is_some() && !self.moving);
        let Some(tip) = &self.tip else {
            return;
        };
        let hit = match self
            .tip_rest
            .update(target, PRESS.get(), Instant::now(), hover_delay())
        {
            sill::tip::Change::Keep => return,
            sill::tip::Change::Hide => {
                tip.hide();
                return;
            }
            sill::tip::Change::Show(hit) => hit,
        };
        let (Some(words), Some(area)) = (self.tip_words(hit), self.targets.area_of(hit)) else {
            return;
        };
        let anchor = Rect {
            x: self.rest_x + area.x,
            y: self.y + area.y,
            w: area.w,
            h: area.h,
        };
        tip.show(words, anchor, self.work, self.chip_spot());
    }

    /// The tooltip of the clickable button at `hit`, from the word it shows; the body has none.
    fn tip_words(&self, hit: Hit) -> Option<&'static str> {
        self.buttons
            .iter()
            .filter_map(|slot| slot.spec)
            .find(|spec| spec.hit == hit && spec.state.takes_clicks())
            .map(|spec| spec.label.tooltip())
    }

    /// The card's window, to own a dialog or the clipboard.
    pub fn hwnd(&self) -> HWND {
        self.hwnd
    }

    /// Starts the exit the user asked for; a second call keeps the exit already running.
    pub fn dismiss(&mut self) {
        self.exit.get_or_insert(spring::Exit::new(Tier::User));
    }

    /// Wait on messages when settled, including during an unchanged measured encode.
    pub fn idle_wait(&mut self) -> Wait {
        if !self.shown
            || self.moving
            || self.sweeping
            || self.track_finish.running()
            || self.exit.is_some()
        {
            return Wait::Frame;
        }
        self.clock.rest();
        let tip_wait = self
            .tip
            .as_ref()
            .and_then(|_| self.tip_rest.wait(Instant::now(), hover_delay()));
        let wait = rest_wait(self.busy, self.over, self.sticky, self.remaining, tip_wait);
        if let Wait::Until(left) = wait {
            self.blocked_for = left;
        }
        wait
    }

    /// Advances the animation one frame. Returns false once the card has left the screen.
    pub fn tick(&mut self) -> Result<bool> {
        if !self.shown && !self.ready.load(std::sync::atomic::Ordering::Acquire) {
            self.last = Instant::now();
            return Ok(true);
        }
        let now = Instant::now();
        let elapsed = (now - self.last).as_secs_f64();
        let dt = self.clock.seconds();
        self.last = now;
        let idle_cap = MAX_IDLE_FRAME_SECONDS.max(self.blocked_for.as_secs_f64());
        self.blocked_for = Duration::ZERO;

        let mut pt = POINT::default();
        let pointer_available = unsafe { GetCursorPos(&mut pt) }.is_ok();
        let (cx, cy) = (pt.x - self.rest_x, pt.y - self.y);
        let in_card = cx >= 0 && cx < self.w && cy >= 0 && cy < self.h;
        // The chip hangs outside the card, so the pointer on it still counts as on the card.
        let on_chip = self.chip.as_ref().is_some_and(|chip| chip.contains(pt));
        let over = pointer_available && self.exit.is_none() && (in_card || on_chip);
        self.over = over;
        self.hover.target = if over { 1.0 } else { 0.0 };
        if !self.animate {
            self.hover.value = self.hover.target;
            self.hover.velocity = 0.0;
        }
        let mut hover_moving = self.hover.step(dt);
        let value = self.hover.value;
        let pressed = PRESS
            .get()
            .is_some_and(|hit| press_is_actionable(hit, self.busy));
        // A press shows at once and wins over the hover, as on Banners' card.
        self.overlay.SetOpacity(if pressed {
            spring::PRESS_OVERLAY as f32
        } else {
            (value * spring::HOVER_OVERLAY) as f32
        })?;
        self.rim
            .SetOpacity((self.rim_rest + (self.rim_hover - self.rim_rest) * value) as f32)?;
        for slot in &mut self.buttons {
            let Some(spec) = slot.spec else { continue };
            slot.hover.target = if over && spec.area.contains(cx, cy) {
                1.0
            } else {
                0.0
            };
            if !self.animate {
                slot.hover.value = slot.hover.target;
                slot.hover.velocity = 0.0;
            }
            hover_moving |= slot.hover.step(dt);
            slot.visual
                .SetOpacity(spec.state.opacity(slot.hover.value))?;
        }
        if self.sweeping {
            self.sweep_clock += dt.min(MAX_IDLE_FRAME_SECONDS);
            self.place_sweep(0.0)?;
        }
        // Capped, so painting the result in the same frame can't swallow the motion.
        self.track_finish
            .step((dt * MILLIS_PER_SECOND).min(MAX_EXIT_FRAME_MS))?;
        let hit = if over { hit_at((cx, cy)) } else { None };

        let (offset, opacity, moving) = if let Some(exit) = self.exit.as_mut() {
            exit.ms += (dt * MILLIS_PER_SECOND).min(MAX_EXIT_FRAME_MS);
            if !self.animate || exit.done() {
                return Ok(false);
            }
            (self.slide * exit.position(), exit.opacity(), true)
        } else {
            let moving = self.x.step(dt);
            if !moving && !over && !self.busy && !self.sticky {
                self.remaining = self
                    .remaining
                    .saturating_sub(Duration::from_secs_f64(elapsed.min(idle_cap)));
                if self.remaining.is_zero() {
                    // Nobody asked it to go: a timeout leaves in the system tier, slow enough to notice.
                    self.exit = Some(spring::Exit::new(Tier::System));
                }
            }
            // Solid from the first frame; only the slide animates (spring.rs, ENTRY_SLIDE_DIP).
            (self.x.value, 1.0, moving)
        };

        self.root.SetOpacity(opacity as f32)?;
        let placement = (self.rest_x + offset.round() as i32, self.y, self.w, self.h);
        if !self.shown || self.placed != Some(placement) {
            unsafe {
                SetWindowPos(
                    self.hwnd,
                    Some(HWND_TOPMOST),
                    placement.0,
                    placement.1,
                    placement.2,
                    placement.3,
                    SWP_NOACTIVATE
                        | if self.shown {
                            SWP_NOZORDER
                        } else {
                            SWP_SHOWWINDOW
                        },
                )?;
            }
            self.placed = Some(placement);
        }
        let chip_moving = self.place_chip(placement, pointer_available.then_some(pt), over, dt);
        self.shown = true;
        self.moving = moving || hover_moving || chip_moving;
        self.update_tip(hit);
        Ok(true)
    }
}

#[cfg(test)]
#[path = "card_tests.rs"]
mod tests;
