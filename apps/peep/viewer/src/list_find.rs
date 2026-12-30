//! Find (Ctrl+F) for the details card: the same box and search as the text viewer, over one line of text per row, so
//! a row that matches is shaded whole. The card builds a `Finder` when the box opens and drops it when Esc closes it,
//! so the copy of the row text exists only while the box does.

use crate::{
    Gfx, Key, Size,
    find::{self, FindBox, Handled, Match},
    text::Lines,
};
use std::time::Instant;
use windows::{Win32::Graphics::Direct2D::ID2D1DeviceContext, core::Result};

pub(crate) struct Finder {
    lines: Lines,
    /// The box itself; the card routes pointer events to it directly.
    pub bar: FindBox,
}

impl Finder {
    /// A box over `text`, one row per line.
    pub fn new(text: String) -> Finder {
        let lines = Lines::new(text);
        let bar = FindBox::new();
        Finder { lines, bar }
    }

    /// Ctrl+F while the box is open selects its query.
    pub fn select_all(&mut self) {
        self.bar.field.select_all();
    }

    pub fn handle_key(&mut self, key: Key) -> Handled {
        self.bar.handle_key(key, &self.lines)
    }

    /// A typed character goes into the query (Space included).
    pub fn type_char(&mut self, ch: char) -> bool {
        self.bar.type_char(ch, &self.lines)
    }

    /// Searches on when the last slice did not finish.
    pub fn work(&mut self) {
        if !self.bar.search.done() {
            self.bar.search.advance(&self.lines, Instant::now() + find::SLICE);
        }
    }

    pub fn searching(&self) -> bool {
        !self.bar.search.done()
    }

    /// Once a new query's search is done, makes the first match at or after row `top` current and returns its row.
    pub fn settle(&mut self, top: usize) -> Option<usize> {
        if !self.bar.pick_start || !self.bar.search.done() {
            return None;
        }
        self.bar.pick_start = false;
        self.bar.current = find::first_from(&self.bar.search.matches, top, 0);
        self.current_row()
    }

    /// Moves to the next or previous match, wrapping, and returns its row.
    pub fn step(&mut self, forward: bool, top: usize) -> Option<usize> {
        self.settle(top);
        let count = self.bar.search.matches.len();
        if !self.bar.search.done() || count == 0 {
            return None;
        }
        let next = self.bar.current.map_or(0, |current| find::step(current, count, forward));
        self.bar.current = Some(next);
        self.current_row()
    }

    fn current_row(&self) -> Option<usize> {
        let found: &Match = self.bar.search.matches.get(self.bar.current?)?;
        Some(found.line as usize)
    }

    /// How row `row` matches: None for no match, Some(true) when the current match is in it.
    pub fn row_state(&self, row: usize) -> Option<bool> {
        let matches = &self.bar.search.matches;
        let first = matches.partition_point(|m| (m.line as usize) < row);
        matches.get(first).filter(|m| m.line as usize == row)?;
        Some(self.current_row() == Some(row))
    }

    pub fn draw(&self, gfx: &Gfx, dc: &ID2D1DeviceContext, size: Size) -> Result<()> {
        self.bar.draw(gfx, dc, size)
    }
}
