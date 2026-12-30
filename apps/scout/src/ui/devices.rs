//! Device rows have a display label and a separate opaque object identity.
//! They never participate in shell actions, icon lookup, previews or history.
use super::*;
use crate::portable::{self, Selection, Session};

#[derive(Default)]
pub(super) struct Devices {
    pub(super) active: bool,
    session: Session,
    focus: Focus,
    objects: Vec<Selection>,
}

#[derive(Default, Clone, Copy, Debug, PartialEq, Eq)]
enum Focus {
    #[default]
    Best,
    Chosen,
    Evicted,
}

impl Focus {
    fn update(self, position: Option<usize>) -> (Self, usize) {
        match (self, position) {
            (Self::Best, _) => (Self::Best, 0),
            (Self::Chosen, Some(index)) => (Self::Chosen, index),
            _ => (Self::Evicted, 0),
        }
    }
}

impl Devices {
    pub(super) fn choose(&mut self) {
        if self.active && !self.objects.is_empty() {
            self.focus = Focus::Chosen;
        }
    }
}

impl Popup {
    fn clear_device_rows(&mut self) {
        self.rows.clear();
        self.devices.objects.clear();
        self.devices.focus = Focus::Best;
        self.pressed = None;
        self.hover = None;
        self.selected = 0;
        self.selection = Spring::new(spring::SNAP_Y, 0.0);
        self.reset_scroll();
        self.pending = None;
        self.painted_generation = 0;
        self.dirty = true;
    }

    pub(super) fn leave_devices(&mut self) {
        if self.devices.active {
            self.devices.session.close();
            self.clear_device_rows();
            self.devices.active = false;
            self.notice.clear();
            self.error = false;
        }
    }

    pub(super) fn device_change(&mut self) {
        if self.devices.active {
            self.devices.session.close();
            self.clear_device_rows();
            self.notice = "Devices changed · edit to refresh".into();
        }
    }

    pub(super) fn submit_devices(&mut self, query: &str) {
        self.devices.active = true;
        self.content.stop();
        self.generation = self.worker.invalidate();
        self.icon_loader.replace([]);
        self.pending_icons.clear();
        self.clear_device_rows();
        self.more_pressed = false;
        self.result_paint = None;
        self.search_phase = results::SearchPhase::Quiet;
        self.error = false;
        self.close_preview();
        if query.is_empty() {
            self.devices.session.close();
            self.notice = "Type a name or * to search devices".into();
            return;
        }
        if portable::unsupported(query) {
            self.notice = "Device search supports file names, type and size".into();
            self.devices.session.close();
            return;
        }
        self.notice = "Reading devices…".into();
        let wake = self.wake_endpoint.clone();
        match self
            .devices
            .session
            .submit(self.generation, query, RESULTS, move || wake.post())
        {
            Ok(true) => self.notice = "Device busy · waiting to retry".into(),
            Ok(false) => {}
            Err(_) => {
                self.notice = "Couldn’t start device search".into();
                self.error = true;
            }
        }
    }

    pub(super) fn drain_devices(&mut self) {
        let Some((generation, page)) = self.devices.session.take() else {
            return;
        };
        if generation != self.generation {
            return;
        }
        let selected = self
            .devices
            .objects
            .get(self.selected)
            .filter(|_| self.devices.focus == Focus::Chosen)
            .and_then(|old| page.objects.iter().position(|o| o.same_object(old)));
        // A new batch may have inserted a better match above the pressed row.
        self.pressed = None;
        self.hover = None;
        self.rows = page.rows;
        self.devices.objects = page.objects;
        self.painted_generation = generation;
        let (focus, index) = self.devices.focus.update(selected);
        self.select(index);
        self.devices.focus = focus;
        self.notice = if focus == Focus::Evicted {
            "List changed · select a file again".into()
        } else if !page.complete {
            format!("Reading devices… · {} found", page.matches)
        } else if page.partial && self.rows.is_empty() {
            "Partial scan · unlock device or allow access".into()
        } else if page.devices == 0 {
            "Connect and unlock a USB phone or camera".into()
        } else if self.rows.is_empty() {
            "No matching files on device".into()
        } else {
            let status = if page.partial { "Partial · " } else { "" };
            let count = if page.matches > RESULTS {
                format!("{RESULTS} of {} · ", page.matches)
            } else {
                String::new()
            };
            format!("{status}{count}Enter to save a copy")
        };
        self.dirty = true;
    }

    pub(super) fn device_action(&mut self, action: Action) {
        if !matches!(action, Action::Open) || self.painted_generation != self.generation {
            return;
        }
        if self.devices.focus == Focus::Evicted {
            self.notice = "List changed · select a file again".into();
            self.dirty = true;
            return;
        }
        let Some(file) = self.devices.objects.get(self.selected) else {
            return;
        };
        if !file.can_copy() {
            self.notice = "Device lacks a stable file ID or size".into();
        } else if portable::save_copy(file.clone()).is_err() {
            self.notice = "Couldn’t start copy".into();
        }
        self.dirty = true;
    }
}

#[cfg(test)]
mod tests {
    use super::Focus;
    #[test]
    fn progressive_reordering_keeps_an_explicit_choice_even_at_zero() {
        assert_eq!(Focus::Best.update(Some(9)), (Focus::Best, 0));
        assert_eq!(Focus::Chosen.update(Some(0)), (Focus::Chosen, 0));
        assert_eq!(Focus::Chosen.update(Some(9)), (Focus::Chosen, 9));
        assert_eq!(Focus::Chosen.update(None), (Focus::Evicted, 0));
        assert_eq!(Focus::Evicted.update(Some(0)), (Focus::Evicted, 0));
    }
}
