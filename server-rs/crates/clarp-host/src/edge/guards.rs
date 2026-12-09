use axum::Json;
use axum::extract::{DefaultBodyLimit, Extension, MatchedPath, Request, State};
use axum::http::{HeaderValue, Method, StatusCode, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use clarp_kernel::{python, request_body};
use serde::Deserialize;
use serde_json::json;

use crate::tools::{self, ToolAnswer, ToolCall};

use super::{ApiError, App, Principal};

/// The controls of a chat, by their paths: what is asked of an agent a person speaks to.
const CHAT_CONTROLS: [&str; 24] = [
    "/send",
    "/turn-retry",
    "/stop",
    "/select",
    "/focus",
    "/compact",
    "/repair-slot",
    "/agent-voice",
    "/agent-llm",
    "/agent-mcp",
    "/agent-provider",
    "/agent-heartbeat",
    "/agent-archive",
    "/agent-mute",
    "/agent-snooze",
    "/agent-rename",
    "/agent-assign",
    "/agent-portraits",
    "/agent-portrait-generation",
    "/agent-schedules",
    "/agent-goal",
    "/agent-goal/pause",
    "/agent-goal/resume",
    "/agent-goal/clear",
];

fn body_refusal(status: StatusCode, message: &str, close: bool) -> Response {
    let mut response = (status, Json(json!({"error":message}))).into_response();
    if close {
        response
            .headers_mut()
            .insert(header::CONNECTION, HeaderValue::from_static("close"));
    }
    response
}

pub(crate) fn too_large(close: bool) -> Response {
    body_refusal(
        StatusCode::PAYLOAD_TOO_LARGE,
        request_body::TOO_LARGE,
        close,
    )
}

/// This listener speaks HTTP/1. A transfer-coded request has no declared
/// size to admit before reading. Refuse it even when the route needs no body.
pub(super) async fn declared_framing(request: Request, next: Next) -> Response {
    if request.headers().contains_key(header::TRANSFER_ENCODING) {
        return body_refusal(StatusCode::BAD_REQUEST, "bad json", true);
    }
    next.run(request).await
}

pub(super) async fn json_body(request: Request, next: Next) -> Response {
    use tower::{Layer, ServiceExt};
    let path = request.uri().path();
    let Some(limit) = request_body::limit(request.method().as_str(), path) else {
        return next.run(request).await;
    };
    let Some(value) = request.headers().get(header::CONTENT_LENGTH) else {
        // Python's JSON reader treats a missing length as an empty object.
        // Never consume bytes that have no admitted length.
        let (parts, _) = request.into_parts();
        return next
            .run(Request::from_parts(parts, axum::body::Body::from("{}")))
            .await;
    };
    let Some(length) = value.to_str().ok().and_then(|s| s.parse::<u64>().ok()) else {
        return body_refusal(StatusCode::BAD_REQUEST, "bad json", true);
    };
    // A malformed query may be part of the raw path. Log only the router's own route.
    let family = |request: &Request| {
        request.extensions().get::<MatchedPath>().map_or_else(
            || "/unmatched".to_owned(),
            |route| request_body::family(route.as_str()),
        )
    };
    match request_body::admission(length, limit) {
        request_body::Admission::Refuse { close } => {
            eprintln!(
                "requestBodyTooLarge family={} bytes={length}",
                family(&request)
            );
            if close {
                return too_large(true);
            }
            // Drain small refusals so an HTTP/1 client can receive the answer
            // and reuse the connection. Never attempt to parse discarded bytes.
            let complete = axum::body::to_bytes(request.into_body(), length as usize)
                .await
                .is_ok_and(|b| b.len() as u64 == length);
            return too_large(!complete);
        }
        request_body::Admission::LogLarge => {
            eprintln!(
                "requestBodyLarge family={} bytes={length}",
                family(&request)
            )
        }
        request_body::Admission::Accept => {}
    }
    // Downstream Bytes and Json extractors receive the admitted body under
    // the same cap, including a control inspected by the janitor middleware.
    DefaultBodyLimit::max(limit)
        .layer(next)
        .oneshot(request)
        .await
        .unwrap_or_else(|never| match never {})
}

/// A janitor is looked at and not spoken to: a control of a chat that names one, by its
/// session or its id, is refused in the Python Host's word and words, whatever it asks
/// (`server.py`, `_reject_janitor_control`). So is the removal of a janitor as an agent.
/// Anything else goes on as it came.
pub(super) async fn looked_at_only(State(app): State<App>, request: Request, next: Next) -> Response {
    let refused = || {
        let told = json!({
            "error": "Janitors are inspection-only. Use their Pause or Configure controls.",
            "code": "janitor_inspection_only",
        });
        (StatusCode::FORBIDDEN, Json(told)).into_response()
    };
    let is_janitor = |named: &str| {
        let named = python::strip(named);
        !named.is_empty() && app.fleet.directory().janitor(named).is_some()
    };
    let path = request.uri().path().to_string();
    if request.method() == Method::DELETE
        && let Some(named) = path.strip_prefix("/agents/")
    {
        let named = percent_decoded(named);
        if is_janitor(named.trim_matches('/')) {
            return refused();
        }
        return next.run(request).await;
    }
    if request.method() != Method::POST || !CHAT_CONTROLS.contains(&path.as_str()) {
        return next.run(request).await;
    }
    let (parts, body) = request.into_parts();
    let Ok(bytes) = axum::body::to_bytes(body, request_body::JSON_LIMIT).await else {
        return too_large(true);
    };
    // Extract only `session` / `replace_sid` without allocating a full `Value` tree for large
    // message bodies (such as attachments or long prompts).
    struct OptStr(Option<String>);
    impl<'de> serde::Deserialize<'de> for OptStr {
        fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
            struct V;
            impl<'de> serde::de::Visitor<'de> for V {
                type Value = Option<String>;
                fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                    f.write_str("any json value")
                }
                fn visit_str<E: serde::de::Error>(self, v: &str) -> Result<Self::Value, E> {
                    Ok(Some(v.to_owned()))
                }
                fn visit_string<E: serde::de::Error>(self, v: String) -> Result<Self::Value, E> {
                    Ok(Some(v))
                }
                fn visit_bool<E: serde::de::Error>(self, _: bool) -> Result<Self::Value, E> {
                    Ok(None)
                }
                fn visit_i64<E: serde::de::Error>(self, _: i64) -> Result<Self::Value, E> {
                    Ok(None)
                }
                fn visit_u64<E: serde::de::Error>(self, _: u64) -> Result<Self::Value, E> {
                    Ok(None)
                }
                fn visit_f64<E: serde::de::Error>(self, _: f64) -> Result<Self::Value, E> {
                    Ok(None)
                }
                fn visit_none<E: serde::de::Error>(self) -> Result<Self::Value, E> {
                    Ok(None)
                }
                fn visit_unit<E: serde::de::Error>(self) -> Result<Self::Value, E> {
                    Ok(None)
                }
                fn visit_seq<A: serde::de::SeqAccess<'de>>(
                    self,
                    mut seq: A,
                ) -> Result<Self::Value, A::Error> {
                    while seq.next_element::<serde::de::IgnoredAny>()?.is_some() {}
                    Ok(None)
                }
                fn visit_map<A: serde::de::MapAccess<'de>>(
                    self,
                    mut map: A,
                ) -> Result<Self::Value, A::Error> {
                    while map
                        .next_entry::<serde::de::IgnoredAny, serde::de::IgnoredAny>()?
                        .is_some()
                    {}
                    Ok(None)
                }
            }
            deserializer.deserialize_any(V).map(OptStr)
        }
    }
    #[derive(Default, Deserialize)]
    struct ControlPeek {
        #[serde(default)]
        session: Option<OptStr>,
        #[serde(default)]
        replace_sid: Option<OptStr>,
    }
    let peek: ControlPeek = serde_json::from_slice(&bytes).unwrap_or_default();
    let session = peek
        .session
        .and_then(|v| v.0)
        .filter(|text| !text.is_empty());
    let replace_sid = peek
        .replace_sid
        .and_then(|v| v.0)
        .filter(|text| !text.is_empty());
    if session
        .as_deref()
        .or(replace_sid.as_deref())
        .is_some_and(is_janitor)
    {
        return refused();
    }
    let request = Request::from_parts(parts, axum::body::Body::from(bytes));
    next.run(request).await
}

/// A part of a path as it was meant: `%41` is `A`. What is no such sign stays as it is.
fn percent_decoded(part: &str) -> String {
    let bytes = part.as_bytes();
    let (mut out, mut at) = (Vec::with_capacity(bytes.len()), 0);
    while at < bytes.len() {
        let hex = bytes
            .get(at + 1..at + 3)
            .and_then(|hex| std::str::from_utf8(hex).ok());
        let sign = hex.and_then(|hex| u8::from_str_radix(hex, 16).ok());
        match (bytes[at], sign) {
            (b'%', Some(sign)) => {
                out.push(sign);
                at += 3;
            }
            (other, _) => {
                out.push(other);
                at += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

pub(crate) async fn no_route() -> ApiError {
    ApiError::plain(StatusCode::NOT_FOUND, "not found")
}

// ---- who may ask: `edge/auth.rs` ----

// ---- who the Host is: `edge/server_info.rs` ----

// ---- who its agents are: `edge/agents.rs`; making one: `edge/make_agent.rs` ----

// ---- a conversation: `edge/conversation.rs` ----

// ---- the commands: `edge/commands.rs` ----

// ---- background jobs, and the agents' own tools ----------------------------------------------

pub(super) fn has_owner_token(app: &App, principal: &Principal) -> bool {
    matches!(principal, Principal::Administrator) && !app.config.auth_token.is_empty()
}

/// An agent's own tool, calling its Host.
pub(super) async fn run_tool(
    State(app): State<App>,
    Extension(principal): Extension<Principal>,
    seen: Option<Extension<crate::owner_token_log::Seen>>,
    Json(call): Json<ToolCall>,
) -> Json<ToolAnswer> {
    let owner_token = has_owner_token(&app, &principal);
    if let Some(Extension(seen)) = seen {
        let turn = call
            .env
            .get(crate::turn_identity::TURN_ENV)
            .is_some_and(|token| !token.trim().is_empty());
        if let Some(line) = crate::owner_token_log::tool_line(seen, &call, turn) {
            eprintln!("{line}");
        }
    }
    let caller_scope = match &principal {
        Principal::Administrator => "admin",
        Principal::Device { device_id, .. } => device_id.as_str(),
        Principal::Tools => "tools",
    };
    let turn_scope = call
        .env
        .get(crate::turn_identity::TURN_ENV)
        .map_or("", String::as_str);
    let scope = format!("{caller_scope}:{owner_token}:{}:{turn_scope}", call.tool);
    Json(
        app.tool_calls
            .run_idempotent(&scope, call.call_id.as_deref(), || {
                tools::run(&app, &call, owner_token)
            })
            .await,
    )
}

// ---- the stream of events: `edge/events.rs` ----

