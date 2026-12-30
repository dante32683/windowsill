//! Snapshot reconciliation, layout, and retirement.
use super::*;

impl Host {
    /// Groups with a placed surface; the "+N more" row is not a group. Hidden groups
    /// keep their engine lifetime until the work area has room for them.
    pub fn presented_card_ids(&self) -> HashSet<i64> {
        self.slots
            .iter()
            .filter(|s| s.shown && s.exit.is_none() && s.fold.is_none())
            .filter_map(|s| s.key.map(|k| k.card))
            .filter(|&id| id != plan::OVERFLOW_CARD_ID)
            .collect()
    }
    pub(super) fn apply(&mut self) -> Result<()> {
        if !self.warmed {
            self.deferred = true;
            return Ok(());
        }
        self.prepare_graphics()?;
        self.deferred = false;
        // A stack on screen keeps its monitor; a new one goes where the setting says (`monitor::choose`).
        let target = self.target_monitor(self.placement.show_on);
        if let Some(display) = monitor::info(target) {
            if target != self.display {
                super::super::paths::log(&format!(
                    "cards show on the monitor at {:?} (work {:?}, scale {})",
                    display.monitor, display.work, display.scale
                ));
            }
            (self.monitor, self.work, self.scale) = (display.monitor, display.work, display.scale);
        }
        self.display = target;
        if let Some(theme) = self.pending_theme.take() {
            self.theme = theme;
        }
        self.animate = UISettings::new()
            .and_then(|s| s.AnimationsEnabled())
            .unwrap_or(true);
        // What this layout moves (arrivals, reflow, expansion, exits) runs in the tier of what changed the snapshot.
        let tier = Tier::of(self.user_driven || std::mem::take(&mut self.deferred_user));
        let factory: windows::Win32::Graphics::DirectWrite::IDWriteFactory = unsafe {
            windows::Win32::Graphics::DirectWrite::DWriteCreateFactory(
                windows::Win32::Graphics::DirectWrite::DWRITE_FACTORY_TYPE_SHARED,
            )?
        };
        let top = (self.monitor.y + self.placement.dock_bottom_px).max(self.work.y)
            + self.placement.edge_gap_px;
        let desired = plan::project_cards(
            &self.wanted,
            self.slots.len(),
            (self.work.bottom() - top).max(0),
            self.scale,
            self.placement.stack_gap_px,
            |card| Content::layout(&factory, card, &self.theme, self.scale).map(|c| c.height),
        )?;
        let identities: Vec<_> = self
            .slots
            .iter()
            .map(|slot| plan::SlotIdentity {
                key: slot.key,
                exiting: slot.exit.is_some(),
                visible_y: slot.visible.map_or(i32::MAX, |r| r.y),
            })
            .collect();
        for (slot, key) in self
            .slots
            .iter_mut()
            .zip(plan::plan_slots(&self.wanted, &identities))
        {
            slot.key = key;
        }
        self.projected = desired.iter().map(|(key, _)| *key).collect();
        // Source picture bytes remain on the notice, including away/held batches.
        // Rebuild decoded pixels only when that notice is about to be painted.
        for (_, card) in &desired {
            let notice = card.featured();
            self.decode_logo(notice);
            if !self.pictures.contains_key(&notice.id)
                && let Some(bytes) = &notice.picture
                && let Some(pixels) = icons::decode(bytes)
            {
                self.pictures.insert(notice.id, pixels);
            }
        }
        let keys: HashSet<_> = desired.iter().map(|(k, _)| *k).collect();
        for index in 0..self.slots.len() {
            if let Some(key) = self.slots[index].key
                && !keys.contains(&key)
                && self.slots[index].exit.is_none()
                && self.slots[index].fold.is_none()
            {
                let into = self.slots.iter().position(|s| {
                    s.key
                        == Some(Key {
                            card: key.card,
                            notice: None,
                        })
                });
                let still_wanted = self
                    .wanted
                    .iter()
                    .any(|c| c.id == key.card && c.items.iter().any(|n| Some(n.id) == key.notice));
                if key.notice.is_some()
                    && still_wanted
                    && let Some(front) = into
                {
                    let generation = self.slots[front].generation;
                    self.slots[index].fold = Some((front, generation));
                } else {
                    self.exit(index, 0., None, tier);
                }
            }
        }
        let mut placed = vec![];
        let mut heights = vec![];
        let mut previous: Option<(Key, usize)> = None;
        for (key, card) in &desired {
            let existing = self.slots.iter().position(|s| s.key == Some(*key));
            let index = existing
                .or_else(|| self.slots.iter().position(|s| s.key.is_none()))
                .or_else(|| {
                    self.slots
                        .iter()
                        .position(|s| s.exit.is_some() || s.fold.is_some())
                });
            let Some(index) = index else {
                continue;
            };
            if self.slots[index].key.is_some_and(|old| old != *key) {
                self.slots[index].hide();
            }
            let front = previous
                .filter(|(k, _)| key.notice.is_some() && k.card == key.card)
                .map(|(_, i)| (i, self.slots[i].generation));
            let slot = &mut self.slots[index];
            let fresh = slot.key.is_none();
            slot.key = Some(*key);
            slot.exit = None;
            slot.fold = None;
            slot.front = front;
            let height = Content::layout(&factory, card, &self.theme, self.scale)?.height;
            slot.stack = card.count().saturating_sub(1).min(2);
            // Paint on both paths: an unchanged card still repaints when the theme,
            // picture, or logo changed while it waited for hover to end.
            let changed = fresh || slot.card.as_ref() != Some(card);
            // The "+N more" row's notice id isn't a toast id, so it never takes a picture.
            let overflow = key.card == plan::OVERFLOW_CARD_ID;
            let picture = (!overflow)
                .then(|| self.pictures.get(&card.featured().id))
                .flatten();
            let pixels = picture.or_else(|| {
                self.logos
                    .get(&card.key.to_string())
                    .and_then(|(p, _)| p.as_ref())
            });
            let has_picture = picture.is_some();
            let swap = changed
                && slot
                    .card
                    .as_ref()
                    .is_some_and(|c| c.id == card.id && c.featured().id != card.featured().id);
            slot.popup
                .paint_card(card, &self.theme, self.scale, pixels, has_picture)?;
            if swap {
                // The result belonged to the notice this one takes over from.
                slot.copy_result = None;
            }
            // With the rest of the new ink, so the commit that reveals the card already holds its button.
            slot.paint_copy(&self.theme, self.scale)?;
            if changed {
                slot.swap.snap(if swap && self.animate { 0. } else { 1. });
                slot.swap.target = 1.;
                slot.card = Some(card.clone());
            }
            for sheet in &mut slot.sheets {
                sheet.paint_sheet(&self.theme)?;
            }
            placed.push((index, height, fresh));
            heights.push(
                height
                    + if slot.stack > 0 {
                        geometry::SHEET_BELOW[slot.stack - 1]
                    } else {
                        0.
                    },
            );
            previous = Some((*key, index));
        }
        let rects = placement::stack(
            self.monitor,
            self.work,
            self.scale,
            self.theme.width,
            &heights,
            &self.placement,
        );
        for ((index, height, fresh), rect) in placed.into_iter().zip(rects) {
            let Some(mut rect) = rect else {
                self.slots[index].hide();
                continue;
            };
            rect.height = (height * self.scale).ceil() as i32;
            let front = self
                .live_front(self.slots[index].front)
                .and_then(|i| self.slots[i].bounds());
            let slot = &mut self.slots[index];
            if slot.busy() {
                continue;
            }
            let growth = rect.height > slot.content_h;
            slot.content_h = slot.content_h.max(rect.height);
            slot.popup.size(rect.width, slot.content_h)?;
            slot.tier = tier;
            slot.y.set_spec(motion::snap(tier));
            slot.h.set_spec(motion::snap_y(tier));
            if fresh || !slot.shown {
                slot.x.set_spec(motion::frame(tier));
                slot.x.snap(
                    (rect.x as f64)
                        + if front.is_some() {
                            0.
                        } else {
                            (motion::ENTRY_SLIDE_DIP * self.scale).round_ties_even()
                        },
                );
                slot.y.snap(front.map_or(rect.y, |f| f.y) as f64);
                slot.h
                    .snap(front.map_or(rect.height, |f| f.height.min(rect.height)) as f64);
                slot.entering = front.is_none();
                slot.shown = true;
                slot.reveal = true;
                for i in 0..2 {
                    slot.sheet_off[i].snap(
                        -(geometry::SHEET_BELOW[i] * self.scale).round_ties_even()
                            - geometry::SHEET_HIDDEN_EXTRA,
                    );
                }
            } else {
                slot.x.set_spec(motion::snap(tier));
            }
            if growth {
                slot.reveal = true;
            } // hold the old clip until the new painted surface commits
            slot.rect = Some(rect);
            slot.x.target = rect.x as f64;
            slot.y.target = rect.y as f64;
            slot.h.target = rect.height as f64;
            if !self.animate {
                slot.x.snap(slot.x.target);
                slot.y.snap(slot.y.target);
                slot.h.snap(slot.h.target);
            }
        }
        if let Some(started) = self.cold_present {
            super::super::paths::log(&format!(
                "cold presentation: surfaces ready for commit at {:.2} ms",
                started.elapsed().as_secs_f64() * 1000.
            ));
        }
        self.frame_problem = false;
        self.request_frame();
        Ok(())
    }
    /// Starts a card's exit, as long as `tier` says: a dismissal is the user's, a timeout the system's.
    pub(super) fn exit(&mut self, index: usize, velocity: f64, to: Option<f64>, tier: Tier) {
        let slot = &mut self.slots[index];
        if slot.exit.is_some() {
            return;
        }
        if !self.animate {
            slot.hide();
            return;
        }
        let from = slot.x.value;
        let total_ms = tier.out_ms();
        let to = to
            .unwrap_or(from + (motion::ENTRY_SLIDE_DIP * self.scale).round_ties_even())
            .max(from + velocity.max(0.) * total_ms / 1000.);
        slot.exit = Some(Exit {
            from,
            to,
            velocity: velocity.max(0.),
            ms: 0.,
            total_ms,
            opacity: slot.opacity,
        });
        slot.chip_wanted = false;
        slot.chip_opacity = 0.;
        slot.chip.hide();
        for sheet in &slot.sheets {
            unsafe {
                // Returns the previous visibility, not an error.
                let _ = ShowWindow(sheet.hwnd, SW_HIDE);
            }
        }
        slot.sheet_rects = [None, None];
        self.request_frame();
    }
}
