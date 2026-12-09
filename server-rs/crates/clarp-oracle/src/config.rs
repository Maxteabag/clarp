//! Pure Oracle primary-agent configuration and `/oracle/status` contract builders.

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

/// Default backend for the anonymous internal Oracle primary agent when none is stored.
pub const DEFAULT_PRIMARY_BACKEND: &str = "claude";

/// Legacy v1 call model and voice reported in `/oracle/status`.
pub const FIRST_KIND: (&str, &str) = ("gpt-realtime-2.1", "cedar");

/// Configuration of the anonymous internal Oracle primary agent.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrimaryConfig {
    pub backend: String,
    pub model: String,
    pub effort: String,
}

/// Validation refusal when updating `/oracle/primary`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrimaryUpdateError {
    pub message: String,
}

/// Resolves stored `(backend, model, effort)` strings against backend availability and valid
/// effort normalization.
pub fn resolve_primary_config<'a>(
    stored_backend: Option<&'a str>,
    stored_model: Option<&'a str>,
    stored_effort: Option<&'a str>,
    canonical_backend: impl Fn(&'a str) -> &'a str,
    backend_exists: impl Fn(&str) -> bool,
    normalize_effort: impl Fn(&str, &str) -> Option<String>,
) -> PrimaryConfig {
    let backend = stored_backend
        .map(str::trim)
        .filter(|b| !b.is_empty())
        .map(canonical_backend)
        .filter(|b| backend_exists(b))
        .unwrap_or(DEFAULT_PRIMARY_BACKEND)
        .to_string();
    let model = stored_model.map(str::trim).unwrap_or("").to_string();
    let effort = stored_effort
        .map(str::trim)
        .and_then(|e| normalize_effort(&backend, e))
        .unwrap_or_default();
    PrimaryConfig {
        backend,
        model,
        effort,
    }
}

/// Validates and merges a `POST /oracle/primary` patch against the current [`PrimaryConfig`].
pub fn validate_primary_update(
    current: &PrimaryConfig,
    patch: &Map<String, Value>,
    canonical_backend: impl Fn(&str) -> &str,
    backend_exists: impl Fn(&str) -> bool,
    normalize_effort: impl Fn(&str, &str) -> Option<String>,
) -> Result<PrimaryConfig, PrimaryUpdateError> {
    fn err(message: impl Into<String>) -> PrimaryUpdateError {
        PrimaryUpdateError {
            message: message.into(),
        }
    }

    let backend = match patch.get("backend") {
        None => current.backend.clone(),
        Some(Value::String(raw)) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                return Err(err("backend must not be empty"));
            }
            let canonical = canonical_backend(trimmed);
            if !backend_exists(canonical) {
                return Err(err(format!("unknown backend: {canonical}")));
            }
            canonical.to_string()
        }
        Some(_) => return Err(err("backend must be a string")),
    };

    let model = match patch.get("model") {
        None => current.model.clone(),
        Some(Value::Null) => String::new(),
        Some(Value::String(raw)) => raw.trim().to_string(),
        Some(_) => return Err(err("model must be a string")),
    };

    let effort = match patch.get("effort") {
        None => {
            if current.effort.is_empty() {
                String::new()
            } else {
                normalize_effort(&backend, &current.effort).unwrap_or_default()
            }
        }
        Some(Value::Null) => String::new(),
        Some(Value::String(raw)) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                String::new()
            } else {
                normalize_effort(&backend, trimmed)
                    .ok_or_else(|| err("invalid effort for backend"))?
            }
        }
        Some(_) => return Err(err("effort must be a string")),
    };

    Ok(PrimaryConfig {
        backend,
        model,
        effort,
    })
}

/// Builds the JSON payload for `GET /oracle/primary` and `POST /oracle/primary`.
pub fn primary_payload(cfg: &PrimaryConfig) -> Value {
    json!({
        "backend": cfg.backend,
        "model": cfg.model,
        "effort": cfg.effort,
        "anonymous": true,
        "supported": true,
    })
}

/// Inputs for building the `GET /oracle/status` response contract.
pub struct StatusContractInput<'a> {
    pub has_openai_key: bool,
    pub live_model: &'a str,
    pub default_voice: &'a str,
    pub voice_choice: &'a Value,
}

/// Builds the wire JSON response for `GET /oracle/status`.
pub fn build_status_payload(input: &StatusContractInput<'_>) -> Value {
    let provider_key = input.voice_choice["provider"].as_str().unwrap_or_default();
    let selected = &input.voice_choice[provider_key];
    json!({
        "available": false,
        "internal_primary": true,
        "model": FIRST_KIND.0,
        "voice": FIRST_KIND.1,
        "transport": "clarp-websocket-proxy",
        "webrtc": false,
        "v2": {
            "context_memory": true,
            "context_reset": true,
            "direct_contact": true,
            "direct_contact_available": input.has_openai_key,
            "internal_primary": true,
            "available": input.has_openai_key,
            "model": selected["model"].as_str().unwrap_or(input.live_model),
            "voice": selected["voice"].as_str().unwrap_or(input.default_voice),
            "podcast": false,
            "podcast_history": false,
            "voice_provider": input.voice_choice["provider"],
            "voice_providers": input.voice_choice["available"],
        },
        "v2_tinkered": {
            "context_memory": false,
            "context_reset": false,
            "direct_contact": false,
            "direct_contact_available": false,
            "available": false,
            "model": input.live_model,
            "voice": input.default_voice,
            "mode": "api",
            "webrtc": false,
            "router": "api",
            "podcast": false,
            "podcast_history": false,
        },
    })
}
