//! The theme shadow the suite's popups cast in their own compositor tree, inside a window grown by the shadow's
//! room, so the shadow is part of the popup's visuals: it fades and moves with them, and nothing of it is left once
//! they are gone. WinUI does the same for its flyouts and tooltips (a `ThemeShadow` on the popup's content, which
//! its fade animations carry), where a frame from Windows (DWM's window shadow) would stay at full strength while
//! the content faded, and outlast it by a frame (seen 2026-11-16: an empty shadow after the result tip's fade).
//!
//! A window that wants it draws its own corners and shadow and drops DWM's frame (no `WS_CAPTION`, no DWM corner
//! preference), as `sill::tip`, `sill::dropdown`, Scout's popup, and Stash's panel do; a captioned window's DWM
//! frame, backdrop edge, and shadow stay at full strength while its visuals fade. `Body` is that whole recipe: the
//! shadow at the bottom of the window's root and, over it, the popup's body, `Room` in from the window's corner and
//! cut to its rounded corners. The glass (a host-backdrop brush) goes inside the body, so the clip keeps it off the
//! shadow's room, which stays transparent.
//!
//! The numbers are WinUI's recipe (microsoft-ui-xaml `DropShadowRecipe.h`): an element at `Translation.Z` z casts,
//! for z up to 32, only a directional shadow whose blur is z / 2, shifted down by half of that, at 0.26 opacity in
//! the dark theme. Microsoft Learn, "Layering and elevation in Windows", puts flyouts at 32 and tooltips at 16.

use crate::{palette::Rgba, tip::solid};
use windows::{
    UI::Composition::{
        CompositionRoundedRectangleGeometry, CompositionVisualSurface, Compositor, ContainerVisual,
        SpriteVisual,
    },
    core::Result,
};
use windows_numerics::{Vector2, Vector3};

/// An elevation's shadow, in DIPs.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Elevation {
    blur: f32,
    offset_y: f32,
}

/// The dark theme's directional shadow opacity in WinUI's recipe.
const OPACITY: f32 = 0.26;

impl Elevation {
    /// The shadow of an element at `Translation.Z` `z` (32 or lower, where the recipe casts no ambient shadow).
    const fn at(z: f32) -> Elevation {
        Elevation {
            blur: z / 2.0,
            offset_y: z / 4.0,
        }
    }

    /// The room the shadow needs around its element inside the window, in pixels at `scale`. As WinUI's recipe
    /// reserves it: the blur at the sides, the blur less the offset above, and the blur plus the offset below.
    pub fn room(self, scale: f32) -> Room {
        let px = |dips: f32| (dips * scale).ceil() as i32;
        Room {
            side: px(self.blur),
            top: px(self.blur - self.offset_y),
            bottom: px(self.blur + self.offset_y),
        }
    }
}

/// The shadow's room around a popup's body inside its window, in pixels: `side` at the left and the right, `top`
/// above, and `bottom` below. The default is no room.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Room {
    pub side: i32,
    pub top: i32,
    pub bottom: i32,
}

impl Room {
    /// The window `(x, y, w, h)` holding a body `(w, h)` at `(x, y)` on screen with this room around it.
    pub fn window(self, (x, y): (i32, i32), (w, h): (i32, i32)) -> (i32, i32, i32, i32) {
        (
            x - self.side,
            y - self.top,
            w + 2 * self.side,
            h + self.top + self.bottom,
        )
    }

    /// A point in the window's client pixels as a point in the body's own pixels (its top-left corner at 0, 0).
    pub fn body_point(self, (x, y): (i32, i32)) -> (i32, i32) {
        (x - self.side, y - self.top)
    }

    /// Whether a point in the window's client pixels is on a body `(w, h)` pixels, not in the shadow's room.
    pub fn on_body(self, client: (i32, i32), (w, h): (i32, i32)) -> bool {
        let (x, y) = self.body_point(client);
        (0..w).contains(&x) && (0..h).contains(&y)
    }

    /// Where the body sits inside the window, as a visual's offset.
    pub fn offset(self) -> Vector3 {
        Vector3 {
            X: self.side as f32,
            Y: self.top as f32,
            Z: 0.0,
        }
    }
}

/// A popup's body with its shadow, in a window grown by the shadow's room: the shadow at the bottom of the
/// window's root, and over it `visual`, the body, `room` in from the window's corner and cut to rounded corners.
/// The popup puts its glass and drawing inside `visual`, and fades the whole root, so the shadow fades with them.
/// `resize` follows a body whose size changes (a tooltip's words, Scout's popup growing a list).
pub struct Body {
    pub visual: ContainerVisual,
    corners: CompositionRoundedRectangleGeometry,
    shadow: Cast,
    pub room: Room,
}

impl Body {
    /// Puts `elevation`'s shadow and an empty body on `root`, the window's root visual, with corners of `radius`
    /// pixels at `scale`. It has no size until `resize`.
    pub fn new(
        compositor: &Compositor,
        root: &ContainerVisual,
        elevation: Elevation,
        radius: f32,
        scale: f32,
    ) -> Result<Body> {
        let room = elevation.room(scale);
        let shadow = Cast::new(compositor, root, elevation, room.offset(), radius, scale)?;
        let corners = compositor.CreateRoundedRectangleGeometry()?;
        corners.SetCornerRadius(Vector2 {
            X: radius,
            Y: radius,
        })?;
        let visual = compositor.CreateContainerVisual()?;
        visual.SetOffset(room.offset())?;
        visual.SetClip(&compositor.CreateGeometricClipWithGeometry(&corners)?)?;
        root.Children()?.InsertAtTop(&visual)?;
        Ok(Body {
            visual,
            corners,
            shadow,
            room,
        })
    }

    /// Sizes the body, its rounded clip, and its shadow to `size` pixels. The body's children keep their own sizes,
    /// so a body shorter than its drawing shows only its top part.
    pub fn resize(&self, size: Vector2) -> Result<()> {
        self.visual.SetSize(size)?;
        self.corners.SetSize(size)?;
        self.shadow.resize(size)
    }
}

/// A flyout or menu (the suite's dropdown).
pub const FLYOUT: Elevation = Elevation::at(32.0);
/// A tooltip (`sill::tip`).
pub const TOOLTIP: Elevation = Elevation::at(16.0);

/// A shadow cast under everything in a popup's root: a sprite the element's size whose drop shadow is cast from a
/// black silhouette with the element's rounded corners, so the shadow follows the corners. The element's own
/// glass covers the shadow's part under it. `resize` follows an element whose size changes (a tooltip's words).
pub struct Cast {
    silhouette: SpriteVisual,
    shape: CompositionRoundedRectangleGeometry,
    mask: CompositionVisualSurface,
    caster: SpriteVisual,
}

impl Cast {
    /// Puts `elevation`'s shadow at the bottom of `root`, for an element at `at` (pixels from the window's corner)
    /// with corners of `radius` pixels, at `scale`. It has no size until `resize`.
    pub fn new(
        compositor: &Compositor,
        root: &ContainerVisual,
        elevation: Elevation,
        at: Vector3,
        radius: f32,
        scale: f32,
    ) -> Result<Cast> {
        let shape = compositor.CreateRoundedRectangleGeometry()?;
        shape.SetCornerRadius(Vector2 {
            X: radius,
            Y: radius,
        })?;
        let silhouette = compositor.CreateSpriteVisual()?;
        silhouette.SetBrush(&solid(compositor, Rgba::black(1.0))?)?;
        silhouette.SetClip(&compositor.CreateGeometricClipWithGeometry(&shape)?)?;
        let mask = compositor.CreateVisualSurface()?;
        mask.SetSourceVisual(&silhouette)?;
        let shadow = compositor.CreateDropShadow()?;
        shadow.SetBlurRadius(elevation.blur * scale)?;
        shadow.SetOffset(Vector3 {
            X: 0.0,
            Y: elevation.offset_y * scale,
            Z: 0.0,
        })?;
        shadow.SetOpacity(OPACITY)?;
        shadow.SetMask(&compositor.CreateSurfaceBrushWithSurface(&mask)?)?;
        let caster = compositor.CreateSpriteVisual()?;
        caster.SetOffset(at)?;
        caster.SetShadow(&shadow)?;
        root.Children()?.InsertAtBottom(&caster)?;
        Ok(Cast {
            silhouette,
            shape,
            mask,
            caster,
        })
    }

    /// Casts the shadow of an element `size` pixels.
    pub fn resize(&self, size: Vector2) -> Result<()> {
        self.shape.SetSize(size)?;
        self.silhouette.SetSize(size)?;
        self.mask.SetSourceSize(size)?;
        self.caster.SetSize(size)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn room(side: i32, top: i32, bottom: i32) -> Room {
        Room { side, top, bottom }
    }

    #[test]
    fn a_flyout_leaves_winuis_room_for_its_shadow() {
        assert_eq!(FLYOUT.room(1.0), room(16, 8, 24));
        assert_eq!(FLYOUT.room(1.25), room(20, 10, 30));
        assert_eq!(
            FLYOUT.room(1.5),
            room(24, 12, 36),
            "it scales with the monitor"
        );
    }

    #[test]
    fn the_window_grows_by_the_room_and_points_map_back_onto_the_body() {
        let r = TOOLTIP.room(1.25);
        assert_eq!(r.window((100, 200), (80, 38)), (90, 195, 100, 58));
        assert_eq!(r.body_point((10, 5)), (0, 0), "the body's corner");
        assert!(r.on_body((10, 5), (80, 38)));
        assert!(r.on_body((89, 42), (80, 38)), "the body's last pixel");
        assert!(!r.on_body((9, 5), (80, 38)), "the room at the left");
        assert!(!r.on_body((10, 43), (80, 38)), "the room below");
        assert!(!r.on_body((90, 5), (80, 38)), "the room at the right");
    }

    #[test]
    fn a_tooltip_casts_half_a_flyouts_shadow() {
        assert_eq!(
            TOOLTIP,
            Elevation {
                blur: 8.0,
                offset_y: 4.0
            }
        );
        assert_eq!(TOOLTIP.room(1.0), room(8, 4, 12));
        assert_eq!(TOOLTIP.room(1.25), room(10, 5, 15));
    }
}
