//! Pure request validation for creating and mutating meetings.

use serde_json::Value;

use crate::floor::FloorAction;
use crate::roster::MAX_PARTICIPANTS;

/// Maximum allowed length (in Unicode scalar values) for a meeting topic.
pub const MAX_TOPIC_CHARS: usize = 160;

/// Validation error emitted for malformed meeting requests.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MeetingValidationError {
    pub status: u16,
    pub message: String,
}

impl MeetingValidationError {
    pub fn bad_request(message: impl Into<String>) -> Self {
        Self {
            status: 400,
            message: message.into(),
        }
    }
}

/// Validated create-meeting request payload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CreateMeetingRequest {
    pub topic: String,
    pub participants: Vec<String>,
    pub principal: String,
    pub request_id: String,
}

/// Validated meeting action payload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MeetingActionRequest {
    pub action: FloorAction,
    pub meeting_id: String,
    pub target_agent: String,
    pub principal: String,
}

/// Normalizes and bounds a meeting topic string.
pub fn validate_topic(raw: &str) -> Result<String, MeetingValidationError> {
    let trimmed = raw.trim();
    if trimmed.chars().count() > MAX_TOPIC_CHARS {
        return Err(MeetingValidationError::bad_request(format!(
            "topic exceeds {MAX_TOPIC_CHARS} characters"
        )));
    }
    Ok(trimmed.to_string())
}

/// Validates a non-empty, bounded participant list of non-blank agent names.
pub fn validate_participant_list(raw: &[String]) -> Result<Vec<String>, MeetingValidationError> {
    let mut normalized = Vec::with_capacity(raw.len());
    for entry in raw {
        let trimmed = entry.trim();
        if trimmed.is_empty() {
            return Err(MeetingValidationError::bad_request(
                "participant name must not be blank",
            ));
        }
        if !normalized.iter().any(|seen: &String| seen == trimmed) {
            normalized.push(trimmed.to_string());
        }
    }
    if normalized.is_empty() {
        return Err(MeetingValidationError::bad_request(
            "at least one participant is required",
        ));
    }
    if normalized.len() > MAX_PARTICIPANTS {
        return Err(MeetingValidationError::bad_request(format!(
            "at most {MAX_PARTICIPANTS} participants are allowed"
        )));
    }
    Ok(normalized)
}

/// Validates a JSON create-meeting request object.
pub fn validate_create_meeting(body: &Value) -> Result<CreateMeetingRequest, MeetingValidationError> {
    if !body.is_object() {
        return Err(MeetingValidationError::bad_request(
            "json object required",
        ));
    }
    let Some(raw_list) = body.get("agents").and_then(Value::as_array) else {
        return Err(MeetingValidationError::bad_request(
            "agents must be a list",
        ));
    };
    let raw_names: Vec<String> = raw_list
        .iter()
        .map(|entry| entry.as_str().unwrap_or("").to_string())
        .collect();
    let participants = validate_participant_list(&raw_names)?;
    let topic = validate_topic(body.get("topic").and_then(Value::as_str).unwrap_or(""))?;
    Ok(CreateMeetingRequest {
        topic,
        participants,
        principal: body
            .get("principal")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_string(),
        request_id: body
            .get("request_id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_string(),
    })
}

/// Validates a JSON meeting action request (`add`, `remove`, `hold`, `resume`, `switch`,
/// `transfer`, `end`, `route_speech`).
pub fn validate_meeting_action(
    action_name: &str,
    body: &Value,
) -> Result<MeetingActionRequest, MeetingValidationError> {
    let action = FloorAction::parse(action_name)
        .ok_or_else(|| MeetingValidationError::bad_request("unknown meeting action"))?;
    if !body.is_object() {
        return Err(MeetingValidationError::bad_request(
            "json object required",
        ));
    }
    let target_agent = body
        .get("agent")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    if action != FloorAction::End && target_agent.is_empty() {
        return Err(MeetingValidationError::bad_request("agent is required"));
    }
    Ok(MeetingActionRequest {
        action,
        meeting_id: body
            .get("meeting_id")
            .or_else(|| body.get("call_id"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_string(),
        target_agent,
        principal: body
            .get("principal")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_string(),
    })
}
