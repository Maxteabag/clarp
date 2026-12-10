//! Target backend availability judgment, CLI version extraction, and display-label helpers.

use serde_json::{Value, json};

use crate::manifest::is_supported_target;

/// Extracts the first dotted numeric version token from tool CLI output
/// (e.g. `2.1.321` from `2.1.321 (Claude Code)` or `0.167.1` from `codex-cli 0.167.1`).
pub fn version_in(said: &str) -> Option<String> {
    said.split_whitespace()
        .find(|word| word.contains('.') && word.starts_with(|sign: char| sign.is_ascii_digit()))
        .map(str::to_string)
}

/// Pure host-side probe inputs for evaluating whether a backend can accept a transit right now.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ProviderProbe {
    /// Whether the backend is registered in this build.
    pub backend_exists: bool,
    /// Whether the backend's required login credential file exists (true when none is required).
    pub login_present: bool,
    /// If the backend's quota pool is exhausted, the optional epoch-ms reset timestamp.
    pub used_up: bool,
    pub used_up_until_ms: Option<i64>,
}

/// Annotates a single provider row in `GET /agent-model-options` with transit availability
/// (`available`, `unavailable_reason`, `until_ms`, `unavailable_detail`), trims static fallback
/// models when live CLI probing succeeded (`cli_probe`), and marks the default model.
pub fn judge_provider_row(
    backend: &str,
    row: &mut Value,
    probe: &ProviderProbe,
    default: Option<&str>,
) {
    let (reason, until) = if !is_supported_target(backend) {
        (Some("not_supported"), None)
    } else if row["installed"] != true || !probe.backend_exists {
        (Some("not_installed"), None)
    } else if row["authenticated"] == false || !probe.login_present {
        (Some("signed_out"), None)
    } else if probe.used_up {
        (Some("usage_limit"), probe.used_up_until_ms)
    } else {
        (None, None)
    };
    row["available"] = json!(reason.is_none());
    row["unavailable_reason"] = json!(reason);
    row["until_ms"] = json!(until);
    row["unavailable_detail"] = Value::Null;

    let asked_the_tool = row["source"]["kind"] == "cli_probe";
    let Some(models) = row["models"].as_array_mut() else {
        return;
    };
    if asked_the_tool {
        models.retain(|model| model["source"]["kind"] != "static_fallback");
    }
    let named = default.filter(|default| {
        models
            .iter()
            .any(|model| model["id"].as_str() == Some(*default))
    });
    for (at, model) in models.iter_mut().enumerate() {
        let is = match named {
            Some(default) => model["id"].as_str() == Some(default),
            None => at == 0,
        };
        model["default"] = json!(is);
    }
}

/// Builds the `400 Bad Request` JSON body when a requested target backend is unavailable.
pub fn backend_unavailable_body(row: &Value) -> Value {
    let mut body = json!({
        "error": "backend_unavailable",
        "reason": row["unavailable_reason"],
    });
    for key in ["until_ms", "unavailable_detail"] {
        if !row[key].is_null() {
            body[key] = row[key].clone();
        }
    }
    body
}

/// Resolves the human-readable model label from a provider row, falling back to the default
/// model label or `"default"` when `model` is empty.
pub fn model_shown(row: &Value, model: &str) -> String {
    let models = row["models"].as_array().map(Vec::as_slice).unwrap_or(&[]);
    let find_label = |predicate: &dyn Fn(&Value) -> bool| {
        models
            .iter()
            .find(|entry| predicate(entry))
            .and_then(|entry| entry["label"].as_str().or(entry["id"].as_str()))
            .map(str::to_string)
    };
    if model.is_empty() {
        return find_label(&|entry| entry["default"] == true)
            .unwrap_or_else(|| "default".to_string());
    }
    find_label(&|entry| entry["id"].as_str() == Some(model)).unwrap_or_else(|| model.to_string())
}

/// Resolves the human-readable backend label from a provider row or declared fallback label.
pub fn backend_shown(row: &Value, backend: &str, fallback_label: Option<&str>) -> String {
    row["label"]
        .as_str()
        .or(fallback_label)
        .unwrap_or(backend)
        .to_string()
}
