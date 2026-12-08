//! Modular feature resolution for the Clarp desktop client.
//!
//! Core modules (`chats`, `settings`, `core`) are always active and cannot be
//! disabled. Optional modules are governed by the intersection of local desktop
//! preferences (`modules/preset` or an explicit `modules/enabled` list) and the
//! connected Host's `/server-info` module manifest.
//!
//! Safe legacy-Host fallback: a Host's `modules` list is intersected ONLY when
//! `/server-info` explicitly advertises `module_manifest` (under
//! `capabilities.features` or `contract.features["module_manifest"]`) AND
//! includes a top-level `modules` array. Older Hosts without `module_manifest`
//! fall back to local client preferences alone.

use std::collections::HashSet;

use serde_json::Value;

use crate::json::Object;
use crate::prefs;
use crate::settings::Settings;

/// Feature name `/server-info` advertises under `capabilities.features` and/or
/// `contract.features` when the Host publishes a canonical `modules` manifest.
pub const MODULE_MANIFEST_FEATURE: &str = "module_manifest";

/// Settings key for the active feature preset (`standard`, `minimal`, `full`).
pub const PRESET_KEY: &str = "modules/preset";

/// Optional settings key holding an explicit array of enabled module IDs.
/// When present as a JSON array, it overrides `modules/preset`; core modules
/// are always included.
pub const ENABLED_KEY: &str = "modules/enabled";

/// Modular feature areas across Clarp.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ClarpModule {
    // Always-on core
    Chats,
    Settings,
    Core,

    // Standard baseline
    Updates,
    Notifications,
    Organization,

    // Optional modules
    Voice,
    Calls,
    Oracle,
    Meetings,
    Teams,
    Stories,
    Dashboards,
    Goals,
    Intentions,
    Janitors,
    Podcasts,
    CarMode,
    Watch,
    Flic,
}

impl ClarpModule {
    /// Every defined module.
    pub const ALL: &'static [ClarpModule] = &[
        ClarpModule::Chats,
        ClarpModule::Settings,
        ClarpModule::Core,
        ClarpModule::Updates,
        ClarpModule::Notifications,
        ClarpModule::Organization,
        ClarpModule::Voice,
        ClarpModule::Calls,
        ClarpModule::Oracle,
        ClarpModule::Meetings,
        ClarpModule::Teams,
        ClarpModule::Stories,
        ClarpModule::Dashboards,
        ClarpModule::Goals,
        ClarpModule::Intentions,
        ClarpModule::Janitors,
        ClarpModule::Podcasts,
        ClarpModule::CarMode,
        ClarpModule::Watch,
        ClarpModule::Flic,
    ];

    /// Always-on core modules.
    pub const CORE: &'static [ClarpModule] =
        &[ClarpModule::Chats, ClarpModule::Settings, ClarpModule::Core];

    /// Standard baseline modules: Chats + Settings + Core + Updates + Notifications + Organization.
    pub const STANDARD: &'static [ClarpModule] = &[
        ClarpModule::Chats,
        ClarpModule::Settings,
        ClarpModule::Core,
        ClarpModule::Updates,
        ClarpModule::Notifications,
        ClarpModule::Organization,
    ];

    /// Minimal preset modules: core only.
    pub const MINIMAL: &'static [ClarpModule] = Self::CORE;

    /// Modules that consume the global `/artifacts` and `/attention` feed.
    pub const ARTIFACT_FEED_CONSUMERS: &'static [ClarpModule] = &[
        ClarpModule::Updates,
        ClarpModule::Stories,
        ClarpModule::Goals,
        ClarpModule::Intentions,
        ClarpModule::Dashboards,
        ClarpModule::Podcasts,
    ];

    /// Canonical client module ID.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Chats => "chats",
            Self::Settings => "settings",
            Self::Core => "core",
            Self::Updates => "updates",
            Self::Notifications => "notifications",
            Self::Organization => "organization",
            Self::Voice => "voice",
            Self::Calls => "calls",
            Self::Oracle => "oracle",
            Self::Meetings => "meetings",
            Self::Teams => "teams",
            Self::Stories => "stories",
            Self::Dashboards => "dashboards",
            Self::Goals => "goals",
            Self::Intentions => "intentions",
            Self::Janitors => "janitors",
            Self::Podcasts => "podcasts",
            Self::CarMode => "carMode",
            Self::Watch => "watch",
            Self::Flic => "flic",
        }
    }

    /// Human-readable display label for the module.
    pub const fn label(self) -> &'static str {
        match self {
            Self::Chats => "Chats",
            Self::Settings => "Settings",
            Self::Core => "Core",
            Self::Updates => "Updates",
            Self::Notifications => "Notifications",
            Self::Organization => "Organization",
            Self::Voice => "Voice",
            Self::Calls => "Calls",
            Self::Oracle => "Oracle",
            Self::Meetings => "Meetings",
            Self::Teams => "Teams",
            Self::Stories => "Stories",
            Self::Dashboards => "Dashboards",
            Self::Goals => "Goals",
            Self::Intentions => "Intentions",
            Self::Janitors => "Janitors",
            Self::Podcasts => "Podcasts",
            Self::CarMode => "Car Mode",
            Self::Watch => "Watch",
            Self::Flic => "Flic",
        }
    }

    /// Canonical Host module token published in `/server-info`'s `modules` array.
    pub const fn host_key(self) -> &'static str {
        match self {
            Self::CarMode => "car_mode",
            _ => self.as_str(),
        }
    }

    /// Accepted lowercase tokens when matching against a Host's `modules` manifest.
    pub const fn host_aliases(self) -> &'static [&'static str] {
        match self {
            Self::CarMode => &["car_mode", "carmode"],
            Self::Meetings => &["meetings", "meeting"],
            Self::Chats => &["chats"],
            Self::Settings => &["settings"],
            Self::Core => &["core"],
            Self::Updates => &["updates"],
            Self::Notifications => &["notifications"],
            Self::Organization => &["organization", "org"],
            Self::Voice => &["voice"],
            Self::Calls => &["calls"],
            Self::Oracle => &["oracle"],
            Self::Teams => &["teams"],
            Self::Stories => &["stories"],
            Self::Dashboards => &["dashboards"],
            Self::Goals => &["goals"],
            Self::Intentions => &["intentions"],
            Self::Janitors => &["janitors"],
            Self::Podcasts => &["podcasts"],
            Self::Watch => &["watch"],
            Self::Flic => &["flic"],
        }
    }

    /// Whether this module is always active and cannot be turned off.
    pub const fn is_core(self) -> bool {
        matches!(self, Self::Chats | Self::Settings | Self::Core)
    }

    /// Parses a client module ID or Host module token (case-insensitive).
    pub fn parse(token: &str) -> Option<Self> {
        let lower = token.trim().to_ascii_lowercase();
        if lower.is_empty() {
            return None;
        }
        Self::ALL
            .iter()
            .copied()
            .find(|module| module.host_aliases().contains(&lower.as_str()))
    }
}

/// Curated feature presets for the Clarp desktop client.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ModulePreset {
    Standard,
    Minimal,
    Full,
}

impl ModulePreset {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Standard => "standard",
            Self::Minimal => "minimal",
            Self::Full => "full",
        }
    }

    /// The approved baseline profile (`Chats + Settings + Core + Updates + Notifications`).
    pub const fn baseline() -> Self {
        Self::Standard
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "standard" => Some(Self::Standard),
            "minimal" => Some(Self::Minimal),
            "full" => Some(Self::Full),
            _ => None,
        }
    }

    /// Whether this preset enables `module`.
    pub fn includes(self, module: ClarpModule) -> bool {
        if module.is_core() {
            return true;
        }
        match self {
            Self::Minimal => false,
            Self::Standard => ClarpModule::STANDARD.contains(&module),
            Self::Full => true,
        }
    }

    /// All modules enabled by this preset.
    pub fn modules(self) -> HashSet<ClarpModule> {
        match self {
            Self::Minimal => ClarpModule::MINIMAL.iter().copied().collect(),
            Self::Standard => ClarpModule::STANDARD.iter().copied().collect(),
            Self::Full => ClarpModule::ALL.iter().copied().collect(),
        }
    }
}

/// Parsed Host module manifest from `GET /server-info`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct HostModuleManifest {
    /// Whether `/server-info` explicitly advertises `module_manifest`.
    pub has_module_manifest: bool,
    /// Optional top-level `modules` tokens (trimmed and lowercased) from `/server-info`.
    pub modules: Option<Vec<String>>,
}

impl HostModuleManifest {
    /// Parses `module_manifest` advertisement and top-level `modules` from a
    /// `/server-info` JSON object.
    pub fn from_server_info(info: &Object) -> Self {
        let listed_in_capabilities = info
            .get("capabilities")
            .and_then(|c| c.get("features"))
            .and_then(Value::as_array)
            .is_some_and(|features| {
                features
                    .iter()
                    .any(|f| f.as_str() == Some(MODULE_MANIFEST_FEATURE))
            });
        let advertised_in_contract = info
            .get("contract")
            .and_then(|c| c.get("features"))
            .and_then(|f| f.get(MODULE_MANIFEST_FEATURE))
            .is_some_and(|v| v.as_i64().is_some_and(|n| n > 0) || v.as_bool() == Some(true));
        let has_module_manifest = listed_in_capabilities || advertised_in_contract;
        let modules = info
            .get("modules")
            .and_then(Value::as_array)
            .map(|entries| {
                entries
                    .iter()
                    .filter_map(Value::as_str)
                    .map(|s| s.trim().to_ascii_lowercase())
                    .filter(|s| !s.is_empty())
                    .collect()
            });
        Self {
            has_module_manifest,
            modules,
        }
    }

    /// True only when the Host both advertises `module_manifest` and supplies
    /// a top-level `modules` array.
    pub fn enforces_manifest(&self) -> bool {
        self.has_module_manifest && self.modules.is_some()
    }

    /// Pure Host-side support check respecting the safe legacy-Host guardrail.
    pub fn supports(&self, module: ClarpModule) -> bool {
        if module.is_core() {
            return true;
        }
        if !self.has_module_manifest {
            return true;
        }
        let Some(advertised) = &self.modules else {
            return true;
        };
        let aliases = module.host_aliases();
        advertised.iter().any(|token| {
            let normalized = token.trim();
            aliases
                .iter()
                .any(|alias| normalized.eq_ignore_ascii_case(alias))
        })
    }
}

/// Active local preset from `settings` (defaults to `ModulePreset::Full` so
/// existing desktop profiles and tests keep their surfaces until narrowed by a
/// preset choice or a Host module manifest).
pub fn client_preset(settings: &Settings) -> ModulePreset {
    ModulePreset::parse(&prefs::choice_of(settings, "modulespreset")).unwrap_or(ModulePreset::Full)
}

/// Local client enabled module set from `settings`.
///
/// If `modules/enabled` is stored as a JSON array of module IDs, those modules
/// (plus always-on core modules) are used; otherwise `modules/preset` governs
/// the set.
pub fn client_enabled_modules(settings: &Settings) -> HashSet<ClarpModule> {
    if let Some(array) = settings.get(ENABLED_KEY).and_then(Value::as_array) {
        let mut enabled: HashSet<ClarpModule> = array
            .iter()
            .filter_map(Value::as_str)
            .filter_map(ClarpModule::parse)
            .collect();
        enabled.extend(ClarpModule::CORE.iter().copied());
        return enabled;
    }
    client_preset(settings).modules()
}

/// Pure Host-side support check for an optional manifest.
///
/// `ClarpModule::Organization` connects to a standalone self-hosted
/// `pod-org-host` control plane rather than a personal Host capability, so a
/// personal Host's `/server-info` manifest never hides it (matching iOS).
pub fn host_supports(host_modules: Option<&HostModuleManifest>, module: ClarpModule) -> bool {
    if module.is_core() || module == ClarpModule::Organization {
        return true;
    }
    host_modules.is_none_or(|manifest| manifest.supports(module))
}

/// Multi-Host support check: enabled when no Hosts are connected yet or at
/// least one connected Host supports `module`.
pub fn any_host_supports(hosts: &[&HostModuleManifest], module: ClarpModule) -> bool {
    if module.is_core() || module == ClarpModule::Organization || hosts.is_empty() {
        return true;
    }
    hosts.iter().any(|manifest| manifest.supports(module))
}

/// Resolves whether `module` is active for `settings` and optional Host
/// `host_modules`.
pub fn module_enabled(
    settings: &Settings,
    host_modules: Option<&HostModuleManifest>,
    module: ClarpModule,
) -> bool {
    module.is_core()
        || (client_enabled_modules(settings).contains(&module)
            && host_supports(host_modules, module))
}

/// Multi-Host resolution: `module` is enabled locally and supported by at least
/// one connected Host (or no Host manifest is active yet).
pub fn module_enabled_any_host(
    settings: &Settings,
    hosts: &[&HostModuleManifest],
    module: ClarpModule,
) -> bool {
    module.is_core()
        || (client_enabled_modules(settings).contains(&module) && any_host_supports(hosts, module))
}

/// True when the global `/artifacts` and `/attention` feed is needed by any
/// enabled surface on this Host.
pub fn needs_artifacts_and_attention_feed(
    settings: &Settings,
    host_modules: Option<&HostModuleManifest>,
) -> bool {
    ClarpModule::ARTIFACT_FEED_CONSUMERS
        .iter()
        .any(|&module| module_enabled(settings, host_modules, module))
}

/// Multi-Host variant of [`needs_artifacts_and_attention_feed`].
pub fn needs_artifacts_and_attention_feed_any_host(
    settings: &Settings,
    hosts: &[&HostModuleManifest],
) -> bool {
    ClarpModule::ARTIFACT_FEED_CONSUMERS
        .iter()
        .any(|&module| module_enabled_any_host(settings, hosts, module))
}

/// True when transcription capabilities (`/transcription-capabilities`) are
/// needed by any enabled voice, calls, or meetings surface.
pub fn needs_transcription_capabilities(
    settings: &Settings,
    host_modules: Option<&HostModuleManifest>,
) -> bool {
    module_enabled(settings, host_modules, ClarpModule::Voice)
        || module_enabled(settings, host_modules, ClarpModule::Meetings)
        || module_enabled(settings, host_modules, ClarpModule::Calls)
}
