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
    if !(0.0..=1.0).contains(&lightness) || !chroma.is_finite() || chroma < 0.0 || !hue.is_finite()
    {
        return false;
    }
    if lightness == 0.0 || lightness == 1.0 {
        return chroma == 0.0;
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
    let pair = |fg: &str, bg: &str, ratio: f64, lc: f64| -> Result<(), String> {
        let measured = contrast(colors[fg], colors[bg]);
        let signed = apca(colors[fg], colors[bg]);
        if measured < ratio || signed.abs() < lc {
            return Err(format!(
                "{fg} ({}) on {bg} ({}) gives WCAG {measured:.5}:1 and APCA Lc {signed:.5}, requires at least {ratio}:1 and |Lc| {lc}",
                theme[fg], theme[bg]
            ));
        }
        Ok(())
    };
    for surface in SURFACES {
        for role in BODY {
            pair(role, surface, 7.0, 75.0)?;
        }
        for role in CONTENT {
            pair(role, surface, 4.5, 60.0)?;
        }
        pair("focus", surface, 3.0, 45.0)?;
    }
    pair("selectedText", "selection", 4.5, 60.0)?;
    pair("accentText", "accent", 4.5, 60.0)?;
    pair("danger", "dangerSurface", 4.5, 60.0)?;
    harmony(&colors)
}
