//! Host module manifest and conditional subsystem profile (`module_manifest`, contract 233).
//!
//! Canonical module IDs match the client `ClarpModule` host keys 1-for-1:
//! - Always-on core (3): `chats`, `settings`, `core`
//! - Standard baseline (+2): `updates`, `notifications`
//! - Optional (+14): `voice`, `calls`, `oracle`, `meetings`, `teams`, `stories`, `dashboards`,
//!   `goals`, `intentions`, `janitors`, `podcasts`, `car_mode`, `watch`, `flic`
//!
//! When `[modules]` is omitted from `config.toml` and no preset flag/env override is given,
//! the Host defaults to `Preset::Full` so existing installations and tests remain 100%
//! backward compatible on upgrade.

use std::collections::BTreeSet;

/// A canonical Clarp product module advertised in `GET /server-info`'s `modules` manifest.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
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

/// Curated module profile presets for a Clarp Host.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Preset {
    /// Core only (`chats`, `settings`, `core`).
    Minimal,
    /// Lean default profile (`chats`, `settings`, `core`, `updates`, `notifications`).
    Standard,
    /// Every canonical module enabled (default when `[modules]` is omitted).
    Full,
}

impl Preset {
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
}

/// Resolved module and subsystem toggles for a Host instance.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModulesConfig {
    preset: Preset,
    enabled: BTreeSet<Module>,
    search_enabled: bool,
}

impl Default for ModulesConfig {
    fn default() -> Self {
        Self::full()
    }
}

impl ModulesConfig {
    /// Full backward-compatible Host profile (all 19 modules + search enabled).
    pub fn full() -> Self {
        Self::from_preset(Preset::Full)
    }

    /// Builds a configuration from a preset with message search enabled by default.
    pub fn from_preset(preset: Preset) -> Self {
        Self {
            preset,
            enabled: preset.modules(),
            search_enabled: true,
        }
    }

    pub const fn preset(&self) -> Preset {
        self.preset
    }

    pub fn is_enabled(&self, module: Module) -> bool {
        module.is_core() || self.enabled.contains(&module)
    }

    pub const fn search_enabled(&self) -> bool {
        self.search_enabled
    }

    /// Sorted list of enabled canonical module keys for `GET /server-info`'s `modules` field.
    pub fn manifest(&self) -> Vec<String> {
        let mut keys: Vec<String> = self
            .enabled
            .iter()
            .map(|module| module.key().to_string())
            .collect();
        keys.sort();
        keys
    }

    /// Applies explicit enable/disable token lists on top of the active preset.
    ///
    /// Core modules (`chats`, `settings`, `core`) always remain enabled even if listed in
    /// `disable`. The Host-only `"search"` token toggles `search.db` indexing.
    pub fn apply_overrides(&mut self, enable: &[String], disable: &[String]) {
        for token in enable {
            let trimmed = token.trim();
            if trimmed.is_empty() {
                continue;
            }
            if trimmed.eq_ignore_ascii_case("search") {
                self.search_enabled = true;
            } else if let Some(module) = Module::parse(trimmed) {
                self.enabled.insert(module);
            } else {
                eprintln!("clarp-host: config.modules.enable: unknown module `{trimmed}` ignored");
            }
        }
        for token in disable {
            let trimmed = token.trim();
            if trimmed.is_empty() {
                continue;
            }
            if trimmed.eq_ignore_ascii_case("search") {
                self.search_enabled = false;
            } else if let Some(module) = Module::parse(trimmed) {
                if !module.is_core() {
                    self.enabled.remove(&module);
                }
            } else {
                eprintln!("clarp-host: config.modules.disable: unknown module `{trimmed}` ignored");
            }
        }
        for core in Module::CORE {
            self.enabled.insert(core);
        }
    }

    /// Resolves `[modules]` from CLI, environment, and TOML configuration documents.
    ///
    /// Precedence:
    /// 1. Preset: `--modules-preset` > `CLARP_MODULES_PRESET` > `[modules].preset` > `full`
    /// 2. TOML `[modules].enable` / `disable` / `search`
    /// 3. Env `CLARP_MODULES_ENABLE` / `CLARP_MODULES_DISABLE` / `CLARP_MODULES_SEARCH`
    pub fn resolve(
        cli_preset: Option<&str>,
        env_preset: Option<&str>,
        env_enable: Option<&str>,
        env_disable: Option<&str>,
        env_search: Option<bool>,
        docs: &[&toml_edit::DocumentMut],
    ) -> Result<Self, String> {
        let table = docs
            .iter()
            .find_map(|doc| doc.get("modules").and_then(toml_edit::Item::as_table_like));

        let preset = if let Some(raw) = cli_preset {
            Preset::parse(raw).ok_or_else(|| {
                format!("--modules-preset takes standard, minimal or full, not {raw}")
            })?
        } else if let Some(raw) = env_preset.map(str::trim).filter(|raw| !raw.is_empty()) {
            Preset::parse(raw).ok_or_else(|| {
                format!("CLARP_MODULES_PRESET takes standard, minimal or full, not {raw}")
            })?
        } else if let Some(raw) = table
            .and_then(|modules| modules.get("preset"))
            .and_then(toml_edit::Item::as_str)
        {
            match Preset::parse(raw) {
                Some(preset) => preset,
                None => {
                    eprintln!(
                        "clarp-host: config.modules.preset refused: `{raw}` is not standard, minimal or full; full runs"
                    );
                    Preset::Full
                }
            }
        } else {
            Preset::Full
        };

        let mut resolved = Self::from_preset(preset);

        if let Some(modules) = table {
            let cfg_enable = string_array(modules, "enable");
            let cfg_disable = string_array(modules, "disable");
            resolved.apply_overrides(&cfg_enable, &cfg_disable);
            if let Some(search) = modules.get("search").and_then(toml_edit::Item::as_bool) {
                resolved.search_enabled = search;
            }
        }

        let env_enable_list = csv_tokens(env_enable);
        let env_disable_list = csv_tokens(env_disable);
        if !env_enable_list.is_empty() || !env_disable_list.is_empty() {
            resolved.apply_overrides(&env_enable_list, &env_disable_list);
        }
        if let Some(search) = env_search {
            resolved.search_enabled = search;
        }

        Ok(resolved)
    }
}

fn string_array(table: &dyn toml_edit::TableLike, key: &str) -> Vec<String> {
    table
        .get(key)
        .and_then(toml_edit::Item::as_array)
        .map(|array| {
            array
                .iter()
                .filter_map(toml_edit::Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

fn csv_tokens(raw: Option<&str>) -> Vec<String> {
    raw.unwrap_or_default()
        .split(',')
        .map(str::trim)
        .filter(|token| !token.is_empty())
        .map(str::to_owned)
        .collect()
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    fn doc(text: &str) -> toml_edit::DocumentMut {
        text.parse::<toml_edit::DocumentMut>().unwrap()
    }

    #[test]
    fn canonical_module_keys_match_ios_clarp_module_contract() {
        let keys: Vec<&str> = Module::ALL.iter().map(|m| m.key()).collect();
        assert_eq!(
            keys,
            vec![
                "calls",
                "car_mode",
                "chats",
                "core",
                "dashboards",
                "flic",
                "goals",
                "intentions",
                "janitors",
                "meetings",
                "notifications",
                "oracle",
                "podcasts",
                "settings",
                "stories",
                "teams",
                "updates",
                "voice",
                "watch",
            ]
        );
        assert_eq!(Module::parse("carMode"), Some(Module::CarMode));
        assert_eq!(Module::parse("carmode"), Some(Module::CarMode));
        assert_eq!(Module::parse("car_mode"), Some(Module::CarMode));
        assert_eq!(Module::parse("meeting"), Some(Module::Meetings));
        assert_eq!(Module::parse("meetings"), Some(Module::Meetings));
    }

    #[test]
    fn presets_produce_expected_sorted_manifests() {
        let minimal = ModulesConfig::from_preset(Preset::Minimal);
        assert_eq!(minimal.manifest(), vec!["chats", "core", "settings"]);
        assert!(!minimal.is_enabled(Module::Updates));
        assert!(!minimal.is_enabled(Module::Teams));
        assert!(!minimal.is_enabled(Module::Janitors));
        assert!(minimal.search_enabled());

        let standard = ModulesConfig::from_preset(Preset::Standard);
        assert_eq!(
            standard.manifest(),
            vec!["chats", "core", "notifications", "settings", "updates"]
        );
        assert!(standard.is_enabled(Module::Updates));
        assert!(standard.is_enabled(Module::Notifications));
        assert!(!standard.is_enabled(Module::Teams));
        assert!(!standard.is_enabled(Module::Janitors));
        assert!(standard.search_enabled());

        let full = ModulesConfig::from_preset(Preset::Full);
        assert_eq!(full.manifest().len(), 19);
        assert!(full.is_enabled(Module::Teams));
        assert!(full.is_enabled(Module::Janitors));
        assert!(full.is_enabled(Module::CarMode));
        assert!(full.search_enabled());
    }

    #[test]
    fn omitted_modules_config_defaults_to_full_for_backward_compatibility() {
        let resolved = ModulesConfig::resolve(None, None, None, None, None, &[]).unwrap();
        assert_eq!(resolved.preset(), Preset::Full);
        assert_eq!(resolved.manifest().len(), 19);
        assert!(resolved.search_enabled());
    }

    #[test]
    fn core_modules_cannot_be_disabled_by_config_or_env() {
        let cfg = doc(r#"
[modules]
preset = "standard"
disable = ["chats", "settings", "core", "updates"]
enable = ["goals", "carMode"]
"#);
        let resolved =
            ModulesConfig::resolve(None, None, None, Some("chats,core,settings"), None, &[&cfg])
                .unwrap();
        assert!(resolved.is_enabled(Module::Chats));
        assert!(resolved.is_enabled(Module::Settings));
        assert!(resolved.is_enabled(Module::Core));
        assert!(!resolved.is_enabled(Module::Updates));
        assert!(resolved.is_enabled(Module::Notifications));
        assert!(resolved.is_enabled(Module::Goals));
        assert!(resolved.is_enabled(Module::CarMode));
        assert_eq!(
            resolved.manifest(),
            vec![
                "car_mode",
                "chats",
                "core",
                "goals",
                "notifications",
                "settings"
            ]
        );
    }

    #[test]
    fn search_can_be_disabled_via_bool_or_disable_list_or_env() {
        let cfg_bool = doc("[modules]\npreset = \"standard\"\nsearch = false\n");
        let resolved = ModulesConfig::resolve(None, None, None, None, None, &[&cfg_bool]).unwrap();
        assert!(!resolved.search_enabled());
        assert_eq!(
            resolved.manifest(),
            vec!["chats", "core", "notifications", "settings", "updates"]
        );

        let re_enabled =
            ModulesConfig::resolve(None, None, None, None, Some(true), &[&cfg_bool]).unwrap();
        assert!(re_enabled.search_enabled());

        let cfg_disable = doc("[modules]\ndisable = [\"search\", \"teams\"]\n");
        let resolved =
            ModulesConfig::resolve(None, None, None, None, None, &[&cfg_disable]).unwrap();
        assert!(!resolved.search_enabled());
        assert!(!resolved.is_enabled(Module::Teams));

        let env_disabled =
            ModulesConfig::resolve(None, None, None, Some("search"), None, &[]).unwrap();
        assert!(!env_disabled.search_enabled());
    }

    #[test]
    fn cli_and_env_presets_override_toml_and_reject_invalid_values() {
        let cfg = doc("[modules]\npreset = \"minimal\"\n");
        let from_env =
            ModulesConfig::resolve(None, Some("standard"), None, None, None, &[&cfg]).unwrap();
        assert_eq!(from_env.preset(), Preset::Standard);

        let from_cli =
            ModulesConfig::resolve(Some("full"), Some("standard"), None, None, None, &[&cfg])
                .unwrap();
        assert_eq!(from_cli.preset(), Preset::Full);

        assert!(ModulesConfig::resolve(Some("bogus"), None, None, None, None, &[]).is_err());
        assert!(ModulesConfig::resolve(None, Some("bogus"), None, None, None, &[]).is_err());
    }
}
