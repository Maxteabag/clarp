//! Push payload framing helpers, bound-agent redaction previews, and device token validation.

use serde_json::{Map, Value};

use crate::types::{FrameMeta, PushPriority, PushType};

/// Display name used in neutral push banners (persona if non-empty, otherwise session).
pub fn display_name<'a>(persona: &'a str, session: &'a str) -> &'a str {
    if persona.is_empty() { session } else { persona }
}

/// Push preview line for an agent reply: redacts words for bound agents so private content
/// never traverses external push services.
pub fn preview_for_agent(bound: bool, persona: &str, session: &str, said: &str) -> String {
    if bound {
        format!("{} answered", display_name(persona, session))
    } else {
        said.to_string()
    }
}

/// Returns the localization key and argument for a bound agent's reply banner.
pub fn bound_answered_loc_key(
    bound: bool,
    persona: &str,
    session: &str,
) -> Option<(&'static str, String)> {
    bound.then(|| {
        (
            "notify.body.answered",
            display_name(persona, session).to_string(),
        )
    })
}

/// Extracts safe non-word metadata fields from a failed-turn notification payload.
pub fn failed_extra_fields(told: &Value) -> Map<String, Value> {
    let mut extra = Map::new();
    for key in [
        "error_kind",
        "error_code",
        "turn_id",
        "time_ms",
        "primary_action",
    ] {
        if !told[key].is_null() {
            extra.insert(key.to_string(), told[key].clone());
        }
    }
    extra
}

/// Builds APNs/FCM framing metadata (push type, priority, collapse id) for alert vs background jobs.
pub fn frame_meta(is_background: bool, collapse_id: String) -> FrameMeta {
    FrameMeta {
        push_type: if is_background {
            PushType::Background
        } else {
            PushType::Alert
        },
        priority: if is_background {
            PushPriority::Background
        } else {
            PushPriority::Alert
        },
        collapse_id,
    }
}

/// Safe 12-character log prefix for a device push token.
pub fn token_preview(token: &str) -> String {
    token.chars().take(12).collect()
}

/// Validates a push device token by provider (`apns` hex string 32..=512 chars;
/// `fcm` non-empty ASCII token 16..=4096 chars without whitespace).
pub fn validate_device_token(provider: &str, token: &str) -> Result<(), &'static str> {
    let trimmed = token.trim();
    if trimmed.is_empty() {
        return Err("push token is empty");
    }
    if trimmed.len() != token.len() || trimmed.chars().any(char::is_whitespace) {
        return Err("push token must not contain whitespace");
    }
    match provider {
        "apns" | "" => {
            if trimmed.len() < 32 || trimmed.len() > 512 || !trimmed.len().is_multiple_of(2) {
                return Err("apns token length must be an even hex string between 32 and 512 chars");
            }
            if !trimmed.bytes().all(|b| b.is_ascii_hexdigit()) {
                return Err("apns token must be hexadecimal");
            }
            Ok(())
        }
        "fcm" => {
            if trimmed.len() < 16 || trimmed.len() > 4096 {
                return Err("fcm token length must be between 16 and 4096 chars");
            }
            if !trimmed.is_ascii() {
                return Err("fcm token must be ASCII");
            }
            Ok(())
        }
        _ => Err("unsupported push provider"),
    }
}

/// Whether a push registration row is eligible to receive an Android `agent_live_v1` live ring.
pub fn is_live_ring_eligible_row(
    provider: &str,
    platform: &str,
    principal: &str,
    can_receive: bool,
    without: &[String],
    supported_modes_json: &str,
) -> bool {
    provider == "fcm"
        && platform == "android"
        && principal.starts_with("device_")
        && can_receive
        && !without.iter().any(|w| w == principal)
        && serde_json::from_str::<Vec<String>>(supported_modes_json)
            .is_ok_and(|modes| modes.iter().any(|mode| mode == "agent_live_v1"))
}
