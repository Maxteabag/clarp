//! Who a Host is and what it can do: `GET /server-info` (`contract/schemas/server-info.json`).
//!
//! This is how an app decides whether it can talk to a Host, and how a Host that does not have a
//! feature yet says so: the feature is absent from `capabilities.features`.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::modules::{MODULE_MANIFEST_FEATURE, Module, ModulesManifest};

/// Curated model routing profile exposed in `GET /server-info` when gateway/managed mode is active.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelProfile {
    pub id: String,
    pub label: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub default: bool,
    #[serde(default)]
    pub local_only: bool,
    #[serde(default)]
    pub supports_effort: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ServerInfo {
    pub server_id: String,
    #[serde(default)]
    pub previous_server_ids: Vec<String>,
    pub name: String,
    pub deployment_mode: String,
    /// Host operating mode: `"self_hosted"` or `"managed"`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host_mode: Option<String>,
    /// Organization display name when operating in `"managed"` mode.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub managed_org_name: Option<String>,
    /// Curated model routing profiles configured for the gateway backend.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub routing_profiles: Option<Vec<ModelProfile>>,
    pub version: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image_version: Option<String>,
    pub default_cwd: String,
    pub clarp_version: String,
    pub min_app_version: String,
    pub capabilities: Capabilities,
    /// Sorted canonical module identifiers enabled on this Host (`module_manifest`, contract 233).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub modules: Option<ModulesManifest>,
    pub contract: Contract,
    /// Present when the client said who it is: whether this Host can serve it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client: Option<ClientCompatibility>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub local_connection: Option<LocalConnection>,
}

impl ServerInfo {
    /// Returns the effective host mode (`"self_hosted"` when omitted by older Hosts).
    pub fn effective_host_mode(&self) -> &str {
        self.host_mode.as_deref().unwrap_or("self_hosted")
    }

    /// True when this Host advertises `module_manifest` and sent its `modules` array.
    pub fn advertises_module_manifest(&self) -> bool {
        self.capabilities.has(MODULE_MANIFEST_FEATURE) && self.modules.is_some()
    }

    /// True when `module` is available on this Host.
    ///
    /// Core modules are always available; Hosts that do not advertise `module_manifest` keep the
    /// legacy default where every module is considered available.
    pub fn has_module(&self, module: Module) -> bool {
        if module.is_core() {
            return true;
        }
        if !self.capabilities.has(MODULE_MANIFEST_FEATURE) {
            return true;
        }
        self.modules
            .as_ref()
            .is_none_or(|manifest| manifest.has(module))
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Capabilities {
    pub version: u64,
    pub features: Vec<String>,
    #[serde(default)]
    pub hotseat_providers: Vec<String>,
}

impl Capabilities {
    pub fn has(&self, feature: &str) -> bool {
        self.features.iter().any(|f| f == feature)
    }
}

/// The contract numbers: what this Host speaks, the oldest app it still serves, and the contract
/// number at which each feature arrived.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Contract {
    pub host: u64,
    pub min_ios: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_android: Option<u64>,
    pub features: BTreeMap<String, u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Compatibility {
    Compatible,
    ClientOutdated,
    Unknown,
    #[serde(untagged)]
    Other(String),
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ClientCompatibility {
    pub status: Compatibility,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub platform: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub build: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub contract: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LocalConnection {
    pub enabled: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub port: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub certificate_sha256: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub urls: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub service_type: Option<String>,
}
