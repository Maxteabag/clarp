//! Pure janitor configuration, revision parsing, scope normalization, and built-in seeding rules.

use serde_json::{Map, Value, json};

/// Fallback backend for built-in janitors when a template's recommended backend is unavailable.
pub const OWN_TOOL: &str = "codex";

/// Origin actor label for runs started or cancelled by the Host's janitor runner.
pub const FROM_A_JANITOR: &str = "janitor";

/// Request fields forwarded when creating a janitor job.
pub const CREATE_FIELDS: &[&str] = &[
    "template_id",
    "scope",
    "attachments",
    "options",
    "execution",
];

/// Request fields forwarded when configuring an existing janitor.
pub const CONFIGURE_FIELDS: &[&str] = &[
    "template_id",
    "scope",
    "attachments",
    "model",
    "effort",
    "execution",
    "backend",
    "options",
];

/// Ensures a janitor JSON object always carries both sides of its `scope` (`agent_ids` and
/// `exclude_agent_ids`), even when the stored scope omits one or both keys.
pub fn normalize_scope(mut janitor: Value) -> Value {
    let mut scope = json!({ "agent_ids": [], "exclude_agent_ids": [] });
    if let (Some(whole), Some(kept)) = (scope.as_object_mut(), janitor["scope"].as_object()) {
        whole.extend(kept.clone());
        janitor["scope"] = scope;
    }
    janitor
}

/// Selects a whitelisted subset of keys from a JSON object map.
pub fn pick_fields(asked: &Map<String, Value>, keys: &[&str]) -> Map<String, Value> {
    keys.iter()
        .filter_map(|key| Some(((*key).to_string(), asked.get(*key)?.clone())))
        .collect()
}

/// Parses a request body as a JSON object; an empty slice yields an empty object.
pub fn parse_json_object(body: &[u8]) -> Option<Map<String, Value>> {
    if body.is_empty() {
        return Some(Map::new());
    }
    match serde_json::from_slice(body) {
        Ok(Value::Object(fields)) => Some(fields),
        _ => None,
    }
}

/// Parses a signed decimal integer string (trimming whitespace, supporting `+`/`-` and `_`
/// separators, capped at 4,300 digits) saturating to `i128`.
pub fn parse_decimal_int(text: &str) -> Option<i128> {
    let text = text.trim();
    let (negative, digits) = match text.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, text.strip_prefix('+').unwrap_or(text)),
    };
    let mut value = 0_i128;
    let mut count = 0usize;
    let mut after_digit = false;
    for sign in digits.chars() {
        if sign == '_' && after_digit {
            after_digit = false;
            continue;
        }
        let digit = i128::from(sign.to_digit(10)?);
        count += 1;
        if count > 4_300 {
            return None;
        }
        value = value
            .saturating_mul(10)
            .saturating_add(if negative { -digit } else { digit });
        after_digit = true;
    }
    after_digit.then_some(value)
}

/// Parses `expected_revision` as a positive integer JSON value (accepting numbers and strings),
/// delegating string integer parsing to `parse_int`.
pub fn parse_revision_with(
    said: Option<&Value>,
    parse_int: impl Fn(&str) -> Option<i128>,
) -> Result<Value, &'static str> {
    let number = match said {
        Some(Value::Bool(_)) => return Err("expected_revision must be an integer"),
        Some(Value::Number(number)) => match (number.as_i64(), number.as_f64()) {
            (Some(whole), _) => Some((i128::from(whole), false)),
            (None, Some(fraction)) if fraction.is_finite() => {
                Some((fraction.trunc() as i128, fraction.fract() != 0.0))
            }
            _ => None,
        },
        Some(Value::String(written)) => parse_int(written).map(|whole| (whole, false)),
        _ => None,
    };
    match number {
        None => Err("expected_revision is required"),
        Some((whole, fraction)) if whole < 1 || fraction => {
            Err("expected_revision must be a positive integer")
        }
        Some((whole, _)) => Ok(json!(u64::try_from(whole).unwrap_or(u64::MAX))),
    }
}

/// Parses `expected_revision` using [`parse_decimal_int`].
pub fn parse_revision(said: Option<&Value>) -> Result<Value, &'static str> {
    parse_revision_with(said, parse_decimal_int)
}

/// Extracts the target session key from a `POST /janitors` request body.
pub fn extract_session_key(asked: &Map<String, Value>) -> String {
    match asked.get("session") {
        Some(Value::String(session)) => session.trim().to_string(),
        Some(Value::Null | Value::Bool(false)) | None => String::new(),
        Some(other) => other.to_string(),
    }
}

/// Whether a janitor's backend tool may be switched right now: it must have no active backend
/// session, no live turn, and no queued turns.
pub fn can_change_tool(
    has_backend_session: bool,
    has_live_turn: bool,
    has_waiting_turns: bool,
) -> bool {
    !has_backend_session && !has_live_turn && !has_waiting_turns
}

/// Returns `true` when a `configure` payload requests switching to a different backend.
pub fn is_backend_change_requested(job: &Map<String, Value>, current_backend: &Value) -> bool {
    job.get("backend")
        .filter(|named| !named.is_null())
        .is_some_and(|named| named != current_backend)
}

/// Chooses the backend for a built-in janitor: the template's recommended backend when available
/// on this Host, otherwise [`OWN_TOOL`].
pub fn resolve_builtin_backend<'a>(recommended: &'a str, has_recommended: bool) -> &'a str {
    if has_recommended {
        recommended
    } else {
        OWN_TOOL
    }
}

/// Computes the canonical session name for a built-in janitor role, disambiguating with an 8-char
/// prefix of `agent_id` when `clarp-<role>` is already occupied.
pub fn builtin_session_name(role: &str, agent_id: &str, name_taken: bool) -> String {
    if !name_taken {
        format!("clarp-{role}")
    } else {
        let suffix: String = agent_id.chars().take(8).collect();
        format!("clarp-{role}-{suffix}")
    }
}

/// Builds `(preferred_execution, plain_fallback_execution)` JSON objects for installing a built-in
/// janitor template.
pub fn builtin_execution_candidates(job: &Value, backend: &str) -> (Value, Value) {
    let plain = json!({ "executor": "ephemeral", "provider": backend });
    let mut wanted = plain.clone();
    if let (Some(wanted_obj), Some(seed)) =
        (wanted.as_object_mut(), job["seed_execution"].as_object())
    {
        wanted_obj.extend(seed.clone());
    }
    (wanted, plain)
}

/// Builds the attachment seed array for installing a built-in janitor role.
pub fn builtin_attachment_seeds(role: &str, job: &Value) -> Vec<Value> {
    let first = job["default_trigger_id"].as_str().unwrap_or_default();
    let seeds = match job["seed_attachments"].as_array() {
        Some(seeds) => seeds.clone(),
        None => vec![json!({ "trigger_id": first, "config": {} })],
    };
    seeds
        .iter()
        .map(|seed| {
            let trigger = seed["trigger_id"].as_str().unwrap_or_default();
            let id = if trigger == first {
                format!("builtin-{role}-v1")
            } else {
                format!("builtin-{role}-{trigger}-v1")
            };
            json!({ "attachment_id": id, "trigger_id": trigger, "config": seed["config"] })
        })
        .collect()
}

/// Builds default initial options for a built-in janitor role.
pub fn builtin_default_options(role: &str, job: &Value) -> Map<String, Value> {
    let mut options = Map::new();
    if role == "message-delegator" {
        for option in job["options"].as_array().map_or(&[][..], Vec::as_slice) {
            if let Some(key) = option["key"].as_str() {
                options.insert(key.to_string(), option["default"].clone());
            }
        }
    }
    options
}

/// Expands a leading `~` or `~/` prefix against `home`.
pub fn expand_home_prefix(trimmed_path: &str, home: &str) -> String {
    match trimmed_path.strip_prefix("~/") {
        Some(rest) => format!("{home}/{rest}"),
        None if trimmed_path == "~" => home.to_string(),
        None => trimmed_path.to_string(),
    }
}
