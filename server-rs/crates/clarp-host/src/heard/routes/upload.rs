//! A managed upload has one destination, even when the client still
//! remembers an engine from an earlier installation.
use super::*;
use crate::edge::{Presented, Principal};
use crate::voice::organization::{self, Endpoint, Route};
use axum::body::Bytes;
use http::request::Parts;

pub(super) enum Upload {
    Central(Endpoint),
    Local { model: String, language: String },
}

use clarp_kernel::voice_profile::local_input as local;

pub(super) fn plan(
    app: &App,
    directory: &Directory,
    parts: &Parts,
    session: &str,
    requested: &str,
    in_call: bool,
) -> Result<Option<Upload>, Told> {
    let member = directory.named(session);
    let route = app.mouth.speech_route(member.map(|m| &m.record));
    if matches!(route, Route::Personal) {
        return Ok(None);
    }
    let named = header_text(&parts.headers, NAMED_CHAT);
    if (!named.trim().is_empty() && directory.named(named.trim()).is_none())
        || (!session.is_empty() && member.is_none())
    {
        return Err(refuse(
            StatusCode::NOT_FOUND,
            "unknown transcription session",
        ));
    }
    let presented = parts
        .extensions
        .get::<Presented>()
        .copied()
        .unwrap_or(Presented::Nowhere);
    if !parts
        .extensions
        .get::<Principal>()
        .is_some_and(|principal| {
            crate::voice::central::allowed(principal, presented, &parts.headers)
        })
    {
        return Err(refuse(StatusCode::FORBIDDEN, "full device bearer required"));
    }

    let (own, language) = spoken_to(directory, member, &app.ears.language);
    let call = in_call.then(|| call::policy(app, directory));
    if call.as_ref().is_some_and(|policy| !policy.error.is_empty()) {
        return Err(refuse(StatusCode::CONFLICT, "call policy invalid"));
    }
    // The startup default is called "local" even without a worker.
    // Only explicit local selections and policy restrictions override the Org.
    let selected = [
        call.as_ref()
            .and_then(|policy| policy.engines.first())
            .map(String::as_str),
        own.first().map(String::as_str),
        Some(requested),
        directory.setting(ENGINE_KEY),
    ]
    .into_iter()
    .flatten()
    .find(|name| local(name));
    if selected.is_some() || matches!(route, Route::LocalOnly) {
        let default = app
            .ears
            .own_id()
            .ok_or_else(|| refuse(StatusCode::CONFLICT, CLOUD_EARS_OFF))?;
        let model = selected
            .filter(|name| *name != "local")
            .unwrap_or(&default)
            .to_owned();
        return Ok(Some(Upload::Local { model, language }));
    }
    match route {
        Route::Managed(endpoint) => Ok(Some(Upload::Central(endpoint))),
        _ => Err(refuse(
            StatusCode::SERVICE_UNAVAILABLE,
            "organization speech unavailable",
        )),
    }
}

impl Upload {
    pub(super) async fn hear(
        self,
        app: &App,
        audio: &Bytes,
        kind: &str,
    ) -> Result<(Heard, Value), Told> {
        let (said, engine) = match self {
            Self::Central(endpoint) => {
                let said = endpoint
                    .transcribe(audio.clone(), kind.to_owned())
                    .await
                    .map_err(|status| refuse(status, "organization transcription failed"))?;
                (said, organization::ENGINE.to_owned())
            }
            Self::Local { model, language } => {
                let (result, _) =
                    chat_attempt(app, &app.ears, &model, &language, "", (audio, kind), false).await;
                (result.map_err(AttemptError::told)?, model)
            }
        };
        Ok((said, json!({"effective_engine":engine})))
    }
}

/// Reflect the effective upload route without overwriting the user's saved
/// provider choices. A managed upload uses device end-of-speech detection.
pub(super) fn project(app: &App, directory: &Directory, value: &mut Value) {
    let route = app.mouth.speech_route(None);
    if matches!(route, Route::Personal) {
        return;
    }
    let managed =
        matches!(route, Route::Managed(_)) && !directory.setting(ENGINE_KEY).is_some_and(local);
    let engine = if managed {
        organization::ENGINE
    } else {
        "local"
    };
    let Value::Array(mut models) = value["models"].take() else {
        return;
    };
    models.retain(|row| row["weight"] != "cloud");
    if managed {
        models.push(json!({
            "id":engine, "name":"Organization speech", "provider":organization::PROVIDER,
            "model":"transcribe", "weight":"cloud", "available":true,
            "credential":"", "turn_detection":"native", "biasing":"none"
        }));
    }
    if value.get("default_model").is_some() {
        value["available"] = json!(!models.is_empty());
        if managed {
            value["default_model"] = json!(engine);
        }
    } else {
        value["providers"] = json!([{
            "id":organization::PROVIDER, "name":"Organization speech", "kind":"cloud",
            "available":managed, "credential":"", "turn_detection":"native"
        }]);
        value["provider_turn_taking_available"] = json!(false);
        value["live_streaming"] = json!(false);
    }
    value["models"] = Value::Array(models);
    value["engine"] = json!(engine);
    value["turn_taking"] = json!("native");
    value["live_streaming_enabled"] = json!(false);
    value["live_streaming_supported"] = json!(false);
    value["live_streaming_engine"] = Value::Null;
}
