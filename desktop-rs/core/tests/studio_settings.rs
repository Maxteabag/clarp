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

#[test]
fn exported_document_and_dependents_import_together_on_clean_and_existing_destinations() {
    let mut source = Settings::in_memory();
    source.set(CUSTOM_KEY, draft("Incoming"));
    source.set(prefs::THEME_KEY, CUSTOM_ID);
    source.set(prefs::FONT_OVERRIDES_KEY, json!({"custom":{"size":17}}));
    source.set(
        prefs::COLOR_OVERRIDES_KEY,
        json!({"custom":{"text":"#ffffff"}}),
    );
    let exported = prefs::export(&source);
    assert_eq!(exported[CUSTOM_KEY], draft("Incoming"));
    reading_theme::restore(None).unwrap();
    let schema = prefs::schema();
    assert_eq!(schema["properties"][CUSTOM_KEY]["type"], "object");
    assert!(
        schema["properties"][prefs::THEME_KEY]["enum"]
            .as_array()
            .unwrap()
            .contains(&json!(CUSTOM_ID))
    );
    let file = File::new();
    let mut target = file.open();
    for existing in [false, true] {
        if existing {
            target.set(CUSTOM_KEY, draft("Local"));
            target.set(prefs::THEME_KEY, "terminal");
            target.set(
                prefs::FONT_OVERRIDES_KEY,
                json!({"custom":{"family":"Mono"},"terminal":{"size":16}}),
            );
        }
        let revision = target.revision();
        let (count, errors) = prefs::import(&mut target, &exported);
        assert!(errors.is_empty(), "{errors:?}");
        assert_eq!(count, 4);
        assert_eq!(target.revision(), revision + 1);
        assert_eq!(prefs::theme_of(&target), CUSTOM_ID);
        assert_eq!(reading_theme::effective(CUSTOM_ID)["label"], "Incoming");
        let reopened = file.open();
        assert_eq!(reopened.values(), target.values());
        assert_eq!(reopened.get(CUSTOM_KEY), Some(&draft("Incoming")));
        assert_eq!(prefs::number_of(&reopened, "fontsize"), 17.0);
        assert_eq!(
            reopened.get(prefs::COLOR_OVERRIDES_KEY),
            source.get(prefs::COLOR_OVERRIDES_KEY)
        );
        if existing {
            let fonts = reopened.get(prefs::FONT_OVERRIDES_KEY).unwrap();
            assert_eq!(fonts["terminal"]["size"], 16);
            assert_eq!(fonts["custom"]["family"], "Mono");
        }
    }
    reading_theme::restore(None).unwrap();
}

#[test]
fn missing_or_invalid_document_never_binds_imported_preferences_to_a_local_slot() {
    let mut target = Settings::in_memory();
    target.set(CUSTOM_KEY, draft("Local"));
    target.set(prefs::THEME_KEY, "terminal");
    target.set(prefs::FONT_OVERRIDES_KEY, json!({"custom":{"size":16}}));
    let mut incoming = json!({
        "appearance/readingTheme":"custom",
        "appearance/fontOverrides":{"custom":{"size":18},"terminal":{"size":19}},
        "appearance/colorOverrides":{"custom":{"link":"#ababab"}},
        "layout/radius":3
    });
    for invalid in [false, true] {
        if invalid {
            let mut bad = draft("Invalid");
            bad["text"] = bad["window"].clone();
            incoming[CUSTOM_KEY] = bad;
        }
        let (count, errors) = prefs::import(&mut target, &incoming);
        assert_eq!(count, 2);
        assert_eq!(errors.len(), if invalid { 4 } else { 3 });
        assert_eq!(target.get(CUSTOM_KEY), Some(&draft("Local")));
        assert_eq!(reading_theme::effective(CUSTOM_ID)["label"], "Local");
        assert_eq!(prefs::theme_of(&target), "terminal");
        let fonts = target.get(prefs::FONT_OVERRIDES_KEY).unwrap();
        assert_eq!(fonts["custom"]["size"], 16);
        assert_eq!(fonts["terminal"]["size"].as_f64(), Some(19.0));
        assert!(target.get(prefs::COLOR_OVERRIDES_KEY).is_none());
    }
    target.set(CUSTOM_KEY, json!({}));
    target.set(prefs::THEME_KEY, CUSTOM_ID);
    let exported = prefs::export(&target);
    assert!(exported.get(CUSTOM_KEY).is_none());
    assert!(exported.get(prefs::THEME_KEY).is_none());
    assert!(exported[prefs::FONT_OVERRIDES_KEY].get(CUSTOM_ID).is_none());
    assert!(
        exported[prefs::FONT_OVERRIDES_KEY]
            .get("terminal")
            .is_some()
    );
    reading_theme::restore(None).unwrap();
}

#[test]
fn failed_import_reports_zero_and_does_not_publish_the_document() {
    let file = File::new();
    let mut target = file.open();
    target.set(CUSTOM_KEY, draft("Local"));
    let before = target.values().clone();
    std::fs::write(&file.0, "[]").unwrap();
    let incoming = json!({
        "appearance/readingTheme":"custom",
        "appearance/studioTheme":draft("Incoming"),
        "layout/radius":3
    });
    let (count, errors) = prefs::import(&mut target, &incoming);
    assert_eq!(count, 0);
    assert!(!errors.is_empty());
    assert_eq!(target.values(), &before);
    assert_eq!(std::fs::read_to_string(&file.0).unwrap(), "[]");
    assert_eq!(reading_theme::effective(CUSTOM_ID)["label"], "Local");
    reading_theme::restore(None).unwrap();
}

#[test]
fn simultaneous_replacements_cannot_both_claim_the_same_baseline() {
    let file = File::new();
    let barrier = std::sync::Arc::new(std::sync::Barrier::new(2));
    let writers = ["One", "Two"].map(|label| {
        let mut window = file.open();
        let mut snapshot = window.studio_snapshot();
        let barrier = barrier.clone();
        std::thread::spawn(move || {
            let document = draft(label);
            barrier.wait();
            let result = window.apply_studio(&document, &mut snapshot, false);
            if result.is_ok() {
                assert_eq!(reading_theme::effective(CUSTOM_ID)["label"], label);
                Some(document)
            } else {
                assert!(window.get(CUSTOM_KEY).is_none());
                assert_ne!(reading_theme::normalized_theme_id(CUSTOM_ID), CUSTOM_ID);
                None
            }
        })
    });
    let winners = writers
        .into_iter()
        .filter_map(|writer| writer.join().unwrap())
        .collect::<Vec<_>>();
    assert_eq!(winners.len(), 1);
    let saved = file.open();
    assert_eq!(saved.get(CUSTOM_KEY), winners.first());
    assert_eq!(saved.get(prefs::THEME_KEY), Some(&json!(CUSTOM_ID)));
}
