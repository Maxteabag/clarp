//! An enrolled Host can ask its Org a question without disclosing its
//! credential to a turn. Neither transport accepts a URL or a context source.
use super::{EffectivePolicy, OrgState, ToolDecision, org_base, scrub_egress};
use crate::bound_privacy::{Reader, reader_of, reader_of_call};
use crate::edge::{ApiError, App, Presented, Principal};
use crate::tools::{ToolAnswer, ToolCall};
use axum::Json;
use axum::body::Bytes;
use axum::extract::{Extension, Path, State};
use axum::http::{HeaderMap, StatusCode};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::time::Duration;

#[cfg(test)]
mod tests;

#[derive(Clone)]
pub(super) struct Client {
    url: String,
    token: String,
    agent: ureq::Agent,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Question {
    question: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    escalate: Option<bool>,
}

enum Operation {
    List,
    Ask(String, Question),
    Status(String, String),
}

fn invalid() -> ApiError {
    ApiError::new(StatusCode::BAD_REQUEST, "invalid_desk_request")
}

fn forbidden() -> ApiError {
    ApiError::new(StatusCode::FORBIDDEN, "desk_forbidden")
}

fn unavailable() -> ApiError {
    ApiError::new(StatusCode::BAD_GATEWAY, "desk_response_unavailable")
}

fn valid_id(s: &str) -> bool {
    s.len() <= 64
        && s.starts_with(|c: char| c.is_ascii_lowercase())
        && !s.ends_with('-')
        && !s.contains("--")
        && s.bytes()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-')
}

impl Operation {
    fn validate(&self) -> Result<(), ApiError> {
        match self {
            Self::List => Ok(()),
            Self::Ask(desk, input) if valid_id(desk) => {
                let question = input.question.trim();
                if question.is_empty()
                    || question.chars().count() > 512
                    || input.question.chars().any(char::is_control)
                {
                    return Err(invalid());
                }
                let lower = question.to_ascii_lowercase();
                if scrub_egress(question).redactions_count != 0
                    || lower.contains("pod_")
                    || lower.contains("clarp_")
                {
                    return Err(ApiError::new(StatusCode::BAD_REQUEST, "redaction_required"));
                }
                Ok(())
            }
            Self::Status(desk, id)
                if valid_id(desk)
                    && id.strip_prefix("desk_apr_").is_some_and(|s| {
                        s.len() == 32 && s.bytes().all(|b| b.is_ascii_hexdigit())
                    }) =>
            {
                Ok(())
            }
            _ => Err(invalid()),
        }
    }
}

impl Client {
    pub(super) fn new(url: &str, token: &str) -> Option<Self> {
        // Do not forward using an administrator's access token or a runner.
        if !token.starts_with("pod_ht_") {
            return None;
        }
        Some(Self {
            url: format!("{}/v1/front-desk", org_base(url)?),
            token: token.to_owned(),
            agent: ureq::Agent::config_builder()
                .timeout_global(Some(Duration::from_secs(15)))
                .max_redirects(0)
                .proxy(None)
                .http_status_as_error(false)
                .build()
                .into(),
        })
    }

    fn send(&self, operation: Operation) -> Result<Value, ApiError> {
        let authorization = format!("Bearer {}", self.token);
        let mut response = match operation {
            Operation::List => self
                .agent
                .get(&self.url)
                .header("Authorization", &authorization)
                .call(),
            Operation::Status(desk, id) => self
                .agent
                .get(format!("{}/{desk}/requests/{id}", self.url))
                .header("Authorization", &authorization)
                .call(),
            Operation::Ask(desk, input) => self
                .agent
                .post(format!("{}/{desk}/ask", self.url))
                .header("Authorization", &authorization)
                .send_json(&input),
        }
        .map_err(|_| unavailable())?;
        // No upstream diagnostic or header may carry the Host's credential
        // back to the caller. A failed POST is never replayed.
        match response.status().as_u16() {
            200 => {}
            400 | 422 => return Err(invalid()),
            401 | 403 => return Err(forbidden()),
            _ => return Err(unavailable()),
        }
        let bytes = response
            .body_mut()
            .with_config()
            .limit(512 * 1024)
            .read_to_vec()
            .map_err(|_| unavailable())?;
        let value: Value = serde_json::from_slice(&bytes).map_err(|_| unavailable())?;
        if !value.is_object() || value.to_string().contains(&self.token) {
            return Err(unavailable());
        }
        Ok(value)
    }
}

impl OrgState {
    pub(crate) fn front_desk_available(&self) -> bool {
        self.desk.get().is_some() && !self.still_verified(None)
    }

    fn desk_policy(&self) -> Result<String, ApiError> {
        let current = self
            .inner
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let bundle = current.as_ref().ok_or_else(forbidden)?;
        if EffectivePolicy::from_bundle(bundle).evaluate_tool("front-desk") != ToolDecision::Allow {
            return Err(forbidden());
        }
        Ok(bundle.signature.clone())
    }

    async fn query(&self, request: Operation) -> Result<Value, ApiError> {
        request.validate()?;
        let Some(client) = self.desk.get().cloned() else {
            return Err(ApiError::new(
                StatusCode::SERVICE_UNAVAILABLE,
                "desk_not_enrolled",
            ));
        };
        let signature = self.desk_policy()?;
        let result = tokio::task::spawn_blocking(move || client.send(request))
            .await
            .map_err(|_| unavailable())??;
        if !self.still_verified(Some(&signature)) {
            return Err(unavailable());
        }
        Ok(result)
    }
}

// Resolve the current record, including partial or ambiguous provider bindings
// that have no usable identity. Never trust a session string in the request.
async fn dispatch(app: &App, reader: Reader, operation: Operation) -> Result<Value, ApiError> {
    match reader {
        Reader::Owner => {}
        Reader::Agent {
            agent_id,
            home,
            provider,
            ..
        } if home.is_empty()
            && provider.is_empty()
            && app
                .fleet
                .directory()
                .by_id(&agent_id)
                .is_some_and(|m| !m.record.bound()) => {}
        _ => return Err(forbidden()),
    }
    app.org.query(operation).await
}

pub(crate) async fn ask(
    State(app): State<App>,
    Extension(principal): Extension<Principal>,
    Extension(presented): Extension<Presented>,
    Path(desk): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Json<Value>, ApiError> {
    if presented != Presented::Header || crate::coordination::from_a_peer(&headers) {
        return Err(forbidden());
    }
    let reader = reader_of(&app, Some(&principal), &headers).await?;
    let question: Question = serde_json::from_slice(&body).map_err(|_| invalid())?;
    dispatch(&app, reader, Operation::Ask(desk, question))
        .await
        .map(Json)
}

fn parse(args: &[&str]) -> Result<Operation, ApiError> {
    match args {
        ["list"] => Ok(Operation::List),
        ["status", desk, id] => Ok(Operation::Status((*desk).into(), (*id).into())),
        ["ask", desk, "--question", question, options @ ..] => {
            let escalate = match options {
                [] => None,
                ["--read-only"] => Some(false),
                ["--escalate"] => Some(true),
                _ => return Err(invalid()),
            };
            Ok(Operation::Ask(
                (*desk).into(),
                Question {
                    question: (*question).into(),
                    escalate,
                },
            ))
        }
        _ => Err(invalid()),
    }
}

pub(crate) async fn command(
    app: &App,
    call: &ToolCall,
    owner: bool,
    args: &[String],
) -> ToolAnswer {
    let words: Vec<_> = args
        .iter()
        .map(String::as_str)
        .filter(|s| *s != "--json")
        .collect();
    let json_output = words.len() != args.len();
    let result = match parse(&words) {
        Ok(operation) => match reader_of_call(app, call, owner).await {
            Ok(reader) => dispatch(app, reader, operation).await,
            Err(_) => Err(forbidden()),
        },
        Err(why) => Err(why),
    };
    match result {
        Ok(value) if json_output => ToolAnswer::printed(0, value.to_string()),
        Ok(value) => ToolAnswer::printed(0, format!("{value:#}")),
        Err(why) if json_output => ToolAnswer::printed(
            1,
            json!({"error":why.message(),"status":why.status().as_u16()}).to_string(),
        ),
        Err(why) => ToolAnswer::said(1, why.message()),
    }
}
