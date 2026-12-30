//! Every color, alpha, and font the panel draws with, in one place. The Smoke tint and rim come from
//! `sill::smoke`; no top band, white text. A light palette would replace these tokens, so nothing else
//! hard-codes a color.

use sill::palette::{AccentLadder, Rgba};

pub struct Palette {
    /// The glass tint, with its opacity in `a`.
    pub tint: Rgba,
    pub rim: Rgba,
    /// Fill of the search prefix chip and the select-all highlight’s base: the accent, at its lighter step when a
    /// dark one would stand out from the chip's dark ink by less than 3:1 (`AccentLadder::on_dark`).
    pub accent: Rgba,
}

impl Palette {
    pub fn from(ladder: &AccentLadder) -> Palette {
        let smoke = sill::smoke::SmokeTokens::NEUTRAL;
        Palette {
            tint: smoke.tint,
            rim: smoke.rim,
            accent: ladder.on_dark(ON_ACCENT.with_alpha(1.0)),
        }
    }
}

pub const PRIMARY: Rgba = Rgba::white(1.0);

pub const SECONDARY: Rgba = Rgba::white(0.6);
pub const HOVER: Rgba = Rgba::white(crate::ui::spring::HOVER_OVERLAY);
pub const PRESS: Rgba = Rgba::white(crate::ui::spring::PRESS_OVERLAY);

/// Stash's search chip uses a 36 DIP field, with 8 DIP vertical insets.
pub const CHIP_FIELD_HEIGHT: f32 = 36.0;
pub const CHIP_INSET_Y: f32 = 8.0;
/// Text on the accent chip, copied from Stash.
pub const ON_ACCENT: Rgba = Rgba {
    r: 0,
    g: 0,
    b: 0,
    a: 0.9,
};
pub const SELECTION_ALPHA: f64 = sill::chips::SELECTION_ALPHA;
/// Failures: Windows' critical red, lightened to read on dark glass.
pub const CRITICAL: Rgba = Rgba {
    r: 0xFF,
    g: 0x99,
    b: 0xA4,
    a: 1.0,
};

pub const TEXT_FONT: windows::core::PCWSTR = windows::core::w!("Segoe UI Variable Text");
pub const ICON_FONT: windows::core::PCWSTR = windows::core::w!("Segoe Fluent Icons");
/// Windows' type ramp: Body is 14 on a 20 line, Caption 12.
pub const BODY_SIZE: f32 = 14.0;
pub const SMALL_SIZE: f32 = 12.0;

pub const GLYPH_SIZE: f32 = 16.0;
