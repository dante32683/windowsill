//! The sliding page: while the wheel glides a scrolling view, the card draws the stretch of the page the glide
//! crosses once, on a surface of its own under the title row and overlay picture, and moves that surface each frame
//! to where the viewer's glide has the view. The view isn't drawn again for each frame, so the glide holds the
//! screen's rate on the software renderer.
//!
//! The viewer's glide is the only spring: it steps every frame in `Content::draw_overlay`, and the card puts the
//! page where it says (`Card::place_page`), on whole pixels. (A first version ran a second spring in the compositor
//! from the same start. The two drifted apart whenever the wheel turned again or the app's thread was late, which
//! showed as a page that lagged, ran past its drawn stretch into blank card, and jumped when the glide ended.)
//! When the viewer's glide ends, the card draws the whole view again as it always did and drops the page.

use crate::{Card, geometry::Px, tree::Tree};
use peep_viewer::{Slide, Span, style};
use windows::{
    Foundation::Size as WinSize,
    Graphics::{
        DirectX::{DirectXAlphaMode, DirectXPixelFormat},
        SizeInt32,
    },
    UI::Composition::{CompositionDrawingSurface, CompositionStretch, ContainerVisual, InsetClip, SpriteVisual},
    Win32::{
        Foundation::POINT,
        Graphics::Direct2D::{Common::D2D1_COLOR_F, D2D1_ANTIALIAS_MODE_ALIASED, ID2D1DeviceContext},
        System::WinRT::Composition::ICompositionDrawingSurfaceInterop,
    },
    core::{Interface, Result},
};
use windows_numerics::{Vector2, Vector3};

/// How much page is drawn past where the glide is going, in view heights: the next notches of a turning wheel
/// usually land inside it, so they slide the same drawing further instead of drawing a new one.
const AHEAD_VIEWS: f64 = 1.0;
/// How much page is kept behind where the glide started, in DIPs: a notch turned back slides the same drawing.
const BEHIND: f64 = 64.0;
/// A page taller than this many view heights isn't drawn (a wheel set to scroll whole pages, turned fast): the
/// view is then drawn each frame, as it is without a slide. It bounds the page's pixels to a few times the card's.
const MAX_VIEWS: f64 = 5.0;

/// The page layer while a glide slides it.
pub struct Page {
    /// Clips the page to the card's rounded outline; the root's child, above the backdrop and under the pictures.
    frame: ContainerVisual,
    /// The content area, less the strips at its top and bottom that the page slides under (`Slide::top_inset`).
    clip: InsetClip,
    /// Holds the page's surface; its vertical offset in the content area is the scroll position.
    sprite: SpriteVisual,
    surface: CompositionDrawingSurface,
    /// The card the layer was built for.
    card: Px,
    /// The stretch of the content the surface holds, in DIPs from the content's top.
    top: f64,
    bottom: f64,
    /// The content's `Slide::revision` when the surface was drawn.
    revision: u64,
}

impl Page {
    fn covers(&self, low: f64, high: f64) -> bool {
        self.top <= low && high <= self.bottom
    }
}

/// The stretch of content to draw for a glide from `at` to `target` in a view `view` DIPs tall: what the glide
/// crosses, a margin behind it, and room ahead for more notches. None when that is more than `MAX_VIEWS` views.
fn stretch(at: f64, target: f64, view: f64) -> Option<(f64, f64)> {
    let (low, high) = (at.min(target), at.max(target) + view);
    let most = MAX_VIEWS * view;
    if high - low + BEHIND > most {
        return None;
    }
    let ahead = (AHEAD_VIEWS * view).min(most - (high - low + BEHIND));
    Some(if target >= at { (low - BEHIND, high + ahead) } else { (low - ahead, high + BEHIND) })
}

/// Where the page's top row of pixels goes in the content area, in pixels down from the area's top, for a page
/// whose top is `top` DIPs down the content in a view scrolled to `at`. `content_top` is the content area's own
/// place in the card, in pixels. The page lands on whole screen pixels, so its text stays as sharp as it was drawn.
fn page_offset(content_top: f64, top: f64, at: f64, scale: f64) -> f32 {
    ((content_top + (top - at) * scale).round() - content_top) as f32
}

impl Tree {
    /// Whether a page is sliding: the card then draws only the content's overlay on its own picture.
    pub fn sliding(&self) -> bool {
        self.page.is_some()
    }

    /// Builds the page layer for `card`, whose content area starts `content_top` pixels down and is `view` pixels
    /// tall. Nothing shows until `Card::draw_page` fills it.
    fn open_page(&mut self, card: Px, content_top: f32, view: f32) -> Result<()> {
        let c = &self.compositor;
        let frame = c.CreateContainerVisual()?;
        frame.SetRelativeSizeAdjustment(Vector2 { X: 1.0, Y: 1.0 })?;
        frame.SetClip(&self.clip)?;
        let window = c.CreateContainerVisual()?;
        window.SetOffset(Vector3 { X: 0.0, Y: content_top, Z: 0.0 })?;
        window.SetSize(Vector2 { X: card.w as f32, Y: view })?;
        let clip = c.CreateInsetClip()?;
        window.SetClip(&clip)?;
        let surface = self.device.CreateDrawingSurface(
            WinSize { Width: 1.0, Height: 1.0 },
            DirectXPixelFormat::B8G8R8A8UIntNormalized,
            DirectXAlphaMode::Premultiplied,
        )?;
        let brush = c.CreateSurfaceBrushWithSurface(&surface)?;
        // One surface pixel per screen pixel: the sprite is the surface's size, so nothing is resampled.
        brush.SetStretch(CompositionStretch::None)?;
        brush.SetHorizontalAlignmentRatio(0.0)?;
        brush.SetVerticalAlignmentRatio(0.0)?;
        let sprite = c.CreateSpriteVisual()?;
        sprite.SetBrush(&brush)?;
        window.Children()?.InsertAtTop(&sprite)?;
        frame.Children()?.InsertAtTop(&window)?;
        self.root.Children()?.InsertAbove(&frame, &self.background)?;
        self.page = Some(Page { frame, clip, sprite, surface, card, top: 0.0, bottom: 0.0, revision: 0 });
        Ok(())
    }

    /// Drops the page layer and its pixels; the card's own picture is the whole card again.
    pub fn end_page(&mut self) -> Result<()> {
        match self.page.take() {
            Some(page) => self.root.Children()?.Remove(&page.frame),
            None => Ok(()),
        }
    }
}

impl Page {
    /// Sizes the surface for the content from `top` to `bottom` (DIPs) at `scale` pixels per DIP. Its pixels are
    /// undefined until the caller draws them, in the same turn.
    fn hold(&mut self, top: f64, bottom: f64, scale: f64) -> Result<SizeInt32> {
        let size = SizeInt32 { Width: self.card.w.max(1), Height: (((bottom - top) * scale).ceil() as i32).max(1) };
        self.surface.Resize(size)?;
        self.sprite.SetSize(Vector2 { X: size.Width as f32, Y: size.Height as f32 })?;
        (self.top, self.bottom) = (top, bottom);
        Ok(size)
    }

    /// Puts the page where a view scrolled as `slide` says shows it, with the strips it slides under.
    fn place(&self, slide: Slide, content_top: f64, scale: f64) -> Result<()> {
        let inset = |dips: f32| (f64::from(dips) * scale).round() as f32;
        self.clip.SetTopInset(inset(slide.top_inset))?;
        self.clip.SetBottomInset(inset(slide.bottom_inset))?;
        self.sprite.SetOffset(Vector3 { X: 0.0, Y: page_offset(content_top, self.top, slide.at, scale), Z: 0.0 })
    }
}

impl<T> Card<T> {
    /// Whether a wheel glide may slide a page now: not while the card itself is in motion (its pictures stretch
    /// with the frame then, which a page of fixed size can't follow) or showing the icon card after a failed draw.
    fn can_slide(&self) -> bool {
        self.animate
            && self.settle_at.is_none()
            && self.fading_until.is_none()
            && self.close_at.is_none()
            && !self.using_draw_fallback
            && !self.missing
    }

    /// The content area's top in the card, in pixels.
    fn content_top(&self) -> f64 {
        f64::from(style::HEADER_H) * f64::from(self.layout.scale)
    }

    /// Before each draw: opens, redraws, or ends the page to match the content's wheel glide (`Content::slide`).
    /// Afterward `Tree::sliding` says whether the draw is the overlay alone.
    pub(crate) fn sync_page(&mut self) -> Result<()> {
        let Some(slide) = self.content.slide().filter(|_| self.can_slide()) else { return self.tree.end_page() };
        let scale = f64::from(self.layout.scale);
        let view = f64::from(self.content_size().h);
        let content_top = self.content_top();
        if self.tree.page.as_ref().is_some_and(|page| page.card != self.rect) {
            self.tree.end_page()?;
        }
        let (low, high) = (slide.at.min(slide.target), slide.at.max(slide.target) + view);
        let fits = self.tree.page.as_ref().is_some_and(|page| page.covers(low, high) && page.revision == slide.revision);
        if !fits {
            let Some((top, bottom)) = stretch(slide.at, slide.target, view) else { return self.tree.end_page() };
            // Move the top up to where the page's pixels fall on the screen's when the view rests, so the whole
            // draw that replaces the page then puts every row where the page had it.
            let rest = content_top + (top - slide.target) * scale;
            let top = top - (rest - rest.floor()) / scale;
            if self.tree.page.is_none() {
                self.tree.open_page(self.rect, content_top as f32, (view * scale) as f32)?;
            }
            if !self.draw_page(Span { top, height: (bottom - top) as f32 }, scale)? {
                return self.tree.end_page();
            }
            if let Some(page) = self.tree.page.as_mut() {
                page.revision = slide.revision;
            }
        }
        self.place_page()
    }

    /// Moves the page to where the content's glide has the view now. Called before a draw and again after it,
    /// because the glide steps inside the draw (`Content::draw_overlay`): the frame shows this frame's position.
    pub(crate) fn place_page(&self) -> Result<()> {
        match (self.tree.page.as_ref(), self.content.slide()) {
            (Some(page), Some(slide)) => page.place(slide, self.content_top(), f64::from(self.layout.scale)),
            _ => Ok(()),
        }
    }

    /// Draws the content's page for `span` on the page surface. False when the content can't draw it now.
    fn draw_page(&mut self, span: Span, scale: f64) -> Result<bool> {
        let area = self.content_size();
        let Some(page) = self.tree.page.as_mut() else { return Ok(false) };
        let size = page.hold(span.top, span.top + f64::from(span.height), scale)?;
        let s = scale as f32;
        // SAFETY: BeginDraw and EndDraw bracket the drawing on this thread; EndDraw runs even when drawing fails.
        unsafe {
            let interop: ICompositionDrawingSurfaceInterop = page.surface.cast()?;
            let mut offset = POINT::default();
            let dc: ID2D1DeviceContext = interop.BeginDraw(None, &mut offset)?;
            crate::session::begin(&dc, offset, s);
            dc.Clear(Some(&D2D1_COLOR_F { r: 0.0, g: 0.0, b: 0.0, a: 0.0 }));
            let whole = peep_viewer::rect(0.0, 0.0, area.w, size.Height as f32 / s);
            dc.PushAxisAlignedClip(&whole, D2D1_ANTIALIAS_MODE_ALIASED);
            let drawn = self.content.draw_page(&self.gfx, &dc, area, span);
            dc.PopAxisAlignedClip();
            let ended = interop.EndDraw();
            let drawn = drawn?;
            ended?;
            Ok(drawn)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_page_holds_what_the_glide_crosses_with_room_ahead_and_a_margin_behind() {
        // Scrolling down 60 DIPs in a 400 DIP view: from 100 to 160, so the view shows 100 to 560 on the way.
        let (top, bottom) = stretch(100.0, 160.0, 400.0).unwrap();
        assert_eq!(top, 100.0 - BEHIND);
        assert_eq!(bottom, 560.0 + AHEAD_VIEWS * 400.0);
        // Scrolling up, the room is above.
        let (top, bottom) = stretch(160.0, 100.0, 400.0).unwrap();
        assert_eq!(top, 100.0 - AHEAD_VIEWS * 400.0);
        assert_eq!(bottom, 560.0 + BEHIND);
    }

    #[test]
    fn a_long_glide_gives_up_its_room_ahead_and_a_longer_one_is_not_slid() {
        let view = 400.0;
        // Crossing 3.5 views leaves half a view of room under the cap.
        let (top, bottom) = stretch(0.0, 3.5 * view, view).unwrap();
        assert!(bottom - top <= MAX_VIEWS * view);
        assert!(bottom >= 4.5 * view, "it still holds everything the glide shows");
        assert_eq!(stretch(0.0, MAX_VIEWS * view, view), None);
    }

    #[test]
    fn the_page_sits_on_whole_screen_pixels_wherever_the_glide_is() {
        // A content area 52.5 pixels down the card (a 42 DIP header at 125%), a page whose top is 36 DIPs up.
        let (content_top, scale) = (52.5, 1.25);
        for at in [100.0, 100.3, 117.77, 160.0] {
            let on_screen = content_top + f64::from(page_offset(content_top, 64.0, at, scale));
            assert!((on_screen - on_screen.round()).abs() < 1e-3, "at {at} the page is at {on_screen}");
            assert!((on_screen - (content_top + (64.0 - at) * scale)).abs() <= 0.5, "within half a pixel of the glide");
        }
    }

    /// The page leans on the compositor clipping a visual by insets. Checked on a real compositor, with no window.
    #[test]
    fn desktop_the_compositor_accepts_the_inset_clip() -> Result<()> {
        use windows::Win32::System::WinRT::{
            CreateDispatcherQueueController, DQTAT_COM_NONE, DQTYPE_THREAD_CURRENT, DispatcherQueueOptions,
        };
        // SAFETY: a dispatcher queue for this test's thread, which a compositor needs; it lives until the test ends.
        let _queue = unsafe {
            CreateDispatcherQueueController(DispatcherQueueOptions {
                dwSize: size_of::<DispatcherQueueOptions>() as u32,
                threadType: DQTYPE_THREAD_CURRENT,
                apartmentType: DQTAT_COM_NONE,
            })?
        };
        let c = windows::UI::Composition::Compositor::new()?;
        let window = c.CreateContainerVisual()?;
        let clip = c.CreateInsetClip()?;
        clip.SetTopInset(8.0)?;
        clip.SetBottomInset(8.0)?;
        window.SetClip(&clip)
    }
}
