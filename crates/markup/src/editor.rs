//! The markup editor's windowless pieces, which the preview card's edit mode builds on (`crates/preview-card/docs/
//! canvas.md`): the mark layer (`layer`, with its input in `input`), the drawing (`painter`), the image-to-target
//! mapping (`view_map`), the tool row's data and the card's edit row layout (`tool_row`), the full-size output
//! (`export`), the pure mark model (`model`), and the `--demo` sequence (`demo`). None of them holds a window.

pub mod demo;
pub mod export;
mod input;
pub mod layer;
pub mod model;
mod pages;
pub mod painter;
pub mod question;
pub mod tool_row;
pub mod view_map;
