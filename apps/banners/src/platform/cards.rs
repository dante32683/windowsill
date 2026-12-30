//! Fixed, warmed native presentation pool. The engine owns all notification decisions.
use super::{
    accessibility::{self, Button, CardButton, Invocation},
    chip::Chip,
    copy_button::{self, Outcome},
    draw::Content,
    icons::{self, Catalog, Pixels},
    monitor,
    popup::Popup,
    surface,
};
use banners::{
    engine::Card,
    motion::{self, Spring, Tier},
    notices::Notice,
    placement::{self, PixelRect, PlacementOptions, stack_geometry as geometry},
    themes::ResolvedTheme,
};
use std::{
    cell::RefCell,
    collections::{HashMap, HashSet},
    rc::Rc,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Instant,
};
use windows::{
    UI::{
        Composition::{CompositionGraphicsDevice, Compositor},
        ViewManagement::UISettings,
    },
    Win32::{
        Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM},
        Graphics::Gdi::*,
        System::LibraryLoader::GetModuleHandleW,
        UI::{
            Controls::{WM_MOUSEHOVER, WM_MOUSELEAVE},
            Input::KeyboardAndMouse::*,
            WindowsAndMessaging::*,
        },
    },
    core::{Result, w},
};

mod commit;
mod frame;
mod input;
mod native_windows;
mod plan;
mod reconcile;
use native_windows::{PendingWindows, create};

// Existing port policy: retain decoded app logos for one minute after last use.
const LOGO_CACHE_MS: i64 = 60_000;

#[derive(Clone, Copy, Debug)]
pub enum Command {
    Mute,
    Native,
    Center,
}
#[derive(Clone, Debug)]
pub enum Action {
    Dismiss(i64, Option<u32>),
    Activate(i64, Option<u32>),
    Expand(i64),
    Command(i64, Command),
}
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
struct Key {
    card: i64,
    notice: Option<u32>,
}
#[derive(Clone, Copy, PartialEq, Eq)]
enum Part {
    Card,
    Sheet,
    Chip,
    Strip,
    Gap,
}
struct Route {
    index: usize,
    part: Part,
    host: HWND,
    button: Option<Rc<Button>>,
}
struct Input {
    index: usize,
    part: Part,
    message: u32,
    point: POINT,
    time: Instant,
    generation: usize,
    /// The button an `accessibility::INVOKE` message names.
    invocation: Option<Invocation>,
}
thread_local! {static INPUT:RefCell<Vec<Input>>=const {RefCell::new(Vec::new())};}

struct Exit {
    from: f64,
    to: f64,
    velocity: f64,
    ms: f64,
    /// The exit's length: the user tier's close for a dismissal, the system tier's for a timeout.
    total_ms: f64,
    opacity: f64,
}
struct Slot {
    dismiss_button: Rc<Button>,
    expand_zone: CardButton,
    copy_target: CardButton,
    key: Option<Key>,
    card: Option<Card>,
    popup: Popup,
    sheets: [Popup; 2],
    chip: Chip,
    strip: HWND,
    gap: HWND,
    x: Spring,
    y: Spring,
    h: Spring,
    overlay: Spring,
    swap: Spring,
    sheet_off: [Spring; 2],
    /// The tier of the last layout that placed this card; its sheets appear and hide in it.
    tier: Tier,
    /// The close chip's hover fill; a press on it paints at once over it (`chip_pressed`).
    chip_fill: Spring,
    rect: Option<PixelRect>,
    visible: Option<PixelRect>,
    sheet_rects: [Option<PixelRect>; 2],
    chip_rect: Option<PixelRect>,
    gap_rect: Option<PixelRect>,
    strip_rect: Option<PixelRect>,
    /// The visible part of the copy button, when the card has one and takes input.
    copy_rect: Option<PixelRect>,
    copy_over: bool,
    /// A press began on the copy button and is still held: it neither presses nor swipes the card.
    copy_pressed: bool,
    /// What the last copy did, and when the button's own label returns.
    copy_result: Option<(Outcome, i64)>,
    generation: u64,
    front: Option<(usize, u64)>,
    fold: Option<(usize, u64)>,
    exit: Option<Exit>,
    entering: bool,
    shown: bool,
    reveal: bool,
    frame_failed: bool,
    stack: usize,
    hover: bool,
    zone: bool,
    pressed: bool,
    /// A press on the card's body (or strip) is held on it: its pressed overlay paints at once, over the hover
    /// spring (`overlay`), as Glimpse's and Flip's cards do (cohesion rule 6).
    body_pressed: bool,
    /// A press in the expand zone is held there: the sheets dim at once (stack spec, "Press feedback in the expand
    /// zone"), with no spring, as the body's press does.
    zone_pressed: bool,
    /// A press began on the close chip and is still held: its pressed fill paints at once, over the hover spring,
    /// until the release.
    chip_pressed: bool,
    chip_opacity: f64,
    chip_idle: f64,
    chip_wanted: bool,
    chip_over: bool,
    down: Option<(POINT, Part)>,
    dragging: bool,
    settling: bool,
    last_move: Instant,
    drag_offset: f64,
    velocity: f64,
    content_h: i32,
    opacity: f64,
    clip: placement::CardClip,
}
impl Slot {
    fn bounds(&self) -> Option<PixelRect> {
        let rect = self.rect?;
        self.shown.then(|| {
            PixelRect::new(
                self.x.value.round_ties_even() as i32,
                self.y.value.round_ties_even() as i32,
                rect.width,
                self.h.value.round_ties_even() as i32,
            )
        })
    }
    /// Paints the copy button, if the card has one, in its current state; a no-op when nothing changed.
    fn paint_copy(&mut self, theme: &ResolvedTheme, scale: f64) -> Result<()> {
        let state = sill::button::State::of(self.copy_over, self.copy_pressed, true);
        let outcome = self.copy_result.map(|(outcome, _)| outcome);
        self.popup.paint_copy(theme, scale, state, outcome)
    }
    fn busy(&self) -> bool {
        self.dragging || self.settling
    }
    fn contains(&self, p: POINT) -> bool {
        self.key.is_some()
            && self.exit.is_none()
            && [
                self.visible,
                self.chip_rect,
                self.gap_rect,
                self.strip_rect,
                self.sheet_rects[0],
                self.sheet_rects[1],
            ]
            .into_iter()
            .flatten()
            .any(|r| contains(r, p))
    }
    fn hide(&mut self) {
        self.dismiss_button.update(self.generation, false);
        self.expand_zone.hide(self.generation);
        self.copy_target.hide(self.generation);
        unsafe {
            // ShowWindow returns the previous visibility, not an error.
            let _ = ShowWindow(self.popup.hwnd, SW_HIDE);
            for s in &self.sheets {
                let _ = ShowWindow(s.hwnd, SW_HIDE);
            }
            let _ = ShowWindow(self.strip, SW_HIDE);
            let _ = ShowWindow(self.gap, SW_HIDE);
        }
        self.chip.hide();
        self.generation += 1;
        self.visible = None;
        self.shown = false;
        self.frame_failed = false;
        self.key = None;
        self.card = None;
        self.rect = None;
        self.exit = None;
        self.fold = None;
        self.front = None;
        self.down = None;
        self.dragging = false;
        self.settling = false;
        self.chip_rect = None;
        self.gap_rect = None;
        self.strip_rect = None;
        self.copy_rect = None;
        self.copy_over = false;
        self.copy_pressed = false;
        self.copy_result = None;
        self.sheet_rects = [None, None];
        self.chip_opacity = 0.;
        self.chip_wanted = false;
    }
}
fn contains(r: PixelRect, p: POINT) -> bool {
    p.x >= r.x && p.x < r.right() && p.y >= r.y && p.y < r.bottom()
}

// Host owns its desired snapshot. Only apply reconciles slot identities against it;
// hover defers that reconciliation. Compositor commit callbacks govern reveal/growth.
// C# Cards/CardHost.cs:45-57 estimates capacity from a 44 DIP minimum,
// allows four extra fan surfaces, and reserves three for retiring exits.
const POOL_ESTIMATED_CARD_DIP: f64 = 44.;
const POOL_FAN_SLOTS: usize = 4;
const POOL_EXIT_SLOTS: usize = 3;
// C# Cards/CardWindow.cs:181 warms a 256-pixel-high surface before layout.
const WARM_HEIGHT_PX: i32 = 256;
// Retain the port's small initial sheet surface; layout resizes it before reveal.
const WARM_SHEET_EDGE_PX: i32 = 100;
// C# Cards/CardWindow.cs:181 warms at the Win32 off-screen position -32000.
const WARM_POSITION_PX: i32 = -32000;

pub struct Host {
    host: HWND,
    compositor: Compositor,
    device: Option<CompositionGraphicsDevice>,
    slots: Vec<Slot>,
    #[allow(clippy::vec_box)] // Native window pointers need stable allocations.
    _routes: Vec<Box<Route>>,
    theme: ResolvedTheme,
    pending_theme: Option<ResolvedTheme>,
    placement: PlacementOptions,
    wanted: Vec<Card>,
    projected: Vec<Key>,
    work: PixelRect,
    monitor: PixelRect,
    scale: f64,
    /// The monitor the last layout used; a stack on screen keeps it (`monitor::choose`).
    display: HMONITOR,
    logos: HashMap<String, (Option<Pixels>, i64)>,
    logo_bytes: HashMap<String, (Option<Vec<u8>>, i64)>,
    pictures: HashMap<u32, Pixels>,
    catalog: Catalog,
    hover: bool,
    deferred: bool,
    /// The snapshot being shown comes from the user's input (`user_input`), so its motion runs in the user tier.
    user_driven: bool,
    /// A user-driven layout is waiting for the pointer to leave; it keeps the user tier when it runs.
    deferred_user: bool,
    menu_open: bool,
    actions: Vec<Action>,
    clock: sill::motion::FrameClock,
    pending: Arc<AtomicBool>,
    commit: commit::Commit,
    /// Held while any card is on screen or moving (`sill::priority`).
    raised: Option<sill::priority::Raised>,
    warmed: bool,
    animate: bool,
    cold_present: Option<Instant>,
    frame_problem: bool,
}
impl Host {
    pub fn new(
        host: HWND,
        theme: &ResolvedTheme,
        placement: &PlacementOptions,
        max_cards: usize,
    ) -> Result<Self> {
        let compositor = Compositor::new()?;
        let device = surface::graphics_device(&compositor)?;
        // The primary's display seeds the first layout, which picks the real monitor.
        let primary = monitor::info(monitor::primary());
        let (monitor, work, scale) = primary
            .map_or((PixelRect::default(), PixelRect::default(), 1.), |d| {
                (d.monitor, d.work, d.scale)
            });
        // Enough windows for the tallest stack any monitor holds, since a stack may go to any of them.
        let fits = monitor::all()
            .into_iter()
            .chain(primary)
            .map(|d| placement::cards_fit(d.work.height, d.scale, POOL_ESTIMATED_CARD_DIP))
            .max()
            .unwrap_or(0);
        let capacity =
            (fits.min(max_cards + POOL_FAN_SLOTS) + POOL_EXIT_SLOTS).max(POOL_EXIT_SLOTS);
        let mut routes = vec![];
        let mut slots = vec![];
        let mut pending = PendingWindows::default();
        for index in 0..capacity {
            let hwnd = create(index, Part::Card, host, &mut routes, &mut pending)?;
            let mut popup = Popup::new(&compositor, &device, hwnd)?;
            let sheet1 = Popup::new(
                &compositor,
                &device,
                create(index, Part::Sheet, host, &mut routes, &mut pending)?,
            )?;
            let sheet2 = Popup::new(
                &compositor,
                &device,
                create(index, Part::Sheet, host, &mut routes, &mut pending)?,
            )?;
            popup.paint_sheet(theme)?;
            popup.size((theme.width * scale).ceil() as i32, WARM_HEIGHT_PX)?;
            let mut sheets = [sheet1, sheet2];
            for sheet in &mut sheets {
                sheet.paint_sheet(theme)?;
                sheet.size(WARM_SHEET_EDGE_PX, WARM_SHEET_EDGE_PX)?;
            }
            let chip = Chip::new(create(index, Part::Chip, host, &mut routes, &mut pending)?)?;
            let dismiss_button = routes
                .last()
                .and_then(|route| route.button.clone())
                .expect("create registers the chip's route with its dismiss button");
            let expand_zone = CardButton::new(hwnd, Invocation::Expand)?;
            let copy_target = CardButton::new(hwnd, Invocation::Copy)?;
            let strip = create(index, Part::Strip, host, &mut routes, &mut pending)?;
            let gap = create(index, Part::Gap, host, &mut routes, &mut pending)?;
            for hwnd in [popup.hwnd, sheets[0].hwnd, sheets[1].hwnd] {
                unsafe {
                    SetWindowPos(
                        hwnd,
                        Some(HWND_TOPMOST),
                        WARM_POSITION_PX,
                        WARM_POSITION_PX,
                        theme.width.ceil() as i32,
                        WARM_HEIGHT_PX,
                        SWP_NOACTIVATE | SWP_SHOWWINDOW,
                    )?;
                }
            }
            slots.push(Slot {
                dismiss_button,
                expand_zone,
                copy_target,
                generation: 0,
                key: None,
                card: None,
                popup,
                sheets,
                chip,
                strip,
                gap,
                x: Spring::new(motion::frame(Tier::System), 0.),
                y: Spring::new(motion::snap(Tier::System), 0.),
                h: Spring::new(motion::snap_y(Tier::System), 0.),
                overlay: Spring::fraction(motion::HOVER, 0.),
                swap: Spring::fraction(motion::HOVER, 1.),
                sheet_off: [
                    Spring::new(motion::frame(Tier::System), 0.),
                    Spring::new(motion::frame(Tier::System), 0.),
                ],
                tier: Tier::System,
                chip_fill: Spring::fraction(motion::HOVER, 0.),
                rect: None,
                visible: None,
                sheet_rects: [None, None],
                chip_rect: None,
                gap_rect: None,
                strip_rect: None,
                copy_rect: None,
                copy_over: false,
                copy_pressed: false,
                copy_result: None,
                front: None,
                fold: None,
                exit: None,
                entering: false,
                shown: false,
                reveal: false,
                frame_failed: false,
                stack: 0,
                hover: false,
                zone: false,
                pressed: false,
                body_pressed: false,
                zone_pressed: false,
                chip_pressed: false,
                chip_opacity: 0.,
                chip_idle: 0.,
                chip_wanted: false,
                chip_over: false,
                down: None,
                dragging: false,
                settling: false,
                last_move: Instant::now(),
                drag_offset: 0.,
                velocity: 0.,
                content_h: 0,
                opacity: 1.,
                clip: placement::CardClip::default(),
            });
        }
        pending.release();
        let mut result = Self {
            host,
            compositor,
            device: Some(device),
            slots,
            _routes: routes,
            theme: theme.clone(),
            pending_theme: None,
            placement: placement.clone(),
            wanted: vec![],
            projected: vec![],
            work,
            monitor,
            scale,
            display: primary.map_or(HMONITOR::default(), |d| d.handle),
            logos: HashMap::new(),
            logo_bytes: HashMap::new(),
            pictures: HashMap::new(),
            catalog: Catalog::new(host),
            hover: false,
            deferred: false,
            user_driven: false,
            deferred_user: false,
            menu_open: false,
            actions: vec![],
            clock: sill::motion::FrameClock::default(),
            pending: Arc::new(AtomicBool::new(false)),
            commit: commit::Commit::default(),
            raised: None,
            warmed: false,
            animate: true,
            cold_present: None,
            frame_problem: false,
        };
        result.request_frame();
        Ok(result)
    }
    /// A failed slot remains a presentation problem until reconciliation prepares
    /// the snapshot again, even when other slots complete successful frames.
    pub fn has_frame_problem(&self) -> bool {
        self.frame_problem
    }
    pub fn is_ready(&self) -> bool {
        self.warmed
    }
    /// Hidden native windows and their glass stay warm: creating those behind visible
    /// cards can darken the backdrop. Only our painting device and its surfaces sleep.
    pub fn release_idle_graphics(&mut self) -> Result<bool> {
        if !self.warmed
            || !self.wanted.is_empty()
            || self.slots.iter().any(|slot| slot.key.is_some())
            || self.pending.load(Ordering::Relaxed)
        {
            return Ok(false);
        }
        if self.device.is_none() {
            return Ok(true);
        }
        for slot in &mut self.slots {
            slot.popup.release_graphics()?;
            for sheet in &mut slot.sheets {
                sheet.release_graphics()?;
            }
            slot.chip.release_pixels();
        }
        if let Some(device) = &self.device {
            device.Close()?;
        }
        self.device = None;
        self.pictures = HashMap::new();
        // Valid logos may have come only from the listener; preserve their existing
        // TTL rather than replacing an original app logo with a shell fallback.
        self.prune_logos(super::paths::now());
        self.logos.shrink_to_fit();
        // Submit the detached brushes so the compositor can retire old surfaces.
        self.request_frame();
        super::paths::log("idle: released painting device, surfaces, pictures, and chip pixels");
        Ok(true)
    }
    fn prepare_graphics(&mut self) -> Result<()> {
        if self.wanted.is_empty() {
            return Ok(());
        }
        if let Some(device) = &self.device {
            // Reattach after any incomplete teardown before an error retry paints.
            for slot in &mut self.slots {
                slot.popup.restore_graphics(device);
                for sheet in &mut slot.sheets {
                    sheet.restore_graphics(device);
                }
            }
            return Ok(());
        }
        let started = Instant::now();
        self.cold_present = Some(started);
        let device = surface::graphics_device(&self.compositor)?;
        for slot in &mut self.slots {
            slot.popup.restore_graphics(&device);
            for sheet in &mut slot.sheets {
                sheet.restore_graphics(&device);
            }
        }
        self.device = Some(device);
        super::paths::log(&format!(
            "cold presentation: painting device prepared in {:.2} ms",
            started.elapsed().as_secs_f64() * 1000.
        ));
        Ok(())
    }
    pub fn is_hovering(&self) -> bool {
        let mut point = POINT::default();
        unsafe {
            // Fails only off the input desktop (lock or UAC screen); the point stays at
            // the origin, where no card sits, so that reads as not hovering.
            let _ = GetCursorPos(&mut point);
        }
        self.menu_open || self.slots.iter().any(|s| s.busy() || s.contains(point))
    }
    /// The monitor cards go to now: the one the stack on screen (or leaving it) uses, or the one `show_on` names
    /// for a new stack. Quiet's full screen check looks at this monitor (`quiet::reason`).
    pub fn target_monitor(&self, show_on: placement::ShowOn) -> HMONITOR {
        let showing = self.slots.iter().any(|s| s.key.is_some());
        monitor::choose(show_on, showing.then_some(self.display))
    }
    /// Requests a frame unless one is already on its way. Use for state changes the
    /// next frame picks up by itself; `request_frame` is for new ink, which must wait
    /// for a commit that contains it.
    fn wake_frame(&mut self) {
        if !self.commit.is_outstanding() {
            self.request_frame();
        }
    }
    fn request_frame(&mut self) {
        let in_flight = self.pending.swap(true, Ordering::Relaxed);
        let Some(generation) = self.commit.request(in_flight) else {
            return;
        };
        let pending = self.pending.clone();
        let host = self.host.0 as isize;
        let ready = move || {
            pending.store(false, Ordering::Relaxed);
            unsafe {
                // Fails only when the controller is gone (shutdown) or its 10,000-message
                // queue is full; neither happens while cards are live.
                let _ = PostMessageW(
                    Some(HWND(host as *mut _)),
                    super::messages::controller::FRAME,
                    WPARAM(generation),
                    LPARAM(0),
                );
            }
        };
        // Bounded: a completion that never came would leave `pending` set, and no later frame would be drawn.
        sill::commit::after(&self.compositor, move |commit| {
            if let Some(line) = commit.note("frame") {
                super::paths::log(&line);
            }
            ready();
        });
    }
    /// Retain source bytes only; held notices need no shell lookup or decoded pixels.
    pub fn cache_logo(&mut self, notice: &Notice, bytes: Option<Vec<u8>>) {
        let key = notice.group_key.to_string();
        if bytes.is_some() || !self.logo_bytes.contains_key(&key) {
            self.logo_bytes
                .insert(key, (bytes, super::paths::now() + LOGO_CACHE_MS));
        }
    }
    fn decode_logo(&mut self, notice: &Notice) {
        let bytes = self
            .logo_bytes
            .remove(&notice.group_key.to_string())
            .and_then(|(bytes, _)| bytes);
        let key = notice.group_key.to_string();
        let now = super::paths::now();
        self.prune_logos(now);
        // A failed lookup isn't cached: PowerShell's `GetLogo` fails on most toasts and succeeds on some
        // (banners.log, 2026-11-14), and caching the miss kept the letter tile for a minute after a toast that had
        // the logo.
        if self
            .logos
            .get(&key)
            .is_none_or(|(pixels, until)| pixels.is_none() || now >= *until)
        {
            let pwa = notice
                .group_key
                .sub_app
                .as_ref()
                .and_then(|p| self.catalog.find_app(p));
            let pixels = pwa
                .as_ref()
                .and_then(|id| icons::shell_icon(id))
                .or_else(|| bytes.as_deref().and_then(icons::decode))
                .or_else(|| icons::shell_icon(&notice.app_id));
            self.logos.insert(key, (pixels, now + LOGO_CACHE_MS));
        }
    }
    pub fn refresh_display(&mut self) {
        self.deferred = true;
        if !self.is_hovering() {
            // The controller follows this with a forced sync, whose show() applies again
            // and reports a lasting error in the tray (app.rs, WM_DISPLAYCHANGE).
            if let Err(error) = self.apply() {
                super::paths::log(&format!("display change layout: {error}"));
            }
        }
    }
    /// When the first copy button showing a result gets its own label back.
    pub fn copy_result_ends(&self) -> Option<i64> {
        let ends = |slot: &Slot| slot.copy_result.map(|(_, until)| until);
        self.slots.iter().filter_map(ends).min()
    }
    /// Puts back the labels of copy buttons whose result has shown long enough.
    pub fn end_copy_results(&mut self, now: i64) {
        let mut ended = false;
        for slot in &mut self.slots {
            if slot.copy_result.is_some_and(|(_, until)| now >= until) {
                slot.copy_result = None;
                ended = true;
            }
        }
        if ended {
            self.wake_frame();
        }
    }
    pub fn prune_logos(&mut self, now: i64) {
        self.logos.retain(|_, (_, until)| now < *until);
        self.logo_bytes.retain(|_, (_, until)| now < *until);
    }
    pub fn retain_pictures(&mut self, mut live: HashSet<u32>) {
        // A removed engine card may still be painted during its exit or hover deferral.
        live.extend(
            self.wanted
                .iter()
                .flat_map(|c| c.items.iter().map(|n| n.id)),
        );
        self.pictures.retain(|id, _| live.contains(id));
    }
    pub fn hide(&mut self) {
        for s in &mut self.slots {
            s.hide();
        }
        self.wanted.clear();
        self.projected.clear();
        self.check_hover();
        self.raised = None;
    }
    /// Marks the snapshots shown until `end_user_input` as the user's doing (a card action or a tray command), so
    /// the exits, reflow, and expansion they cause run in the user tier.
    pub fn user_input(&mut self) {
        self.user_driven = true;
    }
    pub fn end_user_input(&mut self) {
        self.user_driven = false;
    }
    pub fn show(
        &mut self,
        cards: &[Card],
        theme: &ResolvedTheme,
        placement: &PlacementOptions,
        user_action: bool,
    ) -> Result<()> {
        if !cards.is_empty() {
            self.raised.get_or_insert_with(sill::priority::Raised::new);
        }
        self.wanted = cards.to_vec();
        self.pending_theme = Some(theme.clone());
        self.placement = placement.clone();
        // Match CardHost.cs Show: explicit removals close before hover defers layout.
        // Source removals are already held by the engine while hovered. Keep surviving
        // fan items (including collapse/fold candidates) and the overflow row in place.
        for index in 0..self.slots.len() {
            if self.slots[index]
                .key
                .is_some_and(|key| plan::removed_from_snapshot(key, cards))
            {
                self.exit(index, 0., None, Tier::of(self.user_driven));
            }
        }
        if self.is_hovering() && !user_action {
            self.deferred = true;
            self.deferred_user |= self.user_driven;
            self.request_frame();
            return Ok(());
        }
        self.apply()
    }
}
impl Drop for Host {
    fn drop(&mut self) {
        for slot in &self.slots {
            slot.dismiss_button.update(slot.generation, false);
            slot.expand_zone.hide(slot.generation);
            slot.copy_target.hide(slot.generation);
            for hwnd in [
                slot.popup.hwnd,
                slot.sheets[0].hwnd,
                slot.sheets[1].hwnd,
                slot.chip.hwnd,
                slot.strip,
                slot.gap,
            ] {
                unsafe {
                    // Drop has no caller to report to; the process is shutting down.
                    let _ = DestroyWindow(hwnd);
                }
            }
        }
    }
}
