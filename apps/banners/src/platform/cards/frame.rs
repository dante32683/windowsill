//! Compositor-driven animation and final native placement.
use super::*;

impl Host {
    pub(super) fn live_front(&self, mut link: Option<(usize, u64)>) -> Option<usize> {
        while let Some((index, generation)) = link {
            let slot = self.slots.get(index)?;
            if slot.generation != generation {
                return None;
            }
            if slot.shown {
                return Some(index);
            }
            link = slot.front;
        }
        None
    }
    /// Returns whether this completion actually advanced the committed frame.
    pub fn frame(&mut self, generation: usize) -> Result<bool> {
        match self.commit.complete(generation) {
            commit::Completion::Stale => return Ok(false),
            commit::Completion::Retry => {
                self.request_frame();
                return Ok(false);
            }
            commit::Completion::Ready => {}
        }
        if !self.warmed {
            for slot in &mut self.slots {
                slot.hide();
            }
            self.warmed = true;
            if self.deferred {
                self.apply()?;
            }
            return Ok(true);
        }
        let dt = self.clock.seconds();
        self.check_hover();
        if !self.commit.is_current(generation) {
            // Leaving hover can apply deferred content and request its own commit.
            return Ok(false);
        }
        let mut order: Vec<_> = self
            .projected
            .iter()
            .filter_map(|key| self.slots.iter().position(|s| s.key == Some(*key)))
            .collect();
        for index in 0..self.slots.len() {
            if !order.contains(&index) {
                order.push(index);
            }
        }
        let mut retry = false;
        let mut moves = Moves::default();
        let mut pass = advance_slots(order, |index| {
            let result = self.frame_slot(index, dt, &mut moves).map_err(|error| {
                windows::core::Error::new(
                    error.code(),
                    format!(
                        "slot {index}, key {:?}, featured toast {:?}: {error}",
                        self.slots[index].key,
                        self.slots[index].card.as_ref().map(|c| c.featured().id)
                    ),
                )
            });
            let slot = &mut self.slots[index];
            if result.is_err() {
                if slot.frame_failed {
                    // Match sibling native panels: hide a failed surface and let
                    // the next normal reconciliation prepare it again.
                    slot.hide();
                } else {
                    slot.frame_failed = true;
                    retry = true;
                }
            } else {
                slot.frame_failed = false;
            }
            result
        });
        if let Err(error) = moves.apply() {
            pass.error.get_or_insert(error);
            retry = true;
        }
        self.check_hover();
        if pass.presented
            && let Some(started) = self.cold_present.take()
        {
            super::super::paths::log(&format!(
                "cold presentation: first native reveal issued at {:.2} ms",
                started.elapsed().as_secs_f64() * 1000.
            ));
        }
        // A transient failure gets one commit retry; persistent failures cannot
        // keep a settled app rendering forever. Other moving slots keep running.
        if !pass.moving {
            self.clock.rest();
            if self.slots.iter().all(|slot| slot.key.is_none()) {
                // The last card has left the screen.
                self.raised = None;
            }
        }
        if pass.moving || retry {
            self.request_frame();
        }
        if let Some(error) = pass.error {
            self.frame_problem = true;
            return Err(error);
        }
        Ok(true)
    }

    fn frame_slot(&mut self, index: usize, dt: f64, moves: &mut Moves) -> Result<(bool, bool)> {
        let mut moving = false;
        let mut presented = false;
        if self.slots[index].key.is_none() {
            return Ok((moving, presented));
        }
        let front_index = self.live_front(self.slots[index].front);
        let front = front_index.and_then(|i| self.slots[i].bounds());
        let front_visible = front_index.and_then(|i| self.slots[i].visible);
        let front_hwnd = front_index.map(|i| self.slots[i].popup.hwnd);
        let fold = self.slots[index].fold.and_then(|(i, g)| {
            self.slots
                .get(i)
                .filter(|s| s.generation == g)
                .and_then(|s| s.visible)
        });
        let slot = &mut self.slots[index];
        let Some(rect) = slot.rect else {
            return Ok((moving, presented));
        };
        if let Some(fold) = fold {
            slot.x.target = fold.x as f64;
            slot.y.target = fold.y as f64;
            slot.h.target = fold.height.min(rect.height) as f64;
            slot.stack = 0;
        }
        // This callback follows a commit containing the new ink/size; reveal and growth are now ready.
        if slot.reveal {
            slot.reveal = false;
        }
        let mut opacity = 1.;
        if let Some(exit) = &mut slot.exit {
            exit.ms += dt * 1000.;
            slot.x.snap(motion::exit_x(
                exit.ms,
                exit.total_ms,
                exit.from,
                exit.to,
                exit.velocity,
            ));
            opacity = exit.opacity * motion::exit_opacity(exit.ms, exit.total_ms);
            if exit.ms >= exit.total_ms {
                slot.hide();
                return Ok((moving, presented));
            }
            moving = true;
        } else if !slot.dragging {
            if !self.animate {
                slot.x.snap(slot.x.target);
                slot.y.snap(slot.y.target);
                slot.h.snap(slot.h.target);
            }
            let x = slot.x.step(dt);
            let y = slot.y.step(dt);
            let h = slot.h.step(dt);
            moving |= x | y | h;
            // An entering card is solid from its first frame; only the slide animates (motion.rs, ENTRY_SLIDE_DIP).
            if slot.entering && !x {
                slot.entering = false;
            }
            if !x {
                slot.settling = false;
            }
            if slot.fold.is_some() && !x && !y && !h {
                slot.hide();
                return Ok((moving, presented));
            }
        }
        if slot.exit.is_none() && !slot.entering {
            opacity = if slot.x.value <= rect.x as f64 {
                1.
            } else {
                (1. - (slot.x.value - rect.x as f64)
                    / (rect.width as f64 * motion::SWIPE_FADE_SHARE))
                    .clamp(0., 1.)
            };
        }
        let x = slot.x.value.round_ties_even() as i32;
        let y = slot.y.value.round_ties_even() as i32;
        if slot.h.is_settled() && slot.fold.is_none() && slot.content_h != rect.height {
            slot.popup
                .size(rect.width, rect.height)
                .map_err(context("resize card surface"))?;
            slot.content_h = rect.height;
            slot.clip = placement::CardClip::default();
        }
        let layout = placement::card_geometry(
            PixelRect::new(x, y, rect.width, slot.content_h),
            slot.h.value.round_ties_even() as i32,
            front,
            front_visible,
            self.work,
            self.scale,
            self.theme.corner_radius,
        );
        let height = layout.clip.height;
        let cut = layout.clip.top;
        let radius = layout.clip.radius;
        if slot.clip != layout.clip {
            unsafe {
                let region = if cut >= height {
                    let r = CreateRectRgn(0, 0, 0, 0);
                    (!r.is_invalid()).then_some(r)
                } else if height == slot.content_h && cut == 0 {
                    Some(HRGN::default())
                } else {
                    let r = CreateRoundRectRgn(
                        0,
                        0,
                        rect.width + 1,
                        height + 1,
                        radius * 2,
                        radius * 2,
                    );
                    if r.is_invalid() {
                        None
                    } else if cut > 0 {
                        let c = CreateRectRgn(0, cut, rect.width + 1, height + 1);
                        let combined = !c.is_invalid()
                            && CombineRgn(Some(r), Some(r), Some(c), RGN_AND) != RGN_ERROR;
                        // DeleteObject only fails on a bad handle; a failure can only leak.
                        let _ = DeleteObject(c.into());
                        if combined {
                            Some(r)
                        } else {
                            let _ = DeleteObject(r.into());
                            None
                        }
                    } else {
                        Some(r)
                    }
                };
                install_clip(
                    &mut slot.clip,
                    layout.clip,
                    region,
                    |region| {
                        // SetWindowRgn returns zero on failure, per its API contract.
                        const SET_REGION_FAILED: i32 = 0;
                        SetWindowRgn(slot.popup.hwnd, Some(region), true) != SET_REGION_FAILED
                    },
                    |region| {
                        // A failed delete can only leak this GDI object; there is no
                        // recovery operation. Installation has already failed.
                        let _ = DeleteObject(region.into());
                    },
                );
            }
        }
        slot.popup
            .set_opacity(opacity)
            .map_err(context("card opacity"))?;
        slot.opacity = opacity;
        for spring in [&mut slot.overlay, &mut slot.swap, &mut slot.chip_fill] {
            if !self.animate {
                spring.snap(spring.target);
            }
            moving |= spring.step(dt);
        }
        let overlay = if slot.body_pressed {
            motion::PRESS_OVERLAY
        } else {
            slot.overlay.value
        };
        slot.popup
            .set_overlay(overlay)
            .map_err(context("card overlay"))?;
        slot.popup
            .set_swap(slot.swap.value)
            .map_err(context("card crossfade"))?;
        slot.popup
            .set_rim(height as f64, &self.theme, self.scale, slot.hover)
            .map_err(context("card rim"))?;
        moves.push(
            slot.popup.hwnd,
            front_hwnd.unwrap_or(HWND_TOPMOST),
            layout.window,
        );
        slot.visible = layout.visible;
        presented |= slot.visible.is_some();
        let targets = slot.exit.is_none() && !slot.busy() && slot.fold.is_none();
        slot.expand_zone
            .update(
                slot.generation,
                (targets && slot.stack > 0)
                    .then_some(layout.expand_zone)
                    .flatten(),
            )
            .map_err(context("expand target"))?;
        let (dx, dy) = (layout.window.x, layout.window.y);
        let copy = slot.popup.copy_button().filter(|_| targets);
        slot.copy_rect = copy.zip(slot.visible).and_then(|(button, visible)| {
            let r = button.rect;
            PixelRect::new(r.x + dx, r.y + dy, r.width, r.height).intersection(visible)
        });
        let outcome = slot.copy_result.map(|(outcome, _)| outcome);
        if let Some(button) = copy {
            slot.copy_target.set_name(&button.label(outcome));
        }
        slot.copy_target
            .update(
                slot.generation,
                slot.copy_rect
                    .map(|r| PixelRect::new(r.x - dx, r.y - dy, r.width, r.height)),
            )
            .map_err(context("copy target"))?;
        slot.paint_copy(&self.theme, self.scale)
            .map_err(context("paint copy button"))?;
        slot.strip_rect = targets.then_some(layout.strip).flatten();
        slot.gap_rect = targets.then_some(layout.gap).flatten();
        moves.target(slot.strip, slot.strip_rect, slot.popup.hwnd);
        moves.target(slot.gap, slot.gap_rect, slot.popup.hwnd);
        for i in (0..2).rev() {
            let on = i < slot.stack
                && slot.exit.is_none()
                && (!slot.busy() || slot.down.is_some_and(|(_, p)| p == Part::Sheet));
            let (busy, layout_tier) = (slot.busy(), slot.tier);
            let off = &mut slot.sheet_off[i];
            let target = if on {
                if slot.zone {
                    geometry::SHEET_PUSH[i] * self.scale
                } else {
                    0.
                }
            } else {
                -(geometry::SHEET_BELOW[i] * self.scale).round_ties_even()
                    - geometry::SHEET_HIDDEN_EXTRA
            };
            if target != off.target {
                // Shown sheets sit at 0 or below it; hidden ones above. A move between two shown places is the
                // pointer's hover nudge, and a swipe takes them behind the card: both the user's. Otherwise a sheet
                // appearing or hiding follows the layout that changed the stack.
                let user = busy || (on && off.target >= 0.);
                off.set_spec(motion::frame(if user { Tier::User } else { layout_tier }));
                off.target = target;
            }
            if !self.animate {
                off.snap(off.target);
            }
            moving |= off.step(dt);
            let sheet = placement::sheet_geometry(
                PixelRect::new(x, y, rect.width, height),
                self.scale,
                i,
                off.value,
            )
            .filter(|_| slot.exit.is_none());
            let Some(sheet) = sheet else {
                slot.sheet_rects[i] = None;
                unsafe {
                    // Returns the previous visibility, not an error.
                    let _ = ShowWindow(slot.sheets[i].hwnd, SW_HIDE);
                }
                continue;
            };
            let sheet_rect = sheet.window;
            slot.sheets[i]
                .size(sheet_rect.width, sheet_rect.height)
                .map_err(context(format!("resize sheet {i}")))?;
            slot.sheets[i]
                .set_dim(if slot.zone_pressed {
                    motion::PRESS_OVERLAY
                } else {
                    0.
                })
                .map_err(context(format!("dim sheet {i}")))?;
            moves.push(slot.sheets[i].hwnd, slot.popup.hwnd, sheet_rect);
            slot.sheet_rects[i] = Some(sheet.visible);
        }
        if !targets {
            slot.chip_wanted = false;
            slot.chip_opacity = 0.;
        }
        if slot.chip_wanted {
            slot.chip_opacity = (slot.chip_opacity + dt / motion::CHIP_FADE_SECONDS).min(1.);
            moving |= slot.chip_opacity < 1.;
        } else if slot.chip_opacity > 0. {
            slot.chip_idle += dt;
            if slot.chip_idle >= motion::CHIP_HIDE_DELAY_SECONDS {
                slot.chip_opacity = (slot.chip_opacity - dt / motion::CHIP_FADE_SECONDS).max(0.);
            }
            moving = true;
        }
        if !self.animate {
            slot.chip_opacity = if slot.chip_wanted { 1. } else { 0. };
        }
        if slot.chip_opacity > 0. {
            let r = layout.chip;
            slot.chip
                .paint(
                    r,
                    self.theme.fill.unwrap_or(self.theme.backdrop.tint),
                    self.theme.rim.as_ref().map_or(0., |r| r.alpha),
                    slot.chip_opacity,
                    if slot.chip_pressed {
                        motion::CHIP_PRESS_OVERLAY
                    } else {
                        slot.chip_fill.value
                    },
                )
                .map_err(context("paint close chip"))?;
            // Inserted after the card's own front window, it lands directly above the card.
            moves.push(slot.chip.hwnd, front_hwnd.unwrap_or(HWND_TOPMOST), r);
            slot.chip_rect = Some(r);
            slot.dismiss_button.update(slot.generation, targets);
        } else {
            slot.dismiss_button.update(slot.generation, false);
            slot.chip.hide();
            slot.chip_rect = None;
        }
        Ok((moving, presented))
    }
}

/// One frame's top-level window moves, applied together with DeferWindowPos.
/// Separate SetWindowPos calls cost 1 to 2 ms each; a fanned stack of four cards
/// moves about 24 windows a frame, which pushed frames past the 16.7 ms refresh.
/// Entries apply in order, so "insert after" works as it did for sequential calls.
#[derive(Default)]
struct Moves(Vec<(HWND, HWND, PixelRect)>);
impl Moves {
    fn push(&mut self, hwnd: HWND, after: HWND, rect: PixelRect) {
        self.0.push((hwnd, after, rect));
    }
    /// An edge or gap target: moved directly behind its card, or hidden.
    fn target(&mut self, hwnd: HWND, rect: Option<PixelRect>, behind: HWND) {
        match rect {
            Some(r) => self.push(hwnd, behind, r),
            None => unsafe {
                // Returns the previous visibility, not an error.
                let _ = ShowWindow(hwnd, SW_HIDE);
            },
        }
    }
    fn apply(self) -> Result<()> {
        if self.0.is_empty() {
            return Ok(());
        }
        unsafe {
            // On a DeferWindowPos failure Windows frees the whole batch itself.
            let mut batch =
                BeginDeferWindowPos(self.0.len() as i32).map_err(context("BeginDeferWindowPos"))?;
            for (hwnd, after, r) in self.0 {
                batch = DeferWindowPos(
                    batch,
                    hwnd,
                    Some(after),
                    r.x,
                    r.y,
                    r.width,
                    r.height,
                    SWP_NOACTIVATE | SWP_SHOWWINDOW,
                )
                .map_err(context("DeferWindowPos"))?;
            }
            EndDeferWindowPos(batch).map_err(context("EndDeferWindowPos"))
        }
    }
}

struct FramePass<E> {
    moving: bool,
    presented: bool,
    error: Option<E>,
}

/// Names the native call that failed so `card frame:` log lines say which one did.
fn context(
    what: impl std::fmt::Display,
) -> impl FnOnce(windows::core::Error) -> windows::core::Error {
    move |e| windows::core::Error::new(e.code(), format!("{what}: {e}"))
}

/// A failed native surface cannot prevent later surfaces from advancing.
fn advance_slots<E>(
    order: impl IntoIterator<Item = usize>,
    mut update: impl FnMut(usize) -> std::result::Result<(bool, bool), E>,
) -> FramePass<E> {
    let mut pass = FramePass {
        moving: false,
        presented: false,
        error: None,
    };
    for index in order {
        match update(index) {
            Ok((moving, presented)) => {
                pass.moving |= moving;
                pass.presented |= presented;
            }
            Err(error) => {
                if pass.error.is_none() {
                    pass.error = Some(error);
                }
            }
        }
    }
    pass
}

/// A failed create/combine supplies None; a null region intentionally restores the
/// default window shape. Windows owns a non-null region only after installation.
fn install_clip(
    cached: &mut placement::CardClip,
    proposed: placement::CardClip,
    region: Option<HRGN>,
    install: impl FnOnce(HRGN) -> bool,
    delete: impl FnOnce(HRGN),
) {
    let Some(region) = region else { return };
    if install(region) {
        *cached = proposed;
    } else if !region.is_invalid() {
        // The window didn't take ownership, so the region is still ours.
        delete(region);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn failed_region_creation_or_installation_keeps_the_clip_cache_and_frees_the_region() {
        let old = placement::CardClip::default();
        let proposed = placement::CardClip {
            width: 100,
            height: 50,
            top: 10,
            radius: 8,
        };
        let mut cached = old;
        install_clip(
            &mut cached,
            proposed,
            None,
            |_| panic!("failed creation cannot install"),
            |_| panic!("failed creation owns no region"),
        );
        assert_eq!(cached, old);
        // A non-null sentinel: callbacks model Windows ownership without a window.
        let region = HRGN(std::ptr::dangling_mut());
        let mut deleted = vec![];
        install_clip(
            &mut cached,
            proposed,
            Some(region),
            |owned| {
                assert_eq!(owned, region);
                false
            },
            |owned| deleted.push(owned),
        );
        assert_eq!(cached, old);
        assert_eq!(deleted, [region]);
    }

    #[test]
    fn successful_region_transfer_updates_the_cache_and_does_not_delete_the_new_owner() {
        let proposed = placement::CardClip {
            width: 100,
            height: 50,
            top: 10,
            radius: 8,
        };
        let mut cached = placement::CardClip::default();
        let region = HRGN(std::ptr::dangling_mut());
        let mut transferred = None;
        install_clip(
            &mut cached,
            proposed,
            Some(region),
            |owned| {
                transferred = Some(owned);
                true
            },
            |_| panic!("Windows owns the successfully installed region"),
        );
        assert_eq!(cached, proposed);
        assert_eq!(transferred, Some(region));
        // A default/null region is a valid request, distinct from failed creation.
        install_clip(
            &mut cached,
            placement::CardClip::default(),
            Some(HRGN::default()),
            |r| {
                assert!(r.is_invalid());
                true
            },
            |_| panic!("restoring the default shape owns no region"),
        );
        assert_eq!(cached, placement::CardClip::default());
    }
    #[test]
    fn failed_slot_does_not_abort_later_motion_or_lose_the_first_error() {
        let mut updated = vec![];
        let pass = advance_slots(0..3, |index| {
            updated.push(index);
            match index {
                0 => Err("first surface"),
                1 => Ok((true, true)),
                _ => Err("last surface"),
            }
        });
        assert_eq!(updated, [0, 1, 2]);
        assert!(pass.moving);
        assert!(pass.presented);
        assert_eq!(pass.error, Some("first surface"));
    }
}
