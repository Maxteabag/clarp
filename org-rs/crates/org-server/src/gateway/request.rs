//! The lane supplies data and generation settings. The organization controls
//! authorization, target, model and prices.
use super::{access::Call, Service};
use axum::body::{to_bytes, Body, Bytes};
use http::{header, HeaderMap, HeaderValue, StatusCode};
use org_core::{ApiError, PinnedOutboundTarget};
use reqwest::RequestBuilder;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::time::Duration;

const AUDIO_LIMIT: usize = 32 * 1024 * 1024;
const JSON_LIMIT: usize = 8 * 1024 * 1024;

fn invalid() -> ApiError {
    ApiError::bad_request("invalid_request", "Invalid gateway request")
}

fn unsupported() -> ApiError {
    ApiError::new(
        StatusCode::UNSUPPORTED_MEDIA_TYPE,
        "unsupported_media_type",
        "Unsupported gateway media type",
    )
}

pub(super) fn media_type(headers: &HeaderMap) -> Option<String> {
    let mut values = headers.get_all(header::CONTENT_TYPE).iter();
    let raw = values.next()?.to_str().ok()?;
    if values.next().is_some()
        || raw.contains(',')
        || headers.contains_key(header::CONTENT_ENCODING)
    {
        return None;
    }
    Some(raw.split(';').next()?.trim().to_ascii_lowercase())
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Speech {
    input: String,
    voice: String,
    model: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    language: Option<String>,
    response_format: String,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct StreamOptions {
    #[serde(default)]
    include_usage: bool,
}

#[derive(Serialize, Deserialize)]
pub(super) struct Chat {
    model: String,
    messages: Vec<Value>,
    #[serde(default)]
    stream: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    stream_options: Option<StreamOptions>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reasoning_effort: Option<String>,
    #[serde(flatten)]
    options: std::collections::BTreeMap<String, Value>,
}

impl Chat {
    fn valid(&self) -> bool {
        if self.model.trim().is_empty()
            || self.messages.is_empty()
            || !matches!(
                self.reasoning_effort.as_deref(),
                None | Some("low" | "medium" | "high")
            )
        {
            return false;
        }
        // This tariff is for text and function calls only. Do not let a
        // second modality or a provider-specific routing control through.
        let text = |part: &Value| part["type"] == "text" && part["text"].is_string();
        self.messages.iter().all(|message| {
            message["role"].is_string()
                && match &message["content"] {
                    Value::Null | Value::String(_) => true,
                    Value::Array(parts) => parts.iter().all(text),
                    _ => false,
                }
                && message.get("audio").is_none()
        }) && self.options.iter().all(|(key, value)| match key.as_str() {
            "tools" => value.as_array().is_some_and(|tools| {
                tools
                    .iter()
                    .all(|t| t["type"] == "function" && t["function"].is_object())
            }),
            "tool_choice"
            | "parallel_tool_calls"
            | "max_tokens"
            | "max_completion_tokens"
            | "temperature"
            | "top_p"
            | "response_format"
            | "stop" => true,
            _ => false,
        })
    }
}

pub(super) enum Incoming {
    Clip(HeaderValue, Bytes),
    Speech(Speech),
    Chat(Chat),
}

impl Incoming {
    pub async fn read(service: Service, headers: &HeaderMap, body: Body) -> Result<Self, ApiError> {
        let media = media_type(headers).ok_or_else(unsupported)?;
        let limit = if service == Service::Stt {
            let subtype = media.strip_prefix("audio/").ok_or_else(unsupported)?;
            if subtype.is_empty()
                || !subtype
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b".+-_".contains(&b))
            {
                return Err(unsupported());
            }
            AUDIO_LIMIT
        } else {
            if media != "application/json" {
                return Err(unsupported());
            }
            JSON_LIMIT
        };
        let bytes = to_bytes(body, limit).await.map_err(|_| {
            ApiError::new(
                StatusCode::PAYLOAD_TOO_LARGE,
                "invalid_body",
                "Cannot read gateway body",
            )
        })?;
        if bytes.is_empty() {
            return Err(invalid());
        }
        match service {
            Service::Stt => Ok(Self::Clip(headers[header::CONTENT_TYPE].clone(), bytes)),
            Service::Tts => {
                let speech: Speech = serde_json::from_slice(&bytes).map_err(|_| invalid())?;
                if speech.input.trim().is_empty()
                    || speech.voice.trim().is_empty()
                    || speech.model.trim().is_empty()
                    || speech.response_format != "mp3"
                {
                    return Err(invalid());
                }
                Ok(Self::Speech(speech))
            }
            Service::Chat => {
                let mut chat: Chat = serde_json::from_slice(&bytes).map_err(|_| invalid())?;
                if !chat.valid() {
                    return Err(invalid());
                }
                chat.stream_options = chat.stream.then_some(StreamOptions {
                    include_usage: true,
                });
                Ok(Self::Chat(chat))
            }
        }
    }

    pub fn profile(&self) -> &str {
        match self {
            Self::Chat(chat) => &chat.model,
            _ => "",
        }
    }

    pub fn effort(&self) -> bool {
        matches!(self, Self::Chat(chat) if chat.reasoning_effort.is_some())
    }

    pub fn streaming(&self) -> bool {
        matches!(self, Self::Chat(chat) if chat.stream)
    }

    pub fn upstream(self, target: PinnedOutboundTarget, call: &Call) -> RequestBuilder {
        let request = target
            .client
            .post(target.url)
            .timeout(Duration::from_secs(120))
            .header(header::AUTHORIZATION, call.credential.0.clone());
        match self {
            Self::Clip(media, bytes) => request
                .header(header::CONTENT_TYPE, media)
                .header(header::ACCEPT, "application/json")
                .body(bytes),
            Self::Speech(mut speech) => {
                speech.model.clone_from(&call.adapter.model);
                request.header(header::ACCEPT, "audio/mpeg").json(&speech)
            }
            Self::Chat(mut chat) => {
                chat.model.clone_from(&call.adapter.model);
                let accept = if chat.stream {
                    "text/event-stream"
                } else {
                    "application/json"
                };
                request.header(header::ACCEPT, accept).json(&chat)
            }
        }
    }
}
