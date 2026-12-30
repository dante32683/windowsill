//! Draws `sill::scroll`'s panning indicator with Direct2D for every scrolling view.

use crate::{gfx, style};
use sill::scroll::{INSET_X, PanningIndicator, WIDTH};
use std::time::Instant;
use windows::{
    Win32::Graphics::Direct2D::{Common::D2D_RECT_F, D2D1_ROUNDED_RECT, ID2D1DeviceContext},
    core::Result,
};

#[derive(Default)]
pub struct Scrollbar {
    indicator: PanningIndicator,
}

impl Scrollbar {
    /// Records scrolling or the pointer over the view. Returns true if the thumb must be drawn again.
    pub fn poke(&mut self) -> bool {
        self.indicator.poke(Instant::now())
    }

    /// When the thumb next changes by itself: the moment it starts to fade, then every turn until it is gone.
    pub fn due(&self) -> Option<Instant> {
        self.indicator.due(Instant::now())
    }

    /// Draws the thumb inside the view `area` (DIPs at the current transform), for a view `view` tall in
    /// whatever unit `total` and `scroll` use (rows, DIPs, pages), scrolled `scroll` from the top.
    pub fn draw(&mut self, dc: &ID2D1DeviceContext, area: D2D_RECT_F, view: f32, total: f32, scroll: f32) -> Result<()> {
        let Some(thumb) = self.indicator.thumb(Instant::now(), area.top, area.bottom - area.top, view, total, scroll) else {
            return Ok(());
        };
        let right = area.right - INSET_X;
        let r = WIDTH / 2.0;
        let thumb_rect = D2D1_ROUNDED_RECT {
            rect: gfx::rect(right - WIDTH, thumb.top, right, thumb.top + thumb.length),
            radiusX: r,
            radiusY: r,
        };
        let mut color = style::SCROLL_THUMB;
        color.a *= thumb.opacity;
        unsafe { dc.FillRoundedRectangle(&thumb_rect, &gfx::brush(dc, color)?) };
        Ok(())
    }
}
