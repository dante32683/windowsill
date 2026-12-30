//! Button states: what a button draws at rest, under the pointer, pressed, and disabled, for every kind of button
//! the suite draws. Everything clickable has hover and press states (`docs/design.md`, Cohesion rule 6); this is
//! where their fills live, so a new button takes them from here instead of picking its own numbers.
//!
//! Two families:
//! - Filled buttons ([`Kind`]): WinUI's own `Button` and `AccentButton` in the dark theme, value for value. Their
//!   fills are WinUI's `ControlFillColor*` and `AccentFillColor*` brushes, and their ink its `TextFillColor*` and
//!   `TextOnAccentFillColor*` (microsoft-ui-xaml `controls/dev/CommonStyles/Button_themeresources.xaml`, the
//!   `Default` dictionary, which names the brushes, and `Common_themeresources_any.xaml`, which gives their colors).
//! - Overlays ([`Overlay`]): white laid over whatever is behind, transparent at rest. Icon buttons, rows, menu rows,
//!   cards, and the close chip. Each pair is the value the suite already draws and documents, with its source; they
//!   differ from WinUI's subtle fills on purpose where noted.
//!
//! Press feedback is instant (Cohesion rule 5); an app that eases hover in does so with its own hover spring.

use crate::palette::Rgba;

/// A button's state, as WinUI's button templates name them (`CommonStates`: Normal, PointerOver, Pressed, Disabled).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum State {
    Rest,
    Hover,
    Pressed,
    Disabled,
}

impl State {
    /// The state of a button the pointer is `hovered` over and has `pressed`: disabled wins, then pressed. A press
    /// shows until its release even with the pointer moved off, as every button in the suite does; the release
    /// acts only on the button it began on.
    pub const fn of(hovered: bool, pressed: bool, enabled: bool) -> State {
        match (enabled, pressed, hovered) {
            (false, ..) => State::Disabled,
            (true, true, _) => State::Pressed,
            (true, false, true) => State::Hover,
            (true, false, false) => State::Rest,
        }
    }
}

/// `alpha` out of 255, as the theme resources write it (`#0FFFFFFF` is white at 15/255).
const fn of_255(alpha: u8) -> f64 {
    alpha as f64 / 255.0
}

// WinUI's dark-theme colors (`Common_themeresources_any.xaml`, `Default` dictionary).
/// `ControlFillColorDefault`, #0FFFFFFF: a standard button at rest.
pub const CONTROL_FILL_DEFAULT: Rgba = Rgba::white(of_255(0x0F));
/// `ControlFillColorSecondary`, #15FFFFFF: a standard button under the pointer.
pub const CONTROL_FILL_SECONDARY: Rgba = Rgba::white(of_255(0x15));
/// `ControlFillColorTertiary`, #08FFFFFF: a standard button pressed.
pub const CONTROL_FILL_TERTIARY: Rgba = Rgba::white(of_255(0x08));
/// `ControlFillColorDisabled`, #0BFFFFFF.
pub const CONTROL_FILL_DISABLED: Rgba = Rgba::white(of_255(0x0B));
/// `AccentFillColorSecondaryBrush` and `AccentFillColorTertiaryBrush` are the accent (`AccentFillColorDefault`,
/// `SystemAccentColorLight2`) at these opacities: an accent button under the pointer, and pressed.
pub const ACCENT_FILL_SECONDARY_OPACITY: f64 = 0.9;
pub const ACCENT_FILL_TERTIARY_OPACITY: f64 = 0.8;
/// `AccentFillColorDisabled`, #28FFFFFF.
pub const ACCENT_FILL_DISABLED: Rgba = Rgba::white(of_255(0x28));
/// `TextFillColorSecondary` (#C5FFFFFF) and `TextFillColorDisabled` (#5DFFFFFF): the primary text's white at these
/// opacities, a standard button's label pressed and disabled.
pub const TEXT_FILL_SECONDARY_OPACITY: f64 = of_255(0xC5);
pub const TEXT_FILL_DISABLED_OPACITY: f64 = of_255(0x5D);
/// `TextOnAccentFillColorPrimary` (#000000), `TextOnAccentFillColorSecondary` (#80000000), and
/// `TextOnAccentFillColorDisabled` (#87FFFFFF): an accent button's label at rest and hovered, pressed, and disabled.
pub const TEXT_ON_ACCENT_PRIMARY: Rgba = Rgba::black(1.0);
pub const TEXT_ON_ACCENT_SECONDARY: Rgba = Rgba::black(of_255(0x80));
pub const TEXT_ON_ACCENT_DISABLED: Rgba = Rgba::white(of_255(0x87));

/// A filled button's kind: WinUI's default `Button` style, or `AccentButtonStyle`, the default answer of a dialog.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Standard,
    Accent,
}

/// What a filled button draws: its fill and its label's ink.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Look {
    pub fill: Rgba,
    pub ink: Rgba,
}

impl Kind {
    /// The button's look in `state`. `accent` is the app's accent fill (WinUI's `SystemAccentColorLight2`; Peep's
    /// lifts a dark accent, `AccentLadder::on_dark`), and `text` the app's primary text color, which WinUI draws as
    /// white and dims by opacity: a standard label keeps the app's text color and takes WinUI's opacities.
    pub fn look(self, state: State, accent: Rgba, text: Rgba) -> Look {
        let text_at = |opacity: f64| text.with_alpha(text.a * opacity);
        match (self, state) {
            (Kind::Standard, State::Rest) => Look {
                fill: CONTROL_FILL_DEFAULT,
                ink: text,
            },
            (Kind::Standard, State::Hover) => Look {
                fill: CONTROL_FILL_SECONDARY,
                ink: text,
            },
            (Kind::Standard, State::Pressed) => Look {
                fill: CONTROL_FILL_TERTIARY,
                ink: text_at(TEXT_FILL_SECONDARY_OPACITY),
            },
            (Kind::Standard, State::Disabled) => Look {
                fill: CONTROL_FILL_DISABLED,
                ink: text_at(TEXT_FILL_DISABLED_OPACITY),
            },
            (Kind::Accent, State::Rest) => Look {
                fill: accent,
                ink: TEXT_ON_ACCENT_PRIMARY,
            },
            (Kind::Accent, State::Hover) => Look {
                fill: accent.with_alpha(accent.a * ACCENT_FILL_SECONDARY_OPACITY),
                ink: TEXT_ON_ACCENT_PRIMARY,
            },
            (Kind::Accent, State::Pressed) => Look {
                fill: accent.with_alpha(accent.a * ACCENT_FILL_TERTIARY_OPACITY),
                ink: TEXT_ON_ACCENT_SECONDARY,
            },
            (Kind::Accent, State::Disabled) => Look {
                fill: ACCENT_FILL_DISABLED,
                ink: TEXT_ON_ACCENT_DISABLED,
            },
        }
    }
}

/// White laid over whatever is behind a control that is transparent at rest: these opacities under the pointer and
/// pressed. Rest and disabled draw nothing.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Overlay {
    pub hover: f64,
    pub pressed: f64,
}

impl Overlay {
    /// The white's opacity in `state`.
    pub const fn alpha(self, state: State) -> f64 {
        match state {
            State::Hover => self.hover,
            State::Pressed => self.pressed,
            State::Rest | State::Disabled => 0.0,
        }
    }

    /// The fill in `state`: white at [`Overlay::alpha`].
    pub const fn fill(self, state: State) -> Rgba {
        Rgba::white(self.alpha(state))
    }
}

/// Icon buttons on Peep's card: the title row's actions, the edit and trim rows, the play bar, and the Contents
/// list's pin. Stronger than WinUI's subtle fills (`SubtleFillColorSecondary` #0FFFFFFF, `SubtleFillColorTertiary`
/// #0AFFFFFF), and a press one step stronger than hover rather than fainter, so the press reads on the solid title
/// row and over a video frame alike (`crates/preview-card/docs/actions.md`; `apps/peep/docs/viewers.md`, Video).
pub const ICON: Overlay = Overlay {
    hover: 0.10,
    pressed: 0.16,
};

/// List rows and cards: Scout's and Stash's rows and More buttons, Peep's index sheet tiles, and the whole card of
/// Banners, Flip, and Glimpse. Banners' C# motion tokens (`MotionTokens.cs:16-23`, `apps/banners/docs/
/// visual-source-map.md`, Card hover / press), which the other apps took with them.
pub const ROW: Overlay = Overlay {
    hover: 0.07,
    pressed: 0.12,
};

/// Menu rows (`sill::dropdown`) and the controls styled like them (Peep's find arrows): WinUI's menu item fills,
/// `MenuFlyoutItemBackgroundPointerOver` = `SubtleFillColorSecondary` (#0FFFFFFF, about 6%) and the pressed
/// `SubtleFillColorTertiary` (#0AFFFFFF, about 4%), each a touch stronger so the row reads on the Smoke tint.
pub const MENU_ROW: Overlay = Overlay {
    hover: 0.09,
    pressed: 0.06,
};

/// The close chip (`sill::close_chip`, Banners' own chip): white blended into the chip's fill. Banners'
/// `MotionTokens.cs`, via `apps/banners/src/motion.rs` (`apps/banners/docs/stack-spec.md`: 12% and 22%).
pub const CHIP: Overlay = Overlay {
    hover: 0.12,
    pressed: 0.22,
};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_press_wins_over_hover_and_disabled_over_both() {
        assert_eq!(State::of(false, false, true), State::Rest);
        assert_eq!(State::of(true, false, true), State::Hover);
        assert_eq!(State::of(true, true, true), State::Pressed);
        assert_eq!(
            State::of(false, true, true),
            State::Pressed,
            "a press held off the button stays pressed"
        );
        assert_eq!(State::of(true, true, false), State::Disabled);
    }

    #[test]
    fn the_standard_button_is_winuis() {
        let text = Rgba::white(1.0);
        let accent = Rgba {
            r: 0x4C,
            g: 0xC2,
            b: 0xFF,
            a: 1.0,
        };
        // #0FFFFFFF, #15FFFFFF, #08FFFFFF: brighter under the pointer, fainter than rest when pressed.
        let fill = |state| Kind::Standard.look(state, accent, text).fill.a;
        assert!(fill(State::Hover) > fill(State::Rest) && fill(State::Pressed) < fill(State::Rest));
        assert!((fill(State::Rest) - 15.0 / 255.0).abs() < 1e-9);
        let pressed = Kind::Standard.look(State::Pressed, accent, text).ink;
        assert!(
            (pressed.a - 197.0 / 255.0).abs() < 1e-9 && pressed.r == 0xFF,
            "{pressed:?}"
        );
    }

    #[test]
    fn the_accent_button_fades_toward_the_backdrop_and_its_label_dims_on_a_press() {
        let accent = Rgba {
            r: 0x4C,
            g: 0xC2,
            b: 0xFF,
            a: 1.0,
        };
        let look = |state| Kind::Accent.look(state, accent, Rgba::white(1.0));
        assert_eq!(look(State::Rest).fill, accent);
        assert_eq!(look(State::Hover).fill, accent.with_alpha(0.9));
        assert_eq!(look(State::Pressed).fill, accent.with_alpha(0.8));
        assert_eq!(look(State::Rest).ink, Rgba::black(1.0));
        assert!((look(State::Pressed).ink.a - 128.0 / 255.0).abs() < 1e-9);
    }

    #[test]
    fn overlays_draw_nothing_at_rest_and_the_menu_row_stays_a_touch_over_winuis_subtle_fills() {
        for overlay in [ICON, ROW, MENU_ROW, CHIP] {
            assert_eq!(overlay.alpha(State::Rest), 0.0);
            assert_eq!(overlay.alpha(State::Disabled), 0.0);
            assert!(overlay.alpha(State::Hover) > 0.0 && overlay.alpha(State::Pressed) > 0.0);
        }
        assert!(MENU_ROW.hover > of_255(0x0F) && MENU_ROW.pressed > of_255(0x0A));
        assert_eq!(ROW.fill(State::Pressed), Rgba::white(0.12));
    }
}
