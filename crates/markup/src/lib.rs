//! The screenshot markup editor's windowless pieces and Windows OCR, with the image encoding, atomic saving, and
//! clipboard-image code they share. The editor is the preview card's edit mode in every host, Glimpse's
//! `glimpse edit` included; it builds on `Layer`, `Painter`, `ViewMap`, `tool_row`, `export`, and `demo` from here
//! (`crates/preview-card/docs/canvas.md`).
//!
//! Nothing here loads or initializes anything until the editor or OCR is used: there are no statics that create
//! devices and no WinRT setup at startup. A host that wants this crate's log lines calls `set_log` once.

pub mod editor;
pub mod ocr;
pub mod outcome;
pub mod output;
pub mod pdf;
pub mod shot;
pub mod surface;

pub use editor::{
    demo, export,
    layer::{Ask, Busy, Cursor, Layer},
    model,
    painter::Painter,
    question, tool_row,
    view_map::ViewMap,
};
pub use shot::Shot;

use std::sync::OnceLock;

static LOG: OnceLock<fn(&str)> = OnceLock::new();

/// Sends this crate's log lines to `log`. The first call wins; until one is made, lines are dropped.
pub fn set_log(log: fn(&str)) {
    let _ = LOG.set(log);
}

/// Writes one line to the host's log, if it set one.
pub(crate) fn log(line: &str) {
    if let Some(log) = LOG.get() {
        log(line);
    }
}
