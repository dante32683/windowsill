//! Stash's own color, alpha, and font tokens. The Smoke tint and rim come from `sill::smoke`, following
//! the suite's glass recipe (`docs/design.md`): no top band, white text.
//! A light palette would replace these tokens, so nothing else hard-codes a color.

use sill::palette::{AccentLadder, Rgba};

pub struct Palette {
    /// The glass tint, with its opacity in `a`.
    pub tint: Rgba,
    pub rim: Rgba,
    /// Fill of the search prefix chip and the select-all highlight's base: the accent, at its lighter step when a
    /// dark one would stand out from the chips' black ink by less than 3:1 (`AccentLadder::on_dark`).
    pub accent: Rgba,
}

impl Palette {
    pub fn from(ladder: &AccentLadder) -> Palette {
        let smoke = sill::smoke::SmokeTokens::NEUTRAL;
        Palette { tint: smoke.tint, rim: smoke.rim, accent: ladder.on_dark(ON_ACCENT.with_alpha(1.0)) }
    }
}

pub const PRIMARY: Rgba = Rgba::white(1.0);
pub const BODY: Rgba = Rgba::white(0.85);
pub const SECONDARY: Rgba = Rgba::white(0.6);
pub const HOVER: Rgba = Rgba::white(crate::spring::HOVER_OVERLAY);
pub const PRESS: Rgba = Rgba::white(crate::spring::PRESS_OVERLAY);
/// The search box's fill at rest: a text box inside the panel shows its edge with a faint fill, as WinUI's
/// `TextBox` rests on `ControlFillColorDefault` (#0FFFFFFF, about 6%). It is the row hover's white (7%) so the panel
/// has one faint white, not a hover state: the box doesn't change under the pointer. Scout has no box to fill, since
/// its whole bar is the search field.
pub const SEARCH_FILL: Rgba = HOVER;
/// The hairline around image thumbnails.
pub const EDGE: Rgba = Rgba::white(0.08);
/// Text on the accent chip.
pub const ON_ACCENT: Rgba = Rgba { r: 0, g: 0, b: 0, a: 0.9 };
pub const SELECTION_ALPHA: f64 = sill::chips::SELECTION_ALPHA;
/// Existing missing-file treatment: draw its source icon at half opacity.
pub const MISSING_ICON_ALPHA: f32 = 0.5;
/// Failures: Windows' critical red, lightened to read on dark glass.
pub const CRITICAL: Rgba = Rgba { r: 0xFF, g: 0x99, b: 0xA4, a: 1.0 };

pub const TEXT_FONT: windows::core::PCWSTR = windows::core::w!("Segoe UI Variable Text");
pub const ICON_FONT: windows::core::PCWSTR = windows::core::w!("Segoe Fluent Icons");
/// Windows' type ramp: Body is 14 on a 20 line, Caption 12.
pub const BODY_SIZE: f32 = 14.0;
pub const SMALL_SIZE: f32 = 12.0;
pub const SEARCH_SIZE: f32 = 14.0;
pub const GLYPH_SIZE: f32 = 16.0;
pub const GLYPH_SMALL_SIZE: f32 = 12.0;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn palette_takes_the_neutral_smoke_and_only_its_accent_from_the_ladder() {
        let ladder = AccentLadder {
            dark3: Rgba { r: 1, g: 2, b: 3, a: 1.0 },
            dark2: Rgba { r: 10, g: 20, b: 30, a: 1.0 },
            dark1: Rgba { r: 7, g: 8, b: 9, a: 1.0 },
            accent: Rgba { r: 40, g: 41, b: 42, a: 1.0 },
            light1: Rgba { r: 13, g: 14, b: 15, a: 1.0 },
            light2: Rgba { r: 16, g: 17, b: 18, a: 1.0 },
            light3: Rgba { r: 19, g: 22, b: 23, a: 1.0 },
        };
        let palette = Palette::from(&ladder);
        assert_eq!(palette.tint, Rgba { r: 0x2C, g: 0x2C, b: 0x2C, a: 0.15 });
        assert_eq!(palette.rim, Rgba { r: 255, g: 255, b: 255, a: 0.14 });
        // Light2 here is nearly black, so the accent steps up until the black ink reads on it.
        let ink = ON_ACCENT.with_alpha(1.0);
        assert_eq!(palette.accent, ladder.on_dark(ink));
        assert_ne!(palette.accent, ladder.light2);
        assert!(sill::palette::contrast(palette.accent, ink) >= sill::palette::MARK_MIN_CONTRAST);
        // A light accent is used as it is.
        let light = AccentLadder { light2: Rgba { r: 120, g: 190, b: 255, a: 1.0 }, ..ladder };
        assert_eq!(Palette::from(&light).accent, light.light2);
    }
}
