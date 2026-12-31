//! Window preparation, visibility, scale, and focus.
use super::*;

// Original off-screen startup location, before work-area positioning and the first frame.
const HIDDEN_ORIGIN: i32 = -32_000;
// Preserve the original scale-change tolerance to avoid needless composition rebuilds.
const SCALE_EPSILON: f32 = 0.01;

impl Popup {
    pub(super) fn new(engine: Engine, index: Arc<Switch>) -> Result<Self> {
        let module = unsafe { GetModuleHandleW(None)? };
        let cursor = unsafe { LoadCursorW(None, IDC_ARROW)? };
        let registered = unsafe {
            RegisterClassW(&WNDCLASSW {
                lpfnWndProc: Some(procedure),
                hInstance: module.into(),
                lpszClassName: CLASS,
                hCursor: cursor,
                ..Default::default()
            })
        };
        ensure!(
            registered != 0
                || unsafe { GetLastError() }
                    == windows::Win32::Foundation::ERROR_CLASS_ALREADY_EXISTS,
            "Could not register Scout's popup window"
        );
        let host = Box::new(host::WindowState::new());
        // The boxed host outlives the HWND and handles construction cleanup.
        let hwnd = unsafe {
            CreateWindowExW(
                WS_EX_NOREDIRECTIONBITMAP | WS_EX_TOOLWINDOW | WS_EX_TOPMOST,
                CLASS,
                w!("Scout"),
                // No caption: no DWM frame, corners, or shadow (`surface::configure_popup`).
                WS_POPUP,
                HIDDEN_ORIGIN,
                HIDDEN_ORIGIN,
                1,
                1,
                None,
                None,
                Some(module.into()),
                Some((&*host as *const host::WindowState).cast()),
            )?
        };
        // The uiAccess resident is High integrity for an admin, so a second start (a launcher key) and `scout quit`
        // from a normal-rights process need these let through. Not WM_COPYDATA: `debug-query` stays refused.
        sill::uiaccess::allow_messages(hwnd, &[WM_SHOW, WM_CLOSE], host::log);
        surface::configure_popup(hwnd);
        let palette = style::Palette::from(&sill::palette::read_accent_ladder()?);
        let mut p = Self::state(engine, index, host, hwnd, palette);
        // Warm a complete hidden frame, but keep the resident host alive if
        // the graphics stack is temporarily unavailable at sign-in.
        let warm = (|| -> Result<()> {
            p.graphics = Some(graphics::Graphics::new(hwnd)?);
            p.set_scale(1.0)?;
            p.draw()
        })();
        if let Err(error) = warm {
            p.recover_graphics_error(&error);
        }
        Ok(p)
    }
    // State construction has no visible-window or graphics dependency.
    fn state(
        engine: Engine,
        index: Arc<Switch>,
        host: Box<host::WindowState>,
        hwnd: HWND,
        palette: style::Palette,
    ) -> Self {
        let wake_endpoint = host::UiWake::new(hwnd);
        let icon_loader = icon_loader::IconLoader::new(wake_endpoint.clone());
        let action_worker = action_worker::ActionWorker::new(wake_endpoint.clone());
        let exists_check = exists_check::ExistsCheck::new(wake_endpoint.clone());
        let history = engine.history.clone();
        let removable = removable::Removable::default();
        let catalog = removable.catalog.clone();
        Self {
            host,
            hwnd,
            graphics: None,
            idle_deadline: None,
            cold_open: false,
            palette,
            scale: 0.0,
            devices: devices::Devices::default(),
            worker: QueryWorker::with_media(
                engine,
                {
                    let wake = wake_endpoint.clone();
                    move || wake.post()
                },
                move || catalog.lock().unwrap().clone(),
            ),
            removable,
            keep_path: None,
            wake_endpoint,
            history,
            field: Field::new(is_label),
            browse: browse::Browse::default(),
            restore_position: None,
            generation: 0,
            painted_generation: 0,
            rows: vec![],
            selected: 0,
            hover: None,
            more_hover: false,
            more_tip: sill::tip::Hover::new(w!("ScoutMoreTip")),
            pressed: None,
            more_pressed: false,
            notice: String::new(),
            startup_notice: None,
            // Each show steps to the next tip first, so the first show lands on the first one.
            hint: super::render::PLACEHOLDERS.len() - 1,
            error: false,
            index,
            index_logged: None,
            pending: None,
            search_phase: results::SearchPhase::Quiet,
            content: content::ContentSearch::default(),
            defender_exclusion: false,
            work: RECT::default(),
            monitor: RECT::default(),
            preview_choice: None,
            card_find: None,
            deck: preview_card::Deck::new(log),
            last_closed: None,
            keep_search_seconds: crate::config::DEFAULT_KEEP_SEARCH_SECONDS,
            result_paint: None,
            icons: icon_loader::Cache::new(icon_loader::GPU_CACHE_ENTRIES),
            pending_icons: HashMap::new(),
            icon_loader,
            action_worker,
            exists_check,
            visible: false,
            revealing: false,
            reveal_token: 0,
            show_start: Instant::now(),
            drawn_at: Instant::now(),
            raised: None,
            show_origin: (0, 0),
            animation: true,
            slide: Spring::new(spring::FRAME, 0.0),
            shift: Spring::new(spring::MAKE_ROOM, 0.0),
            scroll: Spring::new(spring::SNAP_Y, 0.0),
            scroll_speed: 0.0,
            scroll_at: Instant::now(),
            indicator: sill::scroll::PanningIndicator::default(),
            mouse: (-1.0, -1.0),
            selection: Spring::new(spring::SNAP_Y, 0.0),
            exit: None,
            open_trace: None,
            exit_trace: None,
            shift_trace: None,
            clock: sill::motion::FrameClock::default(),
            dirty: true,
            caret_lent: false,
            menu: false,
            timer: false,
            pacer: preview_card::Pacer::new(hwnd, PREVIEW_TIMER),
        }
    }
    pub(super) fn prepare_search_for_open(&mut self) {
        let scope = explorer_scope::foreground_folder();
        self.prepare_search(crate::config::load());
        self.adopt_scope(scope);
        // A retained, already-painted query stays usable while media are rediscovered.
        if self.removable.enabled && self.searching_names() {
            self.removable
                .start(self.wake_endpoint.clone(), self.browse.path.as_deref());
        }
    }
    /// Opening over an Explorer folder scopes the search to it (its chip replaces any old one). Opening anywhere
    /// else keeps the kept search's own chip: a chip lasts exactly as long as the query it belongs to
    /// (`keepSearchSeconds`), which a search that wasn't kept has already cleared (`prepare_search`).
    fn adopt_scope(&mut self, scope: Option<PathBuf>) {
        if scope.is_some() {
            self.browse.opened(scope, &mut self.field);
            self.submit();
        }
    }
    fn prepare_search(&mut self, config: crate::config::Config) {
        self.keep_search_seconds = config.keep_search_seconds;
        self.index.set(config.index);
        self.removable.enabled =
            config.search_removable && config.index == scout::index::Backend::Native;
        self.defender_exclusion = config.defender_exclusion_for_search;
        if config.restores(self.last_closed.map(|closed| closed.elapsed())) {
            // The hide killed a content search before it finished; the kept search runs it again.
            if self.content.interrupted() {
                self.content.stop();
                self.submit();
            } else if self.painted_generation != self.generation && self.searching_names() {
                let keep = self.keep_path.take();
                self.submit();
                self.keep_path = keep;
            }
            return;
        }
        self.content.stop();
        self.field.clear();
        self.keep_path = None;
        self.browse = browse::Browse::default();
        self.rows.clear();
        self.generation = self.worker.submit("", RESULTS);
        self.icon_loader.replace([]);
        self.pending_icons.clear();
        self.painted_generation = self.generation;
        self.pending = None;
        self.search_phase = results::SearchPhase::Quiet;
        self.result_paint = None;
        self.notice.clear();
        self.error = false;
        self.selected = 0;
        self.selection = Spring::new(spring::SNAP_Y, 0.0);
        self.reset_scroll();
    }
    /// The preview card never takes the foreground, so Scout has it whenever it is in use.
    pub(super) fn keeps_foreground(&self) -> bool {
        let front = unsafe { GetForegroundWindow() };
        front == self.hwnd
    }
    pub(super) fn expanded(&self) -> bool {
        self.browse.path.is_some()
            || !self.field.query().trim().is_empty()
            || !self.notice.is_empty()
    }
    pub(super) fn height(&self) -> f32 {
        if self.expanded() { BOTTOM } else { SEARCH }
    }
    /// Starts frame ticks. The message loop then paces them to the display (`sill::motion::wait_for_refresh`), as Stash
    /// does; a 10 ms WM_TIMER fired on the 15.6 ms system tick and beat against the refresh rate.
    pub(super) fn wake(&mut self) {
        if !self.timer {
            // Motion starting from rest draws its start pose first.
            self.clock.rest();
        }
        self.timer = true;
    }
    /// Window-thread work that started at `started`, counted toward each running motion's slowest piece.
    pub(super) fn note_work(&mut self, what: &'static str, started: Instant) {
        let ms = started.elapsed().as_secs_f64() * 1000.0;
        for trace in [
            &mut self.open_trace,
            &mut self.exit_trace,
            &mut self.shift_trace,
        ]
        .into_iter()
        .flatten()
        {
            trace.work(what, ms);
        }
    }
    pub(super) fn set_scale(&mut self, scale: f32) -> Result<()> {
        if (scale - self.scale).abs() < SCALE_EPSILON {
            return Ok(());
        }
        self.scale = scale;
        self.host.scale.set(scale);
        self.icons.clear();
        self.pending_icons.clear();
        self.icon_loader.replace([]);
        let graphics = self
            .graphics
            .as_mut()
            .context("Scout graphics are asleep")?;
        graphics.root.Children()?.RemoveAll()?;
        let w = WIDTH * scale;
        let h = BOTTOM * scale;
        // The popup's body over WinUI's flyout shadow, at the radius DWM's `DWMWCP_ROUND` gave it (`docs/design.md`,
        // Frame). The glass and the drawing are the full list's height; the body's clip shows only the part the
        // popup's current height covers (`size`).
        let body = sill::shadow::Body::new(
            &graphics.compositor,
            &graphics.root,
            sill::shadow::FLYOUT,
            WINDOW_RADIUS * scale,
            scale,
        )?;
        self.host.room.set(body.room);
        // `size` sizes the new body's clip and shadow.
        self.host.body.set((0, 0));
        let tint = surface::solid(&graphics.compositor, self.palette.tint)?;
        let glass = sill::glass::glass_brush(&graphics.compositor, &tint)?;
        surface::sprite(&graphics.compositor, &body.visual, &glass, w, h)?;
        graphics.surface = graphics.device.CreateDrawingSurface(
            Size {
                Width: w,
                Height: h,
            },
            DirectXPixelFormat::B8G8R8A8UIntNormalized,
            DirectXAlphaMode::Premultiplied,
        )?;
        let brush = graphics
            .compositor
            .CreateSurfaceBrushWithSurface(&graphics.surface)?;
        surface::sprite(&graphics.compositor, &body.visual, &brush.cast()?, w, h)?;
        graphics.body = Some(body);
        self.dirty = true;
        Ok(())
    }
    /// Remembers `monitor`'s rectangles and returns the popup's centered layout on it at `dpi`.
    fn read_monitor(&mut self, monitor: HMONITOR, dpi: u32) -> Result<MonitorLayout> {
        let mut info = MONITORINFO {
            cbSize: size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        // SAFETY: `info` is a valid MONITORINFO with its size set.
        ensure!(
            unsafe { GetMonitorInfoW(monitor, &mut info) }.as_bool(),
            "Could not read monitor work area"
        );
        self.work = info.rcWork;
        self.monitor = info.rcMonitor;
        Ok(layout_for_monitor(info.rcWork, dpi))
    }

    /// The display scale changed while the popup is up: lay it out again at the new scale, as a fresh show would.
    /// A hidden popup does nothing, since `open` reads the monitor each time. The card is dropped first: its
    /// placement is in the old pixels, and the next Space opens it at the new scale.
    pub(super) fn dpi_changed(&mut self, dpi: u32) -> Result<()> {
        if !self.visible && !self.revealing {
            return Ok(());
        }
        // SAFETY: plain query on our own window.
        let monitor = unsafe { MonitorFromWindow(self.hwnd, MONITOR_DEFAULTTONEAREST) };
        let layout = self.read_monitor(monitor, dpi)?;
        self.drop_previews();
        self.shift = Spring::new(spring::MAKE_ROOM, 0.0);
        self.set_scale(layout.scale)?;
        self.show_origin = layout.origin;
        self.request_icons();
        log(&format!(
            "display scale changed to {dpi} dpi; popup scale {:.2}",
            self.scale
        ));
        self.size()
    }
    /// Places the window: the popup's own rectangle at `show_origin` moved by the slide and the "make room" shift,
    /// grown by its shadow's room (`sill::shadow::Room`), and sizes the body's clip and shadow when its height
    /// changed.
    pub(super) fn size(&self) -> Result<()> {
        // Each move also raises the popup over other topmost windows, except while a preview card is on screen (the
        // card grows out of a row's icon and must stay above the popup as it slides aside) or the shortcut card is
        // up (the popup sits over the middle of the screen, where that card shows).
        let card_on_screen = self.deck.current_on_screen() || sill::shortcuts::showing();
        let (above, keep_order) = if card_on_screen {
            (None, SWP_NOZORDER)
        } else {
            (Some(HWND_TOPMOST), SET_WINDOW_POS_FLAGS(0))
        };
        let body = (
            (WIDTH * self.scale).round() as i32,
            (self.height() * self.scale).round() as i32,
        );
        if body != self.host.body.get()
            && let Some(shape) = self.graphics.as_ref().and_then(|g| g.body.as_ref())
        {
            shape.resize(Vector2 {
                X: body.0 as f32,
                Y: body.1 as f32,
            })?;
            self.host.body.set(body);
        }
        let (x, y, w, h) = self.host.room.get().window(
            (
                self.show_origin.0 + self.shift.value.round() as i32,
                self.show_origin.1 + self.slide.value.round() as i32,
            ),
            body,
        );
        unsafe {
            SetWindowPos(self.hwnd, above, x, y, w, h, SWP_NOACTIVATE | keep_order)?;
        }
        Ok(())
    }
    pub(super) fn open(&mut self) -> Result<()> {
        if self.visible && unsafe { GetForegroundWindow() } == self.hwnd {
            // The hotkey closed the popup: no frame to time.
            sill::latency::cancel(timed::HOTKEY);
            self.leave();
            return Ok(());
        }
        if self.visible {
            // Raising a covered popup is also an invocation over the current foreground app.
            self.adopt_scope(explorer_scope::foreground_folder());
            if !bring_forward(self.hwnd) {
                self.hide();
                log("show: foreground handoff refused");
            }
            return Ok(());
        }
        self.show_start = Instant::now();
        self.raised.get_or_insert_with(sill::priority::Raised::new);
        sill::prefetch::popup_code();
        self.idle_deadline = None;
        unsafe {
            // No timer is also a successful cancellation; no timer state is read back.
            let _ = KillTimer(Some(self.hwnd), IDLE_TIMER);
        }
        self.cold_open = self.graphics.is_none();
        if self.cold_open {
            self.graphics = Some(graphics::Graphics::new(self.hwnd)?);
            self.scale = 0.0;
        }
        self.reveal_token += 1;
        self.hint = self.hint.wrapping_add(1);
        self.revealing = true;
        self.exit = None;
        self.prepare_search_for_open();
        self.hover = None;
        unsafe {
            let mut pointer = POINT::default();
            if GetCursorPos(&mut pointer).is_err() {
                let mut r = RECT::default();
                // If the foreground window disappeared too, the zero rectangle
                // falls back to the monitor nearest the desktop origin.
                let _ = GetWindowRect(GetForegroundWindow(), &mut r);
                pointer = POINT {
                    x: (r.left + r.right) / 2,
                    y: (r.top + r.bottom) / 2,
                };
            }
            let monitor = MonitorFromPoint(pointer, MONITOR_DEFAULTTONEAREST);
            let (mut dx, mut dy) = (LOGICAL_DPI as u32, LOGICAL_DPI as u32);
            // A failed DPI query leaves Windows' base 96-DPI scale; monitor
            // bounds still constrain the popup safely on older display stacks.
            let _ = GetDpiForMonitor(monitor, MDT_EFFECTIVE_DPI, &mut dx, &mut dy);
            let layout = self.read_monitor(monitor, dx)?;
            // The popup stays resident, so pick up an accent change made while it was hidden.
            match sill::palette::read_accent_ladder() {
                Ok(ladder) => {
                    let palette = style::Palette::from(&ladder);
                    if palette.tint != self.palette.tint {
                        // Forces set_scale to rebuild the glass sprite with the new tint.
                        self.scale = 0.0;
                    }
                    self.palette = palette;
                }
                Err(error) => log(&format!("show: accent read failed: {error:#}")),
            }
            self.set_scale(layout.scale)?;
            self.request_icons();
            self.show_origin = layout.origin;
        }
        self.animation = UISettings::new()
            .and_then(|u| u.AnimationsEnabled())
            .unwrap_or(false);
        self.slide = Spring::new(
            spring::FRAME,
            if self.animation {
                -spring::ENTRY_SLIDE_DIP * f64::from(self.scale)
            } else {
                0.0
            },
        );
        self.slide.target = 0.0;
        // Every show starts centered; a card opened later moves the popup aside again.
        self.shift = Spring::new(spring::MAKE_ROOM, 0.0);
        // Prime the shared spring by one frame so the first visible surface is nonzero.
        if self.animation {
            self.slide.step(spring::NOMINAL_FRAME_SECONDS);
        }
        // Solid from the first frame; only the slide animates (spring.rs, ENTRY_SLIDE_DIP).
        self.graphics()?.root.SetOpacity(1.0)?;
        self.size()?;
        self.dirty = true;
        self.draw()?;
        self.drawn_at = Instant::now();
        let hwnd = self.hwnd.0 as isize;
        let token = self.reveal_token;
        // Bounded, so a completion that never comes can't leave the popup hidden (`sill::commit`).
        sill::commit::after(&self.graphics()?.compositor, move |commit| {
            if let Some(line) = commit.note("show") {
                log(&line);
            }
            unsafe {
                if let Err(error) = PostMessageW(
                    Some(HWND(hwnd as *mut _)),
                    WM_REVEAL,
                    WPARAM(token as usize),
                    LPARAM(0),
                ) {
                    // A later show can retry; this completion owns no payload.
                    log(&format!("post prepared reveal: {error}"));
                }
            }
        });
        Ok(())
    }
    pub(super) fn reveal(&mut self, token: u64) -> Result<()> {
        if !self.revealing || token != self.reveal_token {
            return Ok(());
        }
        self.revealing = false;
        let mut open_trace = sill::latency::Motion::start("open", self.show_start);
        open_trace.mark_at("drawn", self.drawn_at);
        open_trace.mark("reveal");
        // The popup appears under a still pointer: its synthesized move isn't the user scrolling the list.
        sill::pointer::settle();
        // Shown and handed the keyboard while cloaked, so the time those take passes before the first visible frame
        // instead of holding it still: the window thread can't move the window until both return, and on a laptop
        // the popup sat at the slide's start pose for 100 to 117 ms on opens whose show took 99 and 124 ms, against
        // none on one that took 52 (60 fps recording and scout.log, 2026-11-17). `ShowWindow` alone takes 5 to 14 ms
        // on a desktop PC (`open_motion_ms`, `shown` minus `reveal`).
        surface::cloak(self.hwnd, true);
        unsafe {
            // ShowWindow returns previous visibility, not a failure indication.
            let _ = ShowWindow(self.hwnd, SW_SHOW);
        }
        open_trace.mark("shown");
        self.visible = true;
        let forward = bring_forward(self.hwnd);
        open_trace.mark("forward");
        if !forward {
            sill::latency::cancel(timed::HOTKEY);
            self.hide();
            surface::cloak(self.hwnd, false);
            log("show: Windows refused keyboard focus");
            return Ok(());
        }
        surface::cloak(self.hwnd, false);
        open_trace.mark("uncloaked");
        let started = self.show_start;
        let cold = self.cold_open;
        self.open_trace = Some(open_trace);
        self.wake();
        // The first frame, primed one step into the slide, is what just went on screen: the first tick moves on from
        // it rather than drawing it again (`FrameClock::start_from_now`).
        self.clock.start_from_now();
        let hwnd = self.hwnd.0 as isize;
        // This completion follows ShowWindow; the hidden preparation commit is not a visible frame.
        self.graphics()?
            .compositor
            .RequestCommitAsync()?
            .SetCompleted(&AsyncActionCompletedHandler::new(move |_, _| {
                if unsafe { IsWindowVisible(HWND(hwnd as *mut _)).as_bool() } {
                    sill::latency::finish(timed::HOTKEY);
                    log(&format!(
                        "show_to_first_frame_ms={:.3} cold={cold}",
                        started.elapsed().as_secs_f64() * 1000.0
                    ));
                }
                Ok(())
            }))?;
        Ok(())
    }
    /// Hidden, with no card, query, check, action, or card job under way, its graphics released, no kept search to
    /// lose, and the hook holding no key: a quiet restart loses nothing (`sill::recycle`).
    pub(super) fn idle_for_recycle(&mut self) -> bool {
        let closed_for = self.last_closed.map(|closed| closed.elapsed());
        let kept =
            !self.field.is_empty() && crate::config::restores(self.keep_search_seconds, closed_for);
        !self.visible
            && !self.revealing
            && !self.menu
            && self.deck.is_empty()
            && self.idle_deadline.is_none()
            && self.pending.is_none()
            && !self.exists_check.pending()
            && !self.action_worker.busy()
            && !preview_card::work_running()
            && !kept
            && !super::hotkey::key_claimed()
    }
    /// When the hidden search stops being kept (`keepSearchSeconds`), so the loop wakes then to ask about the quiet
    /// restart again: nothing else happens at that moment. None when no kept search runs out.
    pub(super) fn kept_search_ends(&self) -> Option<Instant> {
        let closed = self.last_closed?;
        if self.visible || self.field.is_empty() || self.keep_search_seconds <= 0 {
            return None;
        }
        let ends = closed + Duration::from_secs(self.keep_search_seconds as u64);
        (ends > Instant::now()).then_some(ends)
    }
    pub(super) fn hide(&mut self) {
        let was_up = self.visible || self.revealing;
        if was_up {
            self.last_closed = Some(Instant::now());
        }
        // An open card closes with its motion; the popup's own fade is shorter than the card's.
        self.close_preview_into(false);
        // Cards pinned beside the popup stop being a sidebar: they move and resize like Peep's from now on.
        self.deck.free_kept();
        // Closing the popup kills a content search's helper (plan, "Cancelling as the user types").
        if self.devices.active {
            self.leave_devices();
            self.field.clear();
        }
        self.content.hide();
        let media = self.removable.clear();
        if !media.is_empty() && self.searching_names() {
            // A retained query cannot reuse rows from an ejected drive.
            self.keep_path = self
                .selected_path()
                .filter(|path| !media.contains_drive(path));
            self.generation = self.worker.invalidate();
            self.rows.clear();
        }
        self.visible = false;
        self.revealing = false;
        self.reveal_token += 1;
        self.exit = None;
        // The hide leaves no frame to end a key or hover in flight (an Esc or Enter that closed it ends in a fade
        // that draws none), so drop every open measure, as Stash's panel does.
        sill::latency::cancel_all();
        sill::latency::flush();
        // A motion cut short by the hide has no settle time to log.
        self.open_trace = None;
        self.exit_trace = None;
        self.shift_trace = None;
        self.pressed = None;
        self.more_pressed = false;
        self.more_tip.reset();
        unsafe {
            // Release capture on hide as well as mouse-up; the user may switch apps mid-press.
            if GetCapture() == self.hwnd {
                // Hide can race a native capture cancellation; either way the popup stops accepting presses.
                let _ = ReleaseCapture();
            }
            // ShowWindow returns previous visibility, not a failure indication.
            let _ = ShowWindow(self.hwnd, SW_HIDE);
        }
        self.timer = false;
        self.raised = None;
        self.schedule_idle_release();
        if was_up {
            sill::shortcuts::used();
        }
    }
    pub(super) fn leave(&mut self) {
        self.close_preview();
        // The tooltip would outlast the fading popup it labels.
        self.more_tip.hide();
        if self.revealing {
            self.hide();
        } else if self.visible && self.exit.is_none() {
            if self.animation {
                self.exit = Some(0.0);
                self.exit_trace = Some(sill::latency::Motion::start("exit", Instant::now()));
                self.wake();
            } else {
                self.hide();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_popup(dir: &Path) -> Popup {
        let engine = Engine {
            ranker: scout::ranking::Ranker::for_home(r"C:\Example"),
            history: History::new(dir.join("picks.jsonl")),
            pool_size: 1,
            index: scout::index::default_index(),
        };
        let palette = style::Palette {
            tint: style::PRIMARY,
            rim: style::PRIMARY,
            accent: style::PRIMARY,
        };
        Popup::state(
            engine,
            Arc::new(Switch::new(scout::index::Backend::Everything)),
            Box::new(host::WindowState::new()),
            HWND::default(),
            palette,
        )
    }

    #[test]
    fn removable_drive_changes_leave_a_device_search_alone() {
        let dir = tempfile::tempdir().unwrap();
        let mut popup = test_popup(dir.path());
        popup.removable.enabled = true;
        popup.field.insert("device: *.jpg");
        popup.devices.active = true;
        popup.generation = 11;
        popup.pressed = Some(1);
        assert!(!popup.searching_names());
        popup.drives_changed();
        assert_eq!(popup.generation, 11);
        assert_eq!(popup.pressed, Some(1));
        assert!(!popup.removable.scanning());
        popup.leave_devices();
        popup.field.clear();
        popup.field.insert("report");
        assert!(popup.searching_names());
    }

    #[test]
    fn retained_search_survives_idle_release_then_expiration_resets_everything() {
        let dir = tempfile::tempdir().unwrap();
        let mut popup = test_popup(dir.path());
        let (completed_tx, completed_rx) = std::sync::mpsc::channel();
        popup.worker = QueryWorker::with_wake(
            Engine {
                ranker: scout::ranking::Ranker::for_home(r"C:\Example"),
                history: History::new(dir.path().join("picks.jsonl")),
                pool_size: 1,
                index: scout::index::default_index(),
            },
            move || {
                let _ = completed_tx.send(());
            },
        );
        popup.generation = popup.worker.submit("", RESULTS);
        completed_rx.recv_timeout(crate::UNHURRIED).unwrap();
        popup.tick().unwrap();
        assert_eq!(
            popup.worker.try_recv().unwrap().generation,
            popup.generation
        );
        popup.field.insert("example");
        popup.field.caret = 3;
        popup.rows = (0..12)
            .map(|i| Ranked {
                file: scout::Candidate {
                    path: format!(r"C:\Example\{i}.txt"),
                    name: format!("{i}.txt"),
                    modified: None,
                    attributes: 0,
                    run_count: 0,
                },
                score: Default::default(),
                line: None,
            })
            .collect();
        popup.selected = 10;
        popup.selection = Spring::new(spring::SNAP_Y, 10.0 * f64::from(ROW));
        popup.scroll = Spring::new(spring::SNAP_Y, 3.0 * f64::from(ROW));
        popup.generation = 42;
        popup.painted_generation = 42;
        popup.last_closed = Some(Instant::now());
        popup.discard_graphics();
        popup.prepare_search(crate::config::Config {
            search_removable: true,
            ..Default::default()
        });
        assert_eq!(popup.field.text, "example");
        assert_eq!(popup.field.caret, 3);
        assert_eq!(popup.rows.len(), 12);
        assert_eq!(popup.selected_path().as_deref(), Some(r"C:\Example\10.txt"));
        assert_eq!(popup.scroll.value, 3.0 * f64::from(ROW));
        assert_eq!(popup.selection.value, 10.0 * f64::from(ROW));
        popup.last_closed = Some(Instant::now() - Duration::from_secs(90));
        popup.prepare_search(crate::config::Config::default());
        assert!(popup.field.text.is_empty());
        assert!(popup.rows.is_empty());
        assert_eq!(popup.selected, 0);
        assert_eq!(popup.scroll.value, 0.0);
    }
}
