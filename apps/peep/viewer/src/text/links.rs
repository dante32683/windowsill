//! Links in text: which one is under the pointer (`link_at`), the Ctrl hover and hand cursor (`update_hover`), and
//! the Ctrl+click. Clicked links go to the host (`Content::take_link`), which opens them through the desktop's Explorer and
//! says so on its own surface when that fails (the preview card's title row): the viewer owns no window to report
//! from, and a message box of its own blocked and named no app.
use super::{Text, urls::urls};
use crate::{cursor::Shape, find::FindBox};
use windows::{Win32::Graphics::DirectWrite::DWRITE_HIT_TEST_METRICS, core::BOOL};

impl Text {
    /// The URL at `link` (row, index among that row's links), kept for the host's next `take_link`.
    pub(super) fn activate_link(&mut self, link: (usize, usize)) {
        let text = self.lines.get(link.0);
        // The row's cached ranges may have been evicted (the cache is bounded), so recompute them when missing.
        let Some(range) =
            self.urls.get(&link.0).and_then(|ranges| ranges.get(link.1)).cloned().or_else(|| urls(text).get(link.1).cloned())
        else {
            return;
        };
        // Only detector-approved absolute URLs reach the host, which opens them with normal launch rights.
        self.link = Some(text[range].to_owned());
    }

    pub(super) fn link_at(&self, x: f32, y: f32) -> Option<(usize, usize)> {
        let row = self.visible.iter().find(|row| y >= row.y && y < row.y + self.lh)?;
        let mut trailing = BOOL::default();
        let mut inside = BOOL::default();
        let mut hit = DWRITE_HIT_TEST_METRICS::default();
        // Use the exact layout drawn for this wrapped, scrolled row; positions are UTF-16, not columns.
        unsafe { row.layout.HitTestPoint(x - self.text_x(), y - row.y, &mut trailing, &mut inside, &mut hit).ok()? };
        if !inside.as_bool() || !hit.isText.as_bool() {
            return None;
        }
        row.links
            .iter()
            .find(|(range, _)| hit.textPosition >= range.startPosition && hit.textPosition < range.startPosition + range.length)
            .map(|(_, index)| (row.line, *index))
    }

    /// Applies the Ctrl state to the hovered link and the cursor. Returns true if the hovered link changed.
    pub(super) fn update_hover(&mut self, ctrl: bool) -> bool {
        self.ctrl = ctrl;
        let hovered = self.pointer.filter(|_| self.ctrl).and_then(|(x, y)| self.link_at(x, y));
        let changed = hovered != self.hovered;
        self.hovered = hovered;
        // Over the find box's query the box's I-beam stands (`FindBox::hover`).
        if self.pointer.is_some() && !self.find.as_ref().is_some_and(FindBox::over_query) {
            // Explicit Ctrl+URL exception to the suite's arrow-cursor rule.
            crate::cursor::set(if hovered.is_some() { Shape::Link } else { Shape::Arrow });
        }
        changed
    }
}
