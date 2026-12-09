//! Pure CLI payload builders, validation, and encoding helpers for `clarp-admin janitor`.

use serde_json::{Map, Value, json};

use crate::config::CONFIGURE_FIELDS;
use crate::schedule::parse_versioned_trigger;

const ATTACHMENT_KEEP_KEYS: [&str; 5] = [
    "attachment_id",
    "trigger_id",
    "trigger_version",
    "enabled",
    "config",
];

const CREATE_EXTRA_ALLOWED: [&str; 4] = ["name", "cwd", "session", "request_id"];

/// Percent-encodes a path segment matching RFC 3986 unreserved characters (`A-Z`, `a-z`, `0-9`,
/// `_`, `.`, `-`, `~`), equivalent to Python's `urllib.parse.quote(name, safe="")`.
pub fn percent_encode(name: &str) -> String {
    let mut out = String::new();
    for byte in name.bytes() {
        if byte.is_ascii_alphanumeric() || b"_.-~".contains(&byte) {
            out.push(char::from(byte));
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

/// Normalizes a UUID string (stripping optional `urn:` / `uuid:` prefixes and braces/hyphens)
/// into canonical lowercase hyphenated form. Returns `None` if invalid.
pub fn parse_uuid(text: &str) -> Option<String> {
    let text = text.trim_start_matches("urn:").trim_start_matches("uuid:");
    let hex: String = text.chars().filter(|sign| !"{}-".contains(*sign)).collect();
    if hex.len() != 32 || !hex.chars().all(|sign| sign.is_ascii_hexdigit()) {
        return None;
    }
    let hex = hex.to_ascii_lowercase();
    let parts = [
        &hex[..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..],
    ];
    Some(parts.join("-"))
}

/// Formats an HTTP refusal from a janitor route into the user-facing CLI error string.
pub fn format_http_error(status: u16, reason: Option<&str>, answer: &Value) -> String {
    let mut detail = match answer.get("error") {
        Some(Value::String(why)) => why.clone(),
        Some(other) => other.to_string(),
        None => format!("HTTP Error {status}: {}", reason.unwrap_or_default()),
    };
    if status == 404 {
        detail =
            format!("Janitor or route unavailable; this Host may not support Janitors. {detail}");
    } else if status == 409 {
        detail.push_str(
            " Inspect the current configuration and repeat your intent; nothing was retried.",
        );
    }
    format!("Janitor request failed ({status}): {detail}")
}

/// Builds the dry-run JSON envelope returned when `--dry-run` is passed to `clarp-admin janitor`.
pub fn build_dry_run_envelope(method: &str, path: &str, body: Option<Value>) -> Value {
    json!({ "dry_run": true, "method": method, "path": path, "body": body })
}

/// Validates and merges `--config`, `--template`, `--model`, `--effort`, and `--scope` into a
/// janitor configure/create payload map.
pub fn build_configuration_body(
    base_config: Option<&Map<String, Value>>,
    template: Option<&str>,
    model: Option<&str>,
    effort: Option<&str>,
    scope: Option<&Map<String, Value>>,
    allow_create_fields: bool,
) -> Result<Map<String, Value>, String> {
    let mut body = base_config.cloned().unwrap_or_default();
    let mut allowed: Vec<&str> = CONFIGURE_FIELDS.to_vec();
    if allow_create_fields {
        allowed.extend(CREATE_EXTRA_ALLOWED);
    }
    let mut unknown: Vec<&str> = body.keys().map(String::as_str).collect();
    unknown.retain(|key| !allowed.contains(key));
    unknown.sort_unstable();
    if !unknown.is_empty() {
        return Err(format!(
            "unsupported configuration fields: {}",
            unknown.join(", ")
        ));
    }
    for (value, key) in [
        (template, "template_id"),
        (model, "model"),
        (effort, "effort"),
    ] {
        if let Some(value) = value {
            body.insert(key.to_string(), json!(value));
        }
    }
    if let Some(scope) = scope {
        body.insert("scope".to_string(), Value::Object(scope.clone()));
    }
    Ok(body)
}

/// Builds the `POST /janitors/<session>/configure` body for `clarp-admin janitor attach`.
pub fn build_attach_body(
    trigger_spec: &str,
    current_janitor: &Value,
    explicit_revision: Option<i64>,
    config: Option<&Map<String, Value>>,
    scope: Option<&Map<String, Value>>,
) -> Result<Value, String> {
    let Some(parsed) = parse_versioned_trigger(trigger_spec) else {
        return Err(
            "--trigger must be a versioned identifier such as agent-work-completed@1".to_string(),
        );
    };
    let seen = explicit_revision
        .or_else(|| current_janitor["revision"].as_i64())
        .unwrap_or(0);
    let existing = current_janitor["attachments"]
        .as_array()
        .map_or(&[][..], Vec::as_slice);
    let mut attachments: Vec<Value> = existing
        .iter()
        .map(|row| {
            let kept = ATTACHMENT_KEEP_KEYS
                .iter()
                .filter_map(|key| Some(((*key).to_string(), row.get(*key)?.clone())));
            Value::Object(kept.collect())
        })
        .collect();
    attachments.push(json!({
        "trigger_id": parsed.trigger_id,
        "trigger_version": parsed.version,
        "enabled": true,
        "config": config.cloned().unwrap_or_default(),
    }));
    let mut body = json!({ "expected_revision": seen, "attachments": attachments });
    if let Some(scope) = scope {
        body["scope"] = Value::Object(scope.clone());
    }
    Ok(body)
}

/// Pure inputs for building a `POST /janitors` creation/conversion request.
pub struct CreateBodyInput<'a> {
    pub base_config: Option<&'a Map<String, Value>>,
    pub template: Option<&'a str>,
    pub model: Option<&'a str>,
    pub effort: Option<&'a str>,
    pub scope: Option<&'a Map<String, Value>>,
    pub agent: Option<&'a str>,
    pub name: Option<&'a str>,
    pub backend: Option<&'a str>,
    pub cwd: Option<&'a str>,
    pub explicit_request_id: Option<&'a str>,
    pub generated_hex_16: &'a str,
}

/// Output of [`build_create_body`]: the request payload and an optional idempotency `request_id`
/// to print to stderr before submitting.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CreateBodyPlan {
    pub body: Map<String, Value>,
    pub announced_request_id: Option<String>,
}

fn value_truthy(body: &Map<String, Value>, key: &str) -> bool {
    body.get(key).is_some_and(|value| match value {
        Value::Null | Value::Bool(false) => false,
        Value::String(text) => !text.is_empty(),
        _ => true,
    })
}

/// Validates and builds the payload for `clarp-admin janitor create`.
pub fn build_create_body(input: &CreateBodyInput<'_>) -> Result<CreateBodyPlan, String> {
    let mut body = build_configuration_body(
        input.base_config,
        input.template,
        input.model,
        input.effort,
        input.scope,
        true,
    )?;
    let identity = ["name", "backend", "cwd"];
    if let Some(agent) = input.agent.filter(|agent| !agent.is_empty()) {
        if identity.iter().any(|key| value_truthy(&body, key)) {
            return Err("conversion takes --agent without new-agent identity fields".to_string());
        }
        body.insert("session".to_string(), json!(agent));
    } else {
        for (key, value) in [
            ("name", input.name),
            ("backend", input.backend),
            ("cwd", input.cwd),
        ] {
            if let Some(value) = value {
                body.insert(key.to_string(), json!(value));
            }
        }
        let whole = identity.iter().all(|key| value_truthy(&body, key));
        if !value_truthy(&body, "session") && !whole {
            return Err("provide --agent or all of --name, --backend and --cwd".to_string());
        }
    }
    if !body.contains_key("template_id") {
        body.insert("template_id".to_string(), json!("task-labels"));
    }
    let supplied = input
        .explicit_request_id
        .map(str::to_string)
        .or_else(|| {
            let carried = body.get("request_id").filter(|id| !id.is_null())?;
            Some(carried.as_str().map_or_else(|| carried.to_string(), str::to_string))
        });

    let mut announced_request_id = None;
    if value_truthy(&body, "session") {
        if supplied.is_some() {
            return Err(
                "--request-id is only for creating a new identity; conversion uses its existing session"
                    .to_string(),
            );
        }
    } else {
        let request_id = match &supplied {
            Some(supplied) => parse_uuid(supplied),
            None => parse_uuid(input.generated_hex_16),
        };
        let Some(request_id) = request_id else {
            return Err("request_id must be a UUID".to_string());
        };
        body.insert("request_id".to_string(), json!(request_id));
        announced_request_id = Some(request_id);
    }
    Ok(CreateBodyPlan {
        body,
        announced_request_id,
    })
}

/// Validates a label-auditor review outcome and optional `--label` (2–3 words, <= 20 chars).
pub fn validate_review_label(
    outcome: &str,
    label: Option<&str>,
    is_blank: impl Fn(char) -> bool,
) -> Result<(), &'static str> {
    if outcome == "changed" && label.is_none_or(str::is_empty) {
        return Err("changed requires --label");
    }
    if let Some(label) = label {
        let words = label.split(is_blank).filter(|word| !word.is_empty()).count();
        if label.chars().count() > 20 || !(2..=3).contains(&words) {
            return Err("a label must have 2\u{2013}3 words and at most 20 characters");
        }
    }
    Ok(())
}

/// Builds the `POST /janitor-runs/<run_id>/review` request body.
pub fn build_review_body(
    target_session: Option<&str>,
    observed_state_id: Option<i64>,
    outcome: &str,
    reason: Option<&str>,
    label: Option<&str>,
) -> Value {
    let mut body = json!({
        "target_session": target_session,
        "observed_state_id": observed_state_id,
        "outcome": outcome,
        "reason": reason,
    });
    if let Some(label) = label {
        body["label"] = json!(label);
    }
    body
}
