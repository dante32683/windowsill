//! Where a PDF's page column sits across the card: its width at a zoom, how far it scrolls sideways, and the
//! sideways scroll that keeps a spot still through a zoom. Pure arithmetic in DIPs, split from `pdf.rs`.
use crate::style;

/// The width of a page at `zoom` (1.0 is fit width) in a card `view_w` wide.
pub(crate) fn page_width(view_w: f32, zoom: f32) -> f32 {
    (view_w - 2.0 * style::PAGE_GAP).max(1.0) * zoom
}

/// The most the pages can scroll sideways: how far the column (pages and margins) is wider than the card.
pub(crate) fn max_hscroll(view_w: f32, page_w: f32) -> f32 {
    (page_w + 2.0 * style::PAGE_GAP - view_w).max(0.0)
}

/// Where the pages' left edge sits in the card: centered while the column fits, else scrolled.
pub(crate) fn page_left(view_w: f32, page_w: f32, hscroll: f32) -> f32 {
    if max_hscroll(view_w, page_w) > 0.0 { style::PAGE_GAP - hscroll } else { (view_w - page_w) / 2.0 }
}

/// The sideways scroll after the page width goes from `before` to `after`, keeping the spot of the page that is at
/// card x `anchor_x` still.
pub(crate) fn zoom_hscroll(view_w: f32, before: f32, hscroll: f32, after: f32, anchor_x: f32) -> f32 {
    let fraction = (anchor_x - page_left(view_w, before, hscroll)) / before;
    let left = anchor_x - fraction * after;
    (style::PAGE_GAP - left).clamp(0.0, max_hscroll(view_w, after))
}
