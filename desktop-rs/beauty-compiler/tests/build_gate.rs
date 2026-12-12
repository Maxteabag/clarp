//! Run the exact entry points the Cargo build scripts invoke. A validator
//! returning an error is insufficient if the build script drops that error.
use beauty_compiler::{Object, generate};
use std::{fs, path::PathBuf};

struct Scratch(PathBuf);

impl Scratch {
    fn new(name: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("beauty-{name}-{}", std::process::id()));
        fs::create_dir(&dir).unwrap();
        Self(dir)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn failure(action: impl FnOnce() + std::panic::UnwindSafe) -> String {
    let error =
        std::panic::catch_unwind(action).expect_err("invalid input reached code generation");
    *error
        .downcast::<String>()
        .expect("a diagnostic with source context")
}

#[test]
fn invalid_catalog_never_produces_rust_or_slint_tokens() {
    let scratch = Scratch::new("catalog");
    let root = &scratch.0;
    let mut themes: Vec<Object> =
        serde_json::from_str(include_str!("../../core/src/reading_themes.json")).unwrap();
    themes[0].insert("text".into(), serde_json::json!("#1b1a18"));
    fs::write(
        root.join("reading_themes.json"),
        serde_json::to_vec(&themes).unwrap(),
    )
    .unwrap();
    fs::write(root.join("personalities.json"), "[]").unwrap();
    for gate in [generate::rust, generate::slint] {
        let problem = failure(|| gate(root, root));
        for part in [
            "reading_themes.json[0]",
            "studio-dark",
            "text",
            "window",
            "APCA",
            "WCAG",
        ] {
            assert!(problem.contains(part), "{problem}");
        }
    }
    for file in ["themes.rs", "themes.json", "tokens.slint"] {
        assert!(!root.join(file).exists());
    }
}

#[cfg(feature = "slint-audit")]
#[test]
fn the_audit_includes_unimported_nested_components() {
    let scratch = Scratch::new("component");
    let dir = scratch.0.join("ui/panels/staged");
    fs::create_dir_all(&dir).unwrap();
    fs::write(
        dir.join("sample.slint"),
        "component Sample inherits Rectangle {\n    background: #abcdef;\n}",
    )
    .unwrap();
    let problem = failure(|| beauty_compiler::purity::audit(&scratch.0));
    assert!(
        problem.contains("sample.slint:2:17") && problem.contains("#abcdef"),
        "{problem}"
    );
}
