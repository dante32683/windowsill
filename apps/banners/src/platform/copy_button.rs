//! The card's "Copy 482913" button (`docs/design.md`, Copy button): its place in the card's layout, its paint, and
//! the result it shows on itself. `banners::passcode` decides whether a notice has a code. The code goes only onto
//! the card and, on a click, the clipboard: never into a log, an error, or an `Action`.
use super::{
    draw::{self, Text},
    surface,
};
use banners::{
    notices::Notice,
    passcode,
    placement::PixelRect,
    themes::{ResolvedFont, ResolvedTheme, Rgba},
};
use sill::button::{Kind, State};
use windows::{
    UI::Composition::{
        CompositionBrush, CompositionGraphicsDevice, Compositor, ContainerVisual, SpriteVisual,
    },
    Win32::{
        Foundation::HWND,
        Graphics::{
            Direct2D::{Common::D2D_RECT_F, D2D1_ROUNDED_RECT, ID2D1DeviceContext},
            DirectWrite::IDWriteFactory,
        },
    },
    core::Result,
};
use windows_numerics::{Matrix3x2, Vector2, Vector3};

/// WinUI's default `Button`: 32 DIP tall, with 11 DIP beside its label (`ButtonPadding` 11,5,11,6;
/// microsoft-ui-xaml `Button_themeresources.xaml`).
const HEIGHT_DIP: f64 = 32.;
const PADDING_DIP: f64 = 11.;
/// Between the card's text and the button, the gutter the header leaves before its "+N" pill (`PILL_GAP`).
const GAP_DIP: f64 = 8.;
/// How long the result stays on the button before its own label returns (cohesion rule 6, "for about 2 s").
pub const RESULT_MS: i64 = 2_000;

/// What a click did, shown on the button in place of its label.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    Copied,
    Failed,
}
impl Outcome {
    pub const fn label(self) -> &'static str {
        match self {
            Outcome::Copied => "Copied",
            Outcome::Failed => "Couldn't copy",
        }
    }
}
fn copy_label(code: &str) -> String {
    format!("Copy {code}")
}

/// Puts `code` on the clipboard, marked private so it stays out of clipboard history and cloud sync.
pub fn copy(owner: HWND, code: &str) -> Outcome {
    match sill::clipboard::copy_private_text(owner, code) {
        Ok(()) => Outcome::Copied,
        Err(error) => {
            super::paths::log(&format!("copy button: {error}"));
            Outcome::Failed
        }
    }
}

/// The button of a laid-out card: physical pixels from the card's top-left corner.
#[derive(Clone, PartialEq)]
pub struct CopyButton {
    pub code: String,
    pub rect: PixelRect,
}
impl CopyButton {
    /// The button for `notice` at the bottom of the card's text column, if it has a code. `top` is the bottom of
    /// the text above, in DIPs. It is as wide as the longest label it will show, so a result never resizes it.
    pub fn layout(
        factory: &IDWriteFactory,
        notice: &Notice,
        theme: &ResolvedTheme,
        scale: f64,
        (x, top, column): (f64, f64, f64),
    ) -> Result<Option<Self>> {
        let Some(code) = passcode::find(&notice.title, &notice.body) else {
            return Ok(None);
        };
        let mut widest: f64 = 0.;
        for label in [
            copy_label(&code).as_str(),
            Outcome::Copied.label(),
            Outcome::Failed.label(),
        ] {
            widest = widest.max(label_text(factory, label, theme, column)?.width);
        }
        let px = |dip: f64| (dip * scale).round_ties_even() as i32;
        let width = (widest + 2. * PADDING_DIP).min(column);
        Ok(Some(Self {
            code,
            rect: PixelRect::new(
                px(x),
                px(top + GAP_DIP),
                (width * scale).ceil() as i32,
                px(HEIGHT_DIP),
            ),
        }))
    }
    /// What the button adds to the card's height, in DIPs.
    pub const fn height_dip() -> f64 {
        GAP_DIP + HEIGHT_DIP
    }
    pub fn label(&self, outcome: Option<Outcome>) -> String {
        outcome.map_or_else(|| copy_label(&self.code), |o| o.label().into())
    }
    /// Draws the button with its top-left corner at the context's origin.
    pub fn draw(
        &self,
        dc: &ID2D1DeviceContext,
        factory: &IDWriteFactory,
        theme: &ResolvedTheme,
        scale: f64,
        state: State,
        outcome: Option<Outcome>,
    ) -> Result<()> {
        let (fill, ink) = colors(state, theme.title.color);
        let (width, height) = (
            f64::from(self.rect.width) / scale,
            f64::from(self.rect.height) / scale,
        );
        let label = label_text(
            factory,
            &self.label(outcome),
            theme,
            width - 2. * PADDING_DIP,
        )?;
        // SAFETY: `dc` is drawing on this thread, and its transform is restored before returning.
        unsafe {
            let mut old = Matrix3x2::identity();
            dc.GetTransform(&mut old);
            dc.SetTransform(&Matrix3x2 {
                M11: scale as f32,
                M22: scale as f32,
                ..old
            });
            let radius = sill::shape::CONTROL_RADIUS;
            let painted = dc
                .CreateSolidColorBrush(&draw::color(fill), None)
                .map(|brush| {
                    dc.FillRoundedRectangle(
                        &D2D1_ROUNDED_RECT {
                            rect: D2D_RECT_F {
                                left: 0.,
                                top: 0.,
                                right: width as f32,
                                bottom: height as f32,
                            },
                            radiusX: radius,
                            radiusY: radius,
                        },
                        &brush,
                    );
                })
                .and_then(|()| {
                    draw::draw_text(
                        dc,
                        &label,
                        (width - label.width).max(0.) / 2.,
                        (height - label.height) / 2.,
                        ink,
                    )
                });
            dc.SetTransform(&old);
            painted
        }
    }
}

fn label_text(
    factory: &IDWriteFactory,
    label: &str,
    theme: &ResolvedTheme,
    width: f64,
) -> Result<Text> {
    let font = ResolvedFont {
        color: theme.title.color,
        ..theme.body.clone()
    };
    draw::text(factory, label, &font, &theme.font_family, width, 1)
}

/// `sill::button`'s standard button, in the theme's text color: WinUI's fills are its white text color at low
/// opacity, so a theme with dark text gets a dark fill, as the "+N" pill does.
fn colors(state: State, text: Rgba) -> (Rgba, Rgba) {
    let ink = sill::palette::Rgba {
        r: text.r,
        g: text.g,
        b: text.b,
        a: 1.,
    };
    // The accent is an accent button's; a standard one never reads it.
    let look = Kind::Standard.look(state, ink, ink);
    (
        text.with_opacity(look.fill.a),
        text.with_opacity(look.ink.a),
    )
}

/// How the button follows the text crossfade when another notice takes over the card (`Popup::set_swap`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Fade {
    /// Both notices have a button, or no crossfade runs: it stays as it is.
    Steady,
    In,
    Out,
}
impl Fade {
    fn of(swapping: bool, had: bool, has: bool) -> Self {
        match (swapping, had, has) {
            (true, false, true) => Fade::In,
            (true, true, false) => Fade::Out,
            _ => Fade::Steady,
        }
    }
    fn opacity(self, swap: f64, has: bool) -> f64 {
        match self {
            Fade::Steady => f64::from(u8::from(has)),
            Fade::In => swap,
            Fade::Out => 1. - swap,
        }
    }
}

/// What the visual was last painted with, so a frame repaints only a change.
struct Painted {
    button: CopyButton,
    state: State,
    outcome: Option<Outcome>,
    scale: f64,
    theme: ResolvedTheme,
}

/// The button's visual on a card window.
pub struct CopyVisual {
    sprite: SpriteVisual,
    button: Option<CopyButton>,
    painted: Option<Painted>,
    fade: Fade,
}
impl CopyVisual {
    pub fn new(compositor: &Compositor, content: &ContainerVisual) -> Result<Self> {
        let clear = surface::solid(compositor, Rgba::new(0, 0, 0, 0))?;
        let sprite = surface::sprite(compositor, content, &clear, 1., 1.)?;
        sprite.SetOpacity(0.)?;
        Ok(Self {
            sprite,
            button: None,
            painted: None,
            fade: Fade::Steady,
        })
    }
    pub fn button(&self) -> Option<&CopyButton> {
        self.button.as_ref()
    }
    /// Takes the button of the card's new content; `swapping` says its text is crossfading from another notice's.
    pub fn set(&mut self, button: Option<CopyButton>, swapping: bool) -> Result<()> {
        self.fade = Fade::of(swapping, self.button.is_some(), button.is_some());
        self.button = button;
        self.set_swap(if swapping { 0. } else { 1. })
    }
    pub fn set_swap(&self, swap: f64) -> Result<()> {
        let opacity = self.fade.opacity(swap.clamp(0., 1.), self.button.is_some());
        self.sprite.SetOpacity(opacity as f32)
    }
    /// Removes the button and its surface, which holds the painting device.
    pub fn release(&mut self) -> Result<()> {
        self.button = None;
        self.painted = None;
        self.fade = Fade::Steady;
        self.sprite.SetOpacity(0.)?;
        self.sprite.SetBrush(None::<&CompositionBrush>)
    }
    #[allow(clippy::too_many_arguments)] // The popup's painting context and the button's state.
    pub fn paint(
        &mut self,
        compositor: &Compositor,
        device: &CompositionGraphicsDevice,
        factory: &IDWriteFactory,
        theme: &ResolvedTheme,
        scale: f64,
        state: State,
        outcome: Option<Outcome>,
    ) -> Result<()> {
        let Some(button) = &self.button else {
            return Ok(());
        };
        if self.painted.as_ref().is_some_and(|p| {
            p.button == *button
                && (p.state, p.outcome, p.scale) == (state, outcome, scale)
                && p.theme == *theme
        }) {
            return Ok(());
        }
        let (width, height) = (f64::from(button.rect.width), f64::from(button.rect.height));
        let brush = surface::painted_brush(compositor, device, width, height, |dc| {
            button.draw(dc, factory, theme, scale, state, outcome)
        })?;
        self.sprite.SetBrush(&brush)?;
        self.sprite.SetSize(Vector2 {
            X: width as f32,
            Y: height as f32,
        })?;
        self.sprite.SetOffset(Vector3 {
            X: button.rect.x as f32,
            Y: button.rect.y as f32,
            Z: 0.,
        })?;
        self.painted = Some(Painted {
            button: button.clone(),
            state,
            outcome,
            scale,
            theme: theme.clone(),
        });
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_button_fades_only_when_one_side_of_a_crossfade_lacks_it() {
        assert_eq!(Fade::of(false, false, true), Fade::Steady);
        assert_eq!(Fade::of(true, true, true), Fade::Steady);
        let arriving = Fade::of(true, false, true);
        assert_eq!(
            (arriving.opacity(0., true), arriving.opacity(1., true)),
            (0., 1.)
        );
        let leaving = Fade::of(true, true, false);
        assert_eq!(
            (leaving.opacity(0., false), leaving.opacity(1., false)),
            (1., 0.)
        );
        assert_eq!(Fade::Steady.opacity(0.5, false), 0.);
    }

    #[test]
    fn the_fill_is_winuis_standard_button_in_the_themes_text_color() {
        let white = Rgba::new(255, 255, 255, 255);
        let fill = |state| colors(state, white).0.a;
        assert_eq!(
            [State::Rest, State::Hover, State::Pressed].map(fill),
            [0x0F, 0x15, 0x08]
        );
        let black = Rgba::new(0, 0, 0, 255);
        assert_eq!(colors(State::Rest, black).0, Rgba::new(0, 0, 0, 0x0F));
    }

    /// Cards laid out with the shipped theme; the text is measured by DirectWrite, with no window.
    fn layouts(title: &str, body: &str, scale: f64) -> (ResolvedTheme, draw::Content) {
        use banners::{engine::Card, notices::GroupKey, themes};
        use windows::Win32::Graphics::DirectWrite::{
            DWRITE_FACTORY_TYPE_SHARED, DWriteCreateFactory,
        };
        let presets = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("assets/themes");
        let spec = themes::ThemeStore::new(vec![presets])
            .load("smoke")
            .unwrap();
        let theme = themes::resolve("smoke", &spec, &themes::AccentPalette::default()).unwrap();
        let key = GroupKey::new("app", None);
        let notice = Notice::new(1, "app", "Messages", title, body, 0, key.clone());
        let card = Card::new(1, key, vec![notice], 0, None, 5000);
        let factory = unsafe { DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED) }.unwrap();
        let content = draw::Content::layout(&factory, &card, &theme, scale).unwrap();
        (theme, content)
    }

    #[test]
    fn the_button_adds_its_own_row_inside_the_card_however_long_the_text() {
        let long = "Your verification code is 482913. ".repeat(12);
        for scale in [1., 1.25, 1.5, 2.] {
            for body in ["Your One-Time Passcode is 482913.", long.as_str()] {
                let (theme, with) = layouts("226200", body, scale);
                let (_, without) = layouts("226200", &body.replace("482913", "pending"), scale);
                let button = with.copy.expect("the body holds a code");
                assert_eq!(button.code, "482913");
                assert_eq!(with.height, without.height + CopyButton::height_dip());
                let card = PixelRect::new(
                    0,
                    0,
                    (theme.width * scale) as i32,
                    (with.height * scale) as i32,
                );
                assert_eq!(button.rect.intersection(card), Some(button.rect));
                // Clear of the stacked card's expand zone along the bottom edge.
                assert_eq!(
                    button
                        .rect
                        .intersection(banners::placement::expand_zone(card, scale)),
                    None
                );
                assert!(without.copy.is_none());
            }
        }
    }
}
