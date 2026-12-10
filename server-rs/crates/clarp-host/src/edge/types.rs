use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

use axum::Json;
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use clarp_kernel::python;
use clarp_kernel::trust::{self, FailureLimiter};
use futures_util::StreamExt as _;
use serde_json::{Value, json};
use tokio::sync::broadcast::error::RecvError;

use crate::agent::Unavailable;

/// What the door keeps count of.
pub struct Door {
    failures: Mutex<FailureLimiter>,
    any_limited: AtomicBool,
    identity_reads: Mutex<FailureLimiter>,
    since: std::time::Instant,
    /// The devices whose right to speak was taken away, told to the streams they have open.
    pub(super) revoked: tokio::sync::broadcast::Sender<String>,
}

impl Default for Door {
    fn default() -> Self {
        Self {
            failures: Mutex::default(),
            any_limited: AtomicBool::new(false),
            identity_reads: Mutex::new(FailureLimiter::new(
                trust::IDENTITY_READS_MOST,
                trust::FAILURES_WINDOW_S,
                trust::FAILURE_SOURCES_MOST,
            )),
            since: std::time::Instant::now(),
            revoked: tokio::sync::broadcast::channel(64).0,
        }
    }
}

impl Door {
    /// Checks whether `source` is already rate-limited BEFORE running any secret verification.
    /// Uses an atomic fast-path flag so unthrottled traffic incurs no lock or source allocation.
    pub(super) fn limited(&self, source: impl FnOnce() -> String, too_many: &str) -> Option<Response> {
        if !self.any_limited.load(Ordering::Acquire) {
            return None;
        }
        let now = self.since.elapsed().as_secs_f64();
        let source = source();
        let wait = {
            let limiter = self
                .failures
                .lock()
                .unwrap_or_else(|held| held.into_inner());
            let wait = limiter.is_limited(&source, now);
            if wait == 0 && !limiter.has_active_limits(now) {
                self.any_limited.store(false, Ordering::Release);
            }
            wait
        };
        Self::too_many_response(wait, too_many)
    }

    /// Invalid authentication and pairing attempts spend the same failure budget.
    pub(super) fn refused(&self, source: &str, too_many: &str) -> Option<Response> {
        let now = self.since.elapsed().as_secs_f64();
        let wait = {
            let mut limiter = self
                .failures
                .lock()
                .unwrap_or_else(|held| held.into_inner());
            let wait = limiter.failure(source, now);
            if wait > 0 || limiter.is_limited(source, now) > 0 {
                self.any_limited.store(true, Ordering::Release);
            }
            wait
        };
        Self::too_many_response(wait, too_many)
    }

    /// An identity read spends only its own budget.
    pub(super) fn identity_refused(&self, source: &str) -> Option<Response> {
        self.spend(&self.identity_reads, source, "too many identity reads")
    }

    fn spend(
        &self,
        budget: &Mutex<FailureLimiter>,
        source: &str,
        too_many: &str,
    ) -> Option<Response> {
        let now = self.since.elapsed().as_secs_f64();
        let wait = budget
            .lock()
            .unwrap_or_else(|held| held.into_inner())
            .failure(source, now);
        Self::too_many_response(wait, too_many)
    }

    fn too_many_response(wait: u64, too_many: &str) -> Option<Response> {
        (wait > 0).then(|| {
            let mut refused =
                ApiError::new(StatusCode::TOO_MANY_REQUESTS, too_many).into_response();
            if let Ok(wait) = HeaderValue::from_str(&wait.to_string()) {
                refused.headers_mut().insert(header::RETRY_AFTER, wait);
            }
            refused
        })
    }

    /// An answer that goes on for as long as its asker listens, ended when the device that
    /// asked loses its right to speak.
    pub(super) fn until_revoked(&self, device_id: String, answer: Response) -> Response {
        let mut revoked = self.revoked.subscribe();
        let gone = async move {
            loop {
                match revoked.recv().await {
                    Ok(revoked) if revoked == device_id => return,
                    Ok(_) => {}
                    // What was missed may have been this device: the stream ends, and a
                    // device that may still speak opens it again.
                    Err(RecvError::Lagged(_)) => return,
                    Err(RecvError::Closed) => std::future::pending::<()>().await,
                }
            }
        };
        let (head, body) = answer.into_parts();
        let body = body.into_data_stream().take_until(Box::pin(gone));
        Response::from_parts(head, axum::body::Body::from_stream(body))
    }
}

/// Whose failure a request's failure is: put on every request, for a handler that counts
/// failures of its own (a pairing code that is none).
#[derive(Debug, Clone)]
pub struct Asker {
    pub source: String,
}

/// A request that cannot be met, as the Python Host says it: a status with `{"error": ...}`,
/// or, on the one route where the Python Host does so, with plain text.
#[derive(Debug)]
pub struct ApiError {
    pub(super) status: StatusCode,
    pub(super) error: String,
    pub(super) body: ErrorBody,
}

#[derive(Debug)]
pub(super) enum ErrorBody {
    Message,
    Plain,
    Retryable,
    /// A value under `error`, as in a render spec's refusal.
    Detail(Box<Value>),
    /// The complete JSON response, as in a moved-agent refusal.
    Custom(Box<Value>),
}

impl ApiError {
    pub(crate) fn new(status: StatusCode, error: impl Into<String>) -> Self {
        Self {
            status,
            error: error.into(),
            body: ErrorBody::Message,
        }
    }

    /// An error the caller is told it may ask again for (`"retryable": true` beside `error`), as
    /// the Python Host answers a turn's identity it could not look up.
    pub(crate) fn retryable(status: StatusCode, error: impl Into<String>) -> Self {
        Self {
            body: ErrorBody::Retryable,
            ..Self::new(status, error)
        }
    }

    /// An error whose `error` is this value; `error` says it in words, for a tool.
    pub(crate) fn detailed(status: StatusCode, error: impl Into<String>, detail: Value) -> Self {
        Self {
            body: ErrorBody::Detail(Box::new(detail)),
            ..Self::new(status, error)
        }
    }

    /// An error answered with this whole body; `error` says it in words, for a tool.
    pub(crate) fn custom(status: StatusCode, error: impl Into<String>, body: Value) -> Self {
        Self {
            body: ErrorBody::Custom(Box::new(body)),
            ..Self::new(status, error)
        }
    }

    /// The status this error is answered with.
    pub(crate) fn status(&self) -> StatusCode {
        self.status
    }

    /// Why, in words.
    pub(crate) fn message(&self) -> &str {
        &self.error
    }

    pub(crate) fn plain(status: StatusCode, text: impl Into<String>) -> Self {
        Self {
            body: ErrorBody::Plain,
            ..Self::new(status, text)
        }
    }
}

/// A JSON body field read as text, as in the Python Host's R146 reader.
pub(crate) fn body_text<'a>(
    body: &'a serde_json::Map<String, Value>,
    field: &str,
) -> Result<&'a str, ApiError> {
    match body.get(field).filter(|value| python::truthy(value)) {
        None => Ok(""),
        Some(Value::String(text)) => Ok(python::strip(text)),
        Some(_) => Err(ApiError::new(
            StatusCode::BAD_REQUEST,
            format!("{field} must be text"),
        )),
    }
}

impl From<Unavailable> for ApiError {
    fn from(unavailable: Unavailable) -> Self {
        use clarp_kernel::agent::Refusal;
        let body = match unavailable.1 {
            Some(Refusal::Moved(mark)) => json!({
                "ok": false, "error": unavailable.0, "moved_to": mark.to, "moved_at": mark.at,
            }),
            Some(Refusal::AlreadyMoved(mark)) => json!({
                "ok": false, "error": unavailable.0,
                "detail": format!("already moved to {} ({})", mark.to.host, mark.to.id), "moved": mark,
            }),
            _ => return Self::new(StatusCode::SERVICE_UNAVAILABLE, unavailable.0),
        };
        Self {
            body: ErrorBody::Custom(Box::new(body)),
            ..Self::new(StatusCode::CONFLICT, unavailable.0)
        }
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        match self.body {
            ErrorBody::Message => {
                (self.status, Json(json!({ "error": self.error }))).into_response()
            }
            ErrorBody::Plain => {
                let kind = [(header::CONTENT_TYPE, "text/plain")];
                (self.status, kind, self.error).into_response()
            }
            ErrorBody::Retryable => {
                let body = json!({ "error": self.error, "retryable": true });
                (self.status, Json(body)).into_response()
            }
            ErrorBody::Detail(detail) => {
                (self.status, Json(json!({ "error": *detail }))).into_response()
            }
            ErrorBody::Custom(body) => (self.status, Json(*body)).into_response(),
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    #[test]
    fn door_pre_check_blocks_caller_before_verifying_secrets() {
        let door = Door::default();
        assert!(door.limited(|| "198.51.100.77".into(), "too many").is_none());

        for _ in 0..trust::FAILURES_MOST {
            assert!(door.refused("198.51.100.77", "too many").is_none());
        }

        // Next call must be blocked immediately via pre-check with 429 + Retry-After.
        let blocked = door
            .limited(|| "198.51.100.77".into(), "too many authentication failures")
            .expect("exhausted source must be pre-blocked");
        assert_eq!(blocked.status(), StatusCode::TOO_MANY_REQUESTS);
        assert!(blocked.headers().contains_key(header::RETRY_AFTER));

        // Different source is not blocked.
        assert!(door.limited(|| "198.51.100.78".into(), "too many").is_none());
    }

    #[test]
    fn format_agent_caller_logs_identity_without_raw_turn_token() {
        assert_eq!(crate::edge::format_agent_caller(None), "unattributed");
        let caller = crate::edge::ToolCaller {
            agent_id: "agent-abc".into(),
            turn: 42,
        };
        assert_eq!(
            crate::edge::format_agent_caller(Some(&caller)),
            "agent=agent-abc turn=42"
        );
    }
}

