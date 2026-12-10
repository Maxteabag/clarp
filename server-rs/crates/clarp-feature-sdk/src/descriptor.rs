//! Static feature descriptors, serializable manifest entries, and pure registry resolution.

use std::collections::BTreeSet;

use clarp_protocol::modules::{Module, ModulesManifest};
use serde::{Deserialize, Serialize};

use crate::events::EventPrefixPolicy;

/// Static Host-independent description of one plug-and-play optional feature.
///
/// Holds every compile-time contract fact the Host registry and boundary audits need without
/// constructing the feature or importing any HTTP/runtime crate.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FeatureDescriptor {
    /// Canonical module identifier from `clarp-protocol`.
    pub module: Module,
    /// `GET /server-info` `FEATURES` capability keys owned by this feature (withheld while off).
    pub capabilities: &'static [&'static str],
    /// Hub event ownership policy used to filter `/events` even while the feature is disabled.
    pub event_kinds: &'static EventPrefixPolicy,
    /// Keys of shared parts required when this feature is enabled (e.g. `"speech"`).
    pub shared_parts: &'static [&'static str],
    /// `clarp-admin <command>` subcommand claimed by this feature, if any.
    pub admin_command: Option<&'static str>,
    /// Dedicated agent tool name claimed by this feature (e.g. `"clarp-story"`), if any.
    pub agent_tool: Option<&'static str>,
}

impl FeatureDescriptor {
    /// Canonical module key (`"teams"`, `"oracle"`, ...).
    pub const fn id(&self) -> &'static str {
        self.module.key()
    }

    /// True when this descriptor names a core module that cannot be disabled.
    pub const fn is_core(&self) -> bool {
        self.module.is_core()
    }

    /// Builds a serializable [`FeatureManifestEntry`] capturing this descriptor and its active state.
    pub fn to_manifest_entry(&self, enabled: bool) -> FeatureManifestEntry {
        FeatureManifestEntry {
            id: self.id().to_owned(),
            module: self.module,
            is_core: self.is_core(),
            enabled,
            capabilities: self.capabilities.iter().map(|s| (*s).to_owned()).collect(),
            shared_parts: self.shared_parts.iter().map(|s| (*s).to_owned()).collect(),
            admin_command: self.admin_command.map(str::to_owned),
            agent_tool: self.agent_tool.map(str::to_owned),
        }
    }
}

/// Serializable summary of a catalogued feature and whether it is enabled in a resolved Host.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FeatureManifestEntry {
    pub id: String,
    pub module: Module,
    pub is_core: bool,
    pub enabled: bool,
    pub capabilities: Vec<String>,
    pub shared_parts: Vec<String>,
    pub admin_command: Option<String>,
    pub agent_tool: Option<String>,
}

/// Pure, Host-independent resolution of a feature catalog against an enabled-module predicate.
///
/// Computes the exact active modules, enabled baseline modules, withheld `FEATURES` capabilities,
/// deduplicated active shared-part keys (in catalog order), and serializable manifest entries.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RegistrySpec {
    /// Enabled catalogued optional modules, ordered by `Module::ALL`.
    pub enabled_modules: Vec<Module>,
    /// Enabled baseline modules (`Module::STANDARD`) not covered by the optional catalog.
    pub baseline: BTreeSet<Module>,
    /// Capabilities claimed by disabled catalogued features (withheld from `GET /server-info`).
    pub withheld_capabilities: BTreeSet<&'static str>,
    /// Distinct shared-part keys declared by enabled catalog entries, in catalog order.
    pub shared_part_keys: Vec<&'static str>,
    /// Structured manifest entry for each catalogued feature in `Module::ALL` order.
    pub entries: Vec<FeatureManifestEntry>,
}

impl RegistrySpec {
    /// Resolves `catalog` against `is_enabled` without instantiating any Host runtime state.
    pub fn resolve(catalog: &[FeatureDescriptor], is_enabled: impl Fn(Module) -> bool) -> Self {
        let mut spec = Self::default();

        for descriptor in catalog {
            if !is_enabled(descriptor.module) {
                continue;
            }
            for &part in descriptor.shared_parts {
                if !spec.shared_part_keys.contains(&part) {
                    spec.shared_part_keys.push(part);
                }
            }
        }

        for module in Module::ALL {
            let enabled = is_enabled(module);
            if let Some(descriptor) = catalog.iter().find(|entry| entry.module == module) {
                if enabled {
                    spec.enabled_modules.push(module);
                } else {
                    spec.withheld_capabilities
                        .extend(descriptor.capabilities.iter().copied());
                }
                spec.entries.push(descriptor.to_manifest_entry(enabled));
            } else if enabled && Module::STANDARD.contains(&module) {
                spec.baseline.insert(module);
            }
        }

        spec
    }

    /// Whether a capability key is allowed to be advertised in `GET /server-info`.
    pub fn advertises(&self, capability: &str) -> bool {
        !self.withheld_capabilities.contains(capability)
    }

    /// Whether an enabled feature declared the shared part `key`.
    pub fn shares(&self, key: &str) -> bool {
        self.shared_part_keys.contains(&key)
    }

    /// Sorted module keys for `GET /server-info`'s `modules` field.
    pub fn manifest_keys(&self) -> Vec<String> {
        let mut keys: Vec<String> = self
            .baseline
            .iter()
            .chain(self.enabled_modules.iter())
            .map(|module| module.key().to_owned())
            .collect();
        keys.sort();
        keys
    }

    /// Typed wire manifest for `GET /server-info`'s `modules` field.
    pub fn modules_manifest(&self) -> ModulesManifest {
        ModulesManifest::from(self.manifest_keys())
    }
}
