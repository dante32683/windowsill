//! The text view's side of find: opening the box, searching in slices, stepping between matches, scrolling one
//! into view, and shading the matches on a row. The box and the search themselves are `crate::find`.
use super::{Text, fill, locate};
use crate::{
    Size,
    find::{self, FindBox, REVEAL_DIVISOR},
    gfx, style,
};
use std::time::Instant;
use windows::{Win32::Graphics::Direct2D::ID2D1DeviceContext, core::Result};

impl Text {
    /// Opens the find box, or selects its query when it is already open.
    pub(super) fn open_find(&mut self) {
        if let Some(find) = self.find.as_mut() {
            find.field.select_all();
        } else {
            self.find = Some(FindBox::new());
        }
    }

    /// Searches on if the last slice did not finish, then goes to the first match once the search has.
    pub(super) fn work_find(&mut self, size: Size) {
        let Some(find) = self.find.as_mut() else { return };
        if !find.search.done() {
            find.search.advance(&self.lines, Instant::now() + find::SLICE);
        }
        self.settle_find(size);
    }

    /// After a new query's search is done, makes the first match at or after the top of the view the current one.
    pub(super) fn settle_find(&mut self, size: Size) {
        let cols = self.cols_for(size.w);
        self.ensure_cum(cols);
        let (line, sub) = locate(&self.cum, self.top);
        let from = self.row_span(line, sub, cols).0;
        let Some(find) = self.find.as_mut() else { return };
        if !find.pick_start || !find.search.done() {
            return;
        }
        find.pick_start = false;
        find.current = find::first_from(&find.search.matches, line, from);
        if let Some(index) = find.current {
            self.reveal(index, size);
        }
    }

    /// Enter, F3 (forward) and Shift+Enter, Shift+F3 (backward): the next match, wrapping around the file.
    pub(super) fn step_match(&mut self, forward: bool, size: Size) {
        self.settle_find(size);
        let Some(find) = self.find.as_mut() else { return };
        let count = find.search.matches.len();
        if !find.search.done() || count == 0 {
            return;
        }
        let next = find.current.map_or(0, |current| find::step(current, count, forward));
        find.current = Some(next);
        self.reveal(next, size);
    }

    /// Scrolls so match `index` is in view, leaving it alone if it already is.
    pub(super) fn reveal(&mut self, index: usize, size: Size) {
        let Some(found) = self.find.as_ref().and_then(|f| f.search.matches.get(index).copied()) else { return };
        let cols = self.cols_for(size.w);
        self.ensure_cum(cols);
        let row = self.cum[found.line as usize] as usize + self.sub_row_of(found.line as usize, found.col as usize, cols);
        let view = self.view_rows(size.h);
        if row < self.top || row >= self.top + view {
            self.scroll_to(row.saturating_sub(view / REVEAL_DIVISOR), size);
        }
    }

    /// Shades the matches in the screen row `sub` of `line`, which is drawn with its top at `y`.
    pub(super) fn shade_matches(&self, dc: &ID2D1DeviceContext, line: usize, sub: usize, cols: usize, y: f32) -> Result<()> {
        let Some(find) = &self.find else { return Ok(()) };
        let (from, to) = self.row_span(line, sub, cols);
        let first = find.search.matches.partition_point(|m| (m.line as usize) < line);
        for (offset, found) in find.search.matches[first..].iter().enumerate().take_while(|(_, m)| m.line as usize == line) {
            let (start, end) = ((found.col as usize).max(from), ((found.col + found.len) as usize).min(to));
            if start >= end {
                continue;
            }
            let x = self.text_x();
            let color = style::accent_alpha(if find.current == Some(first + offset) {
                style::FIND_CURRENT_ALPHA
            } else {
                style::FIND_MATCH_ALPHA
            });
            let left = self.lines.columns_between(line, from, start);
            let right = left + self.lines.columns_between(line, start, end);
            let area = gfx::rect(x + left as f32 * self.adv, y, x + right as f32 * self.adv, y + self.lh);
            fill(dc, area, color)?;
        }
        Ok(())
    }
}
