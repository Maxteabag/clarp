//! Color proofs shared by the build and the live editor. Measure the exact
//! opaque sRGB bytes the client will draw. Never substitute a fallback color.

use serde_json::{Map, Value};
use std::collections::BTreeMap;

pub type Rgb = [u8; 3];

/// Decode exactly #RRGGBB. Checking bytes first also excludes signs and
/// prevents slicing through a UTF-8 character in malformed editor input.
pub fn parse_rgb(value: &str) -> Option<Rgb> {
    let hex = value.strip_prefix('#')?;
    if hex.len() != 6 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let [_, r, g, b] = u32::from_str_radix(hex, 16).ok()?.to_be_bytes();
    Some([r, g, b])
}

fn linear(rgb: Rgb) -> [f64; 3] {
    rgb.map(|byte| {
        let v = f64::from(byte) / 255.0;
        if v <= 0.04045 {
            v / 12.92
        } else {
            ((v + 0.055) / 1.055).powf(2.4)
        }
    })
}

/// WCAG 2 relative luminance contrast ratio, in [1, 21].
pub fn contrast(fg: Rgb, bg: Rgb) -> f64 {
    let luminance = |rgb| {
        let [r, g, b] = linear(rgb);
        0.2126 * r + 0.7152 * g + 0.0722 * b
    };
    let (a, b) = (luminance(fg), luminance(bg));
    (a.max(b) + 0.05) / (a.min(b) + 0.05)
}

/// APCA-W3 0.0.98G-4g, signed Lc. Reverse polarity has its own
/// exponents. Take the magnitude only after measuring in drawing order.
pub fn apca(fg: Rgb, bg: Rgb) -> f64 {
    let y = |rgb: Rgb| {
        let [r, g, b] = rgb.map(|v| (f64::from(v) / 255.0).powf(2.4));
        let y = 0.2126729 * r + 0.7151522 * g + 0.072175 * b;
        if y < 0.022 {
            y + (0.022 - y).powf(1.414)
        } else {
            y
        }
    };
    let (text, surface) = (y(fg), y(bg));
    if (surface - text).abs() < 0.0005 {
        return 0.0;
    }
    let raw = if surface > text {
        (surface.powf(0.56) - text.powf(0.57)) * 1.14
    } else {
        (surface.powf(0.65) - text.powf(0.62)) * 1.14
    };
    if raw.abs() < 0.1 {
        0.0
    } else {
        100.0 * (raw - 0.027 * raw.signum())
    }
}

// Direct linear sRGB ↔ LMS matrices from the 2021 Oklab definition,
// with the higher-precision LMS ↔ Lab coefficients from CSS Color 4.
/// Return OKLCH (lightness, chroma, hue in degrees). Grays use hue zero.
pub fn oklch(rgb: Rgb) -> (f64, f64, f64) {
    let [r, g, b] = linear(rgb);
    if r == g && g == b {
        return (r.cbrt(), 0.0, 0.0);
    }
    let l = (0.4122214708 * r + 0.5363325363 * g + 0.0514459929 * b).cbrt();
    let m = (0.2119034982 * r + 0.6806995451 * g + 0.1073969566 * b).cbrt();
    let s = (0.0883024619 * r + 0.2817188376 * g + 0.6299787005 * b).cbrt();
    let lightness = 0.210454268309314 * l + 0.7936177747023054 * m - 0.0040720430116193 * s;
    let a = 1.9779985324311684 * l - 2.42859224204858 * m + 0.450593709617411 * s;
    let b = 0.0259040424655478 * l + 0.7827717124575296 * m - 0.8086757549230774 * s;
    (
        lightness,
        a.hypot(b),
        b.atan2(a).to_degrees().rem_euclid(360.0),
    )
}

/// Test an OKLCH candidate before quantization. No clipping or chroma
/// reduction. Hue is periodic. Only allow matrix roundoff at cube faces.
pub fn in_gamut(lightness: f64, chroma: f64, hue: f64) -> bool {
    to_srgb(lightness, chroma, hue).is_some()
}

/// Reject invalid coordinates before encoding. A valid candidate is rounded
/// once. All contrast and harmony checks use those final display bytes.
pub fn to_srgb(lightness: f64, chroma: f64, hue: f64) -> Option<Rgb> {
    if !(0.0..=1.0).contains(&lightness) || !chroma.is_finite() || chroma < 0.0 || !hue.is_finite()
    {
        return None;
    }
    if lightness == 0.0 || lightness == 1.0 {
        return (chroma == 0.0).then_some([if lightness == 0. { 0 } else { 255 }; 3]);
    }
    // The inverse is homogeneous of degree three. Factor out L³ so
    // near-black candidates cannot hide negative channels in the tolerance.
    let chroma = chroma / lightness;
    let (sin, cos) = hue.rem_euclid(360.0).to_radians().sin_cos();
    let (a, b) = (chroma * cos, chroma * sin);
    let l = (1.0 + 0.3963377773761749 * a + 0.2158037573099136 * b).powi(3);
    let m = (1.0 - 0.1055613458156586 * a - 0.0638541728258133 * b).powi(3);
    let s = (1.0 - 0.0894841775298119 * a - 1.2914855480194092 * b).powi(3);
    let rgb = [
        4.0767416621 * l - 3.3077115913 * m + 0.2309699292 * s,
        -1.2684380046 * l + 2.6097574011 * m - 0.3413193965 * s,
        -0.0041960863 * l - 0.7034186147 * m + 1.7076147010 * s,
    ];
    let scale = lightness.powi(3);
    rgb.into_iter()
        .all(|v| v >= -1e-8 && v * scale <= 1.0 + 1e-9)
        .then(|| {
            rgb.map(|channel| {
                let v = channel * scale;
                let c = if v <= 0.0031308 {
                    12.92 * v
                } else {
                    1.055 * v.powf(1.0 / 2.4) - 0.055
                };
                (c * 255.).round() as u8
            })
        })
}

const SURFACES: [&str; 6] = ["window", "raised", "sunken", "control", "bubble", "hover"];
const BODY: [&str; 2] = ["text", "chromeText"];
const CONTENT: [&str; 8] = [
    "mutedText",
    "faintText",
    "secondary",
    "link",
    "danger",
    "success",
    "warning",
    "accent",
];
const OTHER: [&str; 10] = [
    "background",
    "rule",
    "selection",
    "selectedText",
    "border",
    "shadow",
    "focus",
    "accentText",
    "dangerSurface",
    "scrim",
];

fn nonempty(value: &Value) -> bool {
    value.as_str().is_some_and(|s| !s.trim().is_empty())
}

fn metadata(theme: &Map<String, Value>) -> Result<bool, String> {
    for key in ["id", "label", "detail"] {
        if !theme.get(key).is_some_and(nonempty) {
            return Err(format!("{key} requires a nonempty string"));
        }
    }
    if !theme
        .get("fontFamilies")
        .and_then(Value::as_array)
        .is_some_and(|fonts| !fonts.is_empty() && fonts.iter().all(nonempty))
    {
        return Err("fontFamilies requires a nonempty array of nonempty names".into());
    }
    for key in ["fontPixelSize", "measure"] {
        if !theme
            .get(key)
            .and_then(Value::as_f64)
            .is_some_and(|v| v > 0.0 && v.is_finite())
        {
            return Err(format!("{key} requires a positive number"));
        }
    }
    if theme.get("radius").and_then(Value::as_u64).is_none() {
        return Err("radius requires a nonnegative integer".into());
    }
    theme
        .get("light")
        .and_then(Value::as_bool)
        .ok_or_else(|| "light requires true or false".into())
}

type Palette = BTreeMap<&'static str, Rgb>;

fn palette(theme: &Map<String, Value>) -> Result<Palette, String> {
    let mut colors = Palette::new();
    for role in SURFACES.into_iter().chain(BODY).chain(CONTENT).chain(OTHER) {
        let value = theme
            .get(role)
            .and_then(Value::as_str)
            .ok_or_else(|| format!("missing or invalid {role}, supply a hex color string"))?;
        if role == "scrim"
            && value.len() == 9
            && value.starts_with('#')
            && value[1..].bytes().all(|b| b.is_ascii_hexdigit())
        {
            // Only the scrim may be translucent. It participates in no proof.
            continue;
        }
        let rgb = parse_rgb(value).ok_or_else(|| {
            let format = if role == "scrim" {
                "#RRGGBB or #AARRGGBB"
            } else {
                "opaque #RRGGBB"
            };
            format!("{role} requires {format} in sRGB")
        })?;
        colors.insert(role, rgb);
    }
    Ok(colors)
}

fn hierarchy(colors: &Palette, light: bool) -> Result<(), String> {
    let [r, g, b] = colors["window"].map(u16::from);
    let expected = r.max(g).max(b) + r.min(g).min(b) > 255;
    if light != expected {
        return Err(format!("window lightness requires light = {expected}"));
    }
    for [lower, upper] in [
        ["sunken", "window"],
        ["window", "raised"],
        ["raised", "control"],
    ] {
        let step = oklch(colors[upper]).0 - oklch(colors[lower]).0;
        let directed = if light { -step } else { step };
        if directed < 0.018 {
            let direction = if light { "darker" } else { "lighter" };
            return Err(format!(
                "{upper} must be at least 0.018 OKL {direction} than {lower} (directed step {directed:.6})"
            ));
        }
    }
    Ok(())
}

fn harmony(colors: &Palette) -> Result<(), String> {
    for [first, second] in [
        ["danger", "warning"],
        ["danger", "success"],
        ["warning", "success"],
    ] {
        let (_, c1, h1) = oklch(colors[first]);
        let (_, c2, h2) = oklch(colors[second]);
        // Hue is unstable near gray. Keep chromatic signals at least
        // one twelfth of a turn apart, including across the red seam.
        if c1.min(c2) >= 0.02 {
            let distance = (h1 - h2).abs();
            let gap = distance.min(360.0 - distance);
            if gap < 30.0 {
                return Err(format!(
                    "{first} and {second} are {gap:.3}° apart in OKLCH, separate chromatic status hues by at least 30°"
                ));
            }
        }
    }
    Ok(())
}

/// Check the legacy theme fields, surface order, contrast and status hues.
/// The compiler validates the additional grammar separately.
pub fn validate(theme: &Map<String, Value>) -> Result<(), String> {
    let light = metadata(theme)?;
    let colors = palette(theme)?;
    hierarchy(&colors, light)?;
    check_pairs(theme, &colors)?;
    harmony(&colors)
}

/// The same semantic pairs drive validation and the published proof record.
/// Values are (foreground, background, minimum ratio, minimum |Lc|).
pub fn pair_rules() -> impl Iterator<Item = (&'static str, &'static str, f64, f64)> {
    SURFACES
        .into_iter()
        .flat_map(|surface| {
            BODY.into_iter()
                .map(move |fg| (fg, surface, 7., 75.))
                .chain(CONTENT.into_iter().map(move |fg| (fg, surface, 4.5, 60.)))
                .chain([("focus", surface, 3., 45.)])
        })
        .chain([
            ("selectedText", "selection", 4.5, 60.),
            ("accentText", "accent", 4.5, 60.),
            ("danger", "dangerSurface", 4.5, 60.),
            ("focus", "dangerSurface", 3., 45.),
            ("focus", "selection", 3., 45.),
        ])
}

fn check_pairs(theme: &Map<String, Value>, colors: &Palette) -> Result<(), String> {
    for (fg, bg, ratio, lc) in pair_rules() {
        let measured = contrast(colors[fg], colors[bg]);
        let signed = apca(colors[fg], colors[bg]);
        if measured < ratio || signed.abs() < lc {
            return Err(format!(
                "{fg} ({}) on {bg} ({}) gives WCAG {measured:.5}:1 and APCA Lc {signed:.5}, requires at least {ratio}:1 and |Lc| {lc}",
                theme[fg], theme[bg]
            ));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const BLACK: Rgb = [0; 3];
    const WHITE: Rgb = [255; 3];

    fn near(actual: f64, expected: f64, tolerance: f64) {
        assert!(
            (actual - expected).abs() < tolerance,
            "{actual} vs {expected}"
        );
    }

    #[test]
    fn reference_values_include_polarity_and_black_clamp() {
        near(contrast(BLACK, WHITE), 21.0, 1e-12);
        near(contrast(BLACK, [255, 0, 0]), 5.252, 1e-12);
        near(
            contrast(BLACK, [10; 3]),
            1.0 + 20.0 * 10.0 / (255.0 * 12.92),
            1e-12,
        );
        near(apca([136; 3], WHITE), 63.06, 0.05);
        near(apca(WHITE, [136; 3]), -68.54, 0.05);
        near(apca(BLACK, [170; 3]), 58.15, 0.05);
        near(apca([170; 3], BLACK), -56.24, 0.05);
        assert_eq!(apca([120; 3], [124; 3]), 0.0);
        assert_eq!(apca([124; 3], [120; 3]), 0.0);
        for (rgb, l, c, h) in [
            ([255, 0, 0], 0.627955, 0.257683, 29.234),
            ([0, 255, 0], 0.86644, 0.294827, 142.495),
            ([0, 0, 255], 0.452014, 0.313214, 264.052),
        ] {
            let (actual_l, actual_c, actual_h) = oklch(rgb);
            near(actual_l, l, 1e-5);
            near(actual_c, c, 1e-5);
            near(actual_h, h, 0.002);
        }
    }

    #[test]
    fn grayscale_contrast_and_polarity_properties() {
        for a in 0..=255 {
            let fg = [a; 3];
            assert_eq!(oklch(fg).1, 0.0);
            assert_eq!(contrast(fg, fg), 1.0);
            assert_eq!(apca(fg, fg), 0.0);
            let mut previous = 0.0;
            for b in a..=255 {
                let bg = [b; 3];
                let ratio = contrast(fg, bg);
                assert!(ratio > previous && ratio <= 21.0);
                assert_eq!(ratio, contrast(bg, fg));
                assert!(apca(fg, bg) >= 0.0 && apca(bg, fg) <= 0.0);
                previous = ratio;
            }
        }
    }

    #[test]
    fn srgb_grid_including_all_cube_faces_is_in_gamut() {
        for r in (0..=255).step_by(17) {
            for g in (0..=255).step_by(17) {
                for b in (0..=255).step_by(17) {
                    let (l, c, h) = oklch([r, g, b]);
                    assert!((0.0..360.0).contains(&h));
                    assert!(in_gamut(l, c, h), "{r} {g} {b} -> {l} {c} {h}");
                }
            }
        }
    }

    #[test]
    fn gamut_is_checked_before_clipping_or_byte_rounding() {
        for bad in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            assert!(!in_gamut(bad, 0.1, 30.0));
            assert!(!in_gamut(0.5, bad, 30.0));
            assert!(!in_gamut(0.5, 0.1, bad));
        }
        assert!(!in_gamut(-1e-10, 0.0, 0.0));
        assert!(!in_gamut(1.00000001, 0.0, 0.0));
        assert!(!in_gamut(0.5, -0.001, 0.0));
        assert!(!in_gamut(1e-8, 1e-8, 10.0));
        assert!(!in_gamut(0.0, 0.01, 0.0));
        assert!(!in_gamut(1.0, 0.01, 0.0));
        for rgb in [[255, 0, 0], [0, 255, 0], [0, 0, 255]] {
            let (l, c, h) = oklch(rgb);
            assert!(in_gamut(l, c, h - 360.0));
            assert!(!in_gamut(l, c + 0.00001, h + 360.0));
        }
    }

    // An independent enumeration of all legacy keys. Pure black/white are
    // deliberate here to leave room for mutations that isolate one rule.
    fn theme(light: bool) -> Map<String, Value> {
        let (fg, bg, window, raised, control) = if light {
            ("#000000", "#ffffff", "#f7f7f7", "#efefef", "#e7e7e7")
        } else {
            ("#ffffff", "#000000", "#080808", "#101010", "#181818")
        };
        json!({
            "id": "proof", "label": "Proof", "detail": "Proof fixture",
            "fontFamilies": ["sans-serif"], "fontPixelSize": 16, "measure": 700,
            "radius": 8, "light": light,
            "sunken": bg, "window": window, "raised": raised, "control": control,
            "bubble": bg, "hover": bg, "background": window,
            "text": fg, "chromeText": fg, "secondary": fg, "mutedText": fg,
            "faintText": fg, "link": fg, "warning": fg, "success": fg, "danger": fg,
            "dangerSurface": bg, "selection": bg, "selectedText": fg,
            "accent": fg, "accentText": bg, "focus": fg, "rule": fg,
            "border": fg, "shadow": bg, "scrim": "#66000000"
        })
        .as_object()
        .unwrap()
        .clone()
    }

    fn rejects(t: &Map<String, Value>, parts: &[&str]) {
        let message = validate(t).unwrap_err();
        for part in parts {
            assert!(message.contains(part), "missing {part} in {message}");
        }
    }

    #[test]
    fn every_legacy_key_is_required_and_typed() {
        let original = theme(false);
        validate(&original).unwrap();
        for key in original.keys() {
            let mut changed = original.clone();
            changed.remove(key);
            rejects(&changed, &[key]);
            changed.insert(key.clone(), Value::Null);
            rejects(&changed, &[key]);
        }
    }

    #[test]
    fn malformed_and_translucent_inputs_cannot_be_measured_as_opaque() {
        assert_eq!(parse_rgb("#aB01Ff"), Some([171, 1, 255]));
        for value in [
            "abcdef",
            "#abc",
            "#+12345",
            "#1€23",
            "#ff00gg",
            "#123456 ",
            "#00ffffff",
        ] {
            assert_eq!(parse_rgb(value), None);
            for key in ["text", "control", "shadow", "rule"] {
                let mut t = theme(false);
                t.insert(key.into(), json!(value));
                rejects(&t, &[key, "#RRGGBB"]);
            }
        }
        let mut t = theme(false);
        t.insert("scrim".into(), json!("#zz000000"));
        rejects(&t, &["scrim"]);
    }

    #[test]
    fn surface_order_is_directed_and_has_a_minimum_step_in_both_modes() {
        for light in [true, false] {
            let original = theme(light);
            validate(&original).unwrap();
            for (key, adjacent) in [
                ("sunken", "window"),
                ("raised", "window"),
                ("control", "raised"),
            ] {
                let mut t = original.clone();
                t.insert(key.into(), original[adjacent].clone());
                rejects(&t, &[key, adjacent, "0.018"]);
            }
            let mut t = original.clone();
            t.insert("control".into(), original["sunken"].clone());
            rejects(&t, &["control", "raised"]);
            t.insert(
                "control".into(),
                json!(if light { "#eeeeee" } else { "#111111" }),
            );
            rejects(&t, &["control", "raised"]);
            t.insert("light".into(), json!(!light));
            rejects(&t, &["light", "window"]);
        }
    }

    #[test]
    fn every_surface_pair_can_independently_fail_its_tier() {
        // Hold the other five surfaces at black to isolate the contrast
        // proof from surface ordering. White passes even on #505050.
        let mut base = theme(false);
        let surfaces = ["window", "raised", "sunken", "control", "bubble", "hover"];
        for surface in surfaces {
            base.insert(surface.into(), json!("#000000"));
        }
        for (roles, ink, wcag, lc) in [
            (&["text", "chromeText"][..], "#d5d5d5", "7:1", "|Lc| 75"),
            (
                &[
                    "mutedText",
                    "faintText",
                    "secondary",
                    "link",
                    "danger",
                    "success",
                    "warning",
                    "accent",
                ][..],
                "#bbbbbb",
                "4.5:1",
                "|Lc| 60",
            ),
            (&["focus"][..], "#a5a5a5", "3:1", "|Lc| 45"),
        ] {
            for &role in roles {
                let mut t = base.clone();
                t.insert(role.into(), json!(ink));
                check_pairs(&t, &palette(&t).unwrap()).unwrap();
                for surface in surfaces {
                    let mut changed = t.clone();
                    changed.insert(surface.into(), json!("#505050"));
                    let error = check_pairs(&changed, &palette(&changed).unwrap()).unwrap_err();
                    for expected in [role, surface, wcag, lc] {
                        assert!(error.contains(expected), "missing {expected} in {error}");
                    }
                }
            }
        }
    }

    #[test]
    fn wcag_and_apca_are_independent_floors() {
        for (role, light_gray, dark_gray, ratio, lc) in [
            ("text", 96, 187, 7.0, 75.0),
            ("mutedText", 128, 170, 4.5, 60.0),
            ("focus", 160, 136, 3.0, 45.0),
        ] {
            for (light, byte, surface) in [(true, light_gray, WHITE), (false, dark_gray, BLACK)] {
                assert_eq!(contrast([byte; 3], surface) < ratio, light);
                assert_eq!(apca([byte; 3], surface).abs() < lc, !light);
                let mut t = theme(light);
                t.insert(
                    role.into(),
                    json!(format!("#{byte:02x}{byte:02x}{byte:02x}")),
                );
                rejects(&t, &[role, "WCAG", "APCA"]);
                // Check each floor in isolation, including on the easiest surface.
                for key in SURFACES {
                    t.insert(key.into(), json!(if light { "#ffffff" } else { "#000000" }));
                }
                assert!(check_pairs(&t, &palette(&t).unwrap()).is_err());
            }
        }
    }

    #[test]
    fn standalone_pairs_are_checked_in_drawing_order() {
        for (fg, bg) in [
            ("selectedText", "selection"),
            ("accentText", "accent"),
            ("danger", "dangerSurface"),
        ] {
            let mut t = theme(false);
            let key = if fg == "danger" { bg } else { fg };
            let other = if key == bg { fg } else { bg };
            let same = t[other].clone();
            t.insert(key.into(), same);
            rejects(&t, &[fg, bg, "4.5:1", "|Lc| 60"]);
        }
        let mut t = theme(false);
        t.insert("selection".into(), json!("#000000"));
        t.insert("selectedText".into(), json!("#aaaaaa"));
        rejects(&t, &["selectedText", "selection", "-56."]);
    }

    #[test]
    fn status_harmony_compares_every_chromatic_pair_across_the_hue_seam() {
        let mut original = theme(false);
        original.insert("danger".into(), json!("#ffbbcc"));
        original.insert("warning".into(), json!("#ffe375"));
        original.insert("success".into(), json!("#85ffe0"));
        validate(&original).unwrap();
        for (first, second) in [
            ("danger", "warning"),
            ("warning", "success"),
            ("danger", "success"),
        ] {
            let mut t = original.clone();
            t.insert(second.into(), original[first].clone());
            rejects(&t, &[first, second, "30°"]);
        }
        let mut t = original;
        t.insert("warning".into(), json!("#ffbbdd"));
        let colors = palette(&t).unwrap();
        assert!((oklch(colors["danger"]).2 - oklch(colors["warning"]).2).abs() > 330.0);
        rejects(&t, &["danger", "warning", "30°"]);
    }
}
