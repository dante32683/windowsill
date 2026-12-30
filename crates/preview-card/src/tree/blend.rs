//! The crossfade's blend: one brush that mixes the old and the new picture, `old * (1 - t) + new * t` on their
//! premultiplied pixels (Direct2D's ArithmeticComposite), so the mix composites over the backdrop once.
//!
//! Stacking the old picture's sprite over the new one and fading its opacity covered every semi-transparent pixel
//! twice while both showed (1 - (1 - a)^2 instead of a), pulling a soft edge toward the picture's own color and away
//! from the glass: the alpha photo's ring brightened by up to 40 levels for the fade's frames (seen 2026-11-23).
//! A premultiplied lerp has no such overlap: each frame is the lerp of the two resting composites, pixel for pixel.

use std::cell::RefCell;
use windows::{
    Foundation::{IPropertyValue, PropertyValue},
    Graphics::Effects::{IGraphicsEffect, IGraphicsEffect_Impl, IGraphicsEffectSource, IGraphicsEffectSource_Impl},
    UI::Composition::{CompositionBrush, CompositionEffectBrush, CompositionEffectSourceParameter, Compositor},
    Win32::{
        Foundation::E_INVALIDARG,
        Graphics::Direct2D::{
            CLSID_D2D1ArithmeticComposite, D2D1_ARITHMETICCOMPOSITE_PROP_CLAMP_OUTPUT, D2D1_ARITHMETICCOMPOSITE_PROP_COEFFICIENTS,
        },
        System::WinRT::Graphics::Direct2D::{
            GRAPHICS_EFFECT_PROPERTY_MAPPING, GRAPHICS_EFFECT_PROPERTY_MAPPING_VECTORY, GRAPHICS_EFFECT_PROPERTY_MAPPING_VECTORZ,
            IGraphicsEffectD2D1Interop, IGraphicsEffectD2D1Interop_Impl,
        },
    },
    core::{Error, GUID, HSTRING, Interface, PCWSTR, Result, implement},
};

/// The effect's name, which prefixes its animatable properties.
const EFFECT: &str = "Mix";
/// The two pictures, as the brush's source parameters.
const OLD: &str = "old";
const NEW: &str = "new";
/// How much of each source the output takes (Win2D's ArithmeticCompositeEffect names, mapped onto the coefficients
/// vector below), as `CompositionEffectBrush::StartAnimation` and its `Properties` take them.
pub const OLD_SHARE: &str = "Mix.Source1Amount";
pub const NEW_SHARE: &str = "Mix.Source2Amount";

/// Direct2D's ArithmeticComposite: `out = c1 * A * B + c2 * A + c3 * B + c4` per premultiplied channel, with the
/// coefficients as one vector (c1, c2, c3, c4). Only c2 (the old picture's share) and c3 (the new one's) are ever
/// non-zero.
#[implement(IGraphicsEffect, IGraphicsEffectSource, IGraphicsEffectD2D1Interop)]
struct Mix {
    name: RefCell<HSTRING>,
    sources: [IGraphicsEffectSource; 2],
}

impl IGraphicsEffect_Impl for Mix_Impl {
    fn Name(&self) -> Result<HSTRING> {
        Ok(self.name.borrow().clone())
    }
    fn SetName(&self, name: &HSTRING) -> Result<()> {
        *self.name.borrow_mut() = name.clone();
        Ok(())
    }
}

impl IGraphicsEffectSource_Impl for Mix_Impl {}

impl IGraphicsEffectD2D1Interop_Impl for Mix_Impl {
    fn GetEffectId(&self) -> Result<GUID> {
        Ok(CLSID_D2D1ArithmeticComposite)
    }
    fn GetNamedPropertyMapping(
        &self,
        name: &PCWSTR,
        index: *mut u32,
        mapping: *mut GRAPHICS_EFFECT_PROPERTY_MAPPING,
    ) -> Result<()> {
        // SAFETY: the compositor passes a live string and two writable out-pointers.
        let name = unsafe { name.to_string() }.map_err(|_| Error::from(E_INVALIDARG))?;
        let component = match name.as_str() {
            "Source1Amount" => GRAPHICS_EFFECT_PROPERTY_MAPPING_VECTORY,
            "Source2Amount" => GRAPHICS_EFFECT_PROPERTY_MAPPING_VECTORZ,
            _ => return Err(Error::from(E_INVALIDARG)),
        };
        // SAFETY: as above.
        unsafe {
            *index = D2D1_ARITHMETICCOMPOSITE_PROP_COEFFICIENTS.0 as u32;
            *mapping = component;
        }
        Ok(())
    }
    fn GetPropertyCount(&self) -> Result<u32> {
        Ok(2)
    }
    fn GetProperty(&self, index: u32) -> Result<IPropertyValue> {
        match index as i32 {
            // All of the old picture, none of the new: the fade's first frame.
            i if i == D2D1_ARITHMETICCOMPOSITE_PROP_COEFFICIENTS.0 => {
                PropertyValue::CreateSingleArray(&[0.0, 1.0, 0.0, 0.0])?.cast()
            }
            // Two shares that sum to one never leave 0..=1, but rounding at the ends shouldn't wrap.
            i if i == D2D1_ARITHMETICCOMPOSITE_PROP_CLAMP_OUTPUT.0 => PropertyValue::CreateBoolean(true)?.cast(),
            _ => Err(Error::from(E_INVALIDARG)),
        }
    }
    fn GetSource(&self, index: u32) -> Result<IGraphicsEffectSource> {
        self.sources.get(index as usize).cloned().ok_or_else(|| Error::from(E_INVALIDARG))
    }
    fn GetSourceCount(&self) -> Result<u32> {
        Ok(2)
    }
}

/// A brush that shows all of the old picture until its shares are animated (`OLD_SHARE`, `NEW_SHARE`); `point`
/// gives it the two pictures.
pub fn brush(compositor: &Compositor) -> Result<CompositionEffectBrush> {
    let effect: IGraphicsEffect = Mix {
        name: RefCell::new(HSTRING::from(EFFECT)),
        sources: [
            CompositionEffectSourceParameter::Create(&HSTRING::from(OLD))?.cast()?,
            CompositionEffectSourceParameter::Create(&HSTRING::from(NEW))?.cast()?,
        ],
    }
    .into();
    let animatable = windows_collections::IIterable::<HSTRING>::from(vec![HSTRING::from(OLD_SHARE), HSTRING::from(NEW_SHARE)]);
    compositor.CreateEffectFactoryWithProperties(&effect, &animatable)?.CreateBrush()
}

/// Points `brush` at the picture going (`old`) and the one coming (`new`), and puts it back at all of the old one.
pub fn point(brush: &CompositionEffectBrush, old: &CompositionBrush, new: &CompositionBrush) -> Result<()> {
    brush.SetSourceParameter(&HSTRING::from(OLD), old)?;
    brush.SetSourceParameter(&HSTRING::from(NEW), new)?;
    set_shares(brush, 1.0)
}

/// Shows `old` as `old * share + new * (1 - share)`, ending any fade of the shares.
pub fn set_shares(brush: &CompositionEffectBrush, old: f32) -> Result<()> {
    let properties = brush.Properties()?;
    for (name, share) in [(OLD_SHARE, old), (NEW_SHARE, 1.0 - old)] {
        let name = HSTRING::from(name);
        brush.StopAnimation(&name)?;
        properties.InsertScalar(&name, share)?;
    }
    Ok(())
}
