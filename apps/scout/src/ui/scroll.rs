//! Result geometry, selection, scrolling, and icon lookahead.
use super::*;

// Existing velocity filter: favor the latest step while smoothing held-key/wheel input.
const SPEED_SAMPLE_WEIGHT: f64 = 0.6;
const SPEED_CONTINUITY_SECONDS: f64 = 0.3;
// At most one second of history contributes after a pause.
const MAX_SAMPLE_SECONDS: f64 = 1.0;

impl Popup {
    pub(super) fn row_at(&self, x: f32, y: f32) -> Option<usize> {
        VisibleRows {
            scroll: self.scroll.value as f32,
        }
        .row_at(x, y, self.rows.len())
    }
    /// Whether `(x, y)` is on the offer to search inside files, which sits where the first row would.
    pub(super) fn offer_at(&self, x: f32, y: f32) -> bool {
        let row = VisibleRows {
            scroll: self.scroll.value as f32,
        }
        .row_at(x, y, 1);
        row == Some(0) && self.content_offer().is_some()
    }
    pub(super) fn select(&mut self, index: usize) {
        self.devices.choose();
        self.selected = index.min(self.rows.len().saturating_sub(1));
        self.selection.target = self.selected as f64 * f64::from(ROW);
        if !self.animation {
            self.selection.value = self.selection.target;
            self.selection.velocity = 0.0;
        }
        // Keep the selected row inside the visible list.
        let top = self.selection.target;
        let bottom = top + f64::from(ROW);
        if top < self.scroll.target {
            self.scroll_to(top);
        } else if bottom > self.scroll.target + f64::from(LIST) {
            self.scroll_to(bottom - f64::from(LIST));
        }
        self.dirty = true;
        self.wake();
    }
    pub(super) fn reset_scroll(&mut self) {
        self.scroll = Spring::new(spring::SNAP_Y, 0.0);
        self.scroll_speed = 0.0;
        self.indicator = sill::scroll::PanningIndicator::default();
    }
    /// Shows the scroll indicator now and schedules the frame where it starts to fade.
    pub(super) fn show_indicator(&mut self) {
        if self.rows.len() <= ROWS {
            return;
        }
        self.indicator.poke(Instant::now());
        self.dirty = true;
        unsafe {
            SetTimer(
                Some(self.hwnd),
                INDICATOR_TIMER,
                sill::scroll::HOLD_MS as u32,
                None,
            );
        }
    }
    pub(super) fn max_scroll(&self) -> f64 {
        f64::from(ROW) * self.rows.len().saturating_sub(ROWS) as f64
    }
    pub(super) fn scroll_to(&mut self, target: f64) {
        let target = target.clamp(0.0, self.max_scroll());
        let moved = (target - self.scroll.target) / f64::from(ROW);
        if moved == 0.0 {
            return;
        }
        // Estimate speed from this step and the last, so a held key or a flick of the wheel
        // reads as fast and a single step after a pause reads as slow.
        let dt = self.scroll_at.elapsed().as_secs_f64();
        self.scroll_at = Instant::now();
        let step = moved / dt.clamp(spring::NOMINAL_FRAME_SECONDS, MAX_SAMPLE_SECONDS);
        self.scroll_speed =
            if dt < SPEED_CONTINUITY_SECONDS && step.signum() == self.scroll_speed.signum() {
                SPEED_SAMPLE_WEIGHT * step + (1.0 - SPEED_SAMPLE_WEIGHT) * self.scroll_speed
            } else {
                step
            };
        self.scroll.target = target;
        if !self.animation {
            self.scroll.value = target;
            self.scroll.velocity = 0.0;
        }
        self.show_indicator();
        self.request_icons();
        self.dirty = true;
        self.wake();
    }
    /// Asks for the icons of the visible rows and of the rows the list is heading toward,
    /// as many as it would cover in ICON_LOOKAHEAD_S at its current speed.
    pub(super) fn request_icons(&mut self) {
        if self.devices.active {
            return;
        }
        let len = self.rows.len();
        let first = (self.scroll.target / f64::from(ROW)).floor() as usize;
        let visible = first.min(len)..(first + ROWS).min(len);
        let ahead = ((self.scroll_speed.abs() * ICON_LOOKAHEAD_S).ceil() as usize)
            .clamp(ICON_AHEAD_MIN, ICON_AHEAD_MAX);
        let extra = if self.scroll_speed < 0.0 {
            visible.start.saturating_sub(ahead)..visible.start
        } else {
            visible.end..(visible.end + ahead).min(len)
        };
        // Nearest visible rows first, followed by the closest lookahead rows.
        let mut order: Vec<usize> = visible.collect();
        if self.scroll_speed < 0.0 {
            order.extend(extra.rev());
        } else {
            order.extend(extra);
        }
        let mut requests = Vec::new();
        for i in order {
            let row = &self.rows[i];
            let path = &row.file.path;
            if !self.icons.contains_key(path) && !self.pending_icons.contains_key(path) {
                let folder = row.file.attributes & scout::DIRECTORY_ATTRIBUTE != 0;
                requests.push((path.clone(), folder));
            }
        }
        self.icon_loader.replace(requests);
    }
}
