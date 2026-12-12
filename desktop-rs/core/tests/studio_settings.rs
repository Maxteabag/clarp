use clarp_core::reading_theme::{self, CUSTOM_ID, CUSTOM_KEY};
use clarp_core::{prefs, settings::Settings};
use serde_json::{Value, json};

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

#[test]
fn replacement_needs_acknowledgment_and_only_removes_custom_overrides() {
    let file = File::new();
    for mut settings in [Settings::in_memory(), file.open()] {
        settings.set(CUSTOM_KEY, draft("Old"));
        settings.set(prefs::THEME_KEY, "terminal");
        settings.set(
            prefs::COLOR_OVERRIDES_KEY,
            json!({"terminal":{"link":"#ffffff"},"custom":{"text":"#f0e5ff"}}),
        );
        settings.set(
            prefs::FONT_OVERRIDES_KEY,
            json!({"terminal":{"size":18},"custom":{"family":"Mono","size":16}}),
        );
        let mut snapshot = settings.studio_snapshot();
        assert!(snapshot.has_overrides());
        let before = settings.values().clone();
        assert!(
            settings
                .apply_studio(&draft("New"), &mut snapshot, false)
                .is_err()
        );
        assert!(
            settings
                .apply_studio(&json!({}), &mut snapshot, true)
                .is_err()
        );
        assert_eq!(settings.values(), &before);
        assert_eq!(reading_theme::effective(CUSTOM_ID)["label"], "Old");
        let revision = settings.revision();
        settings
            .apply_studio(&draft("New"), &mut snapshot, true)
            .unwrap();
        assert_eq!(settings.revision(), revision + 1);
        assert_eq!(prefs::theme_of(&settings), CUSTOM_ID);
        assert_eq!(reading_theme::effective(CUSTOM_ID)["label"], "New");
        assert_eq!(
            settings.get(prefs::COLOR_OVERRIDES_KEY),
            Some(&json!({"terminal":{"link":"#ffffff"}}))
        );
        assert_eq!(
            settings.get(prefs::FONT_OVERRIDES_KEY),
            Some(&json!({"terminal":{"size":18}}))
        );
        if let Some(path) = settings.path() {
            assert_eq!(Settings::at(path).values(), settings.values());
        }
        reading_theme::restore(None).unwrap();
    }
}

#[test]
fn concurrent_custom_change_requires_a_fresh_decision_but_other_edits_survive() {
    let file = File::new();
    let mut here = file.open();
    let mut snapshot = here.studio_snapshot();
    let mut other = file.open();
    other.set(prefs::FONT_OVERRIDES_KEY, json!({"custom":{"size":16}}));
    assert!(
        here.apply_studio(&draft("Mine"), &mut snapshot, false)
            .is_err()
    );
    assert!(snapshot.has_overrides());
    assert_eq!(file.open().values(), other.values());
    other.set(CUSTOM_KEY, draft("Theirs"));
    assert!(
        here.apply_studio(&draft("Mine"), &mut snapshot, true)
            .is_err()
    );
    assert_eq!(file.open().values(), other.values());
    other.set(
        prefs::FONT_OVERRIDES_KEY,
        json!({"custom":{"size":16},"terminal":{"size":19}}),
    );
    other.set("drafts/a", "preserve");
    here.apply_studio(&draft("Mine"), &mut snapshot, true)
        .unwrap();
    let saved = file.open();
    assert_eq!(
        saved.get(prefs::FONT_OVERRIDES_KEY),
        Some(&json!({"terminal":{"size":19}}))
    );
    assert_eq!(saved.get(CUSTOM_KEY), Some(&draft("Mine")));
    assert_eq!(saved.get("drafts/a"), Some(&json!("preserve")));
    reading_theme::restore(None).unwrap();
}

#[test]
fn failed_write_keeps_document_selection_overrides_revision_and_slot() {
    let file = File::new();
    let mut here = file.open();
    here.set(CUSTOM_KEY, draft("Old"));
    here.set(prefs::THEME_KEY, "terminal");
    here.set(
        prefs::COLOR_OVERRIDES_KEY,
        json!({"custom":{"link":"#eeeeee"}}),
    );
    let before = std::fs::read(&file.0).unwrap();
    let revision = here.revision();
    // Even a privileged runner cannot open a directory as a writable file.
    let blocked = file
        .0
        .with_extension(format!("json.tmp.{}", std::process::id()));
    std::fs::create_dir(&blocked).unwrap();
    let mut snapshot = here.studio_snapshot();
    assert!(
        here.apply_studio(&draft("New"), &mut snapshot, true)
            .is_err()
    );
    assert_eq!(here.revision(), revision);
    assert_eq!(std::fs::read(&file.0).unwrap(), before);
    assert_eq!(here.values(), file.open().values());
    assert_eq!(reading_theme::effective(CUSTOM_ID)["label"], "Old");
    std::fs::remove_dir(blocked).unwrap();
    std::fs::write(&file.0, "{").unwrap();
    assert!(
        here.apply_studio(&draft("New"), &mut snapshot, true)
            .is_err()
    );
    assert_eq!(std::fs::read_to_string(&file.0).unwrap(), "{");
    assert_eq!(reading_theme::effective(CUSTOM_ID)["label"], "Old");
    std::fs::write(&file.0, before).unwrap();
    here.apply_studio(&draft("New"), &mut snapshot, true)
        .unwrap();
    assert_eq!(file.open().get(CUSTOM_KEY), Some(&draft("New")));
    assert!(file.open().get(prefs::COLOR_OVERRIDES_KEY).is_none());
    reading_theme::restore(None).unwrap();
}
