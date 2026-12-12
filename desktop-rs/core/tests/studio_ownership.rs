use clarp_core::{
    prefs::{self, COLOR_OVERRIDES_KEY as COLORS, FONT_OVERRIDES_KEY as FONTS, THEME_KEY},
    reading_theme::{self, CUSTOM_ID, CUSTOM_KEY, FontOverride},
    settings::{FontEdit, PreferenceEdit, Settings},
};
use serde_json::{Value, json};

struct File(std::path::PathBuf);

impl File {
    fn new() -> Self {
        Self(std::env::temp_dir().join(uuid::Uuid::new_v4().to_string()).join("settings.json"))
    }

    fn open(&self) -> Settings {
        Settings::at(&self.0)
    }

    fn studio(&self) -> Settings {
        let mut window = self.open();
        install(&mut window, "First");
        window
    }
}

impl Drop for File {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(self.0.parent().unwrap());
    }
}

fn document(id: &str, label: &str) -> Value {
    let mut spec = Value::Object(reading_theme::theme(id).clone());
    spec["id"] = json!(CUSTOM_ID);
    spec["label"] = json!(label);
    spec
}

fn install(window: &mut Settings, label: &str) {
    let mut snapshot = window.studio_snapshot();
    window.apply_studio(&document("studio-dark", label), &mut snapshot, true).unwrap();
}

fn edit(window: &Settings, name: &str) -> PreferenceEdit {
    PreferenceEdit::new(window, prefs::find(name).unwrap(), CUSTOM_ID)
}

fn font() -> FontOverride {
    FontOverride { family: "Mono".into(), size: Some(18.0) }
}

#[test]
fn escape_cannot_restore_an_override_after_apply_and_clear() {
    for watched in [false, true] {
        for previewed in [false, true] {
            let file = File::new();
            let mut window = file.studio();
            window.set(FONTS, json!({"custom":{"size":17},"terminal":{"size":20}}));
            let mut editor = edit(&window, "fontsize");
            if previewed {
                editor.set(&mut window, json!(18)).unwrap();
            }
            install(&mut file.open(), "Replacement");
            if watched {
                window.reload().unwrap();
                assert!(!editor.is_current(&window));
            }
            let revision = window.revision();
            assert_eq!(editor.cancel(&mut window).is_err(), previewed);
            assert_eq!(window.revision(), revision);
            assert_eq!(file.open().get(FONTS), Some(&json!({"terminal":{"size":20}})));
            assert_eq!(file.open().get(CUSTOM_KEY).unwrap()["label"], "Replacement");
        }
    }
}

#[test]
fn document_change_alone_retires_previews_resets_and_picker_even_after_adoption() {
    for adopt in [false, true] {
        let file = File::new();
        let mut window = file.studio();
        let mut size = edit(&window, "fontsize");
        let mut color = edit(&window, "color.text");
        let picker = FontEdit::new(&window, CUSTOM_ID);
        install(&mut file.open(), "Replacement");
        if adopt {
            window.set("drafts/mine", "keep");
            assert!(window.has_pending_theme());
            assert!(!picker.is_current(&window));
            assert!(!color.is_current(&window));
        }
        let before = file.open().values().clone();
        assert!(size.set(&mut window, json!(19)).is_err());
        assert!(color.set(&mut window, json!("#fff")).is_err());
        assert!(size.reset(&mut window).is_err());
        assert!(color.reset(&mut window).is_err());
        assert!(picker.commit(&mut window, Some(&font())).is_err());
        assert!(picker.commit(&mut window, None).is_err());
        assert_eq!(file.open().values(), &before);
        window.reload().unwrap();
        assert_eq!(window.values(), &before);
    }
}

#[test]
fn a_newer_value_in_the_same_document_supersedes_a_preview() {
    for watched in [false, true] {
        let file = File::new();
        let mut window = file.studio();
        let mut editor = edit(&window, "fontsize");
        editor.set(&mut window, json!(17)).unwrap();
        let picker = FontEdit::new(&window, CUSTOM_ID);
        let mut other = file.open();
        prefs::set_text(&mut other, "fontsize", "21").unwrap();
        if watched {
            window.reload().unwrap();
            assert!(!editor.is_current(&window));
            assert!(!picker.is_current(&window));
        }
        assert!(editor.set(&mut window, json!(19)).is_err());
        assert!(editor.reset(&mut window).is_err());
        assert!(editor.cancel(&mut window).is_err());
        assert!(picker.commit(&mut window, Some(&font())).is_err());
        assert!(picker.commit(&mut window, None).is_err());
        assert_eq!(file.open().values(), other.values());
    }
}

#[test]
fn preview_and_reset_restore_only_the_edited_field() {
    let file = File::new();
    let mut window = file.studio();
    window.set(FONTS, json!({"custom":{"size":17}}));
    let mut editor = edit(&window, "fontsize");
    editor.set(&mut window, json!(18)).unwrap();
    let mut other = file.open();
    other.set(FONTS, json!({"custom":{"family":"New","size":18.0},"terminal":{"size":20}}));
    other.set("drafts/other", "keep");
    other.set(COLORS, json!({"custom":{"text":"#ffffff"}}));
    window.reload().unwrap();
    assert!(editor.is_current(&window));
    editor.reset(&mut window).unwrap();
    assert_eq!(file.open().get(FONTS).unwrap()[CUSTOM_ID], json!({"family":"New"}));
    assert!(editor.set(&mut window, json!(500)).is_err());
    editor.cancel(&mut window).unwrap();
    let saved = file.open();
    assert_eq!(saved.get(FONTS), Some(&json!({"custom":{"family":"New","size":17},"terminal":{"size":20}})));
    assert_eq!(saved.get("drafts/other"), other.get("drafts/other"));
    assert_eq!(saved.get(COLORS), other.get(COLORS));
    let revision = window.revision();
    editor.cancel(&mut window).unwrap();
    assert_eq!(window.revision(), revision);
}

#[test]
fn picker_commits_and_resets_survive_unrelated_saves() {
    let file = File::new();
    let mut window = file.studio();
    let picker = FontEdit::new(&window, CUSTOM_ID);
    let mut other = file.open();
    other.set(FONTS, json!({"terminal":{"size":20}}));
    other.set("drafts/other", "keep");
    picker.commit(&mut window, Some(&font())).unwrap();
    assert_eq!(reading_theme::font_override(file.open().get(FONTS), CUSTOM_ID), Some(font()));
    let reset = FontEdit::new(&window, CUSTOM_ID);
    other.set(COLORS, json!({"custom":{"text":"#ffffff"}}));
    reset.commit(&mut window, None).unwrap();
    assert_eq!(window.get(FONTS), Some(&json!({"terminal":{"size":20}})));
    assert_eq!(window.get("drafts/other"), other.get("drafts/other"));
    assert_eq!(window.get(COLORS), other.get(COLORS));
    assert_eq!(file.open().values(), window.values());
}

#[test]
fn every_custom_color_entry_point_checks_contrast_and_opacity() {
    let file = File::new();
    let mut window = file.studio();
    prefs::set_text(&mut window, "color.text", "#fff").unwrap();
    let original = window.values().clone();
    let revision = window.revision();
    for bad in ["#00000000", "#1b1a18"] {
        assert!(prefs::set_text(&mut window, "color.text", bad).is_err());
        assert!(prefs::set_color(&mut window, "text", bad).is_err());
        let mut editor = edit(&window, "color.text");
        assert!(editor.set(&mut window, json!(bad)).is_err());
        editor.cancel(&mut window).unwrap();
    }
    assert_eq!(window.revision(), revision);
    assert_eq!(window.values(), &original);
    assert_eq!(file.open().values(), &original);
    assert_eq!(original[COLORS][CUSTOM_ID]["text"], "#ffffff");
    // Personal colours on presets still warn and apply.
    prefs::set(&mut window, prefs::find("color.text").unwrap(), "studio-dark", json!("#00000000")).unwrap();
    assert_eq!(window.get(COLORS).unwrap()["studio-dark"]["text"], "#00000000");
}

#[test]
fn import_validates_against_the_incoming_theme_and_counts_only_accepted_fields() {
    let mut window = Settings::in_memory();
    install(&mut window, "Dark");
    let incoming = json!({
        CUSTOM_KEY: document("studio-light", "Light"),
        THEME_KEY: CUSTOM_ID,
        COLORS: {
            "custom": {"text":"#fff", "chromeText":"#000", "link":"#00000000"},
            "terminal": {"text":"#00000000"}
        },
        FONTS: {"custom":{"size":19}},
        "typography/codeFamily":"Iosevka"
    });
    let (count, errors) = prefs::import(&mut window, &incoming);
    assert_eq!(count, 6, "{errors:?}");
    assert_eq!(errors.len(), 2);
    for role in ["text", "link"] {
        assert!(errors.iter().any(|e| e.contains(&format!("custom.{role}"))), "{errors:?}");
    }
    assert_eq!(window.get(COLORS), Some(&json!({"custom":{"chromeText":"#000000"},"terminal":{"text":"#00000000"}})));
    assert_eq!(prefs::number_of(&window, "fontsize"), 19.0);
    assert_eq!(prefs::text_of(&window, "codefont"), "Iosevka");
    assert_eq!(reading_theme::effective(CUSTOM_ID)["label"], "Light");
    assert!(beauty_compiler::validate(prefs::themed(&window, CUSTOM_ID)).is_ok());
}

#[test]
fn import_never_silently_clears_a_newer_incompatible_saved_color() {
    let file = File::new();
    let mut window = file.studio();
    let mut other = file.open();
    other.set(THEME_KEY, "terminal");
    other.set(COLORS, json!({"custom":{"text":"#ffffff"}}));
    other.set(FONTS, json!({"custom":{"size":17}}));
    let incoming = json!({
        CUSTOM_KEY: document("studio-light", "Light"),
        THEME_KEY: CUSTOM_ID,
        FONTS: {"custom":{"size":19}, "terminal":{"size":20}},
        "layout/radius": 6
    });
    let (count, errors) = prefs::import(&mut window, &incoming);
    assert_eq!(count, 2, "{errors:?}");
    assert!(!errors.is_empty());
    for key in [CUSTOM_KEY, THEME_KEY, COLORS] {
        assert_eq!(window.get(key), other.get(key));
    }
    assert_eq!(window.get(FONTS), Some(&json!({"custom":{"size":17},"terminal":{"size":20.0}})));
    assert_eq!(window.integer("layout/radius", 0), 6);
    assert_eq!(file.open().values(), window.values());
}

#[test]
fn a_concurrent_color_is_part_of_the_locked_palette_check() {
    let file = File::new();
    let mut window = file.studio();
    let mut editor = edit(&window, "color.focus");
    let mut other = file.open();
    // Each override passes alone. Together the focus ring loses contrast
    // against the border. The editor must include the concurrent border.
    let mut focus_only = reading_theme::effective(CUSTOM_ID).into_owned();
    focus_only.insert("focus".into(), json!("#cccccc"));
    beauty_compiler::validate(focus_only).unwrap();
    prefs::set_text(&mut other, "color.border", "#808080").unwrap();
    assert!(editor.set(&mut window, json!("#ccc")).is_err());
    assert!(prefs::set_text(&mut window, "color.focus", "#ccc").is_err());
    assert_eq!(file.open().values(), other.values());
    let incoming = json!({
        CUSTOM_KEY: document("studio-dark", "First"),
        COLORS: {"custom":{"focus":"#ccc", "text":"#fff"}}
    });
    let (count, errors) = prefs::import(&mut window, &incoming);
    assert_eq!(count, 2, "{errors:?}");
    assert_eq!(errors.len(), 1);
    assert_eq!(file.open().get(COLORS), Some(&json!({"custom":{"border":"#808080","text":"#ffffff"}})));
}

#[test]
fn an_import_can_change_two_interdependent_status_colors_together() {
    let mut window = Settings::in_memory();
    let theme = document("studio-dark", "Swap");
    let incoming = json!({
        CUSTOM_KEY: theme,
        THEME_KEY: CUSTOM_ID,
        COLORS: {"custom":{"warning": theme["success"], "success":theme["warning"]}}
    });
    let (count, errors) = prefs::import(&mut window, &incoming);
    assert!(errors.is_empty(), "{errors:?}");
    assert_eq!(count, 4);
    assert_eq!(window.get(COLORS), incoming.get(COLORS));
    let mut editor = edit(&window, "color.warning");
    assert!(editor.reset(&mut window).is_err());
    assert_eq!(window.get(COLORS), incoming.get(COLORS));
}

#[test]
fn a_failed_preview_does_not_claim_another_writers_value() {
    let file = File::new();
    let mut window = file.studio();
    let mut edit = edit(&window, "fontsize");
    let blocked = file.0.with_extension(format!("json.tmp.{}", std::process::id()));
    std::fs::create_dir(&blocked).unwrap();
    assert!(edit.set(&mut window, json!(18)).is_err());
    assert!(window.get(FONTS).is_none());
    std::fs::remove_dir(blocked).unwrap();
    prefs::set_text(&mut file.open(), "fontsize", "18").unwrap();
    edit.cancel(&mut window).unwrap();
    assert_eq!(file.open().get(FONTS).unwrap()[CUSTOM_ID]["size"], 18.0);
}
