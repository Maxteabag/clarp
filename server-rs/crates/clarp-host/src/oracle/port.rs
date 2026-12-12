//! SOLID port trait and concrete `App` adapter for Oracle control-plane routes.

use axum::http::StatusCode;
use clarp_kernel::oracle::{
    self, CONTACT_KEY, ELEVEN_MODEL_KEY, PRIMARY_BACKEND_KEY, PRIMARY_EFFORT_KEY,
    PRIMARY_MODEL_KEY, VOICE_KEY,
};
use futures_util::future::BoxFuture;
use serde_json::{Map, Value};

use super::{
    agents, eleven_realtime_enabled, ensure_internal_primary, keep, managed, primary_config,
    primary_payload, voice_plan, voice_told,
};
use crate::edge::{ApiError, App};
use crate::owner::OwnerFile;

/// Narrow port backing `/oracle/status`, `/oracle/contact`, `/oracle/primary`,
/// and `/oracle/voice-provider`.
pub trait OracleControlPort: Clone + Send + Sync + 'static {
    fn status_payload(&self) -> BoxFuture<'_, Value>;
    fn contact_read(&self) -> BoxFuture<'_, Result<Value, ApiError>>;
    fn contact_choose(&self, named: Value) -> BoxFuture<'_, Result<Value, ApiError>>;
    fn primary_read(&self) -> BoxFuture<'_, Value>;
    fn primary_update(&self, said: Map<String, Value>) -> BoxFuture<'_, Result<Value, ApiError>>;
    fn voice_read(&self) -> BoxFuture<'_, Value>;
    fn voice_choose(
        &self,
        chosen: &'static str,
        model: Option<String>,
    ) -> BoxFuture<'_, Result<Value, ApiError>>;
}

impl OracleControlPort for App {
    fn status_payload(&self) -> BoxFuture<'_, Value> {
        Box::pin(async move {
            let (voice_choice, access) = voice_plan(self, &self.fleet.directory());
            let selected = access.selected(&voice_choice);
            let has_openai_key = matches!(selected, Ok(None)) && self.ears.key("openai").is_some();
            let mut status =
                clarp_oracle::build_status_payload(&clarp_oracle::StatusContractInput {
                    has_openai_key,
                    live_model: self.config.live_model,
                    default_voice: oracle::voice::voice(),
                    voice_choice: &voice_choice,
                });
            if let Ok(Some(_)) = selected {
                let v2 = &mut status["v2"];
                v2["available"] = Value::Bool(true);
                v2["direct_contact_available"] = Value::Bool(true);
                v2["tools"] = Value::Bool(true);
                v2["direct_contact_tools"] = Value::Bool(true);
                v2["direct_contact_context"] = Value::Bool(true);
                v2["text_input"] = Value::Bool(true);
                v2["source"] = voice_choice["gemini"]["source"].clone();
            }
            status
        })
    }

    fn contact_read(&self) -> BoxFuture<'_, Result<Value, ApiError>> {
        Box::pin(async move {
            let _turn = self.oracle.turn.lock().await;
            let directory = self.fleet.directory();
            let kept = directory.setting(CONTACT_KEY).unwrap_or("");
            let (told, let_go) = oracle::contact(kept, &agents(&directory));
            if let_go {
                keep(self, CONTACT_KEY, String::new()).await?;
                let gone = &told.stale;
                eprintln!(
                    "clarp-host: the Oracle's contact is no agent any more oracleContactStale cleared={gone:?}"
                );
            }
            Ok(told.told())
        })
    }

    fn contact_choose(&self, named: Value) -> BoxFuture<'_, Result<Value, ApiError>> {
        Box::pin(async move {
            let _turn = self.oracle.turn.lock().await;
            let directory = self.fleet.directory();
            let chosen = oracle::choose_contact(&named, &agents(&directory));
            let (told, kept) = chosen.map_err(|why| ApiError::new(StatusCode::CONFLICT, why))?;
            keep(self, CONTACT_KEY, kept.unwrap_or_default()).await?;
            let session = Some(told.session.as_str()).filter(|session| !session.is_empty());
            let session = session.unwrap_or("-");
            eprintln!(
                "clarp-host: the Oracle's contact is chosen oracleContactSet session={session}"
            );
            Ok(told.told())
        })
    }

    fn primary_read(&self) -> BoxFuture<'_, Value> {
        Box::pin(async move { primary_payload(&self.fleet.directory()) })
    }

    fn primary_update(&self, said: Map<String, Value>) -> BoxFuture<'_, Result<Value, ApiError>> {
        Box::pin(async move {
            let _turn = self.oracle.turn.lock().await;
            let current = primary_config(&self.fleet.directory());
            let updated = clarp_oracle::validate_primary_update(
                &current,
                &said,
                clarp_backend::canonical_id,
                |b| clarp_backend::by_id(b).is_some(),
                |backend, effort| {
                    clarp_kernel::roster::effort(effort, clarp_backend::efforts(backend))
                },
            )
            .map_err(|err| ApiError::new(StatusCode::BAD_REQUEST, err.message))?;

            self.fleet
                .set(vec![
                    (PRIMARY_BACKEND_KEY.to_string(), updated.backend),
                    (PRIMARY_MODEL_KEY.to_string(), updated.model),
                    (PRIMARY_EFFORT_KEY.to_string(), updated.effort),
                ])
                .await?;

            let has_internal = self.fleet.directory().oracle_internal().is_some();
            if has_internal && let Err(why) = ensure_internal_primary(self).await {
                return Err(ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, why));
            }

            Ok(primary_payload(&self.fleet.directory()))
        })
    }

    fn voice_read(&self) -> BoxFuture<'_, Value> {
        Box::pin(async move { voice_told(self, &self.fleet.directory()) })
    }

    fn voice_choose(
        &self,
        chosen: &'static str,
        model: Option<String>,
    ) -> BoxFuture<'_, Result<Value, ApiError>> {
        Box::pin(async move {
            let mut settings = vec![(VOICE_KEY.to_string(), chosen.to_string())];
            if let Some(model) = model {
                settings.push((ELEVEN_MODEL_KEY.to_string(), model));
            }
            let _turn = self.oracle.turn.lock().await;
            if chosen == "elevenlabs"
                && !OwnerFile::new(self.config.speech_keys.clone())
                    .read()
                    .as_ref()
                    .is_some_and(eleven_realtime_enabled)
            {
                return Err(ApiError::new(
                    StatusCode::CONFLICT,
                    "Eleven Realtime is disabled on this Host",
                ));
            }
            if chosen == "gemini" {
                let access = managed::Access::resolve(self, &self.fleet.directory());
                let billing = match access {
                    managed::Access::Live(_) => "managed",
                    managed::Access::Personal => "personal",
                    _ => {
                        return Err(ApiError::new(
                            StatusCode::CONFLICT,
                            "Gemini Live unavailable",
                        ));
                    }
                };
                settings.push((managed::BILLING.into(), billing.into()));
            }
            self.fleet.set(settings).await?;
            let told = voice_told(self, &self.fleet.directory());
            let (selected, effective) = (&told["selected"], &told["provider"]);
            eprintln!(
                "clarp-host: the Oracle's voice is chosen oracleVoiceProvider selected={selected} \
                 effective={effective}"
            );
            Ok(told)
        })
    }
}
