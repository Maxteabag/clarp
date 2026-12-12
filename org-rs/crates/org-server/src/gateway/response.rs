use super::access::Call;
use super::meter::{ChatUsage, Units};
use super::{bad_upstream, request::media_type, stream, Service};
use axum::response::{IntoResponse, Response};
use axum::Json;
use http::{header, HeaderMap, StatusCode};
use org_core::ApiError;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::sync::Arc;

const JSON_LIMIT: usize = 8 * 1024 * 1024;
const MP3_LIMIT: usize = 32 * 1024 * 1024;

#[derive(Deserialize)]
struct Transcription {
    text: String,
    usage: Duration,
    error: Option<serde::de::IgnoredAny>,
}

#[derive(Deserialize)]
struct Duration {
    duration_ms: i64,
}

// Keep standard completion and function-call fields. Discard provider-only
// transport metadata, debug fields, error bodies and upstream model names.
#[derive(Deserialize, Serialize)]
pub(super) struct Completion {
    #[serde(skip_serializing_if = "Option::is_none")]
    id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    object: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    created: Option<u64>,
    #[serde(default)]
    model: String,
    #[serde(default)]
    pub choices: Vec<Value>,
    pub usage: Option<ChatUsage>,
    #[serde(skip_serializing)]
    error: Option<serde::de::IgnoredAny>,
}

impl Completion {
    pub fn parse(bytes: &[u8], call: &Call) -> Result<Self, ApiError> {
        let mut completion: Self = serde_json::from_slice(bytes).map_err(|_| bad_upstream())?;
        if completion.error.is_some()
            || (completion.choices.is_empty() && completion.usage.is_none())
        {
            return Err(bad_upstream());
        }
        completion.model.clone_from(&call.adapter.profile);
        Ok(completion)
    }

    pub fn encoded(&self, call: &Call) -> Result<String, ApiError> {
        let data = serde_json::to_string(self).map_err(|_| bad_upstream())?;
        if call.contains_secret(&data) {
            return Err(bad_upstream());
        }
        Ok(data)
    }
}

async fn read(mut upstream: reqwest::Response, limit: usize) -> Result<Vec<u8>, ApiError> {
    if upstream
        .content_length()
        .is_some_and(|len| len > limit as u64)
    {
        return Err(bad_upstream());
    }
    let mut buf = Vec::new();
    while let Some(chunk) = upstream.chunk().await.map_err(|_| bad_upstream())? {
        if chunk.len() > limit - buf.len() {
            return Err(bad_upstream());
        }
        buf.extend_from_slice(&chunk);
    }
    if buf.is_empty() {
        return Err(bad_upstream());
    }
    Ok(buf)
}

fn characters(headers: &HeaderMap) -> Option<Units> {
    let mut counts = headers.get_all("x-pod-billable-characters").iter();
    let value = counts.next()?.to_str().ok()?;
    if counts.next().is_some() || !value.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    Units::speech(value.parse().ok()?)
}

pub(super) async fn forward(
    upstream: reqwest::Response,
    call: Arc<Call>,
    streaming: bool,
) -> Result<Response, ApiError> {
    if upstream.status() != StatusCode::OK {
        return Err(bad_upstream());
    }
    let media = media_type(upstream.headers()).ok_or_else(bad_upstream)?;
    let response = match (call.service(), media.as_str()) {
        (Service::Stt, "application/json") => {
            let bytes = read(upstream, JSON_LIMIT).await?;
            let report: Transcription =
                serde_json::from_slice(&bytes).map_err(|_| bad_upstream())?;
            if report.error.is_some() {
                return Err(bad_upstream());
            }
            call.settle(Units::speech(report.usage.duration_ms).ok_or_else(bad_upstream)?)
                .await?;
            if call.contains_secret(&report.text) {
                return Err(bad_upstream());
            }
            Json(json!({"text":report.text})).into_response()
        }
        (Service::Tts, "audio/mpeg") => {
            // The header is the final charge, even if delivery of the file fails.
            call.settle(characters(upstream.headers()).ok_or_else(bad_upstream)?)
                .await?;
            let audio = read(upstream, MP3_LIMIT).await?;
            if call.contains_secret_bytes(&audio) {
                return Err(bad_upstream());
            }
            ([(header::CONTENT_TYPE, "audio/mpeg")], audio).into_response()
        }
        (Service::Chat, "application/json") => {
            let completion = Completion::parse(&read(upstream, JSON_LIMIT).await?, &call)?;
            let units = completion
                .usage
                .and_then(ChatUsage::units)
                .ok_or_else(bad_upstream)?;
            call.settle(units).await?;
            if completion.choices.is_empty() {
                return Err(bad_upstream());
            }
            (
                [(header::CONTENT_TYPE, "application/json")],
                completion.encoded(&call)?,
            )
                .into_response()
        }
        (Service::Chat, "text/event-stream") if streaming => {
            return Ok(stream::response(upstream, call));
        }
        _ => return Err(bad_upstream()),
    };
    call.check(false).await?;
    Ok(response)
}
