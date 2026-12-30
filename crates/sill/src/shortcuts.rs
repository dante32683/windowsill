//! The suite's shortcut card: a small glass card at the center of the pointer's monitor that lists an app's
//! actions and the keys it has them on, built from the app's own configured keys (chosen 2026-11-16). It shows
//! once when the app's first use ends, and again from the app's menu ("Keyboard shortcuts"); any key or click
//! closes it.
//!
//! First use, not first start (chosen 2026-11-21): a card at install or sign-in came up while the person was
//! doing something else, before they had met the app. The resident arms the card at start ([`arm_first_use`]);
//! the app calls [`used`] each time a use ends (its popup, viewer, or capture closes, or its tray menu does), and
//! the first such call shows it. At the end, not the start, so the card never covers what the person summoned or
//! lands in a screenshot. Opening the card from the menu counts as having seen it.
//!
//! The card never takes the keyboard: it watches keys and clicks through low-level hooks on its own thread for as
//! long as it shows. A card that took focus and closed on losing it vanished at once whenever another app came up,
//! as at sign-in when several apps start together (2026-11-16, the first install). The key that closes it goes on
//! to the app it was typed into, so someone who starts typing while the first-run card shows loses nothing; only
//! Esc, the card's own close key, stops there. A click passes through too.
//!
//! The card runs on a thread of its own, with its own compositor and software device, so it needs nothing from
//! the app's loop and gives every byte back when it closes. One card shows at a time per process.

use crate::{
    motion::Tier,
    palette::Rgba,
    shape::{CONTROL_RADIUS, WINDOW_RADIUS},
    smoke::SmokeTokens,
    tip::{INK, Window, painted_brush, solid, sprite},
};
use std::{
    fs::OpenOptions,
    io,
    path::Path,
    path::PathBuf,
    sync::{
        Mutex,
        atomic::{AtomicBool, AtomicIsize, Ordering},
    },
};
use windows::{
    Foundation::TypedEventHandler,
    UI::Composition::{
        CompositionBatchCompletedEventArgs, CompositionBatchTypes, Compositor, ContainerVisual,
        Desktop::DesktopWindowTarget,
    },
    Win32::{
        Foundation::{HMODULE, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM},
        Graphics::{
            Direct2D::{
                Common::{D2D_RECT_F, D2D1_COLOR_F},
                D2D1_DRAW_TEXT_OPTIONS_NONE, D2D1_ROUNDED_RECT, ID2D1DeviceContext,
            },
            DirectWrite::{
                DWRITE_FACTORY_TYPE_SHARED, DWRITE_FONT_STRETCH_NORMAL, DWRITE_FONT_STYLE_NORMAL,
                DWRITE_FONT_WEIGHT, DWRITE_FONT_WEIGHT_NORMAL, DWRITE_FONT_WEIGHT_SEMI_BOLD,
                DWRITE_MEASURING_MODE_NATURAL, DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
                DWRITE_TEXT_ALIGNMENT_CENTER, DWRITE_TEXT_ALIGNMENT_LEADING, DWRITE_TEXT_METRICS,
                DWriteCreateFactory, IDWriteFactory, IDWriteTextFormat,
            },
            Dwm::{
                DWMWA_BORDER_COLOR, DWMWA_COLOR_NONE, DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_ROUND,
                DwmSetWindowAttribute,
            },
            Gdi::{GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromPoint},
        },
        System::{
            Com::{COINIT_APARTMENTTHREADED, CoInitializeEx, CoUninitialize},
            LibraryLoader::GetModuleHandleW,
            WinRT::{
                Composition::ICompositorDesktopInterop, CreateDispatcherQueueController,
                DQTAT_COM_NONE, DQTYPE_THREAD_CURRENT, DispatcherQueueOptions,
            },
        },
        UI::{
            HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI},
            Input::KeyboardAndMouse::VK_ESCAPE,
            WindowsAndMessaging::*,
        },
    },
    core::{HSTRING, Interface, Result, w},
};
use windows_numerics::Vector2;

/// The menu item that opens the card, in every app's menu.
pub const MENU_ITEM: &str = "Keyboard shortcuts";
/// The last line of the card.
/// It names Esc, the one key that only closes the card: any other key closes it too but also reaches the app in
/// front, so "any key" would invite an Enter or Space that acts there.
const FOOTER: &str = "Press Esc to close";

// The card's measures, in DIPs. The text sizes match the preview card's title (15) and body (13) and its small
// notice text (12); the key chip is a control, so it takes the control radius.
const PAD: f32 = 20.0;
const TITLE_SIZE: f32 = 15.0;
const TITLE_H: f32 = 24.0;
const BODY_SIZE: f32 = 13.0;
const FOOTER_SIZE: f32 = 12.0;
const FOOTER_H: f32 = 18.0;
/// Space under the title and above the footer.
const SECTION_GAP: f32 = 12.0;
const ROW_H: f32 = 30.0;
const CHIP_H: f32 = 22.0;
/// Room left and right of a key inside its chip.
const CHIP_PAD: f32 = 8.0;
/// Least space between an action and its key.
const COLUMN_GAP: f32 = 32.0;
/// The card is never narrower than this, so a short list doesn't make a sliver.
const MIN_W: f32 = 280.0;
/// Layout width limit while measuring, in pixels, far wider than any line, so nothing wraps.
const MEASURE_W: f32 = 2000.0;
/// The chip's fill and the footer's ink over the glass: WinUI's secondary control fill and secondary text
/// (`sill::button`), as the suite's other controls and dim text take them.
const CHIP_FILL: f32 = crate::button::CONTROL_FILL_SECONDARY.a as f32;
const FOOTER_INK: f32 = crate::button::TEXT_FILL_SECONDARY_OPACITY as f32;
/// Posted to the card's window by the reveal once it shows: start the fade in.
const WM_SHOWN: u32 = WM_APP + 1;
/// Posted to the card's window when its fade out has ended: destroy it.
const WM_GONE: u32 = WM_APP + 2;
/// Where Windows parks minimized windows: off every monitor, so the card never shows before it is drawn.
const OFFSCREEN: i32 = -32000;
/// The DPI Windows calls 100% scale.
const BASE_DPI: f32 = 96.0;

/// One line of the card: what happens, and the key that does it ("Screenshot", "Print Screen").
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Shortcut {
    pub action: String,
    pub keys: String,
}

impl Shortcut {
    pub fn new(action: impl Into<String>, keys: impl Into<String>) -> Self {
        Shortcut {
            action: action.into(),
            keys: keys.into(),
        }
    }
}

/// Whether a card is showing in this process.
static OPEN: AtomicBool = AtomicBool::new(false);

/// The card [`used`] shows once, between [`arm_first_use`] and the first use (or the first [`show`]).
struct FirstUse {
    /// A file in the app's data folder; once it exists, the card has been seen.
    marker: PathBuf,
    app: &'static str,
    rows: Box<dyn Fn() -> Vec<Shortcut> + Send>,
    log: fn(&str),
}

static FIRST_USE: Mutex<Option<FirstUse>> = Mutex::new(None);
/// Whether [`FIRST_USE`] holds a card still to show, so a settled [`used`] costs one atomic load.
static ARMED: AtomicBool = AtomicBool::new(false);

/// Arms the first-use card for `app`: the next [`used`] shows it, built from `rows` at that moment, unless
/// `marker` already exists. Call once, in the resident, at start; a second call replaces the first.
pub fn arm_first_use(
    marker: PathBuf,
    app: &'static str,
    rows: impl Fn() -> Vec<Shortcut> + Send + 'static,
    log: fn(&str),
) {
    if marker.exists() {
        return;
    }
    let armed = FirstUse {
        marker,
        app,
        rows: Box::new(rows),
        log,
    };
    *FIRST_USE
        .lock()
        .unwrap_or_else(|poison| poison.into_inner()) = Some(armed);
    ARMED.store(true, Ordering::Release);
}

/// Says a use of the app just ended. The first call after [`arm_first_use`] shows the card, unless one is
/// already up; every later call does nothing. Cheap enough for any hide path. The card comes on its own, so it
/// fades in and out on the system tier, slow enough to notice.
pub fn used() {
    if let Some(first) = settle() {
        let rows = (first.rows)();
        open(first.app, rows, first.log, Tier::System);
    }
}

/// Takes the armed card, if any, and writes its marker. The card to show, when the marker was new.
fn settle() -> Option<FirstUse> {
    if !ARMED.swap(false, Ordering::AcqRel) {
        return None;
    }
    let first = FIRST_USE
        .lock()
        .unwrap_or_else(|poison| poison.into_inner())
        .take()?;
    match claim_first_run(&first.marker) {
        Ok(true) => Some(first),
        Ok(false) => None,
        Err(error) => {
            // A marker that can't be written would show the card on every start; better never than always.
            (first.log)(&format!(
                "shortcut card: couldn't write {}: {error}",
                first.marker.display()
            ));
            None
        }
    }
}

/// Whether this process's card is up. A window that raises itself over other topmost windows as it moves (Scout's
/// popup, Stash's panel) skips that while it is, or it would cover the card it opened.
pub fn showing() -> bool {
    OPEN.load(Ordering::Acquire)
}

/// Shows the card for `app` ("Glimpse") listing `rows`, on a thread of its own; returns at once, and settles the
/// first-use card (the person has now seen it). Does nothing while a card is already showing or when `rows` is
/// empty. A failure goes to `log`. The user asked for it (the menu's "Keyboard shortcuts"), so it fades in and out
/// on the user tier.
pub fn show(app: &'static str, rows: Vec<Shortcut>, log: fn(&str)) {
    settle();
    open(app, rows, log, Tier::User);
}

fn open(app: &'static str, rows: Vec<Shortcut>, log: fn(&str), tier: Tier) {
    if rows.is_empty() || OPEN.swap(true, Ordering::AcqRel) {
        return;
    }
    let spawned = std::thread::Builder::new()
        .name("shortcut card".into())
        .spawn(move || {
            if let Err(error) = run(app, &rows, tier) {
                log(&format!("shortcut card: {error}"));
            }
            OPEN.store(false, Ordering::Release);
        });
    if let Err(error) = spawned {
        OPEN.store(false, Ordering::Release);
        log(&format!("shortcut card: {error}"));
    }
}

/// Creates `marker`, and says whether it was new: for something to show once per account.
pub fn claim_first_run(marker: &Path) -> io::Result<bool> {
    if let Some(folder) = marker.parent() {
        std::fs::create_dir_all(folder)?;
    }
    match OpenOptions::new().write(true).create_new(true).open(marker) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => Ok(false),
        Err(error) => Err(error),
    }
}

/// The card's size and where each part goes, in DIPs, from the measured widths of the title, the actions, and
/// the keys (each key's chip adds its padding).
#[derive(Clone, Debug, PartialEq)]
struct Layout {
    w: f32,
    h: f32,
    /// The top of the first row.
    rows_top: f32,
}

fn layout(title_w: f32, action_w: f32, key_w: f32, rows: usize, footer_w: f32) -> Layout {
    let content = (action_w + COLUMN_GAP + key_w + 2.0 * CHIP_PAD)
        .max(title_w)
        .max(footer_w);
    let w = (content + 2.0 * PAD).max(MIN_W).ceil();
    let rows_top = PAD + TITLE_H + SECTION_GAP;
    let h = (rows_top + rows as f32 * ROW_H + SECTION_GAP + FOOTER_H + PAD).ceil();
    Layout { w, h, rows_top }
}

/// The card's thread: sets up COM, a dispatcher queue for the compositor, draws, and runs the window until it
/// closes. The loop takes the card's own posted messages: the reveal's `WM_SHOWN`, the hooks' `WM_CLOSE` (which
/// fades the card out first), and the fade's `WM_GONE`.
fn run(app: &str, rows: &[Shortcut], tier: Tier) -> Result<()> {
    // SAFETY: COM is set up and torn down on this thread only, which owns everything made below.
    unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) }.ok()?;
    let ran = (|| {
        let _queue = unsafe {
            CreateDispatcherQueueController(DispatcherQueueOptions {
                dwSize: size_of::<DispatcherQueueOptions>() as u32,
                threadType: DQTYPE_THREAD_CURRENT,
                apartmentType: DQTAT_COM_NONE,
            })
        }?;
        let compositor = Compositor::new()?;
        let mut card = Card::new(&compositor, app, rows, tier)?;
        CARD.store(card.window.0.0 as isize, Ordering::Release);
        let _hooks = Hooks::install()?;
        card.reveal()?;
        let mut msg = MSG::default();
        // SAFETY: the plain message loop of this thread; it ends when the card's WM_DESTROY posts the quit.
        while unsafe { GetMessageW(&mut msg, None, 0, 0) }.as_bool() {
            if msg.hwnd == card.window.0 {
                match msg.message {
                    WM_SHOWN => {
                        card.fade_in();
                        continue;
                    }
                    WM_CLOSE => {
                        card.close();
                        continue;
                    }
                    WM_GONE => {
                        card.destroy();
                        continue;
                    }
                    _ => {}
                }
            }
            unsafe {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
        drop(card);
        Ok(())
    })();
    unsafe { CoUninitialize() };
    ran
}

struct Card {
    window: Window,
    _target: DesktopWindowTarget,
    compositor: Compositor,
    /// Everything the card draws; its opacity fades the card in and out.
    root: ContainerVisual,
    /// Sets how fast it fades (`used` or `show`).
    tier: Tier,
    /// The window has shown, so closing fades it out rather than ending it at once.
    shown: bool,
}

impl Card {
    fn new(compositor: &Compositor, app: &str, rows: &[Shortcut], tier: Tier) -> Result<Card> {
        let (work, scale) = pointer_monitor()?;
        let device = crate::gfx::composition_device(compositor, crate::gfx::Renderer::for_popup())?;
        let smoke = SmokeTokens::NEUTRAL;
        let text = Text::new(scale)?;
        let title = format!("{app} shortcuts");
        let widest = |pick: fn(&Shortcut) -> &str| -> Result<f32> {
            rows.iter().try_fold(0.0f32, |most, row| {
                Ok(most.max(text.width(&text.body, pick(row))?))
            })
        };
        let action_w = widest(|row| &row.action)?;
        let key_w = widest(|row| &row.keys)?;
        let plan = layout(
            text.width(&text.title, &title)? / scale,
            action_w / scale,
            key_w / scale,
            rows.len(),
            text.width(&text.footer, FOOTER)? / scale,
        );
        let (w, h) = ((plan.w * scale).round(), (plan.h * scale).round());

        let window = create_window()?;
        // SAFETY: the window is this card's own, on this COM-initialized thread.
        let target: DesktopWindowTarget = unsafe {
            compositor
                .cast::<ICompositorDesktopInterop>()?
                .CreateDesktopWindowTarget(window.0, false)
        }?;
        let root = compositor.CreateContainerVisual()?;
        target.SetRoot(&root)?;
        // Clear until the fade in starts (`fade_in`), so the first frame the window shows with is the fade's start;
        // with animations off it shows whole and stays.
        if crate::motion::animations_enabled() {
            root.SetOpacity(0.0)?;
        }
        let glass = sprite(
            compositor,
            &root,
            &crate::glass::glass_brush(compositor, &solid(compositor, smoke.tint)?)?,
        )?;
        let brush = painted_brush(compositor, &device, (w, h), |dc| {
            draw(dc, &text, &plan, scale, &title, rows, smoke.rim)
        })?;
        let ink = sprite(compositor, &root, &brush)?;
        let size = Vector2 { X: w, Y: h };
        root.SetSize(size)?;
        glass.SetSize(size)?;
        ink.SetSize(size)?;
        let (w, h) = (w as i32, h as i32);
        let x = work.left + (work.right - work.left - w) / 2;
        let y = work.top + (work.bottom - work.top - h) / 2;
        // SAFETY: the window is this card's own; it stays hidden until `reveal`.
        unsafe { SetWindowPos(window.0, Some(HWND_TOPMOST), x, y, w, h, SWP_NOACTIVATE) }?;
        Ok(Card {
            window,
            _target: target,
            compositor: compositor.clone(),
            root,
            tier,
            shown: false,
        })
    }

    /// Shows the card once the compositor has its first frame, so it never appears blank, without taking the
    /// keyboard from the app in front, then has the loop start the fade in (`WM_SHOWN`).
    fn reveal(&self) -> Result<()> {
        let compositor = &self.compositor;
        let handle = self.window.0.0 as isize;
        let show = move || {
            // The commit's completion or its limit (`crate::commit`) can come after the card closed: `CARD` holds
            // the live card's handle and is cleared as it closes or is destroyed, so a stale reveal shows nothing.
            if CARD.load(Ordering::Acquire) != handle {
                return;
            }
            // SAFETY: on the card's thread (the completion and the limit both run from its message loop), and
            // `CARD` still holds this handle, so the window hasn't been destroyed. ShowWindow only reports the
            // previous visibility.
            let _ = unsafe { ShowWindow(HWND(handle as *mut _), SW_SHOWNOACTIVATE) };
            // SAFETY: posting to the card's live window; should it fail, the card stays clear until it closes.
            let _ = unsafe {
                PostMessageW(Some(HWND(handle as *mut _)), WM_SHOWN, WPARAM(0), LPARAM(0))
            };
        };
        crate::commit::after(compositor, move |commit| {
            if let Some(line) = commit.note("shortcut card") {
                crate::log::note(&line);
            }
            show();
        });
        Ok(())
    }

    /// The card has shown: it fades in on its tier, reaching full opacity early in the arrival as the suite's
    /// menus do (`sill::dropdown`, `motion::CARD_OPEN_FADE_END`). With animations off it is already whole.
    fn fade_in(&mut self) {
        self.shown = true;
        if !crate::motion::animations_enabled() {
            return;
        }
        let faded = (|| -> Result<()> {
            let alpha = self.compositor.CreateScalarKeyFrameAnimation()?;
            alpha.InsertKeyFrame(0.0, 0.0)?;
            alpha.InsertKeyFrame(crate::motion::CARD_OPEN_FADE_END, 1.0)?;
            alpha.InsertKeyFrame(1.0, 1.0)?;
            alpha.SetDuration(crate::motion::time_span(self.tier.in_ms()))?;
            self.root.StartAnimation(&HSTRING::from("Opacity"), &alpha)
        })();
        if faded.is_err() {
            // A card that can't fade still shows whole rather than staying clear.
            let _ = self.root.SetOpacity(1.0);
        }
    }

    /// A key or click closed the card: it fades out on its tier, then `WM_GONE` destroys it; at once when it never
    /// showed, animations are off, or the fade can't start. It leaves the way it came (cohesion rule 5).
    fn close(&self) {
        if !self.shown || !crate::motion::animations_enabled() {
            return self.destroy();
        }
        let handle = self.window.0.0 as isize;
        let faded = (|| -> Result<()> {
            let c = &self.compositor;
            let batch = c.CreateScopedBatch(CompositionBatchTypes::Animation)?;
            let alpha = c.CreateScalarKeyFrameAnimation()?;
            alpha.InsertKeyFrame(1.0, 0.0)?;
            alpha.SetDuration(crate::motion::time_span(self.tier.out_ms()))?;
            self.root
                .StartAnimation(&HSTRING::from("Opacity"), &alpha)?;
            batch.End()?;
            batch.Completed(
                &TypedEventHandler::<_, CompositionBatchCompletedEventArgs>::new(move |_, _| {
                    // SAFETY: posting to a window that may already be gone only fails.
                    let _ = unsafe {
                        PostMessageW(Some(HWND(handle as *mut _)), WM_GONE, WPARAM(0), LPARAM(0))
                    };
                    Ok(())
                }),
            )?;
            Ok(())
        })();
        if faded.is_err() {
            self.destroy();
        }
    }

    /// Destroys the window, whose `WM_DESTROY` ends the loop.
    fn destroy(&self) {
        // SAFETY: the card's own window, on its thread. A window already gone only fails.
        let _ = unsafe { DestroyWindow(self.window.0) };
    }
}

/// The text formats the card draws with, at `scale`.
struct Text {
    factory: IDWriteFactory,
    title: IDWriteTextFormat,
    body: IDWriteTextFormat,
    footer: IDWriteTextFormat,
}

impl Text {
    fn new(scale: f32) -> Result<Text> {
        // SAFETY: plain DirectWrite factory and format creation.
        unsafe {
            let factory: IDWriteFactory = DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED)?;
            let format = |size: f32, weight: DWRITE_FONT_WEIGHT| -> Result<IDWriteTextFormat> {
                let format = factory.CreateTextFormat(
                    w!("Segoe UI"),
                    None,
                    weight,
                    DWRITE_FONT_STYLE_NORMAL,
                    DWRITE_FONT_STRETCH_NORMAL,
                    size * scale,
                    w!("en-us"),
                )?;
                format.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_CENTER)?;
                format.SetTextAlignment(DWRITE_TEXT_ALIGNMENT_LEADING)?;
                Ok(format)
            };
            let title = format(TITLE_SIZE, DWRITE_FONT_WEIGHT_SEMI_BOLD)?;
            let body = format(BODY_SIZE, DWRITE_FONT_WEIGHT_NORMAL)?;
            let footer = format(FOOTER_SIZE, DWRITE_FONT_WEIGHT_NORMAL)?;
            footer.SetTextAlignment(DWRITE_TEXT_ALIGNMENT_CENTER)?;
            Ok(Text {
                factory,
                title,
                body,
                footer,
            })
        }
    }

    /// The width of `line` in `format`, in pixels.
    fn width(&self, format: &IDWriteTextFormat, line: &str) -> Result<f32> {
        let wide: Vec<u16> = line.encode_utf16().collect();
        let mut metrics = DWRITE_TEXT_METRICS::default();
        // SAFETY: DirectWrite copies the text; `metrics` is what GetMetrics writes.
        unsafe {
            let layout = self
                .factory
                .CreateTextLayout(&wide, format, MEASURE_W, MEASURE_W)?;
            layout.GetMetrics(&mut metrics)?;
        }
        Ok(metrics.widthIncludingTrailingWhitespace.ceil())
    }
}

fn color(a: f32) -> D2D1_COLOR_F {
    D2D1_COLOR_F { a, ..INK }
}

fn rect(left: f32, top: f32, right: f32, bottom: f32) -> D2D_RECT_F {
    D2D_RECT_F {
        left,
        top,
        right,
        bottom,
    }
}

/// Draws the title, the rows with each key in a chip at the right, the footer, and the rim, in pixels.
fn draw(
    dc: &ID2D1DeviceContext,
    text: &Text,
    plan: &Layout,
    scale: f32,
    title: &str,
    rows: &[Shortcut],
    rim: Rgba,
) -> Result<()> {
    let px = |dip: f32| dip * scale;
    let (w, h) = (px(plan.w), px(plan.h));
    let line =
        |words: &str, format: &IDWriteTextFormat, area: D2D_RECT_F, alpha: f32| -> Result<()> {
            let wide: Vec<u16> = words.encode_utf16().collect();
            // SAFETY: draw calls on the open drawing session `painted_brush` hands over.
            unsafe {
                dc.DrawText(
                    &wide,
                    format,
                    &area,
                    &dc.CreateSolidColorBrush(&color(alpha), None)?,
                    D2D1_DRAW_TEXT_OPTIONS_NONE,
                    DWRITE_MEASURING_MODE_NATURAL,
                );
            }
            Ok(())
        };
    line(
        title,
        &text.title,
        rect(px(PAD), px(PAD), w - px(PAD), px(PAD + TITLE_H)),
        INK.a,
    )?;
    for (index, row) in rows.iter().enumerate() {
        let top = px(plan.rows_top + index as f32 * ROW_H);
        let bottom = top + px(ROW_H);
        line(
            &row.action,
            &text.body,
            rect(px(PAD), top, w - px(PAD), bottom),
            INK.a,
        )?;
        let chip_w = text.width(&text.body, &row.keys)? + px(2.0 * CHIP_PAD);
        let chip_top = top + (px(ROW_H) - px(CHIP_H)) / 2.0;
        let chip = rect(
            w - px(PAD) - chip_w,
            chip_top,
            w - px(PAD),
            chip_top + px(CHIP_H),
        );
        // SAFETY: as above.
        unsafe {
            dc.FillRoundedRectangle(
                &D2D1_ROUNDED_RECT {
                    rect: chip,
                    radiusX: px(CONTROL_RADIUS),
                    radiusY: px(CONTROL_RADIUS),
                },
                &dc.CreateSolidColorBrush(&color(CHIP_FILL), None)?,
            );
        }
        line(
            &row.keys,
            &text.body,
            rect(chip.left + px(CHIP_PAD), top, chip.right, bottom),
            INK.a,
        )?;
    }
    let footer_top = px(plan.rows_top + rows.len() as f32 * ROW_H + SECTION_GAP);
    line(
        FOOTER,
        &text.footer,
        rect(px(PAD), footer_top, w - px(PAD), footer_top + px(FOOTER_H)),
        FOOTER_INK,
    )?;
    let half = 0.5 * scale;
    let edge = D2D1_ROUNDED_RECT {
        rect: rect(half, half, w - half, h - half),
        radiusX: px(WINDOW_RADIUS) - half,
        radiusY: px(WINDOW_RADIUS) - half,
    };
    let rim = D2D1_COLOR_F {
        r: f32::from(rim.r) / 255.0,
        g: f32::from(rim.g) / 255.0,
        b: f32::from(rim.b) / 255.0,
        a: rim.a as f32,
    };
    // SAFETY: as above.
    unsafe { dc.DrawRoundedRectangle(&edge, &dc.CreateSolidColorBrush(&rim, None)?, scale, None) };
    Ok(())
}

/// The work area of the monitor under the pointer, and that monitor's scale.
fn pointer_monitor() -> Result<(RECT, f32)> {
    let mut pointer = POINT::default();
    // SAFETY: plain queries that write into the locals they are given.
    unsafe {
        GetCursorPos(&mut pointer)?;
        let monitor = MonitorFromPoint(pointer, MONITOR_DEFAULTTONEAREST);
        let mut info = MONITORINFO {
            cbSize: size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        GetMonitorInfoW(monitor, &mut info).ok()?;
        let (mut dpi_x, mut dpi_y) = (0, 0);
        GetDpiForMonitor(monitor, MDT_EFFECTIVE_DPI, &mut dpi_x, &mut dpi_y)?;
        Ok((info.rcWork, dpi_x as f32 / BASE_DPI))
    }
}

/// The showing card's window, for the hooks to close (0 when none).
static CARD: AtomicIsize = AtomicIsize::new(0);

/// Asks the card to close; the hooks run on the card's thread, but posting keeps them quick.
fn close_card() {
    let card = CARD.swap(0, Ordering::AcqRel);
    if card != 0 {
        // SAFETY: the card's window lives until its thread's loop ends, after the hooks are gone; a failed post
        // leaves the card up until the next key or click.
        let _ = unsafe { PostMessageW(Some(HWND(card as *mut _)), WM_CLOSE, WPARAM(0), LPARAM(0)) };
    }
}

/// The card's low-level keyboard and mouse hooks, removed when dropped.
struct Hooks([HHOOK; 2]);

impl Hooks {
    fn install() -> Result<Hooks> {
        // SAFETY: both procedures are this module's and run on this thread's message loop.
        unsafe {
            let module = GetModuleHandleW(None)?;
            let keys = SetWindowsHookExW(WH_KEYBOARD_LL, Some(key_hook), Some(module.into()), 0)?;
            let mouse =
                match SetWindowsHookExW(WH_MOUSE_LL, Some(mouse_hook), Some(module.into()), 0) {
                    Ok(mouse) => mouse,
                    Err(error) => {
                        let _ = UnhookWindowsHookEx(keys);
                        return Err(error);
                    }
                };
            Ok(Hooks([keys, mouse]))
        }
    }
}

impl Drop for Hooks {
    fn drop(&mut self) {
        for hook in self.0 {
            // SAFETY: the hooks are this value's own. Teardown has nothing to retry.
            let _ = unsafe { UnhookWindowsHookEx(hook) };
        }
    }
}

/// A key the user pressed closes the card and still reaches the app it was meant for, except Esc, which only
/// closes the card. Keys another program typed (`LLKHF_INJECTED`, such as Stash's paste) are ignored.
unsafe extern "system" fn key_hook(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code == HC_ACTION as i32 && matches!(wparam.0 as u32, WM_KEYDOWN | WM_SYSKEYDOWN) {
        // SAFETY: for HC_ACTION, Windows passes a KBDLLHOOKSTRUCT in lparam.
        let key = unsafe { &*(lparam.0 as *const KBDLLHOOKSTRUCT) };
        if !key.flags.contains(LLKHF_INJECTED) && CARD.load(Ordering::Acquire) != 0 {
            close_card();
            if is_swallowed(key.vkCode) {
                return LRESULT(1);
            }
        }
    }
    // SAFETY: passing the event on with the arguments this hook was called with.
    unsafe { CallNextHookEx(None, code, wparam, lparam) }
}

/// A click anywhere closes the card and still lands where it was aimed.
unsafe extern "system" fn mouse_hook(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code == HC_ACTION as i32
        && matches!(
            wparam.0 as u32,
            WM_LBUTTONDOWN | WM_RBUTTONDOWN | WM_MBUTTONDOWN | WM_XBUTTONDOWN
        )
    {
        // SAFETY: for HC_ACTION, Windows passes a MSLLHOOKSTRUCT in lparam.
        let click = unsafe { &*(lparam.0 as *const MSLLHOOKSTRUCT) };
        if click.flags & LLMHF_INJECTED == 0 {
            close_card();
        }
    }
    // SAFETY: as in `key_hook`.
    unsafe { CallNextHookEx(None, code, wparam, lparam) }
}

/// Whether the key that closes the card stops there: only Esc, which means "close this" and would otherwise also
/// cancel something in the app underneath. Every other key was meant for that app.
fn is_swallowed(vk: u32) -> bool {
    vk == u32::from(VK_ESCAPE.0)
}

unsafe extern "system" fn proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    match msg {
        // No caption: the window keeps WS_CAPTION only for the rounded corners DWM gives it.
        WM_NCCALCSIZE if wparam.0 != 0 => LRESULT(0),
        WM_NCHITTEST => LRESULT(HTCLIENT as isize),
        WM_MOUSEACTIVATE => LRESULT(MA_NOACTIVATE as isize),
        WM_DESTROY => {
            CARD.store(0, Ordering::Release);
            unsafe { PostQuitMessage(0) };
            LRESULT(0)
        }
        // SAFETY: the default procedure, with the arguments this procedure was called with.
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

/// The card's hidden, off-screen window: rounded corners, no border, and the glass backdrop. Like a tooltip it
/// never takes the keyboard; the hooks close it.
fn create_window() -> Result<Window> {
    let class = w!("WindowsillShortcuts");
    // SAFETY: plain window class registration and creation on the card's thread; `proc` is this module's.
    unsafe {
        let module: HMODULE = GetModuleHandleW(None)?;
        let wc = WNDCLASSW {
            lpfnWndProc: Some(proc),
            hInstance: module.into(),
            lpszClassName: class,
            hCursor: LoadCursorW(None, IDC_ARROW)?,
            ..Default::default()
        };
        // Zero when an earlier card registered it, which is fine.
        RegisterClassW(&wc);
        let window = Window(CreateWindowExW(
            WS_EX_NOREDIRECTIONBITMAP | WS_EX_TOOLWINDOW | WS_EX_TOPMOST | WS_EX_NOACTIVATE,
            class,
            &HSTRING::from("Keyboard shortcuts"),
            WS_CAPTION | WS_POPUP,
            OFFSCREEN,
            OFFSCREEN,
            1,
            1,
            None,
            None,
            Some(module.into()),
            None,
        )?);
        let corner = DWMWCP_ROUND;
        DwmSetWindowAttribute(
            window.0,
            DWMWA_WINDOW_CORNER_PREFERENCE,
            (&raw const corner).cast(),
            size_of_val(&corner) as u32,
        )?;
        let none = DWMWA_COLOR_NONE;
        DwmSetWindowAttribute(
            window.0,
            DWMWA_BORDER_COLOR,
            (&raw const none).cast(),
            size_of_val(&none) as u32,
        )?;
        crate::backdrop::enable_host_backdrop(window.0);
        Ok(window)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_card_fits_its_widest_row_and_never_gets_too_narrow() {
        let wide = layout(100.0, 200.0, 120.0, 4, 140.0);
        assert_eq!(
            wide.w,
            (200.0 + COLUMN_GAP + 120.0 + 2.0 * CHIP_PAD + 2.0 * PAD).ceil()
        );
        assert_eq!(
            wide.h,
            (PAD + TITLE_H + SECTION_GAP + 4.0 * ROW_H + SECTION_GAP + FOOTER_H + PAD).ceil()
        );
        assert_eq!(layout(40.0, 30.0, 20.0, 1, 50.0).w, MIN_W);
        let long_title = layout(500.0, 30.0, 20.0, 1, 50.0);
        assert_eq!(long_title.w, 500.0 + 2.0 * PAD);
    }

    #[test]
    fn only_esc_stops_at_the_card() {
        assert!(is_swallowed(0x1B), "Esc only closes the card");
        assert!(
            !is_swallowed(u32::from(b'A')),
            "a typed letter reaches the app"
        );
        assert!(!is_swallowed(0x0D), "so does Enter");
        assert!(!is_swallowed(0xA2), "and a modifier (left Ctrl)");
    }

    #[test]
    fn the_first_run_marker_says_yes_once() {
        let dir = std::env::temp_dir().join(format!("sill-shortcuts-{}", std::process::id()));
        let marker = dir.join("nested").join("shortcuts-shown");
        let _ = std::fs::remove_dir_all(&dir);
        assert!(claim_first_run(&marker).unwrap());
        assert!(!claim_first_run(&marker).unwrap());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The only test that arms the card, since the armed card is process-wide.
    #[test]
    fn the_first_use_card_comes_once_and_never_after_its_marker() {
        let dir = std::env::temp_dir().join(format!("sill-first-use-{}", std::process::id()));
        let marker = dir.join("shortcuts-shown");
        let _ = std::fs::remove_dir_all(&dir);
        let rows = || vec![Shortcut::new("Search", "Alt+Space")];
        assert!(settle().is_none(), "nothing armed, nothing to show");

        arm_first_use(marker.clone(), "Test", rows, |_| {});
        let first = settle().expect("the first use shows the card");
        assert_eq!((first.rows)(), rows());
        assert!(marker.exists(), "and writes the marker");
        assert!(settle().is_none(), "the second use doesn't");

        arm_first_use(marker.clone(), "Test", rows, |_| {});
        assert!(
            settle().is_none(),
            "nor does the next start, once the marker exists"
        );

        arm_first_use(dir.join("missing").join("x"), "Test", rows, |_| {});
        std::fs::write(dir.join("missing"), b"a file where the folder goes").unwrap();
        assert!(
            settle().is_none(),
            "a marker that can't be written never shows the card"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
