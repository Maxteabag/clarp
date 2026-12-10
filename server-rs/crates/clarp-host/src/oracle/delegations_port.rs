//! SOLID port trait and generic Axum router for `/oracle/delegations*`.

use std::collections::HashMap;

use axum::body::Bytes;
use axum::extract::{Extension, Query, State};
use axum::http::StatusCode;
use axum::routing::{get, post};
use axum::{Json, Router};
use clarp_kernel::oracle::delegations::{SHOWN_USUALLY, normalize_id};
use clarp_kernel::{oracle, python};
use futures_util::future::BoxFuture;
use serde_json::{Map, Value, json};

use crate::calls::caller;
use crate::edge::{ApiError, App, Principal};
use crate::personas::object;

use super::delegations::{
    acknowledge_for_app, called_off, cancel_by_id_for_app, handed, list_for_app, refusal,
};

type Answered = Result<Json<Value>, ApiError>;

fn text(said: &Map<String, Value>, key: &str) -> String {
    oracle::said(said.get(key).unwrap_or(&Value::Null))
}

/// Narrow async port backing `/oracle/delegations`, `/oracle/delegations/ack`, and
/// `/oracle/delegations/cancel`.
pub trait OracleDelegationsPort: Clone + Send + Sync + 'static {
    fn list(
        &self,
        owner: String,
        limit: i64,
        all: bool,
    ) -> BoxFuture<'_, Result<Vec<Value>, ApiError>>;

    fn hand(
        &self,
        owner: String,
        delegation_id: String,
        session: String,
        request: String,
    ) -> BoxFuture<'_, Result<Value, ApiError>>;

    fn acknowledge(
        &self,
        owner: String,
        delegation_id: String,
    ) -> BoxFuture<'_, Result<bool, ApiError>>;

    fn cancel_session(
        &self,
        owner: String,
        session: String,
    ) -> BoxFuture<'_, Result<Vec<Value>, ApiError>>;

    fn cancel_id(
        &self,
        owner: String,
        delegation_id: String,
    ) -> BoxFuture<'_, Result<Option<Value>, ApiError>>;
}

impl OracleDelegationsPort for App {
    fn list(
        &self,
        owner: String,
        limit: i64,
        all: bool,
    ) -> BoxFuture<'_, Result<Vec<Value>, ApiError>> {
        Box::pin(async move { list_for_app(self, &owner, limit, all).await })
    }

    fn hand(
        &self,
        owner: String,
        delegation_id: String,
        session: String,
        request: String,
    ) -> BoxFuture<'_, Result<Value, ApiError>> {
        Box::pin(async move { handed(self, &owner, (&delegation_id, &session, &request)).await })
    }

    fn acknowledge(
        &self,
        owner: String,
        delegation_id: String,
    ) -> BoxFuture<'_, Result<bool, ApiError>> {
        Box::pin(async move { acknowledge_for_app(self, &owner, &delegation_id).await })
    }

    fn cancel_session(
        &self,
        owner: String,
        session: String,
    ) -> BoxFuture<'_, Result<Vec<Value>, ApiError>> {
        Box::pin(async move { called_off(self, &owner, &session).await })
    }

    fn cancel_id(
        &self,
        owner: String,
        delegation_id: String,
    ) -> BoxFuture<'_, Result<Option<Value>, ApiError>> {
        Box::pin(async move { cancel_by_id_for_app(self, &owner, &delegation_id).await })
    }
}

async fn list_for<P: OracleDelegationsPort>(
    State(port): State<P>,
    Extension(principal): Extension<Principal>,
    Query(asked): Query<HashMap<String, String>>,
) -> Answered {
    let owner = caller(&principal)?;
    let (limit, all) = clarp_oracle::parse_delegation_list_query(
        asked.get("limit").map(String::as_str),
        asked.get("all").map(String::as_str),
        SHOWN_USUALLY,
    );
    let rows = port.list(owner, limit, all).await?;
    Ok(Json(json!({ "delegations": rows })))
}

async fn hand_for<P: OracleDelegationsPort>(
    State(port): State<P>,
    Extension(principal): Extension<Principal>,
    body: Bytes,
) -> Answered {
    let said = object(&body)?;
    let owner = caller(&principal)?;
    let (id, session, request) = (
        text(&said, "delegation_id"),
        text(&said, "session"),
        text(&said, "request"),
    );
    let delegation = port.hand(owner, id, session, request).await?;
    Ok(Json(json!({ "delegation": delegation })))
}

async fn acknowledge_for<P: OracleDelegationsPort>(
    State(port): State<P>,
    Extension(principal): Extension<Principal>,
    body: Bytes,
) -> Answered {
    let said = object(&body)?;
    let owner = caller(&principal)?;
    let id = text(&said, "delegation_id");
    let id = normalize_id(&id).map_err(|refused| refusal(&refused))?;
    if !port.acknowledge(owner, id.to_owned()).await? {
        return Err(ApiError::new(
            StatusCode::NOT_FOUND,
            "terminal delegation not found",
        ));
    }
    Ok(Json(json!({ "ok": true })))
}

async fn cancel_for<P: OracleDelegationsPort>(
    State(port): State<P>,
    Extension(principal): Extension<Principal>,
    body: Bytes,
) -> Answered {
    let said = object(&body)?;
    let owner = caller(&principal)?;
    let session = text(&said, "session");
    let session = python::strip(&session);
    if !session.is_empty() {
        let rows = port.cancel_session(owner, session.to_owned()).await?;
        return Ok(Json(
            json!({ "cancelled_count": rows.len(), "delegations": rows }),
        ));
    }
    let id = text(&said, "delegation_id");
    let id = normalize_id(&id).map_err(|refused| refusal(&refused))?;
    let found = port.cancel_id(owner, id.to_owned()).await?;
    let none = || ApiError::new(StatusCode::NOT_FOUND, "delegation not found");
    Ok(Json(json!({ "delegation": found.ok_or_else(none)? })))
}

/// Builds the `/oracle/delegations*` router against any [`OracleDelegationsPort`] implementation.
pub fn routes_for<P: OracleDelegationsPort>() -> Router<P> {
    Router::new()
        .route("/oracle/delegations", get(list_for::<P>).post(hand_for::<P>))
        .route("/oracle/delegations/ack", post(acknowledge_for::<P>))
        .route("/oracle/delegations/cancel", post(cancel_for::<P>))
}
