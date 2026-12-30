//! Queued native input, card commands, and hover state.
use super::*;

// Private TrackPopupMenu command IDs; zero is reserved for cancellation.
const MENU_MUTE: u32 = 1;
const MENU_NATIVE: u32 = 2;
const MENU_CENTER: u32 = 3;

impl Host {
    pub fn take_actions(&mut self) -> Vec<Action> {
        let inputs = INPUT.with(|q| std::mem::take(&mut *q.borrow_mut()));
        for input in inputs {
            if let Err(e) = self.input(input) {
                crate::platform::paths::log(&format!("card input: {e}"));
            }
        }
        if self.check_hover() {
            self.wake_frame();
        }
        std::mem::take(&mut self.actions)
            .into_iter()
            .filter_map(plan::overflow_action)
            .collect()
    }
    pub(super) fn input(&mut self, input: Input) -> Result<()> {
        if input.message == accessibility::INVOKE {
            let mut dismissed = false;
            if input.invocation == Some(Invocation::Copy) {
                if self.slots.get(input.index).is_some_and(|slot| {
                    slot.exit.is_none() && slot.copy_target.accepts(input.generation)
                }) {
                    self.copy_code(input.index);
                }
                return Ok(());
            }
            if let Some(slot) = self.slots.get(input.index)
                && let Some(key) = slot.key
                && slot.exit.is_none()
            {
                if input.part == Part::Chip && slot.dismiss_button.accepts(input.generation) {
                    self.actions.push(Action::Dismiss(key.card, key.notice));
                    dismissed = true;
                } else if input.part == Part::Card && slot.expand_zone.accepts(input.generation) {
                    self.actions.push(Action::Expand(key.card));
                }
            }
            if input.part == Part::Chip && !dismissed {
                let reason = match self.slots.get(input.index) {
                    None => "slot no longer exists",
                    Some(slot) if slot.key.is_none() => "slot has no card",
                    Some(slot) if slot.exit.is_some() => "card is exiting",
                    Some(_) => "button unavailable or stale accessibility generation",
                };
                super::super::paths::log(&format!("close chip ignored: {reason}"));
            }
            return Ok(());
        }
        if input.message == WM_MOUSEHOVER {
            // Only the chip asks for hover messages (`native_windows.rs`), for its tooltip.
            if input.part == Part::Chip {
                self.chip_rest(input.index);
            }
            return Ok(());
        }
        if input.part == Part::Gap {
            // A plain move over the gap only matters for hover, which take_actions checks.
            if input.message != WM_MOUSEMOVE {
                self.wake_frame();
            }
            return Ok(());
        }
        if input.part == Part::Chip && matches!(input.message, WM_MBUTTONDOWN | WM_RBUTTONUP) {
            return Ok(());
        }
        let index = input.index;
        let Some(key) = self.slots.get(index).and_then(|s| s.key) else {
            if input.part == Part::Chip && input.message == WM_LBUTTONUP {
                super::super::paths::log("close chip ignored: slot has no card");
            }
            return Ok(());
        };
        if self.slots[index].exit.is_some() {
            if input.part == Part::Chip && input.message == WM_LBUTTONUP {
                super::super::paths::log("close chip ignored: card is exiting");
            }
            return Ok(());
        }
        match input.message {
            WM_LBUTTONDOWN => {
                let slot = &mut self.slots[index];
                if input.part == Part::Chip {
                    slot.chip.press();
                }
                slot.down = Some((input.point, input.part));
                slot.pressed = true;
                slot.copy_pressed = input.part == Part::Card
                    && slot.copy_rect.is_some_and(|r| contains(r, input.point));
                slot.last_move = input.time;
                slot.drag_offset = 0.;
                slot.velocity = 0.;
            }
            WM_MOUSEMOVE => {
                let slot = &mut self.slots[index];
                // The "+N more" row is a button, not a notification: it doesn't swipe away.
                if let Some((start, part)) = slot.down
                    && !matches!(part, Part::Chip | Part::Gap)
                    && !slot.copy_pressed
                    && key.card != plan::OVERFLOW_CARD_ID
                {
                    let dx = input.point.x - start.x;
                    let dy = input.point.y - start.y;
                    let threshold = unsafe { GetSystemMetrics(SM_CXDRAG) };
                    if !slot.dragging && should_begin_swipe(dx, dy, threshold) {
                        slot.dragging = true;
                        slot.chip.hide();
                        slot.chip_opacity = 0.;
                    }
                    if slot.dragging {
                        let offset = if dx >= 0 {
                            dx as f64
                        } else {
                            motion::rubber_band(dx as f64, motion::RUBBER_BAND_DIP * self.scale)
                        };
                        let seconds = input.time.duration_since(slot.last_move).as_secs_f64();
                        if seconds > 0. {
                            let smoothing =
                                1. - (-seconds / motion::SWIPE_VELOCITY_SMOOTHING_SECONDS).exp();
                            slot.velocity +=
                                ((offset - slot.drag_offset) / seconds - slot.velocity) * smoothing;
                        }
                        slot.drag_offset = offset;
                        slot.last_move = input.time;
                        if let Some(rect) = slot.rect {
                            slot.x.snap(rect.x as f64 + offset);
                        }
                    }
                }
            }
            WM_LBUTTONUP | WM_CAPTURECHANGED => {
                // Capture is acquired only on button-down, never handed off mid-drag.
                // Losing it cancels the gesture even if the physical button stays down.
                let slot = &mut self.slots[index];
                let down = slot.down.take();
                slot.pressed = false;
                let on_copy = std::mem::take(&mut slot.copy_pressed);
                if slot.dragging {
                    slot.dragging = false;
                    // A drag sets rect before it starts; if teardown cleared it, cancel.
                    let Some(rect) = slot.rect else {
                        self.request_frame();
                        return Ok(());
                    };
                    let idle = input.time.duration_since(slot.last_move).as_secs_f64();
                    let velocity =
                        slot.velocity * (-idle / motion::SWIPE_VELOCITY_SMOOTHING_SECONDS).exp();
                    let offset = slot.x.value - rect.x as f64;
                    // `velocity` is in pixels per second; swipe_completes takes pixels per ms.
                    const MS_PER_SECOND: f64 = 1000.;
                    let complete = input.message == WM_LBUTTONUP
                        && motion::swipe_completes(
                            offset,
                            rect.width as f64,
                            velocity / MS_PER_SECOND,
                        );
                    if complete {
                        self.exit(
                            index,
                            velocity,
                            Some(
                                (rect.right() as f64)
                                    + (motion::ENTRY_SLIDE_DIP * self.scale).round_ties_even(),
                            ),
                            Tier::User,
                        );
                        self.actions.push(Action::Dismiss(key.card, key.notice));
                    } else {
                        slot.settling = true;
                        slot.x.set_spec(if offset < 0. {
                            motion::STRETCH
                        } else {
                            motion::SWIPE_BACK
                        });
                        slot.x.target = rect.x as f64;
                        slot.x.velocity = velocity;
                    }
                } else if input.part == Part::Chip || down.is_some_and(|(_, p)| p == Part::Chip) {
                    match chip_release(
                        down.map(|(_, p)| p),
                        input.message,
                        slot.chip_rect,
                        input.point,
                    ) {
                        Ok(()) => {
                            super::super::paths::log(&format!(
                                "close chip: dismiss card {}, notice {:?}",
                                key.card, key.notice
                            ));
                            self.actions.push(Action::Dismiss(key.card, key.notice));
                        }
                        Err(reason) if input.message == WM_LBUTTONUP || down.is_some() => {
                            super::super::paths::log(&format!(
                                "close chip ignored: {reason} (card {}, notice {:?})",
                                key.card, key.notice
                            ));
                        }
                        Err(_) => {}
                    }
                } else if on_copy {
                    // Only a release on the button acts, and never on the card behind it.
                    if input.message == WM_LBUTTONUP
                        && slot.copy_rect.is_some_and(|r| contains(r, input.point))
                    {
                        self.copy_code(index);
                    }
                } else if let Some((_, part)) = down
                    && input.message == WM_LBUTTONUP
                    && self.slots[index].contains(input.point)
                    && part != Part::Gap
                {
                    if part == Part::Sheet || self.slots[index].zone {
                        self.actions.push(Action::Expand(key.card));
                    } else {
                        self.actions.push(Action::Activate(key.card, key.notice));
                    }
                }
            }
            WM_MBUTTONDOWN => self.actions.push(Action::Dismiss(key.card, key.notice)),
            // The card menu acts on one app; the "+N more" row has none.
            WM_RBUTTONUP if key.card != plan::OVERFLOW_CARD_ID => {
                self.menu_open = true;
                self.check_hover();
                let chosen = (|| -> Result<i32> {
                    let menu = crate::platform::tray::PopupMenu::new()?;
                    unsafe {
                        AppendMenuW(menu.0, MF_STRING, MENU_MUTE as usize, w!("Mute 1 hour"))?;
                        AppendMenuW(
                            menu.0,
                            MF_STRING,
                            MENU_NATIVE as usize,
                            w!("Let Windows handle this app"),
                        )?;
                        AppendMenuW(
                            menu.0,
                            MF_STRING,
                            MENU_CENTER as usize,
                            w!("Open Notification Center"),
                        )?;
                        sill::menu::force_dark_menus();
                        // Best effort: without foreground the menu still opens but may not
                        // close on an outside click (the TrackPopupMenu caveat).
                        let _ = SetForegroundWindow(self.host);
                        let result = TrackPopupMenuEx(
                            menu.0,
                            TPM_RETURNCMD.0 | TPM_NONOTIFY.0 | TPM_RIGHTBUTTON.0,
                            input.point.x,
                            input.point.y,
                            self.host,
                            None,
                        )
                        .0;
                        Ok(result)
                    }
                })();
                self.menu_open = false;
                let command = match chosen? as u32 {
                    MENU_MUTE => Some(Command::Mute),
                    MENU_NATIVE => Some(Command::Native),
                    MENU_CENTER => Some(Command::Center),
                    _ => None,
                };
                if let Some(c) = command {
                    self.actions.push(Action::Command(key.card, c));
                }
            }
            _ => {}
        }
        // Each frame's SetWindowPos makes Windows send a synthetic WM_MOUSEMOVE to the
        // card under a still pointer. A plain move changes only hover state, which
        // take_actions checks next and wakes a frame for if it changed.
        let dragging = self
            .slots
            .get(index)
            .is_some_and(|s| s.down.is_some() || s.dragging);
        if input.message != WM_MOUSEMOVE || dragging {
            self.wake_frame();
        }
        Ok(())
    }
    /// Copies the card's one-time code and shows the result on the button. The card stays, its app isn't opened,
    /// and nothing that could be logged carries the code.
    fn copy_code(&mut self, index: usize) {
        let Some(slot) = self.slots.get_mut(index) else {
            return;
        };
        let Some(button) = slot.popup.copy_button() else {
            return;
        };
        let outcome = copy_button::copy(self.host, &button.code);
        slot.copy_result = Some((
            outcome,
            crate::platform::paths::now() + copy_button::RESULT_MS,
        ));
        slot.copy_target.announce(outcome.label());
        self.wake_frame();
    }
    /// The pointer rested on slot `index`'s chip: its tooltip shows, unless the card is going or being dragged.
    fn chip_rest(&mut self, index: usize) {
        let Some(device) = &self.device else { return };
        let Some(slot) = self.slots.get_mut(index) else {
            return;
        };
        let Some(rect) = slot.chip_rect else { return };
        if slot.key.is_none() || slot.exit.is_some() || slot.dragging || slot.pressed {
            return;
        }
        if let Err(e) = slot.chip.rest(rect, self.scale, &self.compositor, device) {
            crate::platform::paths::log(&format!("close chip tooltip: {e}"));
        }
    }
    /// Updates hover targets from the pointer; returns whether any of them changed.
    pub(super) fn check_hover(&mut self) -> bool {
        let before = self.hover_state();
        let mut point = POINT::default();
        unsafe {
            // Fails only off the input desktop (lock or UAC screen); the point stays at
            // the origin, where no card sits, so that reads as not hovering.
            let _ = GetCursorPos(&mut point);
        }
        let hovered = self.menu_open || self.slots.iter().any(|s| s.contains(point) || s.busy());
        if hovered != self.hover {
            self.hover = hovered;
            unsafe {
                // Fails only when the controller is gone (shutdown) or its 10,000-message
                // queue is full; neither happens while cards are live.
                let _ = PostMessageW(
                    Some(self.host),
                    crate::platform::messages::controller::HOVER,
                    WPARAM(hovered as usize),
                    LPARAM(0),
                );
            }
        }
        for slot in &mut self.slots {
            slot.hover = slot.contains(point);
            let chip_over = slot.chip_rect.is_some_and(|r| contains(r, point));
            if slot.chip_over && !chip_over {
                slot.chip.leave();
            }
            slot.chip_over = chip_over;
            slot.copy_over = slot.hover && slot.copy_rect.is_some_and(|r| contains(r, point));
            slot.zone = slot.stack > 0
                && !slot.copy_over
                && (slot
                    .sheet_rects
                    .into_iter()
                    .flatten()
                    .any(|r| contains(r, point))
                    || slot.visible.is_some_and(|r| {
                        contains(r, point) && contains(placement::expand_zone(r, self.scale), point)
                    }));
            slot.body_pressed = !slot.zone
                && slot.pressed
                && !slot.copy_pressed
                && slot
                    .down
                    .is_some_and(|(_, part)| matches!(part, Part::Card | Part::Strip));
            // The spring carries hover only; a press shows at once (`body_pressed`, painted in `frame.rs`).
            // Over the copy button the card stands down, since a click there doesn't open it.
            slot.overlay.target = if slot.hover && !slot.zone && !slot.copy_over {
                motion::HOVER_OVERLAY
            } else {
                0.
            };
            // The chip's press shows until the release, even with the pointer moved off, as every button's does
            // (`sill::button::State::of`). As for the body, the spring carries hover only.
            slot.chip_pressed =
                slot.pressed && slot.down.is_some_and(|(_, part)| part == Part::Chip);
            slot.chip_fill.target = if slot.chip_over {
                motion::CHIP_HOVER_OVERLAY
            } else {
                0.
            };
            // The "+N more" row can't be dismissed, so it has no close chip.
            let want = slot.hover
                && !slot.busy()
                && slot.exit.is_none()
                && slot.fold.is_none()
                && slot.key.is_none_or(|k| k.card != plan::OVERFLOW_CARD_ID);
            if want != slot.chip_wanted {
                slot.chip_wanted = want;
                slot.chip_idle = 0.;
            }
            slot.zone_pressed = slot.zone && slot.pressed;
        }
        if !hovered && self.deferred {
            // The next show() applies again and reports its error to the controller.
            if let Err(error) = self.apply() {
                crate::platform::paths::log(&format!("deferred layout after hover: {error}"));
            }
        }
        before != self.hover_state()
    }
    /// Everything check_hover sets that a frame draws.
    fn hover_state(&self) -> HoverState {
        let slots = self
            .slots
            .iter()
            .map(|s| {
                (
                    [
                        s.hover,
                        s.body_pressed,
                        s.zone_pressed,
                        s.chip_pressed,
                        s.chip_over,
                        s.zone,
                        s.chip_wanted,
                        s.copy_over,
                        s.copy_pressed,
                    ],
                    [s.overlay.target.to_bits(), s.chip_fill.target.to_bits()],
                )
            })
            .collect();
        (self.hover, slots)
    }
}

/// Host hover, then per slot: hover, body_pressed, zone_pressed, chip_pressed, chip_over, zone, chip_wanted,
/// copy_over, and copy_pressed; and the bits of the overlay and chip-fill targets.
type HoverState = (bool, Vec<([bool; 9], [u64; 2])>);

/// `down.take()` consumes a press on either release or capture loss. The normal
/// native order is down, up, capture-changed; capture loss before up cancels it.
fn chip_release(
    down: Option<Part>,
    message: u32,
    rect: Option<PixelRect>,
    point: POINT,
) -> std::result::Result<(), &'static str> {
    if message == WM_CAPTURECHANGED {
        return Err("pointer capture lost");
    }
    if down != Some(Part::Chip) {
        return Err("no matching chip press");
    }
    let Some(rect) = rect else {
        return Err("chip is hidden");
    };
    if !contains(rect, point) {
        return Err("released outside chip");
    }
    Ok(())
}

/// A press becomes a swipe once it travels the system drag width (SM_CXDRAG, physical
/// pixels) sideways and at least as far sideways as vertically; mostly vertical motion
/// never swipes. Either direction starts it: leftward drags rubber-band.
fn should_begin_swipe(dx: i32, dy: i32, threshold: i32) -> bool {
    dx.abs() >= threshold && dx.abs() >= dy.abs()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn chip_press_release_and_capture_loss_pair_once_and_hit_the_overhang() {
        // A chip straddles the card's top-right corner; its own rect is the target.
        let rect = Some(PixelRect::new(90, 0, 20, 20));
        let point = POINT { x: 105, y: 5 };
        let mut down = Some(Part::Chip);
        assert_eq!(chip_release(down.take(), WM_LBUTTONUP, rect, point), Ok(()));
        assert_eq!(
            chip_release(down.take(), WM_CAPTURECHANGED, rect, point),
            Err("pointer capture lost")
        );
        assert_eq!(
            chip_release(down.take(), WM_LBUTTONUP, rect, point),
            Err("no matching chip press")
        );
        down = Some(Part::Chip);
        assert_eq!(
            chip_release(down.take(), WM_CAPTURECHANGED, rect, point),
            Err("pointer capture lost")
        );
        assert_eq!(
            chip_release(down.take(), WM_LBUTTONUP, rect, point),
            Err("no matching chip press")
        );
        assert_eq!(
            chip_release(Some(Part::Card), WM_LBUTTONUP, rect, point),
            Err("no matching chip press")
        );
        assert_eq!(
            chip_release(Some(Part::Chip), WM_LBUTTONUP, None, point),
            Err("chip is hidden")
        );
        for point in [
            POINT { x: 89, y: 5 },
            POINT { x: 110, y: 5 },
            POINT { x: 105, y: 20 },
        ] {
            assert_eq!(
                chip_release(Some(Part::Chip), WM_LBUTTONUP, rect, point),
                Err("released outside chip")
            );
        }
    }
    #[test]
    fn swipes_start_at_the_drag_width_and_only_when_mostly_sideways() {
        // SM_CXDRAG defaults to 4 px; larger widths cover users and scales that raise it.
        for threshold in [4, 6, 8] {
            assert!(!should_begin_swipe(threshold - 1, 0, threshold));
            assert!(should_begin_swipe(threshold, 0, threshold));
            assert!(should_begin_swipe(-threshold, 0, threshold));
            assert!(should_begin_swipe(threshold, threshold, threshold));
            assert!(should_begin_swipe(threshold, -threshold, threshold));
            assert!(!should_begin_swipe(threshold, threshold + 1, threshold));
            assert!(!should_begin_swipe(0, threshold * 3, threshold));
        }
    }
}
