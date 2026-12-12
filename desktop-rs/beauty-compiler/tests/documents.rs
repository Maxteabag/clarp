use beauty_compiler::{Object, parse, validate};
use serde_json::json;

fn themes() -> Vec<Object> {
    [
        include_str!("../../core/src/reading_themes.json"),
        include_str!("../../core/src/personalities.json"),
    ]
    .into_iter()
    .flat_map(|source| serde_json::from_str::<Vec<Object>>(source).unwrap())
    .collect()
}

#[test]
fn both_import_formats_have_the_same_grammar_and_display_bytes() {
    for spec in themes() {
        let a = parse(&serde_json::to_string(&spec).unwrap()).unwrap();
        let b = parse(&toml::to_string(&spec).unwrap()).unwrap();
        assert_eq!(a.spec, b.spec);
        assert_eq!(a.grammar, b.grammar);
        assert_eq!(a.grammar.duration_ms(true), 0);
        assert!((80..=400).contains(&a.grammar.duration_ms(false)));
        assert!(a.feedback().contains("Lc"));
    }
}

#[test]
fn no_field_is_optional_and_unknown_names_cannot_hide_misspellings() {
    let base = themes().remove(0);
    for key in base.keys() {
        let mut broken = base.clone();
        broken.remove(key);
        assert!(validate(broken).is_err(), "{key}");
    }
    for key in base["grammar"].as_object().unwrap().keys() {
        let mut broken = base.clone();
        broken
            .get_mut("grammar")
            .unwrap()
            .as_object_mut()
            .unwrap()
            .remove(key);
        assert!(validate(broken).unwrap_err().contains(key));
    }
    let mut extra = base;
    extra.insert("selectedtext".into(), json!("typo"));
    assert!(validate(extra).unwrap_err().contains("selectedtext"));
}

#[test]
fn grammar_rejects_bad_geometry_type_and_motion_with_local_diagnostics() {
    for (key, bad) in [
        ("inner", json!(7)),
        ("inset", json!(3)),
        ("target", json!(22)),
        ("stroke", json!(3)),
        ("material", json!("paint")),
        ("stream", json!("other")),
        ("weight", json!(200)),
        ("ratio", json!(1.0)),
        ("leading", json!(1.34)),
        ("uiLeading", json!(1.41)),
        ("duration", json!(401)),
        ("damping", json!(0.6)),
    ] {
        let mut spec = themes().remove(0);
        spec.get_mut("grammar").unwrap()[key] = bad;
        let error = validate(spec).unwrap_err();
        assert!(
            error.contains("grammar") && error.contains("studio-dark"),
            "{key} · {error}"
        );
    }
    let mut spec = themes().remove(0);
    spec.insert("radius".into(), json!(4));
    assert!(validate(spec).unwrap_err().contains("inner"));
}

#[test]
fn gamut_rejection_precedes_conversion_and_contrast_checks_use_encoded_bytes() {
    let mut spec = themes().remove(0);
    spec.insert("text".into(), json!([0.7, 0.8, 33]));
    assert!(validate(spec.clone()).unwrap_err().contains("outside sRGB"));
    spec.insert("text".into(), json!([0.0, 0.0, 10.0]));
    assert!(validate(spec.clone()).unwrap_err().contains("APCA"));
    spec.insert("shadow".into(), json!([0.0, 0.0, 10.0]));
    spec.insert("text".into(), json!("#eeece6"));
    assert_eq!(validate(spec).unwrap().spec["shadow"], "#000000");
}

#[test]
fn visible_selection_and_cross_token_constraints() {
    let mut theme = themes().remove(0);
    theme.insert("selection".into(), theme["control"].clone());
    theme.insert("selectedText".into(), theme["text"].clone());
    assert!(
        validate(theme)
            .unwrap_err()
            .contains("selection against")
    );
    let mut theme = themes().remove(0);
    let g = theme.get_mut("grammar").unwrap();
    // Each value is legal on its own. Together they clip the title.
    g["target"] = json!(32);
    g["ratio"] = json!(1.333);
    g["uiLeading"] = json!(1.4);
    g["stroke"] = json!(2);
    assert!(validate(theme).unwrap_err().contains("SectionHeader"));
}
