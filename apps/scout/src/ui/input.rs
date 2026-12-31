//! Keyboard, pointer, menus, and file actions.
use super::*;
use sill::{about, dropdown::Row};
use windows::Win32::UI::Input::KeyboardAndMouse::*;

// Scout's menu commands; zero is a row that picks nothing (a disabled line or a separator).
const MENU_OPEN: usize = 1;
const MENU_REVEAL: usize = 2;
const MENU_PREVIEW: usize = 3;
const MENU_COPY_FILE: usize = 4;
const MENU_COPY_PATH: usize = 5;
const MENU_STARTUP: usize = 10;
const MENU_QUIT: usize = 11;
const MENU_SETTINGS: usize = 12;
const MENU_OPEN_LOG: usize = 13;
const MENU_COPY_DIAGNOSTICS: usize = 14;
const MENU_SHORTCUTS: usize = 15;
const MENU_CLEAR_UNDO_HISTORY: usize = 16;
const MENU_OPEN_WITH: usize = 6;
const MENU_UPDATES: usize = 17;

/// Whether the daily update check is on (`sill::update`), stored in Scout's settings file.
pub(super) fn updates_on() -> bool {
    sill::update::enabled(crate::config::settings_path().as_deref())
}

/// Scout's name, version, and log for the More menu's About group.
fn about_items() -> about::About {
    about::About {
        app: "Scout",
        log: log_path().unwrap_or_default(),
    }
}

impl Popup {
    /// Shows `notice` as a failure on the notice line.
    fn set_failure(&mut self, notice: &str) {
        self.notice = notice.into();
        self.error = true;
        self.dirty = true;
    }
    pub(super) fn selected_path(&self) -> Option<String> {
        if self.devices.active
            || self.painted_generation != self.generation
            || self.pending.is_some()
        {
            return None;
        }
        self.rows.get(self.selected).map(|r| r.file.path.clone())
    }
    /// Starts `action` on the selected row's file (`action_on`).
    pub(super) fn action(&mut self, action: Action) -> Result<()> {
        if self.devices.active {
            return Ok(());
        }
        let Some(path) = self.selected_path() else {
            return Ok(());
        };
        self.action_on(action, path)
    }
    /// Starts `action` on `path` (Scout's string form of it, `names::from_os`). The disk and shell work runs on a
    /// worker; `finish_action` handles its reply. A key held down starts one action, not a queue of them.
    pub(super) fn action_on(&mut self, action: Action, path: String) -> Result<()> {
        if self.action_worker.busy() {
            return Ok(());
        }
        self.action_worker
            .start(action, path, self.field.query(), self.history.clone());
        unsafe {
            SetTimer(
                Some(self.hwnd),
                ACTION_TIMER,
                results::SEARCH_NOTICE_DELAY.as_millis() as u32,
                None,
            );
        }
        Ok(())
    }
    /// What happens when a file action's worker answers: the clipboard write for the copy actions, then the
    /// history pick's result (the worker recorded it) and the notice or hide. It runs even if Scout was hidden
    /// meanwhile (the launched app took the foreground), when it shows nothing.
    pub(super) fn finish_action(&mut self, reply: action_worker::Reply) {
        let action = reply.action;
        unsafe {
            // The one-shot timer may have fired and been removed already.
            let _ = KillTimer(Some(self.hwnd), ACTION_TIMER);
        }
        if self.notice == action.pending_label() {
            self.notice.clear();
            self.error = false;
            self.dirty = true;
        }
        let real_path = PathBuf::from(names::to_os(&reply.path));
        let path = real_path.as_path();
        let fail = |popup: &mut Self, notice: &str| {
            popup.notice = notice.into();
            popup.error = true;
            popup.dirty = true;
            log(notice);
        };
        match reply.result {
            Err(failed) => {
                log(&format!("file action: {}", failed.detail));
                fail(self, failed.notice);
                return;
            }
            Ok(actions::Done::NeedsClipboard) => {
                if let Err(error) = actions::copy(self.hwnd, action, path) {
                    log(&format!("file action: {error:#}"));
                    fail(self, action.clipboard_failure());
                    return;
                }
            }
            Ok(actions::Done::Finished) => {}
        }
        if let Err(error) = reply.picked {
            log(&format!("save recent choice: {error}"));
            self.notice = "Couldn't add this to your recent files".into();
            self.error = false;
            self.dirty = true;
            log(&self.notice);
            return;
        }
        if matches!(action, Action::EditSettings) {
            // Settings aren't a picked result and don't finish the current search.
            return;
        }
        if matches!(action, Action::CopyFile | Action::CopyPath) {
            self.notice = if matches!(action, Action::CopyFile) {
                "File copied"
            } else {
                preview_card::PATH_COPIED
            }
            .into();
            self.error = false;
            self.dirty = true;
        } else {
            if self.visible {
                self.hide();
            }
            // Open and Reveal finish the search, so the next open starts empty whatever keepSearchSeconds says
            // (chosen 2026-11-14). `restores` never keeps a search with no close time.
            self.last_closed = None;
        }
    }
    /// Shows More's tooltip below its button, over the popup.
    fn show_more_tip(&mut self) {
        let Some(graphics) = &self.graphics else {
            return;
        };
        let fill = more_fill();
        let room = self.host.room.get();
        let mut corner = POINT {
            x: room.side + (fill.left * self.scale).round() as i32,
            y: room.top + (fill.top * self.scale).round() as i32,
        };
        // SAFETY: the popup's own window and a stack point.
        if !unsafe { windows::Win32::Graphics::Gdi::ClientToScreen(self.hwnd, &mut corner) }
            .as_bool()
        {
            return;
        }
        let place = sill::tip::Place {
            anchor: sill::tip::Area {
                x: corner.x,
                y: corner.y,
                w: ((fill.right - fill.left) * self.scale).round() as i32,
                h: ((fill.bottom - fill.top) * self.scale).round() as i32,
            },
            side: sill::tip::Side::Below,
            scale: f64::from(self.scale),
            compositor: &graphics.compositor,
            device: &graphics.device,
        };
        if let Err(e) = self.more_tip.rest(MORE_TOOLTIP, place) {
            log(&format!("More tooltip: {e}"));
        }
    }
    pub(super) fn menu(&mut self, more: bool, anchor: Option<(f32, f32)>) -> Result<()> {
        if self.devices.active && !more {
            return Ok(());
        }
        // A menu opened by key over a resting pointer covers what the tooltip names.
        self.more_tip.hide();
        let startup_on = if more { startup::enabled() } else { false };
        // Read before the menu opens, so its line is the store as it is now.
        let undo_history = more.then(|| preview_card::undo_history::row(log));
        let version = about_items().label();
        // Each row with the command it runs.
        let mut rows: Vec<(usize, Row)> = Vec::new();
        if more {
            rows.extend([
                (
                    MENU_STARTUP,
                    Row::item("Start with Windows").checked(startup_on),
                ),
                (
                    MENU_UPDATES,
                    Row::item(sill::update::MENU_ITEM).checked(updates_on()),
                ),
                (MENU_SETTINGS, Row::item(about::EDIT_SETTINGS)),
                (MENU_SHORTCUTS, Row::item(sill::shortcuts::MENU_ITEM)),
                (MENU_OPEN_LOG, Row::item(about::OPEN_LOG)),
                (MENU_COPY_DIAGNOSTICS, Row::item(about::COPY_DIAGNOSTICS)),
                (0, Row::disabled(&version)),
            ]);
            if let Some(row) = &undo_history {
                rows.extend([
                    (0, Row::disabled(&row.line)),
                    (
                        MENU_CLEAR_UNDO_HISTORY,
                        Row::item(row.item).enabled(row.enabled),
                    ),
                ]);
            }
            rows.extend([(0, Row::Separator), (MENU_QUIT, Row::item("Quit Scout"))]);
        } else {
            for (id, title) in [
                (MENU_OPEN, "Open\tEnter"),
                (MENU_OPEN_WITH, "Open with…"),
                (MENU_REVEAL, "Show in folder\tCtrl+Enter"),
                (MENU_PREVIEW, "Preview\tTab"),
                (MENU_COPY_FILE, "Copy file\tCtrl+C"),
                (MENU_COPY_PATH, "Copy path\tCtrl+Shift+C"),
            ] {
                rows.push((id, Row::item(title)));
            }
        }
        // Without a pointer anchor (keyboard), open below the selected row.
        let mut point = match anchor {
            Some((x, y)) => POINT {
                x: (x * self.scale).round() as i32,
                y: (y * self.scale).round() as i32,
            },
            None => {
                let geometry = VisibleRows {
                    scroll: self.scroll.value as f32,
                };
                POINT {
                    x: (ROW_MENU_X * self.scale) as i32,
                    y: ((geometry.top(self.selected) + ROW) * self.scale) as i32,
                }
            }
        };
        // The point is from the popup's own corner; the window's client area starts the shadow's room before it.
        let room = self.host.room.get();
        point.x += room.side;
        point.y += room.top;
        ensure!(
            unsafe { windows::Win32::Graphics::Gdi::ClientToScreen(self.hwnd, &mut point) }
                .as_bool(),
            "Couldn't position the menu"
        );
        // The menu pumps window messages, but our event queue resumes only on return.
        // Settle the selection and stop periodic ticks before entering that nested loop.
        self.timer = false;
        self.slide.value = self.slide.target;
        self.slide.velocity = 0.0;
        self.shift.value = self.shift.target;
        self.shift.velocity = 0.0;
        self.selection.value = self.selection.target;
        self.selection.velocity = 0.0;
        self.exit = None;
        self.graphics()?.root.SetOpacity(1.0)?;
        self.size()?;
        self.draw()?;
        self.menu = true;
        self.host.menu_active.set(true);
        let generation = self.generation;
        let shown: Vec<Row> = rows.iter().map(|&(_, row)| row).collect();
        let picked = sill::dropdown::show(self.hwnd, (point.x, point.y), &shown);
        self.host.menu_active.set(false);
        self.menu = false;
        if self.visible {
            self.wake();
        }
        let chosen = picked
            .context("Couldn't open the menu")?
            .map_or(0, |index| rows[index].0);
        if generation != self.generation {
            return Ok(());
        }
        match chosen {
            MENU_OPEN => self.action(Action::Open)?,
            MENU_OPEN_WITH => self.action(Action::OpenWith)?,
            MENU_REVEAL => self.action(Action::Reveal)?,
            MENU_PREVIEW => self.preview_selected(),
            MENU_COPY_FILE => self.action(Action::CopyFile)?,
            MENU_COPY_PATH => self.action(Action::CopyPath)?,
            MENU_STARTUP => {
                if let Err(error) = startup::set(!startup_on) {
                    log(&format!("startup setting: {error:#}"));
                    self.notice = sill::startup::CHANGE_FAILED.into();
                    self.error = true;
                    self.dirty = true;
                }
            }
            MENU_UPDATES => {
                if let Err(error) = sill::update::toggle(crate::config::settings_path().as_deref())
                {
                    log(&format!("update check switch: {error}"));
                    self.notice = sill::update::TOGGLE_FAILED.into();
                    self.error = true;
                    self.dirty = true;
                }
            }
            MENU_SETTINGS => {
                let result = (|| -> Result<()> {
                    if self.action_worker.busy() {
                        log("edit settings: another action is still running");
                        self.notice = about::OPEN_SETTINGS_FAILED.into();
                        self.error = true;
                        self.dirty = true;
                        return Ok(());
                    }
                    let path = crate::config::settings_path().context("APPDATA is unavailable")?;
                    self.action_worker.start(
                        Action::EditSettings,
                        names::from_os(&path),
                        String::new(),
                        self.history.clone(),
                    );
                    unsafe {
                        SetTimer(
                            Some(self.hwnd),
                            ACTION_TIMER,
                            results::SEARCH_NOTICE_DELAY.as_millis() as u32,
                            None,
                        );
                    }
                    Ok(())
                })();
                if let Err(error) = result {
                    log(&format!("edit settings: {error:#}"));
                    self.notice = about::OPEN_SETTINGS_FAILED.into();
                    self.error = true;
                    self.dirty = true;
                }
            }
            MENU_SHORTCUTS => shortcuts::show(),
            MENU_OPEN_LOG => {
                // Explorer's own failure after this point reaches only the log: the launch thread can't touch the popup.
                let opened = about_items()
                    .open_log(|error| log(&format!("{}: {error}", about::OPEN_LOG_FAILED)));
                if let Err(error) = opened {
                    log(&format!("{}: {error}", about::OPEN_LOG_FAILED));
                    self.set_failure(about::OPEN_LOG_FAILED);
                }
            }
            MENU_COPY_DIAGNOSTICS => {
                match about::copy_text(self.hwnd, &about_items().diagnostics()) {
                    Ok(()) => {
                        self.notice = about::DIAGNOSTICS_COPIED.into();
                        self.error = false;
                        self.dirty = true;
                    }
                    Err(error) => {
                        log(&format!("{}: {error}", about::COPY_DIAGNOSTICS_FAILED));
                        self.set_failure(about::COPY_DIAGNOSTICS_FAILED);
                    }
                }
            }
            MENU_CLEAR_UNDO_HISTORY => {
                if let Some(row) = &undo_history
                    && let Some(Err(error)) = row.ask_and_run(self.hwnd, "Scout")
                {
                    log(&format!("clear undo history: {error}"));
                    self.set_failure(row.failed);
                }
            }
            MENU_QUIT => self.host.push(Event::Quit),
            _ => {}
        }
        if self.visible && !self.keeps_foreground() {
            self.leave();
        }
        Ok(())
    }
    pub(super) fn event(&mut self, event: Event) -> Result<bool> {
        // Posted input can outlive a hide. It must not act on an asleep popup.
        // A closing card outlives the popup's hide, so its timer event passes too, and so does a kept card's
        // input: it stays usable (its Close button, Alt+F4) until it closes, popup or not.
        if !self.visible
            && !self.revealing
            && !matches!(
                &event,
                Event::Quit
                    | Event::Show
                    | Event::Reveal(_)
                    | Event::Tick
                    | Event::PreviewTick
                    | Event::Kept(..)
            )
        {
            return Ok(true);
        }
        match event {
            Event::Quit => return Ok(false),
            Event::Show => self.open()?,
            Event::Reveal(token) => self.reveal(token)?,
            Event::Tick => self.tick()?,
            Event::DrivesChanged => self.drives_changed(),
            Event::DevicesChanged => self.device_change(),
            Event::DpiChanged(dpi) => self.dpi_changed(dpi)?,
            Event::Outside => self.leave(),
            Event::Deactivated => {
                if !self.menu && !self.keeps_foreground() {
                    self.leave();
                }
            }
            Event::Query(text) => {
                if self.visible && unsafe { GetForegroundWindow() } == self.hwnd {
                    self.field.clear();
                    self.field.insert(&text);
                    self.submit();
                }
            }
            // While the card's find box is open, typing goes to it (`deck::offer_key`, `deck::offer_char`).
            Event::Character(c) => {
                if !preview_card::deck::offer_char(self, c) {
                    sill::latency::expect(timed::TYPE);
                    self.field.insert(&c.to_string());
                    self.submit();
                }
            }
            Event::Space(insert) => {
                // Scout takes the Space key on keydown and drops its character, so the find box gets one here.
                if preview_card::deck::offer_key(
                    self,
                    peep_viewer::Key::new(VK_SPACE.0, false, insert),
                ) {
                    preview_card::deck::offer_char(self, ' ');
                } else if insert || !self.field.query().is_empty() {
                    self.field.insert(" ");
                    self.submit();
                } else {
                    self.toggle_preview();
                }
            }
            Event::Key(key, ctrl, shift)
                if preview_card::deck::offer_key(self, peep_viewer::Key::new(key, ctrl, shift)) => {
            }
            Event::Key(key, ctrl, shift) => {
                sill::latency::expect(timed::KEY);
                let before = self.field.clone();
                let before_folder = self.browse.path.clone();
                let mut restore = None;
                match VIRTUAL_KEY(key) {
                    VK_ESCAPE => match preview_control::escape_step(
                        self.preview_open(),
                        self.field.is_empty(),
                        self.browse.path.is_some(),
                    ) {
                        preview_control::EscapeStep::ClosePreview => self.close_preview(),
                        preview_control::EscapeStep::LeaveFolder => {
                            restore = self.browse.leave(&mut self.field)
                        }
                        preview_control::EscapeStep::ClearSearch => self.field.clear(),
                        preview_control::EscapeStep::HidePopup => self.leave(),
                    },
                    // A name search with no results offers to search inside files instead.
                    VK_RETURN if !ctrl && self.content_offer().is_some() => {
                        self.accept_content_offer()
                    }
                    VK_RETURN => self.action(if ctrl { Action::Reveal } else { Action::Open })?,
                    VK_UP => self.select(self.selected.saturating_sub(1)),
                    VK_DOWN => {
                        self.select((self.selected + 1).min(self.rows.len().saturating_sub(1)))
                    }
                    VK_PRIOR => self.select(self.selected.saturating_sub(ROWS - 1)),
                    VK_NEXT => self.select(self.selected + ROWS - 1),
                    VK_HOME if home_end_move_selection(self.field.is_empty(), ctrl, shift) => {
                        self.select(0)
                    }
                    VK_END if home_end_move_selection(self.field.is_empty(), ctrl, shift) => {
                        self.select(usize::MAX)
                    }
                    VK_HOME => self.field.home(),
                    VK_END => self.field.end(),
                    VK_LEFT
                        if browse::leaves(
                            &self.field,
                            self.browse.path.is_some(),
                            ctrl || shift,
                        ) =>
                    {
                        restore = self.browse.leave(&mut self.field);
                    }
                    VK_LEFT => self.field.left(ctrl),
                    VK_RIGHT
                        if browse::enters(
                            &self.field,
                            self.selected_path().is_some()
                                && self.rows.get(self.selected).is_some_and(|row| {
                                    row.file.attributes & scout::DIRECTORY_ATTRIBUTE != 0
                                }),
                            ctrl || shift,
                        ) =>
                    {
                        let path = PathBuf::from(names::to_os(&self.rows[self.selected].file.path));
                        self.browse.enter(
                            path,
                            &mut self.field,
                            browse::Position {
                                selected: self.selected,
                                scroll: self.scroll.target,
                            },
                        );
                    }
                    VK_RIGHT => self.field.right(ctrl),
                    VK_BACK
                        if self.browse.path.is_some()
                            && self.field.caret == 0
                            && !self.field.all =>
                    {
                        self.browse.remove(&mut self.field);
                    }
                    VK_BACK => self.field.backspace(ctrl),
                    VK_DELETE => self.field.delete(ctrl),
                    VK_A if ctrl => self.field.select_all(),
                    VK_C if ctrl => self.action(if shift {
                        Action::CopyPath
                    } else {
                        Action::CopyFile
                    })?,
                    VK_V if ctrl => match actions::read_text(self.hwnd) {
                        Ok(Some(text)) => self.field.insert(&text),
                        Ok(None) => {}
                        Err(error) => {
                            log(&format!("paste: {error:#}"));
                            self.notice = "Couldn't paste into search".into();
                            self.error = true;
                        }
                    },
                    VK_APPS => self.menu(false, None)?,
                    VK_F10 if shift => self.menu(false, None)?,
                    VK_F5 if self.devices.active => self.refresh_devices(),
                    VK_TAB => self.toggle_preview(),
                    VK_M if ctrl => self.menu(true, Some(MORE_MENU_ANCHOR))?,
                    _ => {}
                }
                if before.content() != self.field.content()
                    || before.has_context() != self.field.has_context()
                    || before_folder != self.browse.path
                {
                    self.submit();
                    self.restore_position = restore;
                } else {
                    self.dirty = true;
                }
            }
            Event::Wheel(delta) => {
                // Windows' default is three lines per wheel notch if the setting cannot be read.
                const DEFAULT_WHEEL_LINES: u32 = 3;
                let mut lines = DEFAULT_WHEEL_LINES;
                unsafe {
                    // Keep the documented default initialized above if the setting cannot be read.
                    let _ = SystemParametersInfoW(
                        SPI_GETWHEELSCROLLLINES,
                        0,
                        Some((&raw mut lines).cast()),
                        SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
                    );
                }
                // Touchpads send fractions of a notch; each counts for its share. The setting
                // can be "one page" (u32::MAX), which is a list's worth here.
                let target = wheel_target(delta, lines, self.scroll.target, self.max_scroll());
                self.scroll_to(target);
                let hover = self.row_at(self.mouse.0, self.mouse.1);
                if hover != self.hover {
                    self.hover = hover;
                    self.dirty = true;
                    sill::latency::expect(timed::HOVER);
                }
            }
            Event::Move(x, y, moved) => {
                // Windows also sends a move when the window changes under a still pointer.
                self.mouse = (x, y);
                if moved && (TOP..TOP + LIST).contains(&y) {
                    self.show_indicator();
                }
                let hover = self.row_at(x, y);
                let more = more_hit(x, y);
                // Every move off More is a leave for its tooltip, even with `more_hover` already clear
                // (`sill::tip::Hover::moved`).
                self.more_tip.moved(more);
                if hover != self.hover || more != self.more_hover {
                    self.hover = hover;
                    self.more_hover = more;
                    self.dirty = true;
                    sill::latency::expect(timed::HOVER);
                }
            }
            Event::Rest => {
                if self.more_hover {
                    self.show_more_tip();
                }
            }
            Event::Leave => {
                self.more_tip.leave();
                self.hover = None;
                self.more_hover = false;
                self.dirty = true;
            }
            Event::Click(x, y) => {
                // The offer to search inside files stands where row 0 would, so a press on it is row 0's.
                self.pressed = self
                    .row_at(x, y)
                    .or_else(|| self.offer_at(x, y).then_some(0));
                self.more_pressed = more_hit(x, y);
                if self.more_pressed {
                    self.more_tip.press();
                }
                if let Some(i) = self.pressed {
                    self.select(i);
                }
                if self.pressed.is_some() || self.more_pressed {
                    sill::latency::expect(timed::PRESS);
                }
                if input_hit(x, y) {
                    // A click in the search box takes the keyboard back from the card's find box, which would
                    // otherwise keep taking every character typed (`deck::offer_char`).
                    self.preview_leave_text_field();
                    self.place_caret(x)?;
                }
                self.dirty = true;
            }
            Event::CancelPress => {
                self.pressed = None;
                self.more_pressed = false;
                if self.devices.active {
                    self.drain_devices();
                }
                self.dirty = true;
            }
            Event::Release(x, y) => {
                let pressed = self.pressed.take();
                let more = std::mem::take(&mut self.more_pressed);
                if more && more_hit(x, y) {
                    self.menu(true, Some(MORE_MENU_ANCHOR))?;
                } else if pressed.is_some() && pressed == self.row_at(x, y) {
                    self.action(Action::Open)?;
                } else if pressed == Some(0) && self.offer_at(x, y) {
                    self.accept_content_offer();
                    self.submit();
                }
                if self.devices.active {
                    self.drain_devices();
                }
                self.dirty = true;
            }
            Event::Context(anchor) => match anchor {
                None if self.selected_path().is_some() => self.menu(false, None)?,
                Some((x, y)) => {
                    if let Some(i) = self.row_at(x, y) {
                        self.select(i);
                        self.menu(false, Some((x, y)))?;
                    }
                }
                _ => {}
            },
            Event::PreviewReveal(token) => self.preview_reveal(token),
            Event::PreviewTick => self.arm_preview(),
            Event::Card(input) => {
                preview_card::deck::input(self, preview_card::Slot::Current, input)
            }
            Event::Kept(id, input) => {
                preview_card::deck::input(self, preview_card::Slot::Kept(id), input)
            }
        }
        // The card follows the selection once per burst of input, so a held arrow key doesn't open a card per row.
        if self.host.is_drained() {
            self.sync_preview();
        }
        let lent = self.preview_has_text_field();
        if lent != self.caret_lent {
            self.caret_lent = lent;
            self.dirty = true;
        }
        if self.dirty && (self.visible || self.revealing) {
            self.size()?;
            self.draw()?;
        }
        self.dump_diagnostics();
        Ok(true)
    }
    pub(super) fn dump_diagnostics(&self) {
        if self.devices.active {
            return;
        }
        if std::env::var_os("SCOUT_DIAGNOSTICS").as_deref() != Some(std::ffi::OsStr::new("1")) {
            return;
        }
        let Some(root) = std::env::var_os("LOCALAPPDATA") else {
            return;
        };
        let state = serde_json::json!({
            "visible": self.visible, "query": self.field.query(),
            "graphics_resident": self.graphics.is_some(),
            "generation": self.generation, "painted_generation": self.painted_generation,
            "selected": self.selected, "pending": self.pending.is_some(),
            "rows": self.rows.iter().map(|r| &r.file.path).collect::<Vec<_>>(),
            // A content search's matching line per row (null for a name row), for the content journey.
            "lines": self.rows.iter().map(|r| r.line.as_ref().map(|l| &l.text)).collect::<Vec<_>>(),
            "notice": self.notice,
        });
        // Diagnostics deliberately add I/O after draw submission, and remain off by default.
        match serde_json::to_vec_pretty(&state) {
            Ok(bytes) => {
                if let Err(error) =
                    std::fs::write(PathBuf::from(root).join("Scout/debug.json"), bytes)
                {
                    log(&format!("write diagnostics: {error}"));
                }
            }
            Err(error) => log(&format!("serialize diagnostics: {error}")),
        }
    }
    /// Each chip's label (`pdf` and `today` are two chips, `ChipField::chips`), laid out like the query text so
    /// they share a baseline.
    pub(super) fn chip_labels(&self) -> Result<Vec<IDWriteTextLayout>> {
        let text = &self.graphics()?.text;
        self.field
            .chips()
            .into_iter()
            .map(|word| text.layout(word, &text.body, TEXT_MEASURE_WIDTH, SEARCH))
            .collect()
    }
    /// The text after the chip, its offset from the input's left edge (the chip and its gap, or 0),
    /// and how far the line scrolls to keep the caret in view.
    pub(super) fn query_layout(&self) -> Result<(IDWriteTextLayout, f32, f32)> {
        let text = &self.graphics()?.text;
        let layout = text.layout(&self.field.text, &text.body, TEXT_MEASURE_WIDTH, SEARCH)?;
        let widths = self
            .chip_labels()?
            .iter()
            .map(chips::label_width)
            .collect::<windows::core::Result<Vec<f32>>>()?;
        let origin = chips::row_origin(&widths);
        let (mut x, mut y) = (0.0, 0.0);
        let mut m = DWRITE_HIT_TEST_METRICS::default();
        unsafe {
            layout.HitTestTextPosition(self.field.caret_utf16(), false, &mut x, &mut y, &mut m)?;
        }
        let shift = (origin + x - (INPUT_RIGHT - INPUT_LEFT - CARET_MARGIN)).max(0.0);
        Ok((layout, origin, shift))
    }
    pub(super) fn place_caret(&mut self, x: f32) -> Result<()> {
        let (layout, origin, shift) = self.query_layout()?;
        let (mut trailing, mut inside) = (false.into(), false.into());
        let mut hit = DWRITE_HIT_TEST_METRICS::default();
        unsafe {
            layout.HitTestPoint(
                // A click on the chip lands left of the text, so DirectWrite clamps it to position 0.
                x - INPUT_LEFT + shift - origin,
                SEARCH / 2.0,
                &mut trailing,
                &mut inside,
                &mut hit,
            )?;
        }
        let utf16 = hit.textPosition + if trailing.as_bool() { hit.length } else { 0 };
        let mut units = 0;
        self.field.caret = self.field.text.len();
        for (index, c) in self.field.text.char_indices() {
            if units >= utf16 {
                self.field.caret = index;
                break;
            }
            units += c.len_utf16() as u32;
        }
        self.field.all = false;
        self.dirty = true;
        Ok(())
    }
}

/// Home and End go to the first and last result when the search box is empty or Ctrl is held, as in Stash;
/// otherwise they move the text cursor. Shift keeps the text cursor's behavior.
fn home_end_move_selection(empty: bool, ctrl: bool, shift: bool) -> bool {
    (empty || ctrl) && !shift
}
fn wheel_target(delta: f32, lines: u32, target: f64, max_scroll: f64) -> f64 {
    (target - f64::from(delta) / f64::from(WHEEL_DELTA) * wheel_rows(lines) * f64::from(ROW))
        .clamp(0.0, max_scroll)
}

/// SPI_GETWHEELSCROLLLINES uses UINT_MAX for one page; other values are
/// literal line counts, including zero and values larger than the viewport.
fn wheel_rows(lines: u32) -> f64 {
    if lines == u32::MAX {
        ROWS as f64
    } else {
        f64::from(lines)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn home_and_end_pick_a_result_when_the_box_is_empty_or_ctrl_is_held() {
        assert!(home_end_move_selection(true, false, false));
        assert!(home_end_move_selection(false, true, false));
        // With text they move the text cursor; Shift keeps its old effect on the text.
        assert!(!home_end_move_selection(false, false, false));
        assert!(!home_end_move_selection(true, false, true));
        assert!(!home_end_move_selection(false, true, true));
    }
    #[test]
    fn wheel_target_preserves_signed_fractional_notches_and_clamps_bounds() {
        let row = f64::from(ROW);
        assert_eq!(wheel_target(-60.0, 3, 0.0, 20.0 * row), 1.5 * row);
        assert_eq!(wheel_target(60.0, 3, 4.0 * row, 20.0 * row), 2.5 * row);
        assert_eq!(
            wheel_target(-120.0, u32::MAX, 0.0, 20.0 * row),
            ROWS as f64 * row
        );
        assert_eq!(wheel_target(120.0, 3, row, 20.0 * row), 0.0);
        assert_eq!(wheel_target(-120.0, 3, 19.0 * row, 20.0 * row), 20.0 * row);
        assert_eq!(wheel_target(-120.0, 0, row, 20.0 * row), row);
    }
    #[test]
    fn wheel_preference_keeps_large_counts_and_page_mode() {
        assert_eq!(wheel_rows(0), 0.0);
        assert_eq!(wheel_rows(3), 3.0);
        assert_eq!(wheel_rows(12), 12.0);
        assert_eq!(wheel_rows(u32::MAX), ROWS as f64);
    }
}
