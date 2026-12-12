//! One validation path for bundled catalogs, live previews and saved imports.
pub mod color;
pub mod generate;
pub mod grammar;
pub mod paint;
#[cfg(feature = "slint-audit")]
pub mod purity;
pub mod readability;

use grammar::Grammar;
use serde_json::{Map, Value};

pub type Object = Map<String, Value>;

#[derive(Debug, Clone)]
pub struct Verified {
    pub spec: Object,
    pub grammar: Grammar,
    pub paint: paint::Paint,
}

impl Verified {
    pub fn feedback(&self) -> String {
        let t = &self.spec;
        let text = t["text"].as_str().unwrap();
        let window = t["window"].as_str().unwrap();
        format!(
            "Text on canvas   Lc {:.1}   ·   {:.2}:1\nCorners   {} + {} = {} px   ·   {} ms",
            readability::apca(text, window).abs(),
            readability::contrast(text, window),
            self.grammar.inner,
            self.grammar.inset,
            t["radius"],
            self.grammar.duration
        )
    }
}

/// Only a single theme can be installed from a document. The format is
/// unambiguous even for TOML starting with a comment or table header.
pub fn parse(source: &str) -> Result<Verified, String> {
    let source = source.trim_start_matches('\u{feff}').trim();
    let spec: Object = if source.starts_with('{') {
        serde_json::from_str(source).map_err(|e| format!("JSON · {e}"))?
    } else {
        toml::from_str(source).map_err(|e| format!("TOML · {e}"))?
    };
    validate(spec)
}

pub fn validate(mut spec: Object) -> Result<Verified, String> {
    let id = spec
        .get("id")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    for key in readability::ROLES.iter().copied().chain(["focus"]) {
        if let Some(value) = spec.get_mut(key).filter(|v| v.is_array()) {
            let [l, c, h]: [f64; 3] = serde_json::from_value(value.clone())
                .map_err(|_| format!("{id} · {key} expects OKLCH [lightness, chroma, hue]"))?;
            let [r, g, b] = color::to_srgb(l, c, h)
                .ok_or_else(|| format!("{id} · {key} OKLCH {value} is outside sRGB"))?;
            *value = Value::String(format!("#{r:02x}{g:02x}{b:02x}"));
        }
    }
    let grammar = check(&spec).map_err(|e| format!("theme ‘{id}’ · {e}"))?;
    Ok(Verified {
        grammar,
        paint: paint::Paint::compile(&spec),
        spec,
    })
}

fn check(t: &Object) -> Result<Grammar, String> {
    for key in t.keys() {
        if !readability::ROLES.contains(&key.as_str())
            && !matches!(
                key.as_str(),
                "id" | "label"
                    | "detail"
                    | "fontFamilies"
                    | "fontPixelSize"
                    | "measure"
                    | "radius"
                    | "grammar"
                    | "focus"
                    | "light"
            )
        {
            return Err(format!("unknown token {key}"));
        }
    }
    for key in ["id", "label", "detail"] {
        let s = t.get(key).and_then(Value::as_str).unwrap_or("");
        if s.trim().is_empty() || s.contains(char::is_control) {
            return Err(format!("{key} must be nonempty single-line text"));
        }
        if key == "id"
            && !s
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        {
            return Err("id must use lowercase ASCII, digits and hyphens".into());
        }
    }
    if !t
        .get("fontFamilies")
        .and_then(Value::as_array)
        .is_some_and(|a| {
            !a.is_empty()
                && a.iter().all(|f| {
                    f.as_str()
                        .is_some_and(|s| !s.trim().is_empty() && !s.contains(char::is_control))
                })
        })
    {
        return Err("fontFamilies must contain at least one valid family name".into());
    }
    if !t
        .get("fontPixelSize")
        .and_then(Value::as_f64)
        .is_some_and(|n| (15.0..=18.0).contains(&n))
    {
        return Err("fontPixelSize must be 15..=18".into());
    }
    let grammar: Grammar =
        serde_json::from_value(t.get("grammar").ok_or("missing grammar")?.clone())
            .map_err(|e| format!("grammar · {e}"))?;
    grammar.validate(
        t.get("radius")
            .and_then(Value::as_u64)
            .ok_or("radius must be an unsigned integer")?,
    )?;
    color::validate(t)?;
    // The highlight must be visible even before it covers a glyph.
    let selection = t["selection"].as_str().unwrap();
    let selected_l = color::oklch(color::parse_rgb(selection).unwrap()).0;
    for role in ["window", "sunken", "raised", "control", "bubble", "hover"] {
        let surface = t[role].as_str().unwrap();
        let dl = (selected_l - color::oklch(color::parse_rgb(surface).unwrap()).0).abs();
        let de = readability::delta_e(selection, surface);
        if dl < 0.04 || de < 8. {
            return Err(format!(
                "selection against {role} gives ΔL {dl:.4} and ΔE00 {de:.2}, needs 0.04 and 8"
            ));
        }
    }
    if let Some(problem) = readability::failures(t).first() {
        return Err(problem.clone());
    }
    let focus = readability::contrast(t["focus"].as_str().unwrap(), t["border"].as_str().unwrap());
    if focus < 3.0 {
        return Err(format!("focus on border is {focus:.2}:1, needs 3:1"));
    }
    Ok(grammar)
}
