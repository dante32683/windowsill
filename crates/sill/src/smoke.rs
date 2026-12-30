//! The Smoke glass tokens: one neutral dark gray for every floating surface in the suite.
use crate::palette::Rgba;

/// The tint's gray: WinUI's default dark acrylic, `AcrylicBackgroundFillColorDefaultBrush` and
/// `AcrylicInAppFillColorDefaultBrush` in the dark theme (TintColor and FallbackColor #2C2C2C, microsoft-ui-xaml
/// `AcrylicBrush_themeresources.xaml`), so the suite's glass reads like Windows 11's own flyouts and menus. Neutral,
/// not the accent ladder's Dark2: the accent marks selection and emphasis only (chosen 2026-11-16, "Neutral glass in
/// the apps"; `docs/design.md`, Glass).
const TINT_GRAY: u8 = 0x2C;
/// The same brush's TintOpacity and TintLuminosityOpacity (dark theme, `AcrylicBrush_themeresources.xaml`): the
/// tint at 15% over a luminosity layer of the same gray at 96% (`sill::glass`).
const TINT_ALPHA: f64 = 0.15;
const LUMINOSITY_ALPHA: f64 = 0.96;
// docs/design.md, Glass: white hairline at 14%.
const RIM_ALPHA: f64 = 0.14;

/// Smoke, the suite's one glass recipe (`docs/design.md`): WinUI's dark acrylic (a neutral gray luminosity layer at
/// 96% and the same gray tint at 15% over the blurred backdrop) and a 14% white hairline rim, with no top band and
/// no sheen.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SmokeTokens {
    pub tint: Rgba,
    /// The luminosity layer's color under the tint (`sill::glass`).
    pub luminosity: Rgba,
    pub rim: Rgba,
}

impl SmokeTokens {
    /// The recipe's tokens. They no longer depend on the accent color, so nothing has to read it to draw glass.
    pub const NEUTRAL: SmokeTokens = SmokeTokens {
        tint: Rgba {
            r: TINT_GRAY,
            g: TINT_GRAY,
            b: TINT_GRAY,
            a: TINT_ALPHA,
        },
        luminosity: Rgba {
            r: TINT_GRAY,
            g: TINT_GRAY,
            b: TINT_GRAY,
            a: LUMINOSITY_ALPHA,
        },
        rim: Rgba {
            r: 255,
            g: 255,
            b: 255,
            a: RIM_ALPHA,
        },
    };
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn smoke_is_neutral_gray_with_the_recipe_alphas() {
        let smoke = SmokeTokens::NEUTRAL;
        assert_eq!(
            (smoke.tint.r, smoke.tint.g, smoke.tint.b, smoke.tint.a),
            (0x2C, 0x2C, 0x2C, 0.15)
        );
        assert_eq!(
            smoke.luminosity,
            Rgba {
                a: 0.96,
                ..smoke.tint
            }
        );
        assert_eq!(smoke.rim, Rgba::white(0.14));
    }
}
