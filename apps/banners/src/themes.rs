use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{collections::BTreeMap, fs, path::PathBuf};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Rgba {
    pub r: u8,
    pub g: u8,
    pub b: u8,
    pub a: u8,
}
impl Rgba {
    pub const fn new(r: u8, g: u8, b: u8, a: u8) -> Self {
        Self { r, g, b, a }
    }
    pub fn from_hex(hex: &str) -> Result<Self, String> {
        let h = hex.trim_start_matches('#');
        if !matches!(h.len(), 6 | 8) {
            return Err(format!("Color '{hex}' must be #RRGGBB or #AARRGGBB."));
        }
        let v = u32::from_str_radix(h, 16)
            .map_err(|_| format!("Color '{hex}' must be #RRGGBB or #AARRGGBB."))?;
        Ok(Self::new(
            (v >> 16) as u8,
            (v >> 8) as u8,
            v as u8,
            if h.len() == 6 { 255 } else { (v >> 24) as u8 },
        ))
    }
    pub fn with_opacity(self, o: f64) -> Self {
        Self {
            a: (self.a as f64 * o.clamp(0., 1.)).round_ties_even() as u8,
            ..self
        }
    }
    pub fn opaque(self) -> Self {
        Self { a: 255, ..self }
    }
    pub fn over(self, bg: Self) -> Self {
        let a = self.a as f64 / 255.;
        let mix = |f: u8, b: u8| (f as f64 * a + b as f64 * (1. - a)).round_ties_even() as u8;
        Self::new(mix(self.r, bg.r), mix(self.g, bg.g), mix(self.b, bg.b), 255)
    }
}
impl std::fmt::Display for Rgba {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "#{:02X}{:02X}{:02X}{:02X}",
            self.a, self.r, self.g, self.b
        )
    }
}
#[derive(Clone, Debug, PartialEq)]
pub struct AccentPalette {
    pub accent: Rgba,
    pub dark1: Rgba,
    pub dark2: Rgba,
    pub dark3: Rgba,
    pub light1: Rgba,
    pub light2: Rgba,
    pub light3: Rgba,
    pub is_dark_mode: bool,
}
impl Default for AccentPalette {
    fn default() -> Self {
        let c = |s| Rgba::from_hex(s).unwrap();
        Self {
            accent: c("#0078D4"),
            dark1: c("#005A9E"),
            dark2: c("#004275"),
            dark3: c("#002642"),
            light1: c("#429CE3"),
            light2: c("#76B9ED"),
            light3: c("#99EBFF"),
            is_dark_mode: true,
        }
    }
}
impl AccentPalette {
    pub fn lookup(&self, s: &str) -> Option<Rgba> {
        match s.to_ascii_lowercase().as_str() {
            "accent" => Some(self.accent),
            "accent.dark1" => Some(self.dark1),
            "accent.dark2" => Some(self.dark2),
            "accent.dark3" => Some(self.dark3),
            "accent.light1" => Some(self.light1),
            "accent.light2" => Some(self.light2),
            "accent.light3" => Some(self.light3),
            _ => None,
        }
    }
}
pub fn color_ref(value: &str, palette: &AccentPalette) -> Result<Rgba, String> {
    let value = value.trim();
    let (name, opacity) = if let Some((name, text)) = value.split_once('@') {
        let o = text
            .trim()
            .parse::<f64>()
            .map_err(|_| format!("Opacity '{text}' in '{value}' must be a number from 0 to 1."))?;
        if !o.is_finite() || !(0. ..=1.).contains(&o) {
            return Err(format!(
                "Opacity '{text}' in '{value}' must be a number from 0 to 1."
            ));
        }
        (name.trim(), Some(o))
    } else {
        (value, None)
    };
    let color = if name.starts_with('#') {
        Rgba::from_hex(name)?
    } else {
        palette.lookup(name).ok_or_else(||format!("Unknown color '{name}'. Use #RRGGBB, #AARRGGBB, accent, or accent.dark1-3 / accent.light1-3."))?
    };
    Ok(opacity.map_or(color, |o| color.with_opacity(o)))
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum SurfaceKind {
    #[default]
    Solid,
    Smoke,
    Acrylic,
    Plain,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum CornerStyle {
    #[default]
    Round,
    Small,
    Square,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Density {
    #[default]
    Comfortable,
    Compact,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum IconTreatment {
    #[default]
    Plain,
    Squircle,
}
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields, rename_all = "camelCase")]
pub struct ThemeSpec {
    pub surface: SurfaceKind,
    pub tint: String,
    pub opacity: f64,
    pub rim: RimSpec,
    pub corner: CornerStyle,
    pub width: f64,
    pub density: Density,
    pub fonts: FontsSpec,
    pub icon: IconSpec,
}
impl Default for ThemeSpec {
    fn default() -> Self {
        Self {
            surface: SurfaceKind::Solid,
            tint: "#202020".into(),
            opacity: 1.,
            rim: RimSpec::default(),
            corner: CornerStyle::Round,
            width: 360.,
            density: Density::Comfortable,
            fonts: FontsSpec::default(),
            icon: IconSpec::default(),
        }
    }
}
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct RimSpec {
    pub color: Option<String>,
    pub spec: f64,
}
impl Default for RimSpec {
    fn default() -> Self {
        Self {
            color: Some("#FFFFFF@0.12".into()),
            spec: 0.,
        }
    }
}
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct FontSpec {
    pub size: f64,
    pub weight: i32,
    pub color: String,
}
impl Default for FontSpec {
    fn default() -> Self {
        Self {
            size: 13.,
            weight: 400,
            color: "#FFFFFF".into(),
        }
    }
}
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct FontsSpec {
    pub family: String,
    pub header: FontSpec,
    pub title: FontSpec,
    pub body: FontSpec,
}
impl Default for FontsSpec {
    fn default() -> Self {
        Self {
            family: "Segoe UI Variable Text".into(),
            header: FontSpec {
                size: 12.,
                color: "#FFFFFF@0.7".into(),
                ..Default::default()
            },
            title: FontSpec {
                size: 14.,
                weight: 600,
                ..Default::default()
            },
            body: FontSpec {
                color: "#FFFFFF@0.85".into(),
                ..Default::default()
            },
        }
    }
}
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct IconSpec {
    pub treatment: IconTreatment,
    pub tile: String,
    pub rim: f64,
    pub spec: f64,
    pub wash: f64,
}
impl Default for IconSpec {
    fn default() -> Self {
        Self {
            treatment: IconTreatment::Plain,
            tile: "accent.dark2".into(),
            rim: 0.,
            spec: 0.,
            wash: 0.,
        }
    }
}
pub fn validate(t: &ThemeSpec) -> Vec<String> {
    let mut e = Vec::new();
    fn range(e: &mut Vec<String>, p: &str, v: f64, min: f64, max: f64) {
        if !v.is_finite() || v < min || v > max {
            e.push(format!("{p}: {v} is outside {min}-{max}."));
        }
    }
    fn color(e: &mut Vec<String>, p: &str, v: &str) {
        if let Err(s) = color_ref(v, &AccentPalette::default()) {
            e.push(format!("{p}: {s}"));
        }
    }
    color(&mut e, "tint", &t.tint);
    range(&mut e, "opacity", t.opacity, 0., 1.);
    if let Some(c) = &t.rim.color {
        color(&mut e, "rim.color", c);
    }
    range(&mut e, "rim.spec", t.rim.spec, 0., 1.);
    range(&mut e, "width", t.width, 240., 640.);
    if t.fonts.family.trim().is_empty() {
        e.push("fonts.family: must name a font.".into());
    }
    for (p, f) in [
        ("fonts.header", &t.fonts.header),
        ("fonts.title", &t.fonts.title),
        ("fonts.body", &t.fonts.body),
    ] {
        range(&mut e, &format!("{p}.size"), f.size, 8., 32.);
        range(&mut e, &format!("{p}.weight"), f.weight as f64, 100., 900.);
        color(&mut e, &format!("{p}.color"), &f.color);
    }
    color(&mut e, "icon.tile", &t.icon.tile);
    for (p, v) in [
        ("icon.rim", t.icon.rim),
        ("icon.spec", t.icon.spec),
        ("icon.wash", t.icon.wash),
    ] {
        range(&mut e, p, v, 0., 1.);
    }
    e
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BackdropKind {
    None,
    AcrylicBase,
    AcrylicThin,
}
#[derive(Clone, Debug, PartialEq)]
pub struct BackdropSpec {
    pub kind: BackdropKind,
    pub tint: Rgba,
    pub tint_opacity: f64,
    pub luminosity_opacity: f64,
    pub dark_mode: bool,
}
#[derive(Clone, Debug, PartialEq)]
pub struct ResolvedRim {
    pub color: Rgba,
    pub alpha: f64,
    pub spec: f64,
    pub hover_alpha: f64,
    pub radius: f64,
}
impl ResolvedRim {
    pub fn combine(a: f64, b: f64) -> f64 {
        1. - (1. - a) * (1. - b)
    }
    pub fn top(&self) -> f64 {
        Self::combine(self.alpha, self.spec)
    }
    pub fn hover_top(&self) -> f64 {
        Self::combine(self.hover_alpha, self.spec)
    }
}
#[derive(Clone, Debug, PartialEq)]
pub struct ResolvedTile {
    pub fill: Rgba,
    pub rim: f64,
    pub spec: f64,
    pub wash: f64,
}
#[derive(Clone, Debug, PartialEq)]
pub struct ResolvedFont {
    pub size: f64,
    pub weight: i32,
    pub color: Rgba,
}
#[derive(Clone, Debug, PartialEq)]
pub struct ResolvedTheme {
    pub name: String,
    pub backdrop: BackdropSpec,
    pub fill: Option<Rgba>,
    pub rim: Option<ResolvedRim>,
    pub corner: CornerStyle,
    pub width: f64,
    pub padding: f64,
    pub line_gap: f64,
    pub icon_size: f64,
    pub font_family: String,
    pub header: ResolvedFont,
    pub title: ResolvedFont,
    pub body: ResolvedFont,
    pub icon_treatment: IconTreatment,
    pub tile: ResolvedTile,
    pub sheet_rim: Option<Rgba>,
    pub corner_radius: f64,
}
// C# Core/Themes/ThemeResolver.cs:7-9, sheet tint and hover rim treatment.
pub const SHEET_RIM_SHARE: f64 = 0.7;
pub const HOVER_LIFT: f64 = 0.6;
pub const FAINT_RIM: f64 = 0.2;
/// Radii from `sill::shape` match the corner Windows gives the card window (`DWMWCP_ROUND` is 8, `DWMWCP_ROUNDSMALL` is 4;
/// Microsoft's "Geometry in Windows 11"), so the drawn rim sits exactly on the window's own edge.
pub fn corner_radius(c: CornerStyle) -> f64 {
    match c {
        CornerStyle::Round => sill::shape::WINDOW_RADIUS as f64,
        CornerStyle::Small => sill::shape::CONTROL_RADIUS as f64,
        CornerStyle::Square => 0.,
    }
}
pub fn resolve(name: &str, s: &ThemeSpec, p: &AccentPalette) -> Result<ResolvedTheme, String> {
    let c = |s: &str| color_ref(s, p);
    let tint = c(&s.tint)?.opaque();
    let (kind, opacity) = match s.surface {
        SurfaceKind::Smoke => (BackdropKind::AcrylicThin, s.opacity),
        SurfaceKind::Acrylic => (BackdropKind::AcrylicBase, s.opacity),
        _ => (BackdropKind::None, 1.),
    };
    let radius = corner_radius(s.corner);
    let plain = s.surface == SurfaceKind::Plain;
    let rc = s.rim.color.as_ref().map(|s| c(s)).transpose()?;
    let alpha = rc.map_or(0., |c| c.a as f64 / 255.);
    let rim = (!plain).then(|| ResolvedRim {
        color: rc.unwrap_or(Rgba::new(255, 255, 255, 255)).opaque(),
        alpha,
        spec: if rc.is_some() { s.rim.spec } else { 0. },
        hover_alpha: if rc.is_some() {
            ResolvedRim::combine(alpha, HOVER_LIFT)
        } else {
            FAINT_RIM
        },
        radius,
    });
    let sheet_rim = if plain {
        None
    } else {
        rc.map(|c| c.with_opacity(SHEET_RIM_SHARE).over(tint))
    };
    let compact = s.density == Density::Compact;
    let font = |f: &FontSpec| -> Result<ResolvedFont, String> {
        Ok(ResolvedFont {
            size: f.size,
            weight: f.weight,
            color: c(&f.color)?,
        })
    };
    Ok(ResolvedTheme {
        name: name.into(),
        backdrop: BackdropSpec {
            kind,
            tint,
            tint_opacity: opacity,
            // The one luminosity layer the shared glass lays under every tint (`sill::glass`, WinUI's dark acrylic).
            luminosity_opacity: sill::smoke::SmokeTokens::NEUTRAL.luminosity.a,
            dark_mode: p.is_dark_mode,
        },
        fill: (kind == BackdropKind::None).then_some(tint),
        rim,
        corner: s.corner,
        width: s.width,
        padding: if compact { 10. } else { 14. },
        line_gap: if compact { 1. } else { 3. },
        icon_size: if compact { 24. } else { 32. },
        font_family: s.fonts.family.clone(),
        header: font(&s.fonts.header)?,
        title: font(&s.fonts.title)?,
        body: font(&s.fonts.body)?,
        icon_treatment: s.icon.treatment,
        tile: ResolvedTile {
            fill: c(&s.icon.tile)?,
            rim: s.icon.rim,
            spec: s.icon.spec,
            wash: s.icon.wash,
        },
        sheet_rim,
        corner_radius: radius,
    })
}
pub fn canonicalize(name: &str) -> String {
    if ["sea-glass", "frost", "mid-glass", "mid", "dark"]
        .iter()
        .any(|s| s.eq_ignore_ascii_case(name))
    {
        "smoke".into()
    } else {
        name.into()
    }
}

fn schema(value: &Value, path: &str) -> Result<(), String> {
    let object = value
        .as_object()
        .ok_or_else(|| format!("{path}: must be an object."))?;
    let allowed: &[&str] = match path {
        "" => &[
            "surface", "tint", "opacity", "rim", "corner", "width", "density", "fonts", "icon",
        ],
        "rim" => &["color", "spec"],
        "fonts" => &["family", "header", "title", "body"],
        "fonts.header" | "fonts.title" | "fonts.body" => &["size", "weight", "color"],
        "icon" => &["treatment", "tile", "rim", "spec", "wash"],
        _ => &[],
    };
    for (k, v) in object {
        let p = if path.is_empty() {
            k.clone()
        } else {
            format!("{path}.{k}")
        };
        if !allowed.contains(&k.as_str()) {
            return Err(format!("{p}: unknown field."));
        }
        if v.is_null() {
            if p != "rim.color" {
                return Err(format!("{p}: null is not allowed."));
            }
            continue;
        }
        if matches!(
            p.as_str(),
            "rim" | "fonts" | "icon" | "fonts.header" | "fonts.title" | "fonts.body"
        ) {
            schema(v, &p)?;
        } else if matches!(
            p.as_str(),
            "surface" | "corner" | "density" | "icon.treatment"
        ) {
            let s = v
                .as_str()
                .ok_or_else(|| format!("{p}: must name an enum value."))?;
            let valid: &[&str] = match p.as_str() {
                "surface" => &["solid", "smoke", "acrylic", "plain"],
                "corner" => &["round", "small", "square"],
                "density" => &["comfortable", "compact"],
                _ => &["plain", "squircle"],
            };
            if !valid.iter().any(|s2| s2.eq_ignore_ascii_case(s)) {
                return Err(format!("{p}: unknown value '{s}'."));
            }
        } else if matches!(
            p.as_str(),
            "opacity" | "width" | "rim.spec" | "icon.rim" | "icon.spec" | "icon.wash"
        ) || p.ends_with(".size")
        {
            if !v.is_number() {
                return Err(format!("{p}: must be a number."));
            }
        } else if p.ends_with(".weight") {
            if v.as_i64().is_none() {
                return Err(format!("{p}: must be an integer."));
            }
        } else if !v.is_string() {
            return Err(format!("{p}: must be a string."));
        }
    }
    Ok(())
}
pub fn parse_theme(value: &mut Value, source: &str) -> Result<ThemeSpec, String> {
    crate::settings::canonical_keys(value);
    if let Some(s) = value.get_mut("surface")
        && s.as_str()
            .is_some_and(|s| s.eq_ignore_ascii_case("frost") || s.eq_ignore_ascii_case("mid-glass"))
    {
        *s = Value::String("smoke".into());
    }
    schema(value, "").map_err(|e| format!("{source}: {e}"))?;
    fn lower_enums(v: &mut Value) {
        if let Some(o) = v.as_object_mut() {
            for (k, v) in o {
                if matches!(k.as_str(), "surface" | "corner" | "density" | "treatment") {
                    if let Some(s) = v.as_str() {
                        *v = Value::String(s.to_ascii_lowercase());
                    }
                } else {
                    lower_enums(v)
                }
            }
        }
    }
    lower_enums(value);
    let t: ThemeSpec =
        serde_json::from_value(value.clone()).map_err(|e| format!("{source}: {e}"))?;
    let errors = validate(&t);
    if !errors.is_empty() {
        return Err(format!("{source}: {}", errors.join(" ")));
    }
    Ok(t)
}
pub fn merge(target: &mut Value, top: Value) {
    if let (Value::Object(a), Value::Object(b)) = (&mut *target, &top) {
        for (k, v) in b {
            if let Some(old) = a.get_mut(k)
                && old.is_object()
                && v.is_object()
            {
                merge(old, v.clone());
                continue;
            }
            a.insert(k.clone(), v.clone());
        }
    } else {
        *target = top
    }
}
/// Why a theme couldn't load. The tray words a missing theme differently from a broken
/// file (app/config.rs `theme_failure`), so the kind is typed rather than parsed back
/// out of the message.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ThemeError {
    /// The selected theme, or a theme it extends, has no file.
    Missing(String),
    /// A theme file exists but couldn't be read, parsed, or validated.
    Invalid(String),
}
impl std::fmt::Display for ThemeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Missing(message) | Self::Invalid(message) => f.write_str(message),
        }
    }
}
impl From<String> for ThemeError {
    fn from(message: String) -> Self {
        Self::Invalid(message)
    }
}

/// Filesystem boundary only: the platform watcher owns change detection and debounce.
pub struct ThemeStore {
    pub folders: Vec<PathBuf>,
}
// Chosen bound: real themes extend one or two levels; deeper means a cycle or a mistake.
const MAX_EXTENDS_DEPTH: usize = 8;
impl ThemeStore {
    pub fn new(folders: Vec<PathBuf>) -> Self {
        Self { folders }
    }
    fn files(&self) -> Result<BTreeMap<String, PathBuf>, String> {
        let mut map = BTreeMap::new();
        for folder in &self.folders {
            if !folder.exists() {
                continue;
            }
            for f in fs::read_dir(folder).map_err(|e| e.to_string())? {
                let path = f.map_err(|e| e.to_string())?.path();
                if path
                    .extension()
                    .is_some_and(|e| e.eq_ignore_ascii_case("json"))
                    && let Some(stem) = path.file_stem()
                {
                    map.insert(stem.to_string_lossy().to_ascii_lowercase(), path);
                }
            }
        }
        Ok(map)
    }
    fn merged(
        &self,
        name: &str,
        files: &BTreeMap<String, PathBuf>,
        depth: usize,
    ) -> Result<Value, ThemeError> {
        let name = canonicalize(name);
        if depth > MAX_EXTENDS_DEPTH {
            return Err(ThemeError::Invalid(format!(
                "Theme '{name}': extends chain is too deep or circular."
            )));
        }
        let path = files
            .get(&name.to_ascii_lowercase())
            .ok_or_else(|| ThemeError::Missing(format!("Theme '{name}' not found.")))?;
        let source = path.display().to_string();
        let text = fs::read_to_string(path).map_err(|e| format!("{source}: {e}"))?;
        let mut own = crate::settings::json_value(&text).map_err(|e| format!("{source}: {e}"))?;
        crate::settings::canonical_keys(&mut own);
        let object = own
            .as_object_mut()
            .ok_or_else(|| format!("{source}: a theme must be a JSON object."))?;
        let parent = match object.remove("extends") {
            None | Some(Value::Null) => None,
            Some(Value::String(s)) => Some(s),
            _ => {
                return Err(ThemeError::Invalid(format!(
                    "{source}: extends: must be a theme name."
                )));
            }
        };
        parse_theme(&mut own, &source)?;
        if let Some(parent) = parent {
            let mut merged = self.merged(&parent, files, depth + 1)?;
            merge(&mut merged, own);
            Ok(merged)
        } else {
            Ok(own)
        }
    }
    pub fn load(&self, name: &str) -> Result<ThemeSpec, ThemeError> {
        let mut v = self.merged(name, &self.files()?, 0)?;
        Ok(parse_theme(
            &mut v,
            &format!("theme '{}'", canonicalize(name)),
        )?)
    }
    pub fn try_resolve(
        &self,
        name: &str,
        palette: &AccentPalette,
    ) -> Result<ResolvedTheme, ThemeError> {
        Ok(resolve(&canonicalize(name), &self.load(name)?, palette)?)
    }
}

// C# Core/Themes/TileRenderer.cs:9-18: phone icon rim (1.6 px at 108 px),
// specular/wash vertical reach, and antialiasing samples per pixel axis.
pub const RIM_FRACTION: f64 = 1.6 / 108.;
pub const SPEC_REACH: f64 = 0.35;
pub const WASH_REACH: f64 = 0.45;
const TILE_SAMPLES_PER_AXIS: usize = 8;
pub fn coverage(px: usize, half_size: f64, samples: usize) -> Vec<f32> {
    let mut map = vec![0.; px * px];
    let c = px as f64 / 2.;
    for y in 0..px {
        for x in 0..px {
            let mut hit = 0;
            for sy in 0..samples {
                for sx in 0..samples {
                    let dx = (x as f64 + (sx as f64 + 0.5) / samples as f64 - c) / half_size;
                    let dy = (y as f64 + (sy as f64 + 0.5) / samples as f64 - c) / half_size;
                    if dx.powi(4) + dy.powi(4) <= 1. {
                        hit += 1
                    }
                }
            }
            map[y * px + x] = hit as f32 / (samples * samples) as f32;
        }
    }
    map
}
pub fn over_white(r: &mut f64, g: &mut f64, b: &mut f64, a: &mut f64, la: f64) {
    if la <= 0. {
        return;
    }
    let out = la + *a * (1. - la);
    *r = (255. * la + *r * *a * (1. - la)) / out;
    *g = (255. * la + *g * *a * (1. - la)) / out;
    *b = (255. * la + *b * *a * (1. - la)) / out;
    *a = out;
}
pub fn render_tile(px: usize, tile: &ResolvedTile) -> Vec<u8> {
    let shape = coverage(px, px as f64 / 2., TILE_SAMPLES_PER_AXIS);
    let width = (px as f64 * RIM_FRACTION).max(1.);
    let inner = if tile.rim > 0. || tile.spec > 0. {
        coverage(px, px as f64 / 2. - width, TILE_SAMPLES_PER_AXIS)
    } else {
        vec![0.; px * px]
    };
    let mut bytes = vec![0; px * px * 4];
    for y in 0..px {
        let t = (y as f64 + 0.5) / px as f64;
        let wash = tile.wash * (1. - t / WASH_REACH).clamp(0., 1.);
        let spec = tile.spec * (1. - t / SPEC_REACH).clamp(0., 1.);
        for x in 0..px {
            let i = y * px + x;
            let s = shape[i] as f64;
            if s <= 0. {
                continue;
            }
            let (mut r, mut g, mut b, mut a) = (
                tile.fill.r as f64,
                tile.fill.g as f64,
                tile.fill.b as f64,
                tile.fill.a as f64 / 255. * s,
            );
            let ring = (shape[i] - inner[i]).max(0.) as f64;
            over_white(&mut r, &mut g, &mut b, &mut a, wash * s);
            over_white(&mut r, &mut g, &mut b, &mut a, tile.rim * ring);
            over_white(&mut r, &mut g, &mut b, &mut a, spec * ring);
            bytes[i * 4] = (b * a).round_ties_even() as u8;
            bytes[i * 4 + 1] = (g * a).round_ties_even() as u8;
            bytes[i * 4 + 2] = (r * a).round_ties_even() as u8;
            bytes[i * 4 + 3] = (a * 255.).round_ties_even() as u8;
        }
    }
    bytes
}
