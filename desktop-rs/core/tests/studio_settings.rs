use clarp_core::{prefs, settings::Settings};

struct File(std::path::PathBuf);

impl File {
    fn new() -> Self {
        Self(
            std::env::temp_dir()
                .join(uuid::Uuid::new_v4().to_string())
                .join("settings.json"),
        )
    }

    fn open(&self) -> Settings {
        Settings::at(&self.0)
    }
}

impl Drop for File {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(self.0.parent().unwrap());
    }
}

#[test]
fn keyboard_default_and_explicit_studio_dark_survive_reopening() {
    let file = File::new();
    let mut settings = file.open();
    assert_eq!(prefs::theme_of(&settings), "studio-dark");
    settings.set(prefs::INTERACTION_MODE_KEY, "keyboard");
    assert!(settings.get(prefs::THEME_KEY).is_none());
    assert_eq!(prefs::theme_of(&file.open()), "terminal");
    prefs::set_text(&mut settings, "readingtheme", "studio-dark").unwrap();
    assert_eq!(prefs::theme_of(&file.open()), "studio-dark");
    settings.remove(prefs::THEME_KEY);
    assert_eq!(prefs::theme_of(&file.open()), "terminal");
}

use clarp_core::reading_theme::{self, CUSTOM_ID, CUSTOM_KEY};
use serde_json::{Value, json};

fn draft(label: &str) -> Value {
    let mut value = Value::Object(reading_theme::theme("studio-dark").clone());
    value["id"] = json!(CUSTOM_ID);
    value["label"] = json!(label);
    value
}

#[test]
fn unrelated_save_adopts_a_foreign_theme_and_keeps_the_watch_notification() {
    let file = File::new();
    let mut here = file.open();
    here.set(CUSTOM_KEY, draft("First"));
    here.set(prefs::THEME_KEY, CUSTOM_ID);
    let mut other = file.open();
    std::thread::spawn(move || other.set(CUSTOM_KEY, draft("Second")))
        .join()
        .unwrap();
    assert_eq!(reading_theme::effective(CUSTOM_ID)["label"], "First");
    here.set("layout/radius", 4);
    assert_eq!(reading_theme::effective(CUSTOM_ID)["label"], "Second");
    assert!(here.has_pending_theme());
    assert_eq!(here.reload().unwrap(), [CUSTOM_KEY]);
    assert!(!here.has_pending_theme());
    assert!(here.reload().unwrap().is_empty());
    let mut other = file.open();
    std::thread::spawn(move || other.remove(CUSTOM_KEY))
        .join()
        .unwrap();
    here.remove("layout/radius");
    assert_ne!(reading_theme::normalized_theme_id(CUSTOM_ID), CUSTOM_ID);
    assert_eq!(here.reload().unwrap(), [CUSTOM_KEY]);
}

#[test]
fn first_custom_reload_precedes_diagnostics_and_bad_edits_keep_last_verified_theme() {
    reading_theme::restore(None).unwrap();
    let file = File::new();
    let mut here = file.open();
    let mut other = file.open();
    std::thread::spawn(move || {
        other.set(CUSTOM_KEY, draft("First"));
        other.set(prefs::THEME_KEY, CUSTOM_ID);
        other.set(prefs::FONT_OVERRIDES_KEY, json!({"custom":{"size":17}}));
    })
    .join()
    .unwrap();
    here.reload().unwrap();
    assert_eq!(prefs::theme_of(&here), CUSTOM_ID);
    assert!(prefs::problems(&here).is_empty());
    std::fs::write(
        &file.0,
        r#"{"appearance/studioTheme":{},"appearance/readingTheme":"custom"}"#,
    )
    .unwrap();
    here.reload().unwrap();
    assert!(!prefs::problems(&here).is_empty());
    assert_eq!(reading_theme::effective(CUSTOM_ID)["label"], "First");
    reading_theme::restore(None).unwrap();
}

#[test]
fn editing_another_theme_does_not_restore_cleared_custom_fields() {
    let file = File::new();
    let key = prefs::COLOR_OVERRIDES_KEY;
    let mut first = file.open();
    first.set(
        key,
        json!({"custom":{"link":"#ffffff"},"terminal":{"text":"#eeeeee"}}),
    );
    let mut second = file.open();
    first.set(
        key,
        json!({"terminal":{"text":"#eeeeee","accent":"#cccccc"}}),
    );
    prefs::reset(&mut second, prefs::find("color.text").unwrap(), "terminal");
    assert_eq!(
        file.open().get(key),
        Some(&json!({"terminal":{"accent":"#cccccc"}}))
    );
}
