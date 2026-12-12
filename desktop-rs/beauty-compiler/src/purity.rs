//! Use Slint's parser, including for files not imported by the entry point.
//! Strings, SVG paths and comments are data. Interpolations remain expressions.
use i_slint_compiler::{
    diagnostics::BuildDiagnostics,
    parser::{self, SyntaxKind as K},
};
use std::{fs, path::Path};

pub fn inspect(source: &str) -> Result<(), String> {
    let mut diag = BuildDiagnostics::default();
    let root = parser::parse(source.to_owned(), None, &mut diag);
    if diag.has_errors() {
        return Err(diag.to_string_vec().join("\n"));
    }
    let mut problems = vec![];
    for node in root.descendants() {
        for item in node.children_with_tokens() {
            let Some(token) = item.as_token() else {
                continue;
            };
            let value = token.text();
            let rule = match token.kind() {
                K::ColorLiteral => "use a semantic palette role",
                K::NumberLiteral if raw_length(value) => "use a spacing, radius or layout token",
                K::Identifier
                    if matches!(
                        value,
                        "rgb" | "rgba" | "hsv" | "hsva" | "hsl" | "hsla" | "Colors"
                    ) =>
                {
                    "create colours in the verified palette"
                }
                K::Identifier
                    if node.kind() == K::QualifiedName
                        && matches!(
                            value,
                            "red"
                                | "green"
                                | "blue"
                                | "yellow"
                                | "cyan"
                                | "magenta"
                                | "black"
                                | "white"
                                | "gray"
                                | "grey"
                                | "orange"
                                | "purple"
                                | "pink"
                                | "silver"
                                | "aqua"
                                | "lime"
                                | "maroon"
                                | "navy"
                                | "olive"
                                | "teal"
                                | "fuchsia"
                        )
                        && node.text().to_string().trim() == value =>
                {
                    "use a semantic palette role"
                }
                _ => continue,
            };
            let offset: usize = item.text_range().start().into();
            let prefix = &source[..offset];
            let line = prefix.bytes().filter(|b| *b == b'\n').count() + 1;
            let column = prefix.rsplit('\n').next().unwrap().chars().count() + 1;
            problems.push(format!("{line}:{column} · {value} · {rule}"));
        }
        if node.kind() == K::Binding
            && node.child_text(K::Identifier).as_deref() == Some("duration")
        {
            let binding = node.text().to_string();
            let allowed = [
                "Look.t-fast",
                "Look.t-normal",
                "Look.t-panel",
                "Design.duration",
                "Design.feedback",
            ];
            let value = binding
                .split_once(':')
                .unwrap()
                .1
                .trim()
                .trim_end_matches(';')
                .trim();
            let duration = value
                .rsplit_once("? 0ms :")
                .map_or(value, |(_, v)| v.trim());
            if !allowed.contains(&duration) {
                problems.push(format!(
                    "animation needs a reduced-motion token · {binding}"
                ));
            }
        }
    }
    if problems.is_empty() {
        Ok(())
    } else {
        Err(problems.join("\n"))
    }
}

fn raw_length(value: &str) -> bool {
    ["px", "phx", "pt", "rem", "mm", "cm", "in"]
        .iter()
        .any(|unit| {
            value
                .strip_suffix(unit)
                .is_some_and(|n| n.parse::<f64>() != Ok(0.))
        })
}

pub fn audit(dir: &Path) {
    println!("cargo:rerun-if-changed={}", dir.display());
    for file in fs::read_dir(dir).unwrap() {
        let entry = file.unwrap();
        let path = entry.path();
        let kind = entry.file_type().unwrap();
        assert!(
            !kind.is_symlink(),
            "untracked Slint input {}",
            path.display()
        );
        if kind.is_dir() {
            audit(&path);
        } else if path.extension().is_some_and(|ext| ext == "slint") {
            let source = fs::read_to_string(&path).unwrap();
            if let Err(problems) = inspect(&source) {
                panic!("{}:{problems}", path.display());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reject_theme_bypasses_even_in_nested_expressions() {
        for binding in [
            "background: #abc;",
            "color: #010203ff;",
            "color: red;",
            "color: rgb(0, 1, 2);",
            "spacing: Math.max(6px, root.width);",
            "padding-left: /* token */ 2pt;",
            "border-radius: 0.5px;",
            "property <length> rogue: 12px;",
            "animate x { duration: 401ms; }",
        ] {
            let source = format!("component Bad inherits Rectangle {{ {binding} }}");
            assert!(inspect(&source).is_err(), "{source}");
        }
    }

    #[test]
    fn content_is_not_a_color_or_dimension() {
        inspect(
            r##"component Good inherits Text {
            // #abc 8px
            text: "#fff or 42px"; x: 0px; color: Palette.text;
            animate x { duration: Look.t-fast; }
        }"##,
        )
        .unwrap();
    }
}
