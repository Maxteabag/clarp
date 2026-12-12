//! Organization metering. Authentication, authorization and the operation share
//! one SQLite snapshot, including when several server processes use the file.
mod budgets;
mod evidence;
mod ledger;
mod money;
mod reservation;
pub(crate) use reservation::Reservation;
mod summary;
mod value;

use axum::extract::{FromRequestParts, Query, State};
use axum::http::{header, request::Parts, StatusCode};
use axum::routing::{get, post};
use axum::{Extension, Json, Router};
pub(crate) use ledger::Event;
use ledger::{Outcome, Source};
use org_core::{
    authenticate_token, constant_time_eq, extract_bearer_token, now_ms, sha256_hex, ApiError,
    AppState, Principal,
};
use rusqlite::{Connection, Transaction, TransactionBehavior};

pub fn router() -> Router<AppState> {
    let gateway = Gateway::new(std::env::var("POD_ORG_USAGE_TOKEN").ok());
    Router::new()
        .route("/v1/usage/events", post(ingest).layer(Extension(gateway)))
        .route("/v1/usage/summary", get(summary))
        .route(
            "/v1/usage/value-feedback",
            post(value::submit).get(value::recent),
        )
        .route("/v1/usage/roi", get(value::roi))
        .route("/v1/compliance/snapshot", get(evidence::snapshot))
        .route("/v1/usage/budgets", get(budgets).put(update))
        .layer(axum::middleware::map_response(
            |mut response: axum::response::Response| async move {
                response.headers_mut().insert(
                    header::CACHE_CONTROL,
                    header::HeaderValue::from_static("no-store"),
                );
                response
            },
        ))
}

struct Bearer(String);

impl FromRequestParts<AppState> for Bearer {
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, _: &AppState) -> Result<Self, ApiError> {
        if parts.headers.get_all(header::AUTHORIZATION).iter().count() != 1 {
            return Err(ApiError::unauthorized(
                "invalid_authorization",
                "one bearer token required",
            ));
        }
        extract_bearer_token(parts).map(Self)
    }
}

#[derive(Clone)]
struct Gateway(Option<String>);

impl Gateway {
    fn new(secret: Option<String>) -> Self {
        // Reject short, repetitive and obviously reused credentials. The
        // operator must generate the secret with a cryptographic RNG.
        let hash = secret
            .filter(|s| {
                (32..=512).contains(&s.len())
                    && s.bytes().all(|b| b.is_ascii_graphic())
                    && s.bytes().collect::<std::collections::HashSet<_>>().len() >= 12
                    && !(1..=s.len() / 2).any(|n| s.as_bytes()[n..] == s.as_bytes()[..s.len() - n])
            })
            .map(|s| sha256_hex(s.as_bytes()));
        Self(hash)
    }

    fn source(&self, conn: &Connection, bearer: &Bearer, user: &str) -> Result<Source, ApiError> {
        let hash = sha256_hex(bearer.0.as_bytes());
        if self
            .0
            .as_ref()
            .is_some_and(|expected| constant_time_eq(hash.as_bytes(), expected.as_bytes()))
            && !conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM tokens WHERE token_hash=?1)",
                [&hash],
                |r| r.get::<_, bool>(0),
            )?
        {
            return Ok(Source::Gateway);
        }
        let principal = authenticate_token(conn, &bearer.0)?;
        if principal.is_runner
            || principal.is_external_guest()
            || principal.user_id != user
            || principal.host_id.as_deref().is_none_or(str::is_empty)
            || !conn.query_row(
                "SELECT kind = 'host' FROM tokens WHERE token_hash=?1",
                [&hash],
                |r| r.get::<_, bool>(0),
            )?
        {
            return Err(ApiError::forbidden(
                "usage_writer_required",
                "gateway or user-bound Host required",
            ));
        }
        Ok(Source::Host)
    }
}

fn transaction<T>(
    state: &AppState,
    behavior: TransactionBehavior,
    operation: impl FnOnce(&Connection, i64) -> Result<T, ApiError>,
) -> Result<T, ApiError> {
    state.db.with_conn(|conn| {
        let tx = Transaction::new_unchecked(conn, behavior)?;
        let result = operation(&tx, now_ms())?;
        tx.commit()?;
        Ok(result)
    })
}

fn exhausted() -> ApiError {
    ApiError::new(
        StatusCode::TOO_MANY_REQUESTS,
        "budget_exceeded",
        "hard monthly budget exhausted or insufficient",
    )
}

async fn ingest(
    State(state): State<AppState>,
    Extension(gateway): Extension<Gateway>,
    bearer: Bearer,
    Json(body): Json<ledger::Submission>,
) -> Result<(StatusCode, Json<ledger::Receipt>), ApiError> {
    let outcome = transaction(&state, TransactionBehavior::Immediate, |conn, now| {
        let source = gateway.source(conn, &bearer, &body.user_id)?;
        body.event()?.record(conn, source, now)
    })?;
    match outcome {
        Outcome::Denied => Err(exhausted()),
        Outcome::Accepted(receipt) => {
            let status = if receipt.duplicate {
                StatusCode::OK
            } else {
                StatusCode::CREATED
            };
            Ok((status, Json(receipt)))
        }
    }
}

fn admin(conn: &Connection, bearer: &Bearer) -> Result<Principal, ApiError> {
    let principal = authenticate_token(conn, &bearer.0)?;
    if !principal.is_org_admin() {
        return Err(ApiError::forbidden(
            "admin_required",
            "organization administrator required",
        ));
    }
    Ok(principal)
}

fn signed_admin(conn: &Connection, bearer: &Bearer) -> Result<(), ApiError> {
    let principal = admin(conn, bearer)?;
    if principal.is_runner || principal.host_id.is_some() || principal.device_id.is_none() {
        return Err(ApiError::forbidden(
            "device_required",
            "sign in as an administrator",
        ));
    }
    Ok(())
}

async fn budgets(
    State(state): State<AppState>,
    bearer: Bearer,
) -> Result<Json<budgets::Budgets>, ApiError> {
    transaction(&state, TransactionBehavior::Deferred, |conn, now| {
        admin(conn, &bearer)?;
        budgets::list(conn, now).map(Json)
    })
}

async fn update(
    State(state): State<AppState>,
    bearer: Bearer,
    headers: axum::http::HeaderMap,
    Json(body): Json<budgets::Update>,
) -> Result<Json<budgets::Updated>, ApiError> {
    transaction(&state, TransactionBehavior::Immediate, |conn, now| {
        let principal = admin(conn, &bearer)?;
        org_core::control::check(conn, &headers)?;
        budgets::upsert(conn, now, &principal.user_id, body).map(Json)
    })
}

async fn summary(
    State(state): State<AppState>,
    bearer: Bearer,
    Query(window): Query<summary::Window>,
) -> Result<Json<summary::Summary>, ApiError> {
    transaction(&state, TransactionBehavior::Deferred, |conn, now| {
        let principal = authenticate_token(conn, &bearer.0)?;
        if principal.is_runner || principal.is_external_guest() {
            return Err(ApiError::forbidden(
                "usage_forbidden",
                "organization membership required",
            ));
        }
        summary::read(conn, now, &principal, window).map(Json)
    })
}

/// Recheck eligibility at each admission, including changes since token issue.
pub(crate) fn check_live_budget(
    state: &org_core::AppState,
    user_id: &str,
) -> Result<(), org_core::ApiError> {
    transaction(state, TransactionBehavior::Deferred, |conn, now| {
        ledger::permitted(conn, user_id)?;
        Remote::Voice.check(conn, user_id)?;
        check_budget(conn, user_id, now)
    })
}

pub(crate) fn check_budget(conn: &Connection, user_id: &str, now: i64) -> Result<(), ApiError> {
    let month = budgets::month(conn, now)?;
    if budgets::accounts(conn, user_id, &month)?
        .iter()
        .any(budgets::Account::hard_exhausted)
    {
        return Err(exhausted());
    }
    Ok(())
}

pub(crate) enum Remote {
    Voice,
    Chat,
}

impl Remote {
    pub(crate) fn check(&self, conn: &Connection, user_id: &str) -> Result<(), ApiError> {
        let denied = || match self {
            Self::Voice => {
                ApiError::forbidden("voice_forbidden", "remote voice is restricted by policy")
            }
            Self::Chat => {
                ApiError::forbidden("chat_forbidden", "remote chat is restricted by policy")
            }
        };
        let restricted = |class: &str| !matches!(class, "public" | "internal");
        let voice = matches!(self, Self::Voice);
        let org: org_core::OrgPolicy = org_core::get_meta_conn(conn, "org_policy")?
            .map(|raw| serde_json::from_str(&raw))
            .transpose()
            .map_err(|_| denied())?
            .unwrap_or_default();
        if (voice && org.require_local_stt) || restricted(&org.data_classification) {
            return Err(denied());
        }
        let mut stmt = conn.prepare_cached(
            "SELECT g.data_classification,g.policy_json FROM groups g
         JOIN group_members gm ON gm.group_id=g.id WHERE gm.user_id=?1",
        )?;
        let mut rows = stmt.query([user_id])?;
        while let Some(row) = rows.next()? {
            let policy: org_core::GroupPolicy =
                serde_json::from_str(&row.get::<_, String>(1)?).map_err(|_| denied())?;
            if restricted(&row.get::<_, String>(0)?)
                || policy
                    .data_classification
                    .as_deref()
                    .is_some_and(restricted)
                || (voice && policy.require_local_stt == Some(true))
            {
                return Err(denied());
            }
        }
        Ok(())
    }
}

/// Live usage is already incurred. Always settle it, then signal the caller
/// to stop when any applicable hard cap has been reached.
#[allow(clippy::too_many_arguments)]
pub(crate) fn record_live_usage(
    state: &org_core::AppState,
    user_id: &str,
    event_id: &str,
    input_units: i64,
    output_units: i64,
    cached_units: i64,
    cost_usd_micros: i64,
    cost_nok_micros: i64,
) -> Result<bool, org_core::ApiError> {
    let event = ledger::Event {
        event_id,
        user_id,
        group_slug: None,
        service: "live_voice",
        input_units,
        output_units,
        cached_units,
        usd: cost_usd_micros,
        nok: cost_nok_micros,
    };
    settle(state, event, Source::Live)
}

pub(crate) fn record_gateway_usage(state: &AppState, event: Event<'_>) -> Result<(), ApiError> {
    settle(state, event, Source::Http).map(|_| ())
}

fn settle(state: &AppState, event: Event<'_>, source: Source) -> Result<bool, ApiError> {
    transaction(
        state,
        TransactionBehavior::Immediate,
        |conn, now| match event.record(conn, source, now)? {
            Outcome::Accepted(receipt) => Ok(receipt.hard_exhausted),
            Outcome::Denied => Err(exhausted()),
        },
    )
}

#[cfg(test)]
mod tests;
