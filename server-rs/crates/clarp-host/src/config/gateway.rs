//! `[gateway]` configuration and effective `host_mode: self_hosted | managed` resolution.
//!
//! Defaults to `self_hosted` with gateway disabled so existing self-hosters observe zero change.
//! When configured in `config.toml` under `[gateway]` or overridden by a verified `clarp_org`
//! signed [`PolicyBundle`], resolves the effective gateway URL, API key, DLP fallback profile,
//! routing profiles, and raw-model visibility policy.

use std::fmt;

use clarp_org::{ModelProfile, PolicyBundle};

/// Host operating mode advertised in `GET /server-info` and `GET /skills/loaded`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HostMode {
    SelfHosted,
    Managed,
}

impl HostMode {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::SelfHosted => "self_hosted",
            Self::Managed => "managed",
        }
    }
}

/// Static `[gateway]` settings read from `config.toml`.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct GatewayConfig {
    pub enabled: bool,
    pub base_url: String,
    api_key: String,
    pub dlp_fallback_profile: Option<String>,
    pub profiles: Vec<ModelProfile>,
    pub managed_mode: bool,
    pub allow_raw_models: bool,
    pub org_name: Option<String>,
}

impl fmt::Debug for GatewayConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GatewayConfig")
            .field("enabled", &self.enabled)
            .field("base_url", &self.base_url)
            .field(
                "api_key",
                &if self.api_key.is_empty() {
                    ""
                } else {
                    "[redacted]"
                },
            )
            .field("dlp_fallback_profile", &self.dlp_fallback_profile)
            .field("profiles", &self.profiles)
            .field("managed_mode", &self.managed_mode)
            .field("allow_raw_models", &self.allow_raw_models)
            .field("org_name", &self.org_name)
            .finish()
    }
}

impl GatewayConfig {
    /// Returns the configured gateway bearer API key (empty if unset).
    pub fn api_key(&self) -> &str {
        &self.api_key
    }

    /// Sets the gateway API key (primarily for programmatic/test configuration).
    pub fn set_api_key(&mut self, key: impl Into<String>) {
        self.api_key = key.into();
    }
}

/// Effective gateway & managed-mode policy combining static `[gateway]` config with any verified
/// `clarp_org` [`PolicyBundle`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EffectiveGateway {
    pub host_mode: HostMode,
    pub managed_org_name: Option<String>,
    pub enabled: bool,
    pub base_url: String,
    pub api_key: String,
    pub allow_raw_models: bool,
    pub dlp_fallback_profile: Option<String>,
    pub profiles: Vec<ModelProfile>,
    pub from_org_bundle: bool,
}

impl EffectiveGateway {
    /// Resolves effective settings from static `[gateway]` config and an optional verified
    /// [`PolicyBundle`]. Verified org bundle fields take precedence over static config.
    pub fn resolve(config: &GatewayConfig, bundle: Option<&PolicyBundle>) -> Self {
        let routing = bundle.and_then(|b| b.routing.as_ref());
        let bundle_managed =
            bundle.is_some_and(|b| b.managed_mode) || routing.is_some_and(|r| r.managed_mode);
        let is_managed = bundle_managed || config.managed_mode;
        let host_mode = if is_managed {
            HostMode::Managed
        } else {
            HostMode::SelfHosted
        };
        let managed_org_name = if is_managed {
            config
                .org_name
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .or_else(|| {
                    bundle
                        .map(|b| b.org_id.trim())
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned)
                })
        } else {
            None
        };
        let bundle_url = routing
            .map(|r| r.gateway_url.trim().trim_end_matches('/'))
            .filter(|s| !s.is_empty());
        let base_url = bundle_url
            .map(str::to_owned)
            .unwrap_or_else(|| config.base_url.clone());
        let profiles = routing
            .filter(|r| bundle_managed || !r.profiles.is_empty())
            .map(|r| r.profiles.clone())
            .unwrap_or_else(|| config.profiles.clone());
        let dlp_fallback_profile = routing
            .and_then(|r| r.dlp_fallback_profile.as_deref())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .or_else(|| {
                config
                    .dlp_fallback_profile
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
            });
        let allow_raw_models = if !is_managed {
            true
        } else if bundle_managed || routing.is_some() {
            routing.is_some_and(|r| r.allow_raw_models)
        } else {
            config.allow_raw_models
        };
        let enabled = config.enabled
            || is_managed
            || bundle_url.is_some()
            || routing.is_some_and(|r| !r.profiles.is_empty());
        Self {
            host_mode,
            managed_org_name,
            enabled,
            base_url,
            api_key: config.api_key.clone(),
            allow_raw_models,
            dlp_fallback_profile,
            profiles,
            from_org_bundle: bundle_managed || routing.is_some(),
        }
    }

    pub(crate) fn for_app(app: &crate::edge::App) -> Self {
        app.org.gateway(&app.config.gateway)
    }

    pub(crate) fn profiles_only(&self) -> bool {
        self.host_mode == HostMode::Managed && !self.allow_raw_models
    }

    pub(crate) fn profile(&self, model: &str) -> Option<&ModelProfile> {
        let id = if model.trim().is_empty() {
            self.default_profile_id()?
        } else {
            model.trim()
        };
        self.profiles.iter().find(|p| p.id == id)
    }

    pub(crate) fn model_label(&self, backend: &str, model: &str) -> Option<String> {
        if backend != clarp_backend::gateway::ID {
            return None;
        }
        self.profile(model).map(|p| p.label.clone())
    }

    /// Resolve an omitted model before persisting a managed selection. Never accept a
    /// display label, upstream deployment name or a raw backend as a profile id.
    pub(crate) fn selection<'a>(
        &'a self,
        backend: &str,
        model: &'a str,
    ) -> Result<&'a str, &'static str> {
        if backend == clarp_backend::gateway::ID {
            if let Some(p) = self.profile(model) {
                return Ok(&p.id);
            }
            if self.profiles_only() {
                return Err("unknown_model");
            }
        } else if self.profiles_only() {
            return Err("managed_profile_required");
        }
        Ok(model)
    }

    pub(crate) fn efforts(&self, backend: &str, model: &str) -> &'static [&'static str] {
        if backend == clarp_backend::gateway::ID
            && !self.profile(model).is_some_and(|p| p.supports_effort)
        {
            return &[];
        }
        clarp_backend::efforts(backend)
    }

    /// Returns the default profile ID (the first profile marked `default`, else the first profile).
    pub fn default_profile_id(&self) -> Option<&str> {
        self.profiles
            .iter()
            .find(|p| p.default)
            .or_else(|| self.profiles.first())
            .map(|p| p.id.as_str())
    }

    /// Converts routing profiles into the wire `clarp_protocol::server_info::ModelProfile` format.
    pub fn wire_profiles(&self) -> Vec<clarp_protocol::server_info::ModelProfile> {
        self.profiles
            .iter()
            .map(|p| clarp_protocol::server_info::ModelProfile {
                id: p.id.clone(),
                label: p.label.clone(),
                description: p.description.clone(),
                default: p.default,
                local_only: p.local_only,
                supports_effort: p.supports_effort,
            })
            .collect()
    }

    /// Builds the `providers["gateway"]` row for `GET /agent-model-options`.
    pub fn provider_row(&self, observed_at: &str) -> serde_json::Value {
        use serde_json::{Value, json};
        let (source_kind, source_detail) = if self.from_org_bundle {
            ("org_bundle", "verified org policy bundle")
        } else {
            ("gateway_config", "[gateway] config.toml")
        };
        let source = json!({
            "kind": source_kind,
            "detail": source_detail,
            "observed_at": observed_at,
            "freshness": "fresh",
        });
        let models: Vec<Value> = self
            .profiles
            .iter()
            .map(|p| {
                json!({
                    "id": p.id,
                    "label": p.label,
                    "description": p.description,
                    "default": p.default,
                    "local_only": p.local_only,
                    "supports_effort": p.supports_effort,
                    "default_effort": p.supports_effort.then_some("medium"),
                    "supported_efforts": self.efforts(clarp_backend::gateway::ID, &p.id),
                    "source": source,
                })
            })
            .collect();
        let label = self.managed_org_name.as_deref().unwrap_or("Model profiles");
        let detail = "Choose a model profile.";
        let effort = self.profiles.iter().any(|p| p.supports_effort);
        json!({
            "id": clarp_backend::gateway::ID,
            "label": label,
            "detail": detail,
            "badge": "BackendGateway",
            "symbol": "network",
            "sort_index": -1,
            "hidden": false,
            "installed": true,
            "availability": "available",
            "available": true,
            "cli_version": Value::Null,
            "cli_version_source": source,
            "authenticated": true,
            "authentication_source": source,
            "supports_fork": false,
            "resumable": false,
            "supports_resume": false,
            "supports_steer": false,
            "supports_compact": false,
            "supports_mcp": true,
            "supports_routing": true,
            "supports_auth": false,
            "supports_usage": false,
            "login_kind": "gateway",
            "effort_ui": if effort { "picker" } else { "none" },
            "effort_help": "",
            "supported_efforts": effort.then_some(clarp_backend::gateway::EFFORTS),
            "supported_efforts_scope": Value::Null,
            "model_effort_compatibility": Value::Null,
            "runs_through": Value::Null,
            "default_model": self.default_profile_id(),
            "models": models,
            "source": source,
        })
    }
}

/// Validates a gateway base URL: must be `https://` or a loopback `http://` address.
fn validate_gateway_url(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim().trim_end_matches('/');
    if trimmed.is_empty() {
        return Ok(String::new());
    }
    let local = ["http://127.0.0.1:", "http://localhost:", "http://[::1]:"];
    let safe = trimmed.starts_with("https://")
        || local.iter().any(|prefix| trimmed.starts_with(prefix));
    if !safe {
        return Err(format!(
            "[gateway] base_url `{trimmed}`: must be https:// or a loopback http:// address"
        ));
    }
    Ok(trimmed.to_string())
}

fn parse_profile_table(table: &dyn toml_edit::TableLike) -> Option<ModelProfile> {
    let id = table.get("id").and_then(toml_edit::Item::as_str)?.trim();
    if id.is_empty() {
        return None;
    }
    let label = table
        .get("label")
        .and_then(toml_edit::Item::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(id);
    let description = table
        .get("description")
        .and_then(toml_edit::Item::as_str)
        .unwrap_or_default()
        .trim()
        .to_string();
    let default = table
        .get("default")
        .and_then(toml_edit::Item::as_bool)
        .unwrap_or(false);
    let local_only = table
        .get("local_only")
        .and_then(toml_edit::Item::as_bool)
        .unwrap_or(false);
    Some(ModelProfile {
        id: id.to_string(),
        label: label.to_string(),
        description,
        default,
        local_only,
        supports_effort: table
            .get("supports_effort")
            .and_then(toml_edit::Item::as_bool)
            .unwrap_or(false),
        upstream_model: table
            .get("upstream_model")
            .and_then(toml_edit::Item::as_str)
            .map(str::to_owned),
    })
}

fn parse_profiles(item: Option<&toml_edit::Item>) -> Vec<ModelProfile> {
    let Some(item) = item else {
        return Vec::new();
    };
    let mut out = Vec::new();
    if let Some(aot) = item.as_array_of_tables() {
        for table in aot.iter() {
            if let Some(profile) = parse_profile_table(table) {
                out.push(profile);
            }
        }
    } else if let Some(arr) = item.as_array() {
        for elem in arr.iter() {
            if let Some(inline) = elem.as_inline_table()
                && let Some(profile) = parse_profile_table(inline)
            {
                out.push(profile);
            }
        }
    }
    out
}

/// Reads `[gateway]` from the first TOML document in `docs` that defines it.
pub(super) fn read_gateway_config(
    docs: &[&toml_edit::DocumentMut],
) -> Result<GatewayConfig, String> {
    let Some(table) = docs
        .iter()
        .find_map(|doc| doc.get("gateway").and_then(toml_edit::Item::as_table_like))
    else {
        return Ok(GatewayConfig::default());
    };
    let enabled = table
        .get("enabled")
        .and_then(toml_edit::Item::as_bool)
        .unwrap_or(false);
    let base_url = validate_gateway_url(
        table
            .get("base_url")
            .and_then(toml_edit::Item::as_str)
            .unwrap_or_default(),
    )?;
    let api_key = table
        .get("api_key")
        .and_then(toml_edit::Item::as_str)
        .unwrap_or_default()
        .trim()
        .to_string();
    let dlp_fallback_profile = table
        .get("dlp_fallback_profile")
        .and_then(toml_edit::Item::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let managed_mode = table
        .get("managed_mode")
        .and_then(toml_edit::Item::as_bool)
        .unwrap_or(false);
    let allow_raw_models = table
        .get("allow_raw_models")
        .and_then(toml_edit::Item::as_bool)
        .unwrap_or(false);
    let org_name = table
        .get("org_name")
        .and_then(toml_edit::Item::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let profiles = parse_profiles(table.get("profiles"));
    Ok(GatewayConfig {
        enabled,
        base_url,
        api_key,
        dlp_fallback_profile,
        profiles,
        managed_mode,
        allow_raw_models,
        org_name,
    })
}
