//! Canonical Clarp product module identifiers, presets, and `/server-info` wire manifest
//! (`module_manifest`, contract 233).
//!
//! Shared between the Host and clients so module keys, preset definitions, and `/server-info`
//! `modules` serialization live in one canonical wire crate without drift:
//! - Always-on core (3): `chats`, `settings`, `core`
//! - Standard baseline (+2): `updates`, `notifications`
//! - Optional (+14): `calls`, `car_mode`, `dashboards`, `flic`, `goals`, `intentions`,
//!   `janitors`, `meetings`, `oracle`, `podcasts`, `stories`, `teams`, `voice`, `watch`

use std::collections::BTreeSet;
use std::fmt;
use std::ops::Deref;
use std::str::FromStr;

use serde::{Deserialize, Serialize};

/// The `GET /server-info` capability name advertising a populated `modules` manifest.
pub const MODULE_MANIFEST_FEATURE: &str = "module_manifest";

/// A canonical Clarp product module advertised in `GET /server-info`'s `modules` manifest.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Module {
    Calls,
    CarMode,
    Chats,
    Core,
    Dashboards,
    Flic,
    Goals,
    Intentions,
    Janitors,
    Meetings,
    Notifications,
    Oracle,
    Podcasts,
    Settings,
    Stories,
    Teams,
    Updates,
    Voice,
    Watch,
}

impl Module {
    /// All 19 canonical modules in alphabetical order by key.
    pub const ALL: [Self; 19] = [
        Self::Calls,
        Self::CarMode,
        Self::Chats,
        Self::Core,
        Self::Dashboards,
        Self::Flic,
        Self::Goals,
        Self::Intentions,
        Self::Janitors,
        Self::Meetings,
        Self::Notifications,
        Self::Oracle,
        Self::Podcasts,
        Self::Settings,
        Self::Stories,
        Self::Teams,
        Self::Updates,
        Self::Voice,
        Self::Watch,
    ];

    /// Always-on core modules that cannot be disabled.
    pub const CORE: [Self; 3] = [Self::Chats, Self::Core, Self::Settings];

    /// Lean standard baseline profile: `Chats + Settings + Core + Updates + Notifications`.
    pub const STANDARD: [Self; 5] = [
        Self::Chats,
        Self::Core,
        Self::Notifications,
        Self::Settings,
        Self::Updates,
    ];

    /// All 14 optional product modules outside [`Self::STANDARD`], in alphabetical order by key.
    pub const OPTIONAL: [Self; 14] = [
        Self::Calls,
        Self::CarMode,
        Self::Dashboards,
        Self::Flic,
        Self::Goals,
        Self::Intentions,
        Self::Janitors,
        Self::Meetings,
        Self::Oracle,
        Self::Podcasts,
        Self::Stories,
        Self::Teams,
        Self::Voice,
        Self::Watch,
    ];

    /// Canonical Host module identifier published in `/server-info`'s `modules` array.
    pub const fn key(self) -> &'static str {
        match self {
            Self::Calls => "calls",
            Self::CarMode => "car_mode",
            Self::Chats => "chats",
            Self::Core => "core",
            Self::Dashboards => "dashboards",
            Self::Flic => "flic",
            Self::Goals => "goals",
            Self::Intentions => "intentions",
            Self::Janitors => "janitors",
            Self::Meetings => "meetings",
            Self::Notifications => "notifications",
            Self::Oracle => "oracle",
            Self::Podcasts => "podcasts",
            Self::Settings => "settings",
            Self::Stories => "stories",
            Self::Teams => "teams",
            Self::Updates => "updates",
            Self::Voice => "voice",
            Self::Watch => "watch",
        }
    }

    /// True for core modules (`chats`, `settings`, `core`) that always remain active.
    pub const fn is_core(self) -> bool {
        matches!(self, Self::Chats | Self::Settings | Self::Core)
    }

    /// Parses a case-insensitive module name or client alias.
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "calls" => Some(Self::Calls),
            "car_mode" | "carmode" | "car-mode" => Some(Self::CarMode),
            "chats" => Some(Self::Chats),
            "core" => Some(Self::Core),
            "dashboards" => Some(Self::Dashboards),
            "flic" => Some(Self::Flic),
            "goals" => Some(Self::Goals),
            "intentions" => Some(Self::Intentions),
            "janitors" => Some(Self::Janitors),
            "meetings" | "meeting" => Some(Self::Meetings),
            "notifications" => Some(Self::Notifications),
            "oracle" => Some(Self::Oracle),
            "podcasts" => Some(Self::Podcasts),
            "settings" => Some(Self::Settings),
            "stories" => Some(Self::Stories),
            "teams" => Some(Self::Teams),
            "updates" => Some(Self::Updates),
            "voice" => Some(Self::Voice),
            "watch" => Some(Self::Watch),
            _ => None,
        }
    }
}

impl fmt::Display for Module {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.key())
    }
}

impl FromStr for Module {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s).ok_or_else(|| format!("unknown module `{s}`"))
    }
}

/// Curated module profile presets for a Clarp Host.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ModulePreset {
    /// Core only (`chats`, `settings`, `core`).
    Minimal,
    /// Lean default profile (`chats`, `settings`, `core`, `updates`, `notifications`).
    Standard,
    /// Every canonical module enabled (default when `[modules]` is omitted).
    Full,
}

/// Convenience alias for [`ModulePreset`].
pub type Preset = ModulePreset;

impl ModulePreset {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Minimal => "minimal",
            Self::Standard => "standard",
            Self::Full => "full",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "minimal" => Some(Self::Minimal),
            "standard" => Some(Self::Standard),
            "full" => Some(Self::Full),
            _ => None,
        }
    }

    pub fn modules(self) -> BTreeSet<Module> {
        match self {
            Self::Minimal => Module::CORE.into_iter().collect(),
            Self::Standard => Module::STANDARD.into_iter().collect(),
            Self::Full => Module::ALL.into_iter().collect(),
        }
    }

    /// Canonical sorted wire manifest for this preset.
    pub fn manifest(self) -> ModulesManifest {
        ModulesManifest::from_modules(self.modules())
    }
}

impl fmt::Display for ModulePreset {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for ModulePreset {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s).ok_or_else(|| format!("unknown module preset `{s}`"))
    }
}

/// Wire representation of `GET /server-info`'s `modules` field.
///
/// Serializes transparently as a JSON array of module keys (`["calls", "chats", ...]`),
/// preserving unknown module identifiers sent by newer Hosts during round-trips.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ModulesManifest(Vec<String>);

impl ModulesManifest {
    /// Wraps raw module keys exactly as sent over the wire.
    pub const fn new(keys: Vec<String>) -> Self {
        Self(keys)
    }

    /// Builds a sorted, deduplicated canonical manifest from known [`Module`] values.
    pub fn from_modules(modules: impl IntoIterator<Item = Module>) -> Self {
        let mut keys: Vec<String> = modules
            .into_iter()
            .map(|module| module.key().to_owned())
            .collect();
        keys.sort();
        keys.dedup();
        Self(keys)
    }

    /// Builds the canonical manifest for a [`ModulePreset`].
    pub fn from_preset(preset: ModulePreset) -> Self {
        preset.manifest()
    }

    pub fn as_slice(&self) -> &[String] {
        &self.0
    }

    pub fn into_keys(self) -> Vec<String> {
        self.0
    }

    pub fn len(&self) -> usize {
        self.0.len()
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn iter(&self) -> std::slice::Iter<'_, String> {
        self.0.iter()
    }

    /// True when the manifest contains this exact module key.
    pub fn has_key(&self, key: &str) -> bool {
        self.0.iter().any(|entry| entry == key)
    }

    /// True when this canonical module is listed in the manifest (matching canonical keys and
    /// aliases).
    pub fn has(&self, module: Module) -> bool {
        self.0
            .iter()
            .any(|entry| entry == module.key() || Module::parse(entry) == Some(module))
    }

    /// All recognized canonical [`Module`] entries present in this manifest.
    pub fn known_modules(&self) -> BTreeSet<Module> {
        self.0
            .iter()
            .filter_map(|entry| Module::parse(entry))
            .collect()
    }

    /// Forward-compatible keys in the manifest not yet known to this build.
    pub fn unknown_keys(&self) -> Vec<&str> {
        self.0
            .iter()
            .filter(|entry| Module::parse(entry).is_none())
            .map(String::as_str)
            .collect()
    }
}

impl Deref for ModulesManifest {
    type Target = [String];

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl AsRef<[String]> for ModulesManifest {
    fn as_ref(&self) -> &[String] {
        &self.0
    }
}

impl From<Vec<String>> for ModulesManifest {
    fn from(keys: Vec<String>) -> Self {
        Self(keys)
    }
}

impl From<ModulesManifest> for Vec<String> {
    fn from(manifest: ModulesManifest) -> Self {
        manifest.0
    }
}

impl IntoIterator for ModulesManifest {
    type Item = String;
    type IntoIter = std::vec::IntoIter<String>;

    fn into_iter(self) -> Self::IntoIter {
        self.0.into_iter()
    }
}

impl<'a> IntoIterator for &'a ModulesManifest {
    type Item = &'a String;
    type IntoIter = std::slice::Iter<'a, String>;

    fn into_iter(self) -> Self::IntoIter {
        self.0.iter()
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    #[test]
    fn canonical_module_keys_and_serde_match() {
        assert_eq!(Module::CORE.len() + 2, Module::STANDARD.len());
        assert_eq!(
            Module::STANDARD.len() + Module::OPTIONAL.len(),
            Module::ALL.len()
        );
        for module in Module::ALL {
            let wire = serde_json::to_string(&module).unwrap();
            assert_eq!(wire, format!("\"{}\"", module.key()));
            let parsed: Module = serde_json::from_str(&wire).unwrap();
            assert_eq!(parsed, module);
            assert_eq!(Module::parse(module.key()), Some(module));
            assert_eq!(module.to_string(), module.key());
        }
    }

    #[test]
    fn preset_manifests_and_wire_round_trip_preserve_unknown_keys() {
        let standard = ModulesManifest::from_preset(ModulePreset::Standard);
        assert_eq!(
            standard.as_slice(),
            &["chats", "core", "notifications", "settings", "updates"]
        );
        assert!(standard.has(Module::Updates));
        assert!(!standard.has(Module::Teams));

        let raw = r#"["chats","core","future_pod","settings"]"#;
        let parsed: ModulesManifest = serde_json::from_str(raw).unwrap();
        assert!(parsed.has(Module::Chats));
        assert!(parsed.has_key("future_pod"));
        assert_eq!(parsed.unknown_keys(), vec!["future_pod"]);
        assert_eq!(
            parsed.known_modules(),
            Module::CORE.into_iter().collect::<BTreeSet<_>>()
        );
        assert_eq!(serde_json::to_string(&parsed).unwrap(), raw);
    }
}
