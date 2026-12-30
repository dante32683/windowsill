//! The card's composition tree on the render window: a drop shadow masked by the card's silhouette, the backdrop
//! (Smoke glass or a solid fill), and two drawing surfaces for the title row and content (the one shown, and the
//! picture it replaced, which crossfades into it while the card morphs), all clipped to the card's rounded rectangle
//! under one root that the motions animate. During a crossfade one sprite shows both pictures through `blend`, a
//! premultiplied mix, and the new picture's own sprite waits hidden until the fade ends.
//!
//! The backdrop and both pictures take the root's size (`RelativeSizeAdjustment`), and the pictures stretch to fill
//! it, so a morph animates the root's `Size` and the clip's and they follow. The shadow keeps the resting card's
//! size and is scaled to the frame instead: resizing it would blur its mask again every frame, which measured
//! 30 fps on a large card.

use crate::{Backdrop, geometry::Px};
use peep_viewer::{Gfx, style};
use sill::shape;
use std::cell::Cell;
use windows::{
    Foundation::Size as WinSize,
    Graphics::{
        DirectX::{DirectXAlphaMode, DirectXPixelFormat},
        SizeInt32,
    },
    UI::Composition::{
        CompositionBrush, CompositionDrawingSurface, CompositionEffectBrush, CompositionGeometricClip, CompositionGraphicsDevice,
        CompositionRoundedRectangleGeometry, CompositionStretch, CompositionSurfaceBrush, CompositionVisualSurface, Compositor,
        ContainerVisual, Desktop::DesktopWindowTarget, DropShadow, SpriteVisual,
    },
    Win32::{
        Foundation::{HWND, RECT},
        Graphics::Direct2D::Common::D2D1_COLOR_F,
        System::WinRT::Composition::{ICompositorDesktopInterop, ICompositorInterop},
    },
    core::{HSTRING, Interface, Result},
};
use windows_numerics::{Vector2, Vector3};

pub(crate) mod blend;

/// The animated properties' names, as `StartAnimation` and `StopAnimation` take them.
pub const OFFSET: &str = "Offset";
pub const SIZE: &str = "Size";
pub const SCALE: &str = "Scale";
pub const OPACITY: &str = "Opacity";

/// A surface this small costs nothing: what the spare layer holds.
const SPARE_SURFACE: SizeInt32 = SizeInt32 { Width: 1, Height: 1 };
/// A visual with this `RelativeSizeAdjustment` (and no size of its own) is as big as its parent.
const FILL_PARENT: Vector2 = Vector2 { X: 1.0, Y: 1.0 };

/// One picture of the card: a drawing surface, and the visual that shows it stretched over the card.
struct Layer {
    surface: CompositionDrawingSurface,
    /// Shows `surface` on `sprite`; `use_device` points it at the new device's surface.
    brush: CompositionSurfaceBrush,
    sprite: SpriteVisual,
}

pub struct Tree {
    /// The card's thread raised for as long as the card has a tree, from the open to the end of its close
    /// (`sill::priority`; here and not on `Card` for card.rs's size ratchet).
    _raised: sill::priority::Raised,
    _target: DesktopWindowTarget,
    pub compositor: Compositor,
    pub(crate) device: CompositionGraphicsDevice,
    /// The backdrop, under everything else that is clipped to the card.
    pub(crate) background: SpriteVisual,
    /// The card's rounded outline as a clip, shared by everything under the root.
    pub(crate) clip: CompositionGeometricClip,
    /// The page a wheel glide is sliding, between the backdrop and the pictures (`page.rs`).
    pub(crate) page: Option<crate::page::Page>,
    /// The two pictures. `layers[front]` is the card as it is now, the one the card draws on. The other is spare:
    /// one pixel and hidden, except during a crossfade, when it holds the picture being replaced and its sprite
    /// shows `fade` instead of its own brush.
    layers: [Layer; 2],
    front: usize,
    /// The mix of the old and the new picture a crossfade shows (`blend`); on no sprite at rest.
    fade: CompositionEffectBrush,
    /// Whether the front surface holds a finished picture (false from a resize or a new device until the next
    /// draw). Only a finished picture can fade out.
    front_drawn: Cell<bool>,
    pub root: ContainerVisual,
    /// The visual that casts the shadow, the resting card's size. A morph animates its scale.
    pub shadow: SpriteVisual,
    drop_shadow: DropShadow,
    /// The clip of everything under the root. A morph animates its size with the root's.
    pub card_shape: CompositionRoundedRectangleGeometry,
    /// The silhouette the shadow is cast from: always the resting card, whatever the clip is animating to.
    mask_shape: CompositionRoundedRectangleGeometry,
    shadow_mask: CompositionVisualSurface,
}

fn ui_color(c: D2D1_COLOR_F) -> windows::UI::Color {
    let byte = |v: f32| (v.clamp(0.0, 1.0) * f32::from(u8::MAX)).round() as u8;
    windows::UI::Color { A: byte(c.a), R: byte(c.r), G: byte(c.g), B: byte(c.b) }
}

fn solid(compositor: &Compositor, c: D2D1_COLOR_F) -> Result<CompositionBrush> {
    compositor.CreateColorBrushWithColor(ui_color(c))?.cast()
}

/// A composition graphics device that draws with `gfx`'s Direct2D device.
fn graphics_device(compositor: &Compositor, gfx: &Gfx) -> Result<CompositionGraphicsDevice> {
    // The viewer owns its Direct2D device, and the composition surfaces draw with that same one.
    // SAFETY: `gfx.d2d` is a live Direct2D device this thread created.
    unsafe { compositor.cast::<ICompositorInterop>()?.CreateGraphicsDevice(&gfx.d2d) }
}

/// A one-pixel drawing surface of `device`.
fn spare_surface(device: &CompositionGraphicsDevice) -> Result<CompositionDrawingSurface> {
    device.CreateDrawingSurface(
        WinSize { Width: SPARE_SURFACE.Width as f32, Height: SPARE_SURFACE.Height as f32 },
        DirectXPixelFormat::B8G8R8A8UIntNormalized,
        DirectXAlphaMode::Premultiplied,
    )
}

/// A picture layer on `device`, clipped to `clip` and filling its parent.
fn layer(compositor: &Compositor, device: &CompositionGraphicsDevice, clip: &CompositionGeometricClip) -> Result<Layer> {
    let surface = spare_surface(device)?;
    let brush = compositor.CreateSurfaceBrushWithSurface(&surface)?;
    brush.SetStretch(CompositionStretch::Fill)?;
    let sprite = compositor.CreateSpriteVisual()?;
    sprite.SetBrush(&brush)?;
    sprite.SetClip(clip)?;
    sprite.SetRelativeSizeAdjustment(FILL_PARENT)?;
    Ok(Layer { surface, brush, sprite })
}

fn vector(r: Px) -> Vector2 {
    Vector2 { X: r.w as f32, Y: r.h as f32 }
}

fn surface_size(card: Px) -> SizeInt32 {
    SizeInt32 { Width: card.w.max(1), Height: card.h.max(1) }
}

/// Makes `sprite` fully visible, ending any fade on it.
fn show(sprite: &SpriteVisual) -> Result<()> {
    sprite.StopAnimation(&HSTRING::from(OPACITY))?;
    sprite.SetOpacity(1.0)
}

/// Makes `sprite` invisible, ending any fade on it.
fn hide(sprite: &SpriteVisual) -> Result<()> {
    sprite.StopAnimation(&HSTRING::from(OPACITY))?;
    sprite.SetOpacity(0.0)
}

impl Tree {
    /// Builds the tree on `render`, transparent until a motion fades it in. `gfx`'s Direct2D device draws the surface.
    pub fn new(render: HWND, gfx: &Gfx, backdrop: Backdrop, scale: f32) -> Result<Tree> {
        let raised = sill::priority::Raised::new();
        let compositor = Compositor::new()?;
        // SAFETY: `render` is the card's live render window, on this thread.
        let target: DesktopWindowTarget =
            unsafe { compositor.cast::<ICompositorDesktopInterop>()?.CreateDesktopWindowTarget(render, false)? };
        let root = compositor.CreateContainerVisual()?;
        // Commit the fully drawn card while transparent, then fade it in once it has composed.
        root.SetOpacity(0.0)?;
        target.SetRoot(&root)?;
        let device = graphics_device(&compositor, gfx)?;
        let back = match backdrop {
            Backdrop::Glass(tint) => {
                let tint = compositor
                    .CreateColorBrushWithColor(windows::UI::Color {
                        A: (tint.a * f64::from(u8::MAX)).round() as u8,
                        R: tint.r,
                        G: tint.g,
                        B: tint.b,
                    })?
                    .cast()?;
                sill::glass::glass_brush(&compositor, &tint)?
            }
            Backdrop::Solid(fill) => solid(&compositor, fill)?,
        };
        let corner = Vector2 { X: shape::WINDOW_RADIUS * scale, Y: shape::WINDOW_RADIUS * scale };
        let card_shape = compositor.CreateRoundedRectangleGeometry()?;
        card_shape.SetCornerRadius(corner)?;
        let clip = compositor.CreateGeometricClipWithGeometry(&card_shape)?;
        // The silhouette has its own shape, so it stays whole while a morph animates the card's clip.
        let mask_shape = compositor.CreateRoundedRectangleGeometry()?;
        mask_shape.SetCornerRadius(corner)?;
        let silhouette = compositor.CreateSpriteVisual()?;
        silhouette.SetBrush(&solid(&compositor, D2D1_COLOR_F { r: 0.0, g: 0.0, b: 0.0, a: 1.0 })?)?;
        silhouette.SetClip(&compositor.CreateGeometricClipWithGeometry(&mask_shape)?)?;
        let shadow_mask = compositor.CreateVisualSurface()?;
        shadow_mask.SetSourceVisual(&silhouette)?;
        let drop_shadow = compositor.CreateDropShadow()?;
        // Blur is in physical pixels, while the vertical offset follows DPI (`place`).
        drop_shadow.SetBlurRadius(style::SHADOW_BLUR)?;
        drop_shadow.SetOpacity(style::SHADOW_OPACITY)?;
        drop_shadow.SetMask(&compositor.CreateSurfaceBrushWithSurface(&shadow_mask)?)?;
        let shadow = compositor.CreateSpriteVisual()?;
        shadow.SetShadow(&drop_shadow)?;
        root.Children()?.InsertAtTop(&shadow)?;
        let background = compositor.CreateSpriteVisual()?;
        background.SetBrush(&back)?;
        background.SetClip(&clip)?;
        background.SetRelativeSizeAdjustment(FILL_PARENT)?;
        root.Children()?.InsertAtTop(&background)?;
        let layers = [layer(&compositor, &device, &clip)?, layer(&compositor, &device, &clip)?];
        // The spare layer sits hidden above the front one, where a fading picture goes.
        root.Children()?.InsertAtTop(&layers[0].sprite)?;
        root.Children()?.InsertAtTop(&layers[1].sprite)?;
        layers[1].sprite.SetOpacity(0.0)?;
        let fade = blend::brush(&compositor)?;
        Ok(Tree {
            _raised: raised,
            _target: target,
            compositor,
            device,
            background,
            clip,
            page: None,
            layers,
            front: 0,
            fade,
            front_drawn: Cell::new(false),
            root,
            shadow,
            drop_shadow,
            card_shape,
            mask_shape,
            shadow_mask,
        })
    }

    /// The surface the card draws on.
    pub fn surface(&self) -> &CompositionDrawingSurface {
        &self.layers[self.front].surface
    }

    /// The card has just drawn a whole picture on `surface()`.
    pub fn mark_drawn(&self) {
        self.front_drawn.set(true);
    }

    fn spare(&self) -> &Layer {
        &self.layers[1 - self.front]
    }

    /// Moves the card's drawing onto `gfx`'s device (a video needs the GPU): new surfaces replace the old ones on the
    /// same visuals, the front one `card` big. Its contents are undefined until the next draw, which the caller does
    /// at once. A picture that was fading out is gone with the old device. On an error the tree keeps its device and
    /// surfaces (a slide or fade under way may have ended), so a card that couldn't move draws on as it did.
    pub fn use_device(&mut self, gfx: &Gfx, card: Px) -> Result<()> {
        // Everything for the new device is made before anything changes.
        let device = graphics_device(&self.compositor, gfx)?;
        let (front, spare) = (spare_surface(&device)?, spare_surface(&device)?);
        front.Resize(surface_size(card))?;
        // A sliding page was drawn with the old device.
        self.end_page()?;
        self.end_fade()?;
        self.layers[self.front].brush.SetSurface(&front)?;
        if let Err(error) = self.spare().brush.SetSurface(&spare) {
            // Best effort: the front brush goes back to the surface it showed; the caller reports the error.
            let _ = self.layers[self.front].brush.SetSurface(&self.layers[self.front].surface);
            return Err(error);
        }
        self.layers[self.front].surface = front;
        self.layers[1 - self.front].surface = spare;
        self.device = device;
        self.front_drawn.set(false);
        Ok(())
    }

    /// Keeps the picture now shown, to crossfade into the next one: the card draws on the other surface from here
    /// on, and the old picture's sprite shows `fade`, all of the old picture until `motion::fade_out` moves the mix
    /// to the new one. False when there is no finished picture to keep; the card then just redraws in place.
    pub fn begin_crossfade(&mut self) -> Result<bool> {
        if !self.front_drawn.get() {
            return Ok(false);
        }
        let (old, new) = (self.front, 1 - self.front);
        // The new sprite goes under the old one, where it is shown once the fade ends (`release_outgoing`).
        let children = self.root.Children()?;
        children.Remove(&self.layers[new].sprite)?;
        children.InsertBelow(&self.layers[new].sprite, &self.layers[old].sprite)?;
        hide(&self.layers[new].sprite)?;
        blend::point(&self.fade, &self.layers[old].brush.cast()?, &self.layers[new].brush.cast()?)?;
        self.layers[old].sprite.SetBrush(&self.fade)?;
        self.front = new;
        self.front_drawn.set(false);
        Ok(true)
    }

    /// Undoes `begin_crossfade` when the next picture couldn't be drawn: the old picture is the card again.
    pub fn cancel_crossfade(&mut self) {
        // Best effort: the caller is already reporting the error that brought it here.
        let _ = hide(&self.layers[self.front].sprite);
        let _ = self.layers[self.front].surface.Resize(SPARE_SURFACE);
        self.front = 1 - self.front;
        let front = &self.layers[self.front];
        let _ = front.sprite.SetBrush(&front.brush);
        self.front_drawn.set(true);
    }

    /// The mix a crossfade shows, whose shares (`blend::OLD_SHARE`, `blend::NEW_SHARE`) `motion::fade_out` animates.
    pub fn fade(&self) -> &CompositionEffectBrush {
        &self.fade
    }

    /// The fade is over: shows the new picture on its own sprite, hides the spare one, and frees its pixels.
    pub fn release_outgoing(&self) -> Result<()> {
        self.end_fade()?;
        self.spare().surface.Resize(SPARE_SURFACE)
    }

    /// Puts both sprites back on their own brushes, the front one shown and the spare hidden.
    fn end_fade(&self) -> Result<()> {
        let spare = self.spare();
        hide(&spare.sprite)?;
        spare.sprite.SetBrush(&spare.brush)?;
        show(&self.layers[self.front].sprite)
    }

    /// Sizes the drawing surface for a card `card` big. Its contents are undefined until the next draw.
    /// How the front picture sits in the frame while it morphs. `None` stretches it to fill the frame (new content,
    /// which morphs with it); `Some((x, y))` draws it at its own size, never scaled, at those alignment ratios and
    /// clipped to the frame, so the same content laid out for the end of the morph holds still on screen
    /// (`motion::still_point`). At rest the surface is the frame's size, so both look the same.
    pub fn pin_front(&self, align: Option<(f32, f32)>) -> Result<()> {
        let brush = &self.layers[self.front].brush;
        match align {
            None => brush.SetStretch(CompositionStretch::Fill),
            Some((x, y)) => {
                brush.SetStretch(CompositionStretch::None)?;
                brush.SetHorizontalAlignmentRatio(x)?;
                brush.SetVerticalAlignmentRatio(y)
            }
        }
    }

    pub fn resize_surface(&self, card: Px) -> Result<()> {
        self.front_drawn.set(false);
        self.surface().Resize(surface_size(card))
    }

    /// Rests the card at `card` on `desktop` (the render window's place), at `scale`: full screen has square corners
    /// and no shadow.
    pub fn place(&self, card: Px, desktop: RECT, full: bool, scale: f32) -> Result<()> {
        let size = vector(card);
        let (x, y) = crate::geometry::rest_offset(card, desktop);
        // A morph cut short leaves its animations on these, and a set value only holds once they are stopped.
        for property in [OFFSET, SIZE] {
            self.root.StopAnimation(&HSTRING::from(property))?;
        }
        self.card_shape.StopAnimation(&HSTRING::from(SIZE))?;
        self.shadow.StopAnimation(&HSTRING::from(SCALE))?;
        self.shadow.SetScale(Vector3 { X: 1.0, Y: 1.0, Z: 1.0 })?;
        self.shadow.SetSize(size)?;
        self.root.SetOffset(Vector3 { X: x, Y: y, Z: 0.0 })?;
        self.root.SetSize(size)?;
        self.root.SetCenterPoint(Vector3 { X: size.X / 2.0, Y: size.Y / 2.0, Z: 0.0 })?;
        let radius = if full { 0.0 } else { shape::WINDOW_RADIUS * scale };
        for shape in [&self.card_shape, &self.mask_shape] {
            shape.SetCornerRadius(Vector2 { X: radius, Y: radius })?;
            shape.SetSize(size)?;
        }
        self.drop_shadow.SetOpacity(if full { 0.0 } else { style::SHADOW_OPACITY })?;
        // The scale changes when the card is dragged to another monitor.
        self.drop_shadow.SetOffset(Vector3 { X: 0.0, Y: style::SHADOW_OFFSET_Y * scale, Z: 0.0 })?;
        self.shadow_mask.SetSourceSize(size)?;
        self.shadow_mask.SourceVisual()?.SetSize(size)
    }
}

#[cfg(test)]
mod tests;
