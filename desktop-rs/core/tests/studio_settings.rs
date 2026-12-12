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
