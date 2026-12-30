//! Windows accent colors and shared RGBA values.
use windows::UI::{
    Color,
    ViewManagement::{UIColorType, UISettings},
};

/// An 8-bit color with a fractional alpha (0.0 to 1.0), as Glimpse, Flip, Scout, and Stash store it.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Rgba {
    pub r: u8,
    pub g: u8,
    pub b: u8,
    pub a: f64,
}

impl Rgba {
    pub const fn white(a: f64) -> Rgba {
        Rgba {
            r: 0xFF,
            g: 0xFF,
            b: 0xFF,
            a,
        }
    }

    pub const fn black(a: f64) -> Rgba {
        Rgba {
            r: 0,
            g: 0,
            b: 0,
            a,
        }
    }

    pub const fn with_alpha(self, a: f64) -> Rgba {
        Rgba { a, ..self }
    }
}

/// Windows' accent ladder (UISettings' AccentDark3 through AccentLight3).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct AccentLadder {
    pub dark3: Rgba,
    pub dark2: Rgba,
    pub dark1: Rgba,
    pub accent: Rgba,
    pub light1: Rgba,
    pub light2: Rgba,
    pub light3: Rgba,
}

/// The contrast an accent mark (a ring, a border, a glyph, a chip against its ink) needs against what is around
/// it: WCAG 2.1, 1.4.11 Non-text Contrast.
pub const MARK_MIN_CONTRAST: f64 = 3.0;

/// WCAG 2.1 relative luminance of `c`, ignoring its alpha.
pub fn luminance(c: Rgba) -> f64 {
    let linear = |v: u8| {
        let v = f64::from(v) / 255.0;
        if v <= 0.04045 {
            v / 12.92
        } else {
            ((v + 0.055) / 1.055).powf(2.4)
        }
    };
    0.2126 * linear(c.r) + 0.7152 * linear(c.g) + 0.0722 * linear(c.b)
}

/// WCAG 2.1 contrast ratio between two colors, ignoring their alpha.
pub fn contrast(a: Rgba, b: Rgba) -> f64 {
    let (la, lb) = (luminance(a), luminance(b));
    (la.max(lb) + 0.05) / (la.min(lb) + 0.05)
}

impl AccentLadder {
    /// The accent the suite draws marks and accent text with on a dark surface (or against dark ink) `against`:
    /// Light2, as WinUI fills accent controls on dark surfaces, or the lighter Light3 (WinUI's accent text on
    /// dark) when a dark accent would stand out from `against` by less than `MARK_MIN_CONTRAST`. A very dark accent
    /// can fail with Light3 too (a desktop PC's blue: Light3 #146EC1 is 2.97:1 on Peep's title row, batch-1 UI review),
    /// so Light3 is then mixed toward white, `LIFT_STEP` at a time, until it reaches the contrast.
    pub fn on_dark(&self, against: Rgba) -> Rgba {
        if contrast(self.light2, against) >= MARK_MIN_CONTRAST {
            return self.light2;
        }
        let mut lifted = self.light3;
        let mut toward_white = 0.0;
        while contrast(lifted, against) < MARK_MIN_CONTRAST && toward_white < 1.0 {
            toward_white = (toward_white + LIFT_STEP).min(1.0);
            lifted = mix_toward_white(self.light3, toward_white);
        }
        lifted
    }
}

/// How much of the way to white each lift of a too-dark Light3 goes (`AccentLadder::on_dark`): small, so the mark
/// keeps as much of the accent's hue as the contrast allows.
const LIFT_STEP: f64 = 0.05;

/// `c` mixed `share` of the way to white, opaque.
fn mix_toward_white(c: Rgba, share: f64) -> Rgba {
    let mix = |v: u8| (f64::from(v) + (255.0 - f64::from(v)) * share).round() as u8;
    Rgba {
        r: mix(c.r),
        g: mix(c.g),
        b: mix(c.b),
        a: 1.0,
    }
}

/// Reads the current accent ladder, every step opaque (a = 1.0).
pub fn read_accent_ladder() -> windows::core::Result<AccentLadder> {
    let ui = UISettings::new()?;
    let get = |kind| -> windows::core::Result<Rgba> {
        let c: Color = ui.GetColorValue(kind)?;
        Ok(Rgba {
            r: c.R,
            g: c.G,
            b: c.B,
            a: 1.0,
        })
    };
    Ok(AccentLadder {
        dark3: get(UIColorType::AccentDark3)?,
        dark2: get(UIColorType::AccentDark2)?,
        dark1: get(UIColorType::AccentDark1)?,
        accent: get(UIColorType::Accent)?,
        light1: get(UIColorType::AccentLight1)?,
        light2: get(UIColorType::AccentLight2)?,
        light3: get(UIColorType::AccentLight3)?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn white_uses_the_given_alpha() {
        assert_eq!(
            Rgba::white(0.14),
            Rgba {
                r: 255,
                g: 255,
                b: 255,
                a: 0.14
            }
        );
    }

    #[test]
    fn a_dark_accent_takes_the_lighter_step() {
        let rgb = |hex: u32| Rgba {
            r: (hex >> 16) as u8,
            g: (hex >> 8) as u8,
            b: hex as u8,
            a: 1.0,
        };
        let header = rgb(0x242426);
        // a desktop PC's accent at Light2, about 2.2:1 on Peep's title row (UI review of card-ux, 2026-11-16).
        let mut ladder = AccentLadder {
            dark3: header,
            dark2: header,
            dark1: header,
            accent: header,
            light1: header,
            light2: rgb(0x105BA1),
            light3: rgb(0x99D9FF),
        };
        assert!(contrast(ladder.light2, header) < MARK_MIN_CONTRAST);
        assert_eq!(ladder.on_dark(header), ladder.light3);
        // Windows' default blue at Light2 stands out already.
        ladder.light2 = rgb(0x4CC2FF);
        assert_eq!(ladder.on_dark(header), ladder.light2);
        assert!((contrast(rgb(0xFFFFFF), rgb(0x000000)) - 21.0).abs() < 1e-9);
    }

    #[test]
    fn an_accent_too_dark_even_at_light3_is_lifted_to_the_contrast() {
        let rgb = |hex: u32| Rgba {
            r: (hex >> 16) as u8,
            g: (hex >> 8) as u8,
            b: hex as u8,
            a: 1.0,
        };
        let header = rgb(0x242426);
        // a desktop PC's ladder (AccentPalette, 2026-11-16): Light3 #146EC1, Light2 #105BA1.
        let ladder = AccentLadder {
            dark3: header,
            dark2: header,
            dark1: header,
            accent: header,
            light1: rgb(0x0E4E8A),
            light2: rgb(0x105BA1),
            light3: rgb(0x146EC1),
        };
        let mark = ladder.on_dark(header);
        assert!(contrast(mark, header) >= MARK_MIN_CONTRAST, "{mark:?}");
        assert!(mark.b > mark.r, "it stays blue: {mark:?}");
    }

    #[test]
    fn with_alpha_preserves_rgb() {
        let color = Rgba {
            r: 12,
            g: 34,
            b: 56,
            a: 0.9,
        };
        assert_eq!(
            color.with_alpha(0.75),
            Rgba {
                r: 12,
                g: 34,
                b: 56,
                a: 0.75
            }
        );
    }
}
