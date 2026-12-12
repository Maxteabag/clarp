//! Host operating mode (`self_hosted` vs `managed`) and abstract model
//! routing profiles parsed leniently from `GET /server-info` and Org
//! discovery (`GET /.well-known/pod-org.json`).

use serde_json::{Value, json};

use crate::json::{self, Object};

/// Feature advertised by `/server-info` when `host_mode == "managed"` is supported.
pub const FEATURE_HOST_MODE_MANAGED: &str = "host_mode_managed";
/// Feature advertised by `/server-info` when `GET /skills/loaded` and `GET /mcp/loaded` exist.
pub const FEATURE_LOADED_SKILLS: &str = "loaded_skills";

/// Whether a Pod Host is self-hosted (full developer controls) or managed by
/// an Organization (abstract routing profiles, simplified user chrome).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum HostMode {
    #[default]
    SelfHosted,
    Managed,
}

impl HostMode {
    /// Parses `"managed"` as [`Self::Managed`]; anything else (including empty
    /// or omitted on older Hosts) defaults cleanly to [`Self::SelfHosted`].
    pub fn from_str_lenient(raw: &str) -> Self {
        if raw.trim().eq_ignore_ascii_case("managed") {
            Self::Managed
        } else {
            Self::SelfHosted
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::SelfHosted => "self_hosted",
            Self::Managed => "managed",
        }
    }

    pub fn is_managed(self) -> bool {
        self == Self::Managed
    }
}

/// Abstract model routing profile offered by a Managed Host or Organization
/// (e.g. `pod-fast` / "Fast", `pod-standard` / "Standard", `pod-deep` /
/// "Deep Analysis", `pod-private` / "Private (Local)").
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RoutingProfile {
    pub id: String,
    pub label: String,
    pub description: String,
    pub default: bool,
    pub local_only: bool,
    pub upstream_model: Option<String>,
}

impl RoutingProfile {
    pub fn from_json(obj: &Object) -> Option<Self> {
        let id = json::string(obj, "id").trim().to_owned();
        if id.is_empty() {
            return None;
        }
        let raw_label = json::string(obj, "label").trim().to_owned();
        let label = if raw_label.is_empty() { id.clone() } else { raw_label };
        let upstream_model = obj
            .get("upstream_model")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        Some(Self {
            id,
            label,
            description: json::string(obj, "description").trim().to_owned(),
            default: json::boolean(obj, "default"),
            local_only: json::boolean(obj, "local_only"),
            upstream_model,
        })
    }

    pub fn to_json(&self) -> Value {
        let mut map = serde_json::Map::new();
        map.insert("id".into(), json!(self.id.trim()));
        map.insert("label".into(), json!(self.label.trim()));
        map.insert("description".into(), json!(self.description.trim()));
        map.insert("default".into(), json!(self.default));
        map.insert("local_only".into(), json!(self.local_only));
        if let Some(upstream) = self.upstream_model.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            map.insert("upstream_model".into(), json!(upstream));
        }
        Value::Object(map)
    }
}

/// Parses a JSON array of routing profiles, ignoring invalid or empty entries.
pub fn parse_routing_profiles(values: &[Value]) -> Vec<RoutingProfile> {
    values
        .iter()
        .filter_map(Value::as_object)
        .filter_map(RoutingProfile::from_json)
        .collect()
}

/// Parsed Host mode & enterprise capabilities from `GET /server-info`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HostModeInfo {
    pub host_mode: HostMode,
    pub managed_org_name: Option<String>,
    pub routing_profiles: Vec<RoutingProfile>,
    pub tiers: Vec<crate::catalog::Tier>,
    pub loaded_skills_offered: bool,
    pub oauth_connectors: bool,
}

impl HostModeInfo {
    /// Parses `host_mode`, `managed_org_name`, `routing_profiles`, and the
    /// `loaded_skills` capability flag leniently so older Hosts default to
    /// `SelfHosted` with zero errors.
    pub fn from_server_info(info: &Object) -> Self {
        let host_mode = HostMode::from_str_lenient(&json::string(info, "host_mode"));
        let managed_org_name = info
            .get("managed_org_name")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let routing_profiles = parse_routing_profiles(&json::array(info, "routing_profiles"));
        let loaded_skills_offered = has_server_info_feature(info, FEATURE_LOADED_SKILLS);
        Self {
            host_mode,
            managed_org_name,
            routing_profiles,
            tiers: crate::catalog::tiers(&json::array(info, "routing_profiles")),
            loaded_skills_offered,
            oauth_connectors: info.get("contract")
                .and_then(|c| c.get("host").unwrap_or(c).as_u64())
                .is_some_and(|n| n >= 246)
                && info.get("capabilities")
                    .and_then(|c| c.get("features"))
                    .and_then(Value::as_array)
                    .is_some_and(|features| features.iter().any(|v| v == "oauth_connectors")),
        }
    }

    pub fn is_managed(&self) -> bool {
        self.host_mode.is_managed()
    }

    /// Returns the default profile (first marked `default == true`, else first).
    pub fn default_profile(&self) -> Option<&RoutingProfile> {
        self.routing_profiles
            .iter()
            .find(|p| p.default)
            .or_else(|| self.routing_profiles.first())
    }
}

fn has_server_info_feature(info: &Object, name: &str) -> bool {
    let in_capabilities = info
        .get("capabilities")
        .and_then(|c| c.get("features"))
        .and_then(Value::as_array)
        .is_some_and(|list| list.iter().any(|f| f.as_str() == Some(name)));
    let in_contract = info
        .get("contract")
        .and_then(|c| c.get("features"))
        .and_then(Value::as_object)
        .is_some_and(|map| map.contains_key(name));
    in_capabilities || in_contract
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn oauth_connectors_require_contract_and_advertised_feature() {
        for (contract, advertised, expected) in [(245, true, false), (246, false, false), (246, true, true), (247, true, true)] {
            let info = json!({
                "contract": {"host":contract, "features":{"oauth_connectors":246}},
                "capabilities":{"features":if advertised { vec!["oauth_connectors"] } else { vec![] }},
            });
            assert_eq!(HostModeInfo::from_server_info(info.as_object().unwrap()).oauth_connectors, expected);
        }
    }

    #[test]
    fn older_server_info_defaults_to_self_hosted() {
        let info = json!({
            "name": "My Laptop",
            "clarp_version": "0.9.0",
            "capabilities": { "features": ["chat_view"] }
        })
        .as_object()
        .cloned()
        .unwrap();
        let parsed = HostModeInfo::from_server_info(&info);
        assert_eq!(parsed.host_mode, HostMode::SelfHosted);
        assert!(!parsed.is_managed());
        assert_eq!(parsed.managed_org_name, None);
        assert!(parsed.routing_profiles.is_empty());
        assert!(!parsed.loaded_skills_offered);
    }

    #[test]
    fn managed_server_info_parses_org_profiles_and_loaded_skills_feature() {
        let info = json!({
            "name": "Acme Managed Host",
            "host_mode": "managed",
            "managed_org_name": "Acme Corp",
            "routing_profiles": [
                { "id": "pod-fast", "label": "Fast", "description": "Quick responses", "default": false, "local_only": false },
                { "id": "pod-standard", "label": "Standard", "description": "Everyday work", "default": true, "local_only": false },
                { "id": "pod-private", "label": "Private (Local)", "description": "Stays on-prem", "default": false, "local_only": true }
            ],
            "capabilities": { "features": ["host_mode_managed", "gateway_backend", "loaded_skills"] }
        })
        .as_object()
        .cloned()
        .unwrap();
        let parsed = HostModeInfo::from_server_info(&info);
        assert_eq!(parsed.host_mode, HostMode::Managed);
        assert!(parsed.is_managed());
        assert_eq!(parsed.managed_org_name.as_deref(), Some("Acme Corp"));
        assert!(parsed.loaded_skills_offered);
        assert_eq!(parsed.routing_profiles.len(), 3);
        assert_eq!(parsed.default_profile().map(|p| p.id.as_str()), Some("pod-standard"));
        assert!(parsed.routing_profiles[2].local_only);
    }

    #[test]
    fn contract_features_map_also_enables_loaded_skills() {
        let info = json!({
            "contract": { "host": 180, "features": { "loaded_skills": 180 } }
        })
        .as_object()
        .cloned()
        .unwrap();
        let parsed = HostModeInfo::from_server_info(&info);
        assert!(parsed.loaded_skills_offered);
        assert_eq!(parsed.host_mode, HostMode::SelfHosted);
    }
}
