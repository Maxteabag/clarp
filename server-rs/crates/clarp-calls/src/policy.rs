//! Call and ring request parsing, principal authorization, and transcript policies.

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

/// Caller label representing the Host administrator or an internal tool request.
pub const ADMINISTRATOR: &str = "administrator";

/// Refusal message when a limited-scope device attempts a group-call or ring request.
pub const FULL_ONLY_ERROR: &str = "Group calls require full-device authentication";

/// Error code when a live call or ring targets an agent whose cloud speech is disabled.
pub const CLOUD_SPEECH_OFF: &str = "cloud_speech_off";

/// Minimum transcript retention in days for live calls.
pub const TRANSCRIPT_MIN_DAYS: u64 = 1;

/// Maximum transcript retention in days for live calls.
pub const TRANSCRIPT_MAX_DAYS: u64 = 365;

/// Supported `/calls/<action>` mutation verbs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CallAction {
    Add,
    Remove,
    Hold,
    Resume,
    Switch,
    Transfer,
    End,
}

impl CallAction {
    /// All supported call action route names.
    pub const ALL: &'static [&'static str] = &[
        "add", "remove", "hold", "resume", "switch", "transfer", "end",
    ];

    /// Parses an action name into a typed [`CallAction`].
    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "add" => Some(Self::Add),
            "remove" => Some(Self::Remove),
            "hold" => Some(Self::Hold),
            "resume" => Some(Self::Resume),
            "switch" => Some(Self::Switch),
            "transfer" => Some(Self::Transfer),
            "end" => Some(Self::End),
            _ => None,
        }
    }

    /// Canonical wire string for this action.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Add => "add",
            Self::Remove => "remove",
            Self::Hold => "hold",
            Self::Resume => "resume",
            Self::Switch => "switch",
            Self::Transfer => "transfer",
            Self::End => "end",
        }
    }

    /// Whether this action requires an explicit target agent name.
    pub const fn requires_agent(self) -> bool {
        !matches!(self, Self::End)
    }
}

/// Transport-independent principal representation for call authorization.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CallPrincipal<'a> {
    Administrator,
    Tools,
    FullDevice(&'a str),
    LimitedDevice,
}

/// Outcome of resolving a caller principal for call and ring routes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CallerResolution {
    pub caller: String,
    pub via_agent_token: bool,
}

/// Refusal emitted by pure call request or authorization validation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CallRefusal {
    pub status: u16,
    pub error: String,
}

impl CallRefusal {
    pub fn new(status: u16, error: impl Into<String>) -> Self {
        Self {
            status,
            error: error.into(),
        }
    }

    /// JSON body matching the Host's refusal wire envelope.
    pub fn body(&self) -> Value {
        json!({ "ok": false, "error": self.error })
    }
}

/// Resolves who is making a call request. Limited devices are refused with 401.
pub fn resolve_caller(principal: CallPrincipal<'_>) -> Result<CallerResolution, CallRefusal> {
    match principal {
        CallPrincipal::Administrator => Ok(CallerResolution {
            caller: ADMINISTRATOR.to_string(),
            via_agent_token: false,
        }),
        CallPrincipal::Tools => Ok(CallerResolution {
            caller: ADMINISTRATOR.to_string(),
            via_agent_token: true,
        }),
        CallPrincipal::FullDevice(device_id) => Ok(CallerResolution {
            caller: device_id.to_string(),
            via_agent_token: false,
        }),
        CallPrincipal::LimitedDevice => Err(CallRefusal::new(401, FULL_ONLY_ERROR)),
    }
}

/// Parses an HTTP JSON body where an empty payload defaults to `{}` and invalid JSON yields `Null`.
pub fn parse_json_body(bytes: &[u8]) -> Value {
    if bytes.is_empty() {
        return json!({});
    }
    serde_json::from_slice(bytes).unwrap_or(Value::Null)
}

/// Coerces a JSON string or number field into text, yielding an empty string for other types.
pub fn extract_text(said: &Value, key: &str) -> String {
    match &said[key] {
        Value::String(text) => text.clone(),
        Value::Number(number) => number.to_string(),
        _ => String::new(),
    }
}

/// Validated `POST /calls` start payload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StartCallRequest {
    pub agents: Vec<String>,
    pub request_id: String,
    pub principal: String,
    pub by_raw: String,
}

/// Validates a `POST /calls` JSON body.
pub fn validate_start_request(said: &Value) -> Result<StartCallRequest, CallRefusal> {
    if said.get("mode").is_some_and(|mode| mode != "normal") {
        return Err(CallRefusal::new(400, "mode_not_supported_here"));
    }
    let Some(raw_agents) = said["agents"].as_array() else {
        return Err(CallRefusal::new(400, "agents must be a list"));
    };
    let agents = raw_agents
        .iter()
        .map(|agent| match agent {
            Value::String(name) => name.clone(),
            Value::Number(number) => number.to_string(),
            _ => String::new(),
        })
        .collect();
    Ok(StartCallRequest {
        agents,
        request_id: extract_text(said, "request_id"),
        principal: extract_text(said, "principal"),
        by_raw: extract_text(said, "by"),
    })
}

/// Validated `POST /calls/<action>` payload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChangeCallRequest {
    pub call_id: String,
    pub principal: String,
    pub by_raw: String,
    pub agent: String,
}

/// Validates a `POST /calls/<action>` JSON object body.
pub fn validate_change_request(said: &Value) -> Result<ChangeCallRequest, CallRefusal> {
    if !said.is_object() {
        return Err(CallRefusal::new(400, "bad json"));
    }
    Ok(ChangeCallRequest {
        call_id: extract_text(said, "call_id"),
        principal: extract_text(said, "principal"),
        by_raw: extract_text(said, "by"),
        agent: extract_text(said, "agent"),
    })
}

/// Validates the outer request constraints for `POST /calls/live`.
pub fn validate_live_user_call_request(
    caller: &str,
    device_ok: bool,
    said: &Value,
    cloud_speech_off: bool,
) -> Result<(), CallRefusal> {
    if !caller.starts_with("device_") || !device_ok {
        return Err(CallRefusal::new(403, "live_auth"));
    }
    if said.as_object().is_none_or(|fields| fields.len() != 3) {
        return Err(CallRefusal::new(400, "live_request_invalid"));
    }
    if cloud_speech_off {
        return Err(CallRefusal::new(409, CLOUD_SPEECH_OFF));
    }
    Ok(())
}

/// Splits a listen-first opening identifier (`call-open:<ring_id>:<suffix>`) into `(ring_id, suffix)`.
pub fn parse_opening_id(id: &str) -> Option<(&str, &str)> {
    id.strip_prefix("call-open:")?.rsplit_once(':')
}

/// Parses an FCM push device's supported conversation modes JSON array.
pub fn parse_android_modes(provider: &str, raw_modes: &str) -> Option<Vec<String>> {
    if provider != "fcm" {
        return None;
    }
    let modes: Vec<String> = serde_json::from_str(raw_modes).ok()?;
    (!modes.is_empty()).then_some(modes)
}

/// Whether live call transcript persistence is enabled in `live_tools` configuration.
pub fn should_save_transcript(live_tools_config: &Value) -> bool {
    live_tools_config["save_transcript"] == true
}

/// Extracts bounded transcript retention days (`1..=365`) from `live_tools` configuration.
pub fn transcript_keep_days(live_tools_config: &Value) -> Option<u64> {
    live_tools_config["transcript_keep_days"]
        .as_u64()
        .filter(|days| (TRANSCRIPT_MIN_DAYS..=TRANSCRIPT_MAX_DAYS).contains(days))
}
