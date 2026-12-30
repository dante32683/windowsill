//! The shared glass brush: WinUI's acrylic recipe on the host backdrop (`docs/design.md`, Glass). Shared by the
//! windowsill apps.

use std::cell::RefCell;
use windows::{
    Foundation::{IPropertyValue, PropertyValue},
    Graphics::Effects::{
        IGraphicsEffect, IGraphicsEffect_Impl, IGraphicsEffectSource, IGraphicsEffectSource_Impl,
    },
    UI::Composition::{CompositionBrush, CompositionEffectSourceParameter, Compositor},
    Win32::{
        Foundation::E_INVALIDARG,
        Graphics::Direct2D::{
            CLSID_D2D1Blend,
            Common::{D2D1_BLEND_MODE, D2D1_BLEND_MODE_COLOR, D2D1_BLEND_MODE_LUMINOSITY},
        },
        System::WinRT::Graphics::Direct2D::{
            GRAPHICS_EFFECT_PROPERTY_MAPPING, IGraphicsEffectD2D1Interop,
            IGraphicsEffectD2D1Interop_Impl,
        },
    },
    core::{Error, GUID, HSTRING, Interface, PCWSTR, Result, implement},
};

#[implement(IGraphicsEffect, IGraphicsEffectSource, IGraphicsEffectD2D1Interop)]
struct ColorBlend {
    name: RefCell<HSTRING>,
    /// The Direct2D effect (Blend) and its one mode property.
    id: GUID,
    mode: u32,
    sources: [IGraphicsEffectSource; 2],
}

impl IGraphicsEffect_Impl for ColorBlend_Impl {
    fn Name(&self) -> Result<HSTRING> {
        Ok(self.name.borrow().clone())
    }
    fn SetName(&self, name: &HSTRING) -> Result<()> {
        *self.name.borrow_mut() = name.clone();
        Ok(())
    }
}

impl IGraphicsEffectSource_Impl for ColorBlend_Impl {}

impl IGraphicsEffectD2D1Interop_Impl for ColorBlend_Impl {
    fn GetEffectId(&self) -> Result<GUID> {
        Ok(self.id)
    }
    fn GetNamedPropertyMapping(
        &self,
        _: &PCWSTR,
        _: *mut u32,
        _: *mut GRAPHICS_EFFECT_PROPERTY_MAPPING,
    ) -> Result<()> {
        Err(Error::from(E_INVALIDARG))
    }
    fn GetPropertyCount(&self) -> Result<u32> {
        Ok(1)
    }
    fn GetProperty(&self, _: u32) -> Result<IPropertyValue> {
        PropertyValue::CreateUInt32(self.mode)?.cast()
    }
    fn GetSource(&self, index: u32) -> Result<IGraphicsEffectSource> {
        self.sources
            .get(index as usize)
            .cloned()
            .ok_or_else(|| Error::from(E_INVALIDARG))
    }
    fn GetSourceCount(&self) -> Result<u32> {
        Ok(2)
    }
}

/// What feeds one input of a glass blend step.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Layer {
    /// The blurred window behind (the host backdrop).
    Backdrop,
    /// The smoke's `luminosity` color.
    Luminosity,
    /// The caller's tint brush.
    Tint,
    /// The step before's result.
    Previous,
}

/// One Direct2D Blend: its mode, and its two sources in the order the effect hands them to the compositor
/// (`IGraphicsEffectD2D1Interop::GetSource`). The compositor gives source i to Direct2D's input 1 - i: the round-2
/// graph, a Color blend with the backdrop as source 0, put the backdrop's hue on screen (73,44,7 sampled over an orange
/// photo, batch-1 UI review), which a Direct2D render reproduces only with the two inputs exchanged (the tests'
/// `render`; Win2D issue 958 reports the same exchange for `BlendEffect`).
#[derive(Clone, Copy, Debug)]
struct Step {
    mode: D2D1_BLEND_MODE,
    sources: [Layer; 2],
}

/// The glass, which `glass_brush` builds on the compositor and the tests render offscreen with Direct2D to measure
/// (`the_glass_stays_gray_over_any_backdrop`).:
/// 1. WinUI's luminosity layer (microsoft-ui-xaml `AcrylicBrush.cpp`): the backdrop's hue at the luminosity color's
///    brightness, so a white page behind doesn't turn the glass white.
/// 2. Ours: the luminosity color's hue and saturation (none: it is gray) at step 1's brightness, so the backdrop's
///    hue goes too. WinUI's own graph keeps it (the on-screen measurement above), which the brief's Windows 11
///    menus don't show; this step is what makes the glass the same dark gray over an orange or blue window.
/// 3. WinUI's tint layer: the caller's tint over that.
const GRAPH: [Step; 3] = [
    Step {
        mode: D2D1_BLEND_MODE_COLOR,
        sources: [Layer::Backdrop, Layer::Luminosity],
    },
    Step {
        mode: D2D1_BLEND_MODE_COLOR,
        sources: [Layer::Luminosity, Layer::Previous],
    },
    Step {
        mode: D2D1_BLEND_MODE_LUMINOSITY,
        sources: [Layer::Previous, Layer::Tint],
    },
];

/// The glass brush on the host backdrop (`GRAPH`). With the dark default (#2C2C2C, tint 0.15, luminosity 0.96,
/// `smoke.rs`) a bright or colorful window behind reads as the same dark gray, as Windows 11's own menus do. The
/// noise texture WinUI adds is left out.
pub fn glass_brush(compositor: &Compositor, tint: &CompositionBrush) -> Result<CompositionBrush> {
    let (back, luminosity, fore) = (
        HSTRING::from("backdrop"),
        HSTRING::from("luminosity"),
        HSTRING::from("tint"),
    );
    let mut previous: Option<IGraphicsEffect> = None;
    for step in GRAPH {
        let source = |layer: Layer| -> Result<IGraphicsEffectSource> {
            match layer {
                Layer::Backdrop => CompositionEffectSourceParameter::Create(&back)?.cast(),
                Layer::Luminosity => CompositionEffectSourceParameter::Create(&luminosity)?.cast(),
                Layer::Tint => CompositionEffectSourceParameter::Create(&fore)?.cast(),
                Layer::Previous => previous
                    .as_ref()
                    .ok_or_else(|| Error::from(E_INVALIDARG))?
                    .cast(),
            }
        };
        let blend: IGraphicsEffect = ColorBlend {
            name: RefCell::new(HSTRING::new()),
            id: CLSID_D2D1Blend,
            mode: step.mode.0 as u32,
            sources: [source(step.sources[0])?, source(step.sources[1])?],
        }
        .into();
        previous = Some(blend);
    }
    let effect = previous.ok_or_else(|| Error::from(E_INVALIDARG))?;
    let luminosity_color = crate::smoke::SmokeTokens::NEUTRAL.luminosity;
    let luminosity_brush = compositor.CreateColorBrushWithColor(windows::UI::Color {
        A: (luminosity_color.a * f64::from(u8::MAX)).round() as u8,
        R: luminosity_color.r,
        G: luminosity_color.g,
        B: luminosity_color.b,
    })?;
    let brush = compositor.CreateEffectFactory(&effect)?.CreateBrush()?;
    brush.SetSourceParameter(&back, &compositor.CreateHostBackdropBrush()?)?;
    brush.SetSourceParameter(&luminosity, &luminosity_brush)?;
    brush.SetSourceParameter(&fore, tint)?;
    brush.cast()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gfx::{Renderer, d2d_device, d3d_device};
    use windows::Win32::Graphics::{
        Direct2D::{
            CLSID_D2D1Flood,
            Common::{
                D2D_SIZE_U, D2D1_ALPHA_MODE_PREMULTIPLIED, D2D1_COLOR_F,
                D2D1_COMPOSITE_MODE_SOURCE_OVER, D2D1_PIXEL_FORMAT,
            },
            D2D1_BITMAP_OPTIONS_CANNOT_DRAW, D2D1_BITMAP_OPTIONS_CPU_READ,
            D2D1_BITMAP_OPTIONS_TARGET, D2D1_BITMAP_PROPERTIES1, D2D1_BLEND_PROP_MODE,
            D2D1_DEVICE_CONTEXT_OPTIONS_NONE, D2D1_FLOOD_PROP_COLOR,
            D2D1_INTERPOLATION_MODE_NEAREST_NEIGHBOR, D2D1_MAP_OPTIONS_READ,
            D2D1_PROPERTY_TYPE_ENUM, D2D1_PROPERTY_TYPE_VECTOR4, ID2D1Bitmap1, ID2D1DeviceContext,
            ID2D1Effect,
        },
        Direct3D11::D3D11_CREATE_DEVICE_FLAG,
        Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM,
    };

    const SIDE: u32 = 4;

    /// A solid color as a Direct2D image (Flood), straight alpha, as a Composition color brush is.
    fn flood(context: &ID2D1DeviceContext, (r, g, b): (u8, u8, u8), a: f64) -> Result<ID2D1Effect> {
        let color = [
            f32::from(r) / 255.0,
            f32::from(g) / 255.0,
            f32::from(b) / 255.0,
            a as f32,
        ];
        let bytes: Vec<u8> = color.iter().flat_map(|c| c.to_le_bytes()).collect();
        // SAFETY: the effect is created and set on this thread; the value is the property's four floats.
        unsafe {
            let effect = context.CreateEffect(&CLSID_D2D1Flood)?;
            effect.SetValue(
                D2D1_FLOOD_PROP_COLOR.0 as u32,
                D2D1_PROPERTY_TYPE_VECTOR4,
                &bytes,
            )?;
            Ok(effect)
        }
    }

    /// The glass `graph` over an opaque `backdrop`, rendered offscreen by Direct2D's software device (no desktop
    /// needed): the fill's RGB. The compositor runs the same Direct2D Blend effects.
    fn render(graph: &[Step], backdrop: (u8, u8, u8)) -> Result<[u8; 3]> {
        let smoke = crate::smoke::SmokeTokens::NEUTRAL;
        let d2d = d2d_device(&d3d_device(
            Renderer::Software,
            D3D11_CREATE_DEVICE_FLAG(0),
        )?)?;
        let props = |options| D2D1_BITMAP_PROPERTIES1 {
            pixelFormat: D2D1_PIXEL_FORMAT {
                format: DXGI_FORMAT_B8G8R8A8_UNORM,
                alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED,
            },
            bitmapOptions: options,
            ..Default::default()
        };
        let size = D2D_SIZE_U {
            width: SIDE,
            height: SIDE,
        };
        // SAFETY: every object is created and used on this thread, the draw is bracketed by BeginDraw and EndDraw,
        // and the mapped bytes are read only while the bitmap stays mapped.
        unsafe {
            let context = d2d.CreateDeviceContext(D2D1_DEVICE_CONTEXT_OPTIONS_NONE)?;
            let layers = [
                flood(&context, backdrop, 1.0)?,
                flood(
                    &context,
                    (smoke.luminosity.r, smoke.luminosity.g, smoke.luminosity.b),
                    smoke.luminosity.a,
                )?,
                flood(
                    &context,
                    (smoke.tint.r, smoke.tint.g, smoke.tint.b),
                    smoke.tint.a,
                )?,
            ];
            let mut first: Option<ID2D1Effect> = None;
            for &step in graph {
                let blend = context.CreateEffect(&CLSID_D2D1Blend)?;
                blend.SetValue(
                    D2D1_BLEND_PROP_MODE.0 as u32,
                    D2D1_PROPERTY_TYPE_ENUM,
                    &(step.mode.0 as u32).to_le_bytes(),
                )?;
                for (source, layer) in step.sources.into_iter().enumerate() {
                    // The compositor gives source i to input 1 - i (`Step`).
                    let index = 1 - source;
                    let source = match layer {
                        Layer::Backdrop => &layers[0],
                        Layer::Luminosity => &layers[1],
                        Layer::Tint => &layers[2],
                        Layer::Previous => first.as_ref().expect("the first step comes first"),
                    };
                    blend.SetInput(index as u32, &source.GetOutput()?, true);
                }
                first = Some(blend);
            }
            let target: ID2D1Bitmap1 =
                context.CreateBitmap(size, None, 0, &props(D2D1_BITMAP_OPTIONS_TARGET))?;
            context.SetTarget(&target);
            context.BeginDraw();
            // The window behind, then the glass over it, as the screen composes them.
            let [r, g, b] = [backdrop.0, backdrop.1, backdrop.2].map(|c| f32::from(c) / 255.0);
            context.Clear(Some(&D2D1_COLOR_F { r, g, b, a: 1.0 }));
            let glass = first.expect("two steps").GetOutput()?;
            context.DrawImage(
                &glass,
                None,
                None,
                D2D1_INTERPOLATION_MODE_NEAREST_NEIGHBOR,
                D2D1_COMPOSITE_MODE_SOURCE_OVER,
            );
            context.EndDraw(None, None)?;
            let readable: ID2D1Bitmap1 = context.CreateBitmap(
                size,
                None,
                0,
                &props(D2D1_BITMAP_OPTIONS_CPU_READ | D2D1_BITMAP_OPTIONS_CANNOT_DRAW),
            )?;
            readable.CopyFromBitmap(None, &target, None)?;
            let mapped = readable.Map(D2D1_MAP_OPTIONS_READ)?;
            let middle = (SIDE / 2 * mapped.pitch + SIDE / 2 * 4) as usize;
            let bgra = std::slice::from_raw_parts(mapped.bits.add(middle), 4).to_vec();
            readable.Unmap()?;
            Ok([bgra[2], bgra[1], bgra[0]])
        }
    }

    /// The backdrops the UI review sampled the menus over, plus white and black.
    const BACKDROPS: [(&str, (u8, u8, u8)); 5] = [
        ("orange", (232, 115, 12)),
        ("purple", (128, 40, 200)),
        ("blue", (16, 96, 208)),
        ("white", (255, 255, 255)),
        ("black", (0, 0, 0)),
    ];
    /// The gray the glass should read as: the smoke's #2C2C2C.
    const GRAY: u8 = 0x2C;
    /// How far apart its channels may be: a hue nobody sees (the round-2 glass was 73 apart over orange).
    const MAX_HUE_SPREAD: u8 = 6;
    /// How much brighter than #2C2C2C it may be: the luminosity layer is 96% opaque, so 4% of the backdrop's
    /// brightness comes through (over white, 0.96 x 44 + 0.04 x 255, about 52), as in WinUI's acrylic.
    const MAX_BRIGHTER: u8 = 12;

    #[test]
    fn the_glass_stays_gray_over_any_backdrop() -> Result<()> {
        for (name, backdrop) in BACKDROPS {
            let [r, g, b] = render(&GRAPH, backdrop)?;
            let (low, high) = (r.min(g).min(b), r.max(g).max(b));
            assert!(
                high - low <= MAX_HUE_SPREAD,
                "over {name}: ({r},{g},{b}) shows the backdrop's hue"
            );
            assert!(
                low + 2 >= GRAY && high <= GRAY + MAX_BRIGHTER,
                "over {name}: ({r},{g},{b}) is not the smoke's gray"
            );
        }
        Ok(())
    }

    /// The render models the compositor: the round-2 graph comes out as the screen showed it (the backdrop's hue
    /// at the gray's brightness), which is what `Step`'s input exchange rests on.
    #[test]
    fn the_render_reproduces_the_hue_the_screen_showed() -> Result<()> {
        let round_two = [GRAPH[0], GRAPH[2]];
        let [r, g, b] = render(&round_two, BACKDROPS[0].1)?;
        assert!(
            r > 60 && b < 20 && g > b,
            "({r},{g},{b}) should be the dark orange the review sampled (73,44,7)"
        );
        Ok(())
    }
}
