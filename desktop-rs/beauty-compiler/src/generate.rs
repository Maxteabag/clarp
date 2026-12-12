//! The two build scripts have different OUT_DIRs. Emit only validated values
//! there. The compiler never edits a checked-out Slint or Rust source file.
use crate::{Object, Verified, validate};
use std::{collections::HashSet, fmt::Write, fs, path::Path};

pub fn catalog(root: &Path) -> Vec<Verified> {
    let mut ids = HashSet::new();
    let mut themes = Vec::new();
    let mut errors = Vec::new();
    for name in ["reading_themes.json", "personalities.json"] {
        let path = root.join(name);
        println!("cargo:rerun-if-changed={}", path.display());
        let source =
            fs::read_to_string(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
        let entries: Vec<Object> =
            serde_json::from_str(&source).unwrap_or_else(|e| panic!("{name}: {e}"));
        for (index, spec) in entries.into_iter().enumerate() {
            match validate(spec) {
                Ok(theme) => {
                    let id = theme.spec["id"].as_str().unwrap();
                    if !ids.insert(id.to_owned()) || id == "custom" {
                        errors.push(format!("{name}[{index}] duplicate or reserved id {id}"));
                    }
                    themes.push(theme);
                }
                Err(e) => errors.push(format!("{name}[{index}] {e}")),
            }
        }
    }
    for id in ["studio-dark", "terminal"] {
        if !ids.contains(id) {
            errors.push(format!("missing verified default {id}"));
        }
    }
    assert!(
        errors.is_empty(),
        "Theme compilation failed\n{}",
        errors.join("\n")
    );
    themes
}

pub fn rust(root: &Path, out: &Path) {
    let themes = catalog(root);
    let data: Vec<_> = themes.iter().map(|t| &t.spec).collect();
    fs::write(out.join("themes.json"), serde_json::to_vec(&data).unwrap()).unwrap();
    let mut code = String::from(
        "use beauty_compiler::grammar::*;\npub fn builtin(id: &str) -> Option<Grammar> { Some(match id {\n",
    );
    for theme in themes {
        let g = theme.grammar;
        writeln!(code, "{:?} => Grammar {{ material: Material::{:?}, rhythm: Rhythm::{:?}, stream: Stream::{:?}, chrome: Chrome::{:?},
            weight: {}, tracking: {:?}, stroke: {}, inset: {}, inner: {}, duration: {}, damping: {:?},
            ratio: {:?}, leading: {:?}, ui_leading: {:?}, target: {} }},",
            theme.spec["id"].as_str().unwrap(), g.material, g.rhythm, g.stream, g.chrome,
            g.weight, g.tracking, g.stroke, g.inset, g.inner, g.duration, g.damping,
            g.ratio, g.leading, g.ui_leading, g.target).unwrap();
    }
    code.push_str("_ => return None,\n}) }\n");
    fs::write(out.join("themes.rs"), code).unwrap();
}

pub fn slint(root: &Path, out: &Path) {
    let themes = catalog(root);
    let t = &themes
        .iter()
        .find(|t| t.spec["id"] == "studio-dark")
        .unwrap()
        .spec;
    let mut code = String::from("export global Defaults {\n");
    for &role in readability_roles() {
        let name = role.chars().fold(String::new(), |mut s, c| {
            if c.is_uppercase() {
                s.push('-');
            }
            s.push(c.to_ascii_lowercase());
            s
        });
        let hex = t[role].as_str().unwrap();
        // JSON stores ARGB, Slint stores RGBA.
        let color = if hex.len() == 9 {
            format!("#{}{}", &hex[3..], &hex[1..3])
        } else {
            hex.into()
        };
        writeln!(code, "    out property <color> {name}: {color};").unwrap();
    }
    code.push_str("}\n");
    fs::write(out.join("tokens.slint"), code).unwrap();
}

fn readability_roles() -> &'static [&'static str] {
    &[
        "window",
        "raised",
        "sunken",
        "control",
        "hover",
        "border",
        "rule",
        "text",
        "chromeText",
        "mutedText",
        "faintText",
        "accent",
        "focus",
        "accentText",
        "bubble",
        "success",
        "warning",
        "danger",
        "dangerSurface",
        "link",
        "selection",
        "selectedText",
        "shadow",
        "scrim",
    ]
}

#[cfg(feature = "slint-audit")]
pub fn prepare(ui: &Path) -> std::path::PathBuf {
    crate::purity::audit(ui);
    let out = std::path::PathBuf::from(std::env::var_os("OUT_DIR").unwrap());
    slint(Path::new("../core/src"), &out);
    out
}
