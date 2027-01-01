//! A portable result is display-only. Its key is an append-only file position
//! in this scan, never a path for shell actions, previews or history.
use super::*;
use crate::portable::{self, Page, Session};

#[derive(Default)]
pub(super) struct Devices {
    pub(super) active: bool,
    session: Session,
    chosen: bool,
    positions: Vec<usize>,
}

impl Devices {
    pub(super) fn choose(&mut self) {
        self.chosen = self.active && !self.positions.is_empty();
    }

    fn merge(&mut self, rows: &mut Vec<Ranked>, selected: usize, page: &mut Page) -> Option<usize> {
        let choice = self
            .positions
            .get(selected)
            .copied()
            .filter(|_| self.chosen);
        let selection = choice.map(|id| {
            if let Some(index) = page.positions.iter().position(|p| *p == id) {
                return index;
            }
            // Within a query the catalog only grows. If a better match pushed
            // the selected file past the limit, reserve one slot for that file.
            let index = selected.min(page.rows.len().saturating_sub(1));
            page.rows.pop();
            page.positions.pop();
            page.rows.insert(index, rows.remove(selected));
            page.positions.insert(index, id);
            index
        });
        *rows = std::mem::take(&mut page.rows);
        self.positions = std::mem::take(&mut page.positions);
        selection
    }
}

fn ready_page(
    pressed: Option<usize>,
    take: impl FnOnce() -> Option<(u64, Page)>,
) -> Option<(u64, Page)> {
    if pressed.is_some() { None } else { take() }
}

impl Popup {
    fn clear_device_rows(&mut self) {
        self.rows.clear();
        self.devices.positions.clear();
        self.devices.chosen = false;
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

    pub(super) fn device_change(&self) {
        if self.devices.active {
            let wake = self.wake_endpoint.clone();
            self.devices.session.check_devices(move || wake.post());
        }
    }

    pub(super) fn refresh_devices(&mut self) {
        if self.devices.active {
            self.devices.session.close();
            self.submit();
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
        if self.devices.session.devices_changed() {
            self.refresh_devices();
            return;
        }
        // Leave the latest page queued until mouse-up or capture loss. The
        // highlighted row cannot change under a button that is still down.
        let Some((generation, mut page)) = ready_page(self.pressed, || self.devices.session.take())
        else {
            return;
        };
        if generation != self.generation {
            return;
        }
        let selected = self.devices.merge(&mut self.rows, self.selected, &mut page);
        self.painted_generation = generation;
        if let Some(index) = selected {
            self.select(index);
        }
        self.hover = self.row_at(self.mouse.0, self.mouse.1);
        self.notice = if page.waiting {
            "Waiting for files · unlock device or press F5".into()
        } else if !page.complete {
            format!("Reading devices… · {} found", page.matches)
        } else if page.partial && self.rows.is_empty() {
            "Unlock device or allow access · F5 to refresh".into()
        } else if page.devices == 0 {
            "Connect and unlock a USB phone or camera · F5 to refresh".into()
        } else if self.rows.is_empty() {
            "No matching files on device · F5 to refresh".into()
        } else {
            let status = if page.partial { "Partial · " } else { "" };
            format!(
                "{status}{} of {} · Search only · F5 to refresh",
                self.rows.len(),
                page.matches
            )
        };
        self.dirty = true;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn batch(ids: &[usize]) -> Page {
        let mut page = Page::default();
        for &id in ids {
            page.positions.push(id);
            page.rows.push(Ranked {
                file: scout::Candidate {
                    path: "Camera\\same.jpg".into(),
                    name: "same.jpg".into(),
                    modified: None,
                    attributes: 0,
                    run_count: 0,
                },
                score: Default::default(),
                line: None,
            });
        }
        page
    }

    #[test]
    fn a_held_click_defers_the_latest_page_until_release() {
        let mut calls = 0;
        let mut take = || {
            calls += 1;
            Some((9, batch(&[2, 0, 1])))
        };
        assert!(ready_page(Some(1), &mut take).is_none());
        let (generation, page) = ready_page(None, &mut take).unwrap();
        assert_eq!(generation, 9);
        assert_eq!(page.positions, [2, 0, 1]);
        assert_eq!(calls, 1);
    }

    #[test]
    fn reordering_and_eviction_keep_the_selected_file_even_with_identical_labels() {
        let mut devices = Devices {
            active: true,
            ..Devices::default()
        };
        let mut rows = Vec::new();
        assert_eq!(devices.merge(&mut rows, 0, &mut batch(&[1, 2])), None);
        devices.choose();
        assert_eq!(devices.merge(&mut rows, 0, &mut batch(&[3, 1, 2])), Some(1));
        assert_eq!(devices.merge(&mut rows, 1, &mut batch(&[4, 3, 2])), Some(1));
        assert_eq!(devices.positions, [4, 1, 3]);
        assert_eq!(rows.len(), 3);
        assert_eq!(devices.merge(&mut rows, 1, &mut batch(&[1, 2, 4])), Some(0));
    }
}
