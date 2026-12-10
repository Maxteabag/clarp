//! Pure request parsing, normalization, and validation for schedule HTTP endpoints.

use serde_json::{Value, json};

use crate::{Change, text};

/// Minimum runner polling interval in milliseconds.
pub const MIN_POLL_INTERVAL_MS: u64 = 50;

/// Validated payload for `POST /agent-schedules`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CreateInput {
    pub session: String,
    pub name: String,
    pub cron: String,
    pub prompt: String,
    pub enabled: bool,
}

/// Validated payload for `POST /agent-schedules/toggle`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToggleInput {
    pub schedule_id: String,
    pub enabled: bool,
}

/// Owned partial update parsed from `PATCH /schedules/{id}`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct PatchInput {
    pub enabled: Option<bool>,
    pub name: Option<String>,
    pub cron: Option<String>,
    pub prompt: Option<String>,
}

impl PatchInput {
    /// Borrows this owned patch as a [`Change`] for [`crate::Schedules::update`].
    pub fn as_change(&self) -> Change<'_> {
        Change {
            enabled: self.enabled,
            name: self.name.as_deref(),
            cron: self.cron.as_deref(),
            prompt: self.prompt.as_deref(),
        }
    }
}

/// Parses raw JSON request bytes as an object (empty body counts as `{}`).
pub fn parse_json_object(bytes: &[u8]) -> Result<Value, &'static str> {
    let said = if bytes.is_empty() {
        json!({})
    } else {
        serde_json::from_slice(bytes).unwrap_or(Value::Null)
    };
    if said.is_object() {
        Ok(said)
    } else {
        Err("bad json")
    }
}

/// Normalizes `(session, agent_id)` query filters for `GET /agent-schedules`.
pub fn normalize_list_filter(session: Option<&str>, agent_id: Option<&str>) -> (String, String) {
    (
        text::strip(session.unwrap_or("")).to_string(),
        text::strip(agent_id.unwrap_or("")).to_string(),
    )
}

/// Parses and validates `POST /agent-schedules`.
pub fn parse_create(bytes: &[u8]) -> Result<CreateInput, &'static str> {
    let said = parse_json_object(bytes)?;
    let cron = match text::field_text(&said, "cron_expression") {
        empty if empty.is_empty() => text::field_text(&said, "cron"),
        given => given,
    };
    let session = text::field_text(&said, "session");
    let name = text::field_text(&said, "name");
    let prompt = text::field_text(&said, "prompt");
    if [&session, &name, &cron, &prompt]
        .iter()
        .any(|given| given.is_empty())
    {
        return Err("session, name, cron_expression, and prompt are required");
    }
    let enabled = said.get("enabled").is_none_or(text::truthy);
    Ok(CreateInput {
        session,
        name,
        cron,
        prompt,
        enabled,
    })
}

/// Parses and validates `POST /agent-schedules/toggle`.
pub fn parse_toggle(bytes: &[u8]) -> Result<ToggleInput, &'static str> {
    let said = parse_json_object(bytes)?;
    let schedule_id = text::field_text(&said, "schedule_id");
    let Some(enabled) = said["enabled"].as_bool() else {
        return Err("schedule_id and enabled boolean required");
    };
    if schedule_id.is_empty() {
        return Err("schedule_id and enabled boolean required");
    }
    Ok(ToggleInput {
        schedule_id,
        enabled,
    })
}

/// Parses and validates `POST /agent-schedules/delete`.
pub fn parse_delete_id(bytes: &[u8]) -> Result<String, &'static str> {
    let said = parse_json_object(bytes)?;
    let schedule_id = text::field_text(&said, "schedule_id");
    if schedule_id.is_empty() {
        return Err("schedule_id required");
    }
    Ok(schedule_id)
}

/// Parses `PATCH /schedules/{id}` body into a [`PatchInput`].
pub fn parse_patch(bytes: &[u8]) -> Result<PatchInput, &'static str> {
    let said = parse_json_object(bytes)?;
    let given = |key: &str| text::truthy(&said[key]).then(|| text::field_text(&said, key));
    let name = given("name");
    let prompt = given("prompt");
    let cron = given("cron_expression").or_else(|| given("cron"));
    Ok(PatchInput {
        enabled: said["enabled"].as_bool(),
        name,
        cron,
        prompt,
    })
}

/// Trims leading/trailing slashes from wildcard `/schedules/{*schedule_id}` paths.
pub fn normalize_path_id(path: &str) -> &str {
    path.trim_matches('/')
}

/// Clamps runner polling intervals to at least [`MIN_POLL_INTERVAL_MS`].
pub fn clamp_poll_interval_ms(configured_ms: u64) -> u64 {
    configured_ms.max(MIN_POLL_INTERVAL_MS)
}
