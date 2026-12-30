//! Composition content for one card or sheet. The host owns placement, showing, and motion time.
use super::{
    copy_button::{CopyButton, CopyVisual, Outcome},
    draw,
    icons::Pixels,
    surface,
};
use banners::{
    engine::Card,
    themes::{BackdropKind, CornerStyle, ResolvedRim, ResolvedTheme, Rgba},
};
use windows::{
    UI::Composition::{
        CompositionBrush, CompositionColorBrush, CompositionGraphicsDevice, Compositor,
        ContainerVisual, Desktop::DesktopWindowTarget, SpriteVisual,
    },
    Win32::{
        Foundation::HWND,
        Graphics::{
            Direct2D::{
                Common::{D2D_RECT_F, D2D1_GRADIENT_STOP},
                D2D1_EXTEND_MODE_CLAMP, D2D1_GAMMA_2_2, D2D1_LINEAR_GRADIENT_BRUSH_PROPERTIES,
                D2D1_ROUNDED_RECT, ID2D1RenderTarget,
            },
            DirectWrite::{DWRITE_FACTORY_TYPE_SHARED, DWriteCreateFactory, IDWriteFactory},
            Dwm::{
                DWMWA_BORDER_COLOR, DWMWA_COLOR_NONE, DWMWA_WINDOW_CORNER_PREFERENCE,
                DWMWCP_DONOTROUND, DWMWCP_ROUND, DWMWCP_ROUNDSMALL, DwmSetWindowAttribute,
            },
        },
        System::WinRT::Composition::ICompositorDesktopInterop,
    },
    core::{Interface, Result},
};
use windows_numerics::Vector2;

#[derive(PartialEq)]
struct RimPaint {
    width: i32,
    height: i32,
    visible_height: f64,
    scale: f64,
    hover: bool,
    rim: ResolvedRim,
}

pub struct Popup {
    pub hwnd: HWND,
    pub root: ContainerVisual,
    _target: DesktopWindowTarget,
    compositor: Compositor,
    device: Option<CompositionGraphicsDevice>,
    factory: IDWriteFactory,
    background: SpriteVisual,
    tint: CompositionColorBrush,
    fill: CompositionColorBrush,
    glass: CompositionBrush,
    content: ContainerVisual,
    static_ink: SpriteVisual,
    copy: CopyVisual,
    ink: SpriteVisual,
    ghost: SpriteVisual,
    rim: SpriteVisual,
    overlay: SpriteVisual,
    dim: SpriteVisual,
    width: i32,
    height: i32,
    has_ink: bool,
    shown_for: Option<(i64, u32)>,
    swapping: bool,
    rim_paint: Option<RimPaint>,
}
impl Popup {
    pub fn new(
        compositor: &Compositor,
        device: &CompositionGraphicsDevice,
        hwnd: HWND,
    ) -> Result<Self> {
        let root = compositor.CreateContainerVisual()?;
        let target = unsafe {
            compositor
                .cast::<ICompositorDesktopInterop>()?
                .CreateDesktopWindowTarget(hwnd, true)?
        };
        target.SetRoot(&root)?;
        let clear = surface::solid(compositor, Rgba::new(0, 0, 0, 0))?;
        let tint = compositor.CreateColorBrushWithColor(windows::UI::Color {
            A: 255,
            R: 0,
            G: 0,
            B: 0,
        })?;
        let fill = compositor.CreateColorBrushWithColor(windows::UI::Color {
            A: 255,
            R: 0,
            G: 0,
            B: 0,
        })?;
        let glass = sill::glass::glass_brush(compositor, &tint.cast()?)?;
        let background = surface::sprite(compositor, &root, &glass, 1., 1.)?;
        let content = compositor.CreateContainerVisual()?;
        root.Children()?.InsertAtTop(&content)?;
        // The ghost (the old text) sits above the ink (the new text) and fades out over it while the ink stays at
        // full opacity (motion-spec.md, Text crossfade). Fading both made text the two share (the app name, an
        // unchanged title) dim to 75% mid-swap and come back.
        let ink = surface::sprite(compositor, &content, &clear, 1., 1.)?;
        let ghost = surface::sprite(compositor, &content, &clear, 1., 1.)?;
        let static_ink = surface::sprite(compositor, &content, &clear, 1., 1.)?;
        // Under the overlay, so the card's hover and press light the button as they do the text.
        let copy = CopyVisual::new(compositor, &content)?;
        let overlay = surface::sprite(
            compositor,
            &content,
            &surface::solid(compositor, Rgba::new(255, 255, 255, 255))?,
            1.,
            1.,
        )?;
        let rim = surface::sprite(compositor, &content, &clear, 1., 1.)?;
        let dim = surface::sprite(
            compositor,
            &content,
            &surface::solid(compositor, Rgba::new(0, 0, 0, 255))?,
            1.,
            1.,
        )?;
        ghost.SetOpacity(0.)?;
        overlay.SetOpacity(0.)?;
        dim.SetOpacity(0.)?;
        let factory = unsafe { DWriteCreateFactory::<IDWriteFactory>(DWRITE_FACTORY_TYPE_SHARED)? };
        Ok(Self {
            hwnd,
            root,
            _target: target,
            compositor: compositor.clone(),
            device: Some(device.clone()),
            factory,
            background,
            tint,
            fill,
            glass,
            content,
            static_ink,
            copy,
            ink,
            ghost,
            rim,
            overlay,
            dim,
            width: 1,
            height: 1,
            has_ink: false,
            shown_for: None,
            swapping: false,
            rim_paint: None,
        })
    }
    /// Keep the warmed backdrop/target, but release every surface that holds our D2D device.
    pub fn release_graphics(&mut self) -> Result<()> {
        for visual in [&self.static_ink, &self.ink, &self.ghost, &self.rim] {
            visual.SetBrush(None::<&CompositionBrush>)?;
        }
        self.copy.release()?;
        self.device = None;
        self.has_ink = false;
        self.shown_for = None;
        self.swapping = false;
        self.rim_paint = None;
        Ok(())
    }
    pub fn restore_graphics(&mut self, device: &CompositionGraphicsDevice) {
        self.device = Some(device.clone());
    }
    fn graphics(&self) -> Result<&CompositionGraphicsDevice> {
        self.device.as_ref().ok_or_else(|| {
            windows::core::Error::new(
                windows::Win32::Foundation::E_UNEXPECTED,
                "painting requires an active graphics device",
            )
        })
    }
    fn theme_background(&self, t: &ResolvedTheme) -> Result<()> {
        let color = |c: Rgba| windows::UI::Color {
            A: c.a,
            R: c.r,
            G: c.g,
            B: c.b,
        };
        self.tint
            .SetColor(color(t.backdrop.tint.with_opacity(t.backdrop.tint_opacity)))?;
        self.fill
            .SetColor(color(t.fill.unwrap_or(t.backdrop.tint)))?;
        let brush = if t.backdrop.kind == BackdropKind::None {
            self.fill.cast::<CompositionBrush>()?
        } else {
            self.glass.clone()
        };
        self.background.SetBrush(&brush)?;
        let corner = match t.corner {
            CornerStyle::Round => DWMWCP_ROUND,
            CornerStyle::Small => DWMWCP_ROUNDSMALL,
            CornerStyle::Square => DWMWCP_DONOTROUND,
        };
        let none = DWMWA_COLOR_NONE;
        unsafe {
            DwmSetWindowAttribute(
                self.hwnd,
                DWMWA_WINDOW_CORNER_PREFERENCE,
                &raw const corner as _,
                size_of_val(&corner) as u32,
            )?;
            DwmSetWindowAttribute(
                self.hwnd,
                DWMWA_BORDER_COLOR,
                &raw const none as _,
                size_of_val(&none) as u32,
            )?;
        }
        Ok(())
    }
    pub fn paint_card(
        &mut self,
        card: &Card,
        t: &ResolvedTheme,
        scale: f64,
        pixels: Option<&Pixels>,
        picture: bool,
    ) -> Result<f64> {
        let layout = draw::Content::layout(&self.factory, card, t, scale)?;
        let w = (t.width * scale).ceil() as i32;
        let h = (layout.height * scale).ceil() as i32;
        let brush = surface::painted_brush(
            &self.compositor,
            self.graphics()?,
            w as f64,
            h as f64,
            |dc| layout.paint_messages(dc, t, scale),
        )?;
        let static_brush = surface::painted_brush(
            &self.compositor,
            self.graphics()?,
            w as f64,
            h as f64,
            |dc| layout.paint_static(dc, t, scale, pixels, picture),
        )?;
        self.static_ink.SetBrush(&static_brush)?;
        self.static_ink.SetSize(Vector2 {
            X: w as f32,
            Y: h as f32,
        })?;
        self.static_ink.SetOpacity(1.)?;
        let featured = card.featured();
        self.swapping = self.has_ink
            && self
                .shown_for
                .is_some_and(|(id, notice)| id == card.id && notice != featured.id);
        if self.swapping {
            if let Ok(old) = self.ink.Brush() {
                self.ghost.SetBrush(&old)?;
                self.ghost.SetSize(self.ink.Size()?)?;
            }
            self.ghost.SetOpacity(1.)?;
            self.ink.SetOpacity(1.)?;
        } else {
            self.ghost.SetOpacity(0.)?;
            self.ink.SetOpacity(1.)?;
        }
        self.ink.SetBrush(&brush)?;
        self.ink.SetSize(Vector2 {
            X: w as f32,
            Y: h as f32,
        })?;
        self.copy.set(layout.copy, self.swapping)?;
        self.has_ink = true;
        self.shown_for = Some((card.id, featured.id));
        self.size(w, h)?;
        self.theme_background(t)?;
        self.overlay
            .SetBrush(&surface::solid(&self.compositor, t.title.color)?)?;
        self.set_rim(h as f64, t, scale, false)?;
        Ok(layout.height)
    }
    pub fn size(&mut self, w: i32, h: i32) -> Result<()> {
        self.width = w.max(1);
        self.height = h.max(1);
        let size = Vector2 {
            X: self.width as f32,
            Y: self.height as f32,
        };
        self.root.SetSize(size)?;
        self.content.SetSize(size)?;
        self.background.SetSize(size)?;
        self.overlay.SetSize(size)?;
        self.dim.SetSize(size)?;
        Ok(())
    }
    pub fn set_opacity(&self, opacity: f64) -> Result<()> {
        // The glass fades with the content so the whole card enters and exits together.
        let opacity = opacity.clamp(0., 1.) as f32;
        self.background.SetOpacity(opacity)?;
        self.content.SetOpacity(opacity)
    }
    pub fn set_overlay(&self, opacity: f64) -> Result<()> {
        self.overlay.SetOpacity(opacity.clamp(0., 1.) as f32)
    }
    pub fn set_dim(&self, opacity: f64) -> Result<()> {
        self.dim.SetOpacity(opacity.clamp(0., 1.) as f32)
    }
    /// The copy button the card shows, if its notice has a one-time code.
    pub fn copy_button(&self) -> Option<&CopyButton> {
        self.copy.button()
    }
    pub fn paint_copy(
        &mut self,
        t: &ResolvedTheme,
        scale: f64,
        state: sill::button::State,
        outcome: Option<Outcome>,
    ) -> Result<()> {
        if self.copy.button().is_none() {
            return Ok(());
        }
        let device = self.graphics()?.clone();
        self.copy.paint(
            &self.compositor,
            &device,
            &self.factory,
            t,
            scale,
            state,
            outcome,
        )
    }
    pub fn set_swap(&self, opacity: f64) -> Result<()> {
        self.copy
            .set_swap(if self.swapping { opacity } else { 1. })?;
        if !self.swapping {
            self.ink.SetOpacity(1.)?;
            return self.ghost.SetOpacity(0.);
        }
        let opacity = opacity.clamp(0., 1.) as f32;
        self.ink.SetOpacity(1.)?;
        self.ghost.SetOpacity(1. - opacity)
    }
    pub fn set_rim(
        &mut self,
        height_px: f64,
        t: &ResolvedTheme,
        scale: f64,
        hover: bool,
    ) -> Result<()> {
        let Some(rim) = &t.rim else {
            self.rim_paint = None;
            self.rim.SetOpacity(0.)?;
            return Ok(());
        };
        let h = height_px.clamp(1., self.height as f64);
        let paint = RimPaint {
            width: self.width,
            height: self.height,
            visible_height: h,
            scale,
            hover,
            rim: rim.clone(),
        };
        if self.rim_paint.as_ref() == Some(&paint) {
            return self.rim.SetOpacity(1.);
        }
        let w = self.width as f64;
        let a = if hover { rim.hover_alpha } else { rim.alpha };
        let top = if hover { rim.hover_top() } else { rim.top() };
        let brush = surface::painted_brush(
            &self.compositor,
            self.graphics()?,
            w,
            self.height as f64,
            |dc| unsafe {
                let rt: ID2D1RenderTarget = dc.cast()?;
                let rgba = |a: f64| draw::color(rim.color.with_opacity(a));
                let stops = rt.CreateGradientStopCollection(
                    &[
                        D2D1_GRADIENT_STOP {
                            position: 0.,
                            color: rgba(top),
                        },
                        D2D1_GRADIENT_STOP {
                            position: 0.35,
                            color: rgba(a),
                        },
                        D2D1_GRADIENT_STOP {
                            position: 1.,
                            color: rgba(a),
                        },
                    ],
                    D2D1_GAMMA_2_2,
                    D2D1_EXTEND_MODE_CLAMP,
                )?;
                let gradient = rt.CreateLinearGradientBrush(
                    &D2D1_LINEAR_GRADIENT_BRUSH_PROPERTIES {
                        startPoint: Vector2 { X: 0., Y: 0. },
                        endPoint: Vector2 { X: 0., Y: h as f32 },
                    },
                    None,
                    &stops,
                )?;
                let half_stroke = scale * 0.5;
                let radius = (rim.radius * scale - half_stroke).max(0.) as f32;
                rt.DrawRoundedRectangle(
                    &D2D1_ROUNDED_RECT {
                        rect: D2D_RECT_F {
                            left: half_stroke as f32,
                            top: half_stroke as f32,
                            right: (w - half_stroke) as f32,
                            bottom: (h - half_stroke) as f32,
                        },
                        radiusX: radius,
                        radiusY: radius,
                    },
                    &gradient,
                    scale as f32,
                    None,
                );
                Ok(())
            },
        )?;
        self.rim.SetBrush(&brush)?;
        self.rim.SetSize(Vector2 {
            X: self.width as f32,
            Y: self.height as f32,
        })?;
        self.rim.SetOpacity(1.)?;
        self.rim_paint = Some(paint);
        Ok(())
    }
    pub fn paint_sheet(&mut self, t: &ResolvedTheme) -> Result<()> {
        self.theme_background(t)?;
        self.copy.release()?;
        self.dim
            .SetBrush(&surface::solid(&self.compositor, t.title.color)?)?;
        self.has_ink = false;
        self.shown_for = None;
        self.swapping = false;
        self.static_ink.SetOpacity(0.)?;
        self.ink.SetOpacity(0.)?;
        self.ghost.SetOpacity(0.)?;
        self.rim.SetOpacity(0.)?;
        self.overlay.SetOpacity(0.)?;
        let border = t.sheet_rim.map_or(DWMWA_COLOR_NONE, |c| {
            c.r as u32 | ((c.g as u32) << 8) | ((c.b as u32) << 16)
        });
        unsafe {
            DwmSetWindowAttribute(
                self.hwnd,
                DWMWA_BORDER_COLOR,
                &raw const border as _,
                size_of_val(&border) as u32,
            )?;
        }
        Ok(())
    }
}
