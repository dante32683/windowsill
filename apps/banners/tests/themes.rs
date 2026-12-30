use banners::themes::*;
use std::{
    fs,
    path::PathBuf,
    sync::atomic::{AtomicUsize, Ordering},
};
static NEXT: AtomicUsize = AtomicUsize::new(0);
struct Dir(PathBuf);
impl Dir {
    fn new(files: &[(&str, &str)]) -> Self {
        let p = std::env::temp_dir().join(format!(
            "banners-themes-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&p).unwrap();
        for (n, j) in files {
            fs::write(p.join(format!("{n}.json")), j).unwrap();
        }
        Self(p)
    }
    fn store(&self) -> ThemeStore {
        ThemeStore::new(vec![self.0.clone()])
    }
}
impl Drop for Dir {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.0).unwrap();
    }
}
fn presets() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("assets/themes")
}
fn smoke() -> ThemeSpec {
    ThemeStore::new(vec![presets()]).load("smoke").unwrap()
}
fn r(s: &ThemeSpec) -> ResolvedTheme {
    resolve("t", s, &AccentPalette::default()).unwrap()
}
fn near(a: f64, b: f64, dec: i32) {
    assert!((a - b).abs() < 0.5 * 10_f64.powi(-dec), "{a} != {b}");
}
#[test]
fn shipped_smoke_preset_loads_and_resolves() {
    let s = smoke();
    assert_eq!(
        "smoke",
        resolve("smoke", &s, &AccentPalette::default())
            .unwrap()
            .name
    );
}
#[test]
fn accent_references_follow_the_palette() {
    // A user's theme may still name the accent ladder; the shipped Smoke no longer does.
    let mut s = smoke();
    s.tint = "accent.dark2".into();
    s.icon.tile = "accent.dark1@0.67".into();
    let p = AccentPalette::default();
    let blue = resolve("smoke", &s, &p).unwrap();
    let red = resolve(
        "smoke",
        &s,
        &AccentPalette {
            dark1: Rgba::from_hex("#AA0000").unwrap(),
            dark2: Rgba::from_hex("#550000").unwrap(),
            ..p.clone()
        },
    )
    .unwrap();
    assert_eq!(p.dark2, blue.backdrop.tint);
    assert_eq!(Rgba::from_hex("#550000").unwrap(), red.backdrop.tint);
    assert_eq!(p.dark1, blue.tile.fill.opaque());
    assert_eq!(Rgba::from_hex("#AA0000").unwrap(), red.tile.fill.opaque());
}
#[test]
fn color_refs_parse() {
    for (s, c) in [
        ("#102030", Rgba::new(0x10, 0x20, 0x30, 255)),
        ("#80102030", Rgba::new(0x10, 0x20, 0x30, 0x80)),
        ("accent.light1@0.5", Rgba::new(0x42, 0x9c, 0xe3, 0x80)),
    ] {
        assert_eq!(c, color_ref(s, &AccentPalette::default()).unwrap());
    }
}
#[test]
fn unknown_color_is_a_clear_error() {
    assert!(
        color_ref("accent.dark9", &AccentPalette::default())
            .unwrap_err()
            .contains("accent.dark9")
    );
}
#[test]
fn smoke_uses_thin_acrylic_while_solid_and_plain_surfaces_stay_supported() {
    let s = r(&smoke());
    assert_eq!(BackdropKind::AcrylicThin, s.backdrop.kind);
    assert_eq!(0.15, s.backdrop.tint_opacity);
    assert_eq!(0.96, s.backdrop.luminosity_opacity);
    assert_eq!(None, s.fill);
    assert!(
        r(&ThemeSpec {
            surface: SurfaceKind::Solid,
            opacity: 0.4,
            ..Default::default()
        })
        .fill
        .is_some()
    );
    assert!(
        r(&ThemeSpec {
            surface: SurfaceKind::Plain,
            opacity: 0.4,
            ..Default::default()
        })
        .rim
        .is_none()
    );
}

#[test]
fn shipped_smoke_matches_shared_recipe() {
    use sill::{palette, smoke::SmokeTokens};

    // Both palettes resolve to the same neutral glass: the accent no longer tints it.
    for dark2 in [Rgba::new(0, 66, 117, 255), Rgba::new(85, 0, 0, 255)] {
        let p = AccentPalette {
            dark2,
            ..Default::default()
        };
        let shared_color = |c: Rgba| palette::Rgba {
            r: c.r,
            g: c.g,
            b: c.b,
            a: f64::from(c.a) / 255.0,
        };
        let shared = SmokeTokens::NEUTRAL;
        let theme = smoke();
        let resolved = resolve("smoke", &theme, &p).unwrap();
        assert_eq!(BackdropKind::AcrylicThin, resolved.backdrop.kind);
        assert_eq!(
            shared_color(resolved.backdrop.tint),
            shared.tint.with_alpha(1.0)
        );
        assert_eq!(resolved.backdrop.tint_opacity, shared.tint.a);
        assert_eq!(resolved.backdrop.luminosity_opacity, shared.luminosity.a);
        let rim = resolved.rim.unwrap();
        assert_eq!(shared_color(rim.color), shared.rim.with_alpha(1.0));
        // Banners quantizes theme colors to an 8-bit alpha before resolving the rim.
        let expected_alpha =
            (shared.rim.a * f64::from(u8::MAX)).round_ties_even() / f64::from(u8::MAX);
        assert_eq!(rim.alpha, expected_alpha);
        assert_eq!(rim.spec, 0.0); // No top band in the shared recipe.
    }
}

#[test]
fn smoke_resolves_its_glass_recipe_values() {
    let t = r(&smoke());
    assert_eq!(BackdropKind::AcrylicThin, t.backdrop.kind);
    assert_eq!(0.15, t.backdrop.tint_opacity);
    assert_eq!(Rgba::from_hex("#2C2C2C").unwrap(), t.backdrop.tint);
    let rim = t.rim.unwrap();
    near(0.14, rim.alpha, 2);
    assert_eq!(0., rim.spec);
    near(0.14, rim.top(), 2);
    assert_eq!(IconTreatment::Squircle, t.icon_treatment);
    assert_eq!(Rgba::from_hex("#FFFFFF").unwrap(), t.tile.fill.opaque());
    assert_eq!((0.08_f64 * 255.).round_ties_even() as u8, t.tile.fill.a);
    assert_eq!(0.14, t.tile.rim);
    assert_eq!(0., t.tile.spec);
    assert_eq!(0.08, t.tile.wash);
    let mut alphas = Vec::new();
    for f in [t.header, t.title, t.body] {
        assert_eq!(Rgba::new(255, 255, 255, 255), f.color.opaque());
        alphas.push((f.color.a as f64 / 255. * 100.).round_ties_even() / 100.);
    }
    assert_eq!(vec![0.7, 1., 0.85], alphas);
}
#[test]
fn retired_theme_names_and_extends_targets_load_smoke() {
    for name in ["sea-glass", "frost", "mid-glass", "mid", "dark"] {
        let d = Dir::new(&[("mine", &format!(r#"{{"extends":"{name}"}}"#))]);
        let st = ThemeStore::new(vec![presets(), d.0.clone()]);
        let smoke = st.load("smoke").unwrap();
        assert_eq!(smoke, st.load(name).unwrap());
        assert_eq!(smoke, st.load("mine").unwrap());
        assert_eq!(
            "smoke",
            st.try_resolve(name, &AccentPalette::default())
                .unwrap()
                .name
        );
    }
}
#[test]
fn retired_surface_values_in_custom_themes_load_as_smoke() {
    for old in ["frost", "mid-glass"] {
        let d = Dir::new(&[(
            "legacy",
            &format!(r#"{{"surface":"{old}","opacity":0.75}}"#),
        )]);
        let s = d.store().load("legacy").unwrap();
        let t = r(&s);
        assert_eq!(SurfaceKind::Smoke, s.surface);
        assert_eq!(BackdropKind::AcrylicThin, t.backdrop.kind);
        assert_eq!(0.75, t.backdrop.tint_opacity);
    }
}
#[test]
fn hover_brightens_the_rim_and_a_card_with_no_rim_shows_a_faint_one() {
    let smoke = r(&smoke()).rim.unwrap();
    near(1. - 0.86 * 0.4, smoke.hover_alpha, 2);
    near(smoke.hover_alpha, smoke.hover_top(), 2);
    let none = r(&ThemeSpec {
        surface: SurfaceKind::Smoke,
        rim: RimSpec {
            color: None,
            ..Default::default()
        },
        ..Default::default()
    })
    .rim
    .unwrap();
    assert_eq!(0., none.alpha);
    assert_eq!(0.2, none.hover_alpha);
}
#[test]
fn tile_is_a_clean_squircle_with_the_style_layers() {
    let tile = ResolvedTile {
        fill: Rgba::new(0x42, 0x9c, 0xe3, 153),
        rim: 0.3,
        spec: 0.5,
        wash: 0.12,
    };
    let bytes = render_tile(108, &tile);
    let a = |x: usize, y: usize| bytes[(y * 108 + x) * 4 + 3];
    assert_eq!(0, a(0, 0));
    assert_eq!(153, a(54, 54));
    assert!(a(54, 0) > 153);
    assert!(a(54, 107) > 153 && a(54, 107) < a(54, 0));
    assert!(a(1, 54) > 153 && a(1, 54) < 255);
    let flat = render_tile(
        108,
        &ResolvedTile {
            fill: Rgba::new(0, 0x42, 0x75, 171),
            rim: 0.,
            spec: 0.,
            wash: 0.,
        },
    );
    assert_eq!(171, flat[(54 * 108 + 1) * 4 + 3]);
}
#[test]
fn sheet_rim_is_the_rim_at_seventy_percent_of_its_opacity() {
    let s = ThemeSpec {
        surface: SurfaceKind::Smoke,
        tint: "#000000".into(),
        rim: RimSpec {
            color: Some("#FFFFFF@0.5".into()),
            ..Default::default()
        },
        ..Default::default()
    };
    let t = r(&s);
    near(0.5, t.rim.unwrap().alpha, 2);
    assert_eq!(Some(Rgba::new(90, 90, 90, 255)), t.sheet_rim);
    assert_eq!(
        None,
        r(&ThemeSpec {
            surface: SurfaceKind::Plain,
            ..s
        })
        .sheet_rim
    );
}
#[test]
fn corner_is_one_of_the_dwm_shapes() {
    for (json, c) in [
        ("round", CornerStyle::Round),
        ("small", CornerStyle::Small),
        ("square", CornerStyle::Square),
    ] {
        let d = Dir::new(&[("t", &format!(r#"{{"corner":"{json}"}}"#))]);
        assert_eq!(c, d.store().load("t").unwrap().corner);
    }
}
#[test]
fn user_theme_extends_a_preset_and_overrides_only_what_it_states() {
    let d = Dir::new(&[(
        "mine",
        "// comments and trailing commas are fine\n{\"extends\":\"smoke\",\"corner\":\"small\",\"fonts\":{\"title\":{\"size\":18}},}",
    )]);
    let st = ThemeStore::new(vec![presets(), d.0.clone()]);
    let dark = st.load("smoke").unwrap();
    let mine = st.load("mine").unwrap();
    assert_eq!(CornerStyle::Small, mine.corner);
    assert_eq!(18., mine.fonts.title.size);
    assert_eq!(dark.fonts.title.weight, mine.fonts.title.weight);
    assert_eq!(dark.tint, mine.tint);
}
#[test]
fn resolving_after_a_watched_edit_rereads_parent_and_recovers_after_invalid_content() {
    let dir = Dir::new(&[
        ("parent", r#"{"width":320}"#),
        ("child", r#"{"extends":"parent"}"#),
    ]);
    let store = dir.store();
    assert_eq!(store.load("child").unwrap().width, 320.);
    fs::write(dir.0.join("parent.json"), r#"{"width":360}"#).unwrap();
    assert_eq!(store.load("child").unwrap().width, 360.);
    fs::write(dir.0.join("parent.json"), "{ broken").unwrap();
    assert!(matches!(
        store.load("child"),
        Err(banners::themes::ThemeError::Invalid(_))
    ));
    fs::write(dir.0.join("parent.json"), r#"{"width":400}"#).unwrap();
    assert_eq!(store.load("child").unwrap().width, 400.);
}
#[test]
fn broken_theme_file_reports_its_name() {
    let d = Dir::new(&[("bad", "{ \"surface\": ")]);
    assert!(
        d.store()
            .load("bad")
            .unwrap_err()
            .to_string()
            .contains("bad")
    );
}
#[test]
fn invalid_theme_is_rejected_naming_file_and_field() {
    for (json, field) in [
        (r#"{"surfac":"solid"}"#, "surfac"),
        (r#"{"fonts":{"titel":{}}}"#, "titel"),
        (r#"{"radius":8}"#, "radius"),
        (r#"{"fonts":null}"#, "fonts"),
        (r#"{"tint":null}"#, "tint"),
        (r#"{"surface":"glass"}"#, "surface"),
        (r#"{"corner":2}"#, "corner"),
        (r#"{"opacity":1.5}"#, "opacity"),
        (r#"{"width":5000}"#, "width"),
        (r#"{"fonts":{"title":{"size":0}}}"#, "fonts.title.size"),
        (r#"{"fonts":{"body":{"weight":1000}}}"#, "fonts.body.weight"),
        (r#"{"fonts":{"family":" "}}"#, "fonts.family"),
        (r#"{"icon":{"wash":-1}}"#, "icon.wash"),
        (r#"{"rim":{"spec":2}}"#, "rim.spec"),
        (r##"{"tint":"#12345"}"##, "tint"),
        (r##"{"tint":"#123456789"}"##, "tint"),
        (r#"{"rim":{"color":"accent.dark9"}}"#, "rim.color"),
        (r#"{"icon":{"tile":"accent@2"}}"#, "icon.tile"),
        (
            r##"{"fonts":{"header":{"color":"#FFFFFF@x"}}}"##,
            "fonts.header.color",
        ),
    ] {
        let d = Dir::new(&[("bad", json)]);
        let e = d.store().load("bad").unwrap_err().to_string();
        assert!(e.contains("bad.json"), "{e}");
        assert!(e.contains(field), "{e}");
    }
}
#[test]
fn custom_corner_radius_is_rejected() {
    let d = Dir::new(&[("t", r#"{"cornerRadius":8}"#)]);
    let e = d.store().load("t").unwrap_err().to_string();
    assert!(e.contains("cornerRadius: unknown field"), "{e}");
}
#[test]
fn null_rim_color_is_allowed_and_means_no_rim() {
    let d = Dir::new(&[("t", r#"{"rim":{"color":null}}"#)]);
    assert_eq!(None, d.store().load("t").unwrap().rim.color);
}
#[test]
fn error_in_a_child_theme_names_the_child_file() {
    let d = Dir::new(&[
        ("base", r##"{"tint":"#101010"}"##),
        ("child", r#"{"extends":"base","opacity":7}"#),
    ]);
    let e = d.store().load("child").unwrap_err().to_string();
    assert!(e.contains("child.json"));
    assert!(e.contains("opacity"));
}
#[test]
fn try_resolve_reports_bad_json_missing_and_locked_files() {
    let d = Dir::new(&[
        ("good", "{}"),
        ("broken", "{ \"surface\": "),
        ("locked", "{}"),
    ]);
    let st = d.store();
    let p = AccentPalette::default();
    assert_eq!("good", st.try_resolve("good", &p).unwrap().name);
    let broken = st.try_resolve("broken", &p).unwrap_err();
    assert!(matches!(broken, ThemeError::Invalid(_)));
    assert!(broken.to_string().contains("broken.json"));
    assert!(matches!(
        st.try_resolve("gone", &p),
        Err(ThemeError::Missing(_))
    ));
    assert!(
        st.try_resolve("gone", &p)
            .unwrap_err()
            .to_string()
            .contains("gone")
    );
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        let locked = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .share_mode(0)
            .open(d.0.join("locked.json"))
            .unwrap();
        assert!(
            st.try_resolve("locked", &p)
                .unwrap_err()
                .to_string()
                .contains("locked")
        );
        drop(locked);
    }
    assert!(st.try_resolve("locked", &p).is_ok());
}
#[test]
fn try_resolve_reports_a_missing_parent() {
    let d = Dir::new(&[("orphan", r#"{"extends":"deleted"}"#)]);
    let error = d
        .store()
        .try_resolve("orphan", &AccentPalette::default())
        .unwrap_err();
    assert!(matches!(error, ThemeError::Missing(_)));
    assert!(error.to_string().contains("deleted"));
}
#[test]
fn theme_enums_keep_their_json_spellings_and_defaults() {
    fn parse<T: serde::de::DeserializeOwned>(word: &str) -> T {
        serde_json::from_str(&format!("\"{word}\"")).unwrap()
    }
    for (word, kind) in [
        ("solid", SurfaceKind::Solid),
        ("smoke", SurfaceKind::Smoke),
        ("acrylic", SurfaceKind::Acrylic),
        ("plain", SurfaceKind::Plain),
    ] {
        assert_eq!(kind, parse(word));
    }
    for (word, corner) in [
        ("round", CornerStyle::Round),
        ("small", CornerStyle::Small),
        ("square", CornerStyle::Square),
    ] {
        assert_eq!(corner, parse(word));
    }
    for (word, density) in [
        ("comfortable", Density::Comfortable),
        ("compact", Density::Compact),
    ] {
        assert_eq!(density, parse(word));
    }
    for (word, icon) in [
        ("plain", IconTreatment::Plain),
        ("squircle", IconTreatment::Squircle),
    ] {
        assert_eq!(icon, parse(word));
    }
    assert_eq!(SurfaceKind::Solid, SurfaceKind::default());
    assert_eq!(CornerStyle::Round, CornerStyle::default());
    assert_eq!(Density::Comfortable, Density::default());
    assert_eq!(IconTreatment::Plain, IconTreatment::default());
}
