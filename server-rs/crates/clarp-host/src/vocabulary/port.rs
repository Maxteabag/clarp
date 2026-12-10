//! SOLID port trait and concrete `App` adapter for the Vocabulary & Judgments HTTP router.

use axum::http::StatusCode;
use clarp_vocabulary::judge as judge_domain;
use futures_util::future::BoxFuture;
use serde_json::{Value, json};

use super::{audio, compile, judge};
use crate::edge::{ApiError, App};

/// Narrow port backing `/vocab/*`, `/judgments/settings`, and `/transcription-audio`.
pub trait VocabularyPort: Clone + Send + Sync + 'static {
    fn perform(
        &self,
        action: String,
        data: Value,
        write: bool,
    ) -> BoxFuture<'_, Result<Value, ApiError>>;

    fn preview(
        &self,
        session: String,
        model: String,
        delegated: bool,
    ) -> BoxFuture<'_, Result<Value, ApiError>>;

    fn judgment_settings(&self) -> BoxFuture<'_, Value>;

    fn update_judgment_settings(
        &self,
        changes: Vec<(String, String)>,
    ) -> BoxFuture<'_, Result<Value, ApiError>>;

    fn load_retained_audio(&self, trace_id: String) -> BoxFuture<'_, Option<(Value, Vec<u8>)>>;
}

impl VocabularyPort for App {
    fn perform(
        &self,
        action: String,
        data: Value,
        write: bool,
    ) -> BoxFuture<'_, Result<Value, ApiError>> {
        Box::pin(async move {
            let root = self.config.data_dir.clone();
            let now = self.clock.now_ms();
            let directory = self.fleet.directory();
            let agent = data["agent_id"].as_str().unwrap_or("").trim();
            let known = directory.members.iter().any(|m| m.record.agent_id == agent);
            let book = &self.ears.vocab;
            let mut value = if !write && matches!(action.as_str(), "runs" | "run") {
                book.report(&self.fleet, &action, &data).await
            } else {
                book.administration(&self.fleet, &action, &data, now, known, write)
                    .await
            }
            .map_err(|(status, why)| ApiError::new(status, why))?;
            if action == "run" {
                let trace = clarp_kernel::vocabulary::book::text(&data["trace_id"]);
                let url = format!("/transcription-audio?trace_id={trace}");
                if tokio::task::spawn_blocking(move || audio::exists(&root, &trace))
                    .await
                    .unwrap_or(false)
                {
                    value["audio_url"] = json!(url);
                }
            }
            Ok(value)
        })
    }

    fn preview(
        &self,
        session: String,
        model: String,
        delegated: bool,
    ) -> BoxFuture<'_, Result<Value, ApiError>> {
        Box::pin(async move {
            compile(self, &session, &model, delegated, None)
                .await
                .map(|(audit, _)| audit)
                .map_err(|(status, why)| ApiError::new(status, why))
        })
    }

    fn judgment_settings(&self) -> BoxFuture<'_, Value> {
        Box::pin(async move {
            judge_domain::build_settings_response(
                judge::status(self),
                judge::provider_availability(self),
            )
        })
    }

    fn update_judgment_settings(
        &self,
        changes: Vec<(String, String)>,
    ) -> BoxFuture<'_, Result<Value, ApiError>> {
        Box::pin(async move {
            self.fleet.set(changes).await?;
            self.ears.judge.record(true, false);
            Ok(json!({
                "ok": true,
                "settings": judge::status(self),
                "available_providers": judge_domain::available_providers(judge::provider_availability(self)),
                "recommended_models": judge_domain::recommended_models()
            }))
        })
    }

    fn load_retained_audio(&self, trace_id: String) -> BoxFuture<'_, Option<(Value, Vec<u8>)>> {
        Box::pin(async move {
            let root = self.config.data_dir.clone();
            tokio::task::spawn_blocking(move || audio::load(&root, &trace_id))
                .await
                .ok()
                .flatten()
        })
    }
}

/// Frames a retained diagnostic audio response with byte-range (`200` / `206` / `416`) support.
pub(super) fn audio_response(
    meta: &Value,
    bytes: Vec<u8>,
    range_header: &str,
) -> Result<axum::response::Response, ApiError> {
    let kind = clarp_vocabulary::audio::clip_content_type(meta);
    let total = bytes.len() as u64;
    let mut response = axum::response::Response::builder().header("accept-ranges", "bytes");
    let part = clarp_kernel::media::byte_range(range_header, total);
    let bytes = axum::body::Bytes::from(bytes);
    let body = match part {
        clarp_kernel::media::Part::Whole => bytes,
        clarp_kernel::media::Part::Bytes { first, last } => {
            response = response
                .status(StatusCode::PARTIAL_CONTENT)
                .header("content-range", format!("bytes {first}-{last}/{total}"));
            bytes.slice(first as usize..=last as usize)
        }
        clarp_kernel::media::Part::Missing => {
            response = response
                .status(StatusCode::RANGE_NOT_SATISFIABLE)
                .header("content-range", format!("bytes */{total}"));
            axum::body::Bytes::new()
        }
    };
    response
        .header("content-type", kind)
        .header("content-length", body.len())
        .header("x-content-type-options", "nosniff")
        .header("content-security-policy", "sandbox; default-src 'none'")
        .header("content-disposition", "attachment")
        .body(axum::body::Body::from(body))
        .map_err(|_| {
            ApiError::new(
                StatusCode::INTERNAL_SERVER_ERROR,
                "retained audio unavailable",
            )
        })
}
