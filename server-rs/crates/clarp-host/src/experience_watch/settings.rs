//! The owner's settings, read anew each time the watcher looks.
//!
//! Pure threshold parsing and recipient routing live in [`clarp_experience::ExperienceSettings`].

use std::ops::Deref;

pub(super) struct Settings(pub clarp_experience::ExperienceSettings);

impl Deref for Settings {
    type Target = clarp_experience::ExperienceSettings;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl Settings {
    pub(super) fn read() -> Self {
        let path = crate::config::host_config_file();
        let file = crate::owner::OwnerFile::new(path);
        let table = file.read();
        let section = table
            .as_ref()
            .and_then(|table| table.get("experience_watch"));
        Self::from_section(section)
    }

    pub(super) fn from_section(section: Option<&toml::Value>) -> Self {
        let json_section = section.and_then(|val| serde_json::to_value(val).ok());
        Self(clarp_experience::ExperienceSettings::from_json_section(
            json_section.as_ref(),
        ))
    }
}
