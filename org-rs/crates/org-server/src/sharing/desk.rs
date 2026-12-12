//! A question selects a registered desk. It cannot supply a source, owner,
//! destination, agent, query language, conversation or credential.
mod registration;
use super::{check_text, member, Input};
use axum::extract::{Path, State};
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use org_core::{auth::Session, desk_cards, sha256_hex, ApiError, AppState, Principal};
use org_desk::Publication;
use rusqlite::{params, Connection, OptionalExtension};
use serde::Deserialize;
use serde_json::{json, Value};

pub(super) fn router() -> Router<AppState> {
    Router::new()
        .route(
            "/v1/front-desk",
            get(registration::list).post(registration::register),
        )
        .route("/v1/front-desk/approvals", get(inbox))
        .route("/v1/front-desk/{desk_id}", delete(registration::remove))
        .route(
            "/v1/front-desk/{desk_id}/accept",
            post(registration::accept),
        )
        .route("/v1/front-desk/{desk_id}/ask", post(ask))
        .route("/v1/front-desk/{desk_id}/requests/{id}", get(status))
}

fn denied() -> ApiError {
    ApiError::forbidden("desk_forbidden", "no access to this front desk")
}

// Even an organization administrator must actually belong to the team.
// Return the same status for a missing, unaccepted or out-of-scope desk.
fn requester(conn: &Connection, session: &Session, desk: &str) -> Result<Principal, ApiError> {
    let p = member(session.principal(conn)?)?;
    let eligible: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM front_desks d
         JOIN group_members gm ON d.group_id=gm.group_id
         WHERE d.id=?1 AND d.accepted=1 AND gm.user_id=?2)",
        params![desk, p.user_id],
        |row| row.get(0),
    )?;
    if !eligible {
        return Err(denied());
    }
    Ok(p)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Ask {
    question: String,
    // None routes obvious permission requests to the owner. False prohibits
    // all handoffs. True explicitly asks for judgment in any language.
    escalate: Option<bool>,
}

async fn ask(
    State(state): State<AppState>,
    session: Session,
    Path(desk): Path<String>,
    Input(input): Input<Ask>,
) -> Result<Json<Value>, ApiError> {
    let question = input.question.trim();
    if question.is_empty()
        || question.chars().count() > 512
        || question.chars().any(char::is_control)
    {
        return Err(ApiError::bad_request(
            "invalid_question",
            "ask one short, single-line question",
        ));
    }
    let judgment = org_desk::needs_review(question);
    if input.escalate.unwrap_or(judgment) {
        return state.db.write(|conn| {
            let p = requester(conn, &session, &desk)?;
            check_text(question)?;
            let card = desk_cards::open(conn, &desk, &p.user_id, question)?;
            Ok(Json(json!({
                "status":"approval_required", "desk_id":desk,
                "escalation":{"approval_id":card["approval_id"],"owner_user_id":card["owner_user_id"],
                    "decision_card":card}
            })))
        });
    }

    // Materialize only approved text under one read snapshot. Release the
    // store before ranking. No history or audit row for a private lookup.
    let articles = state.db.with_conn(|conn| {
        let tx = conn.unchecked_transaction()?;
        requester(&tx, &session, &desk)?;
        if judgment {
            return Ok(Vec::new());
        }
        publications(&tx, &desk)
    })?;
    if judgment {
        return Ok(Json(json!({"status":"needs_review","desk_id":desk})));
    }
    let Some(hit) = org_desk::lookup(question, &articles) else {
        return Ok(Json(json!({"status":"no_match","desk_id":desk})));
    };
    Ok(Json(json!({
        "status":"answered", "desk_id":desk, "answer":hit.content,
        "source":{"artifact_id":hit.artifact_id,"title":hit.title,"sha256":hit.sha256}
    })))
}

fn publications(conn: &Connection, desk: &str) -> Result<Vec<Publication>, ApiError> {
    let mut stmt = conn.prepare(
        "SELECT artifact_id,sha256,title,content FROM desk_publications
         WHERE desk_id=?1 ORDER BY artifact_id",
    )?;
    let mut rows = stmt.query([desk])?;
    let mut articles = Vec::new();
    while let Some(row) = rows.next()? {
        let article = Publication {
            artifact_id: row.get(0)?,
            sha256: row.get(1)?,
            title: row.get(2)?,
            content: row.get(3)?,
        };
        if sha256_hex(article.content.as_bytes()) != article.sha256 {
            return Err(ApiError::conflict(
                "publication_changed",
                "approved publication changed",
            ));
        }
        articles.push(article);
    }
    Ok(articles)
}

async fn inbox(State(state): State<AppState>, session: Session) -> Result<Json<Value>, ApiError> {
    state.db.with_conn(|conn| {
        let tx = conn.unchecked_transaction()?;
        let p = member(session.human(&tx)?)?;
        Ok(Json(json!({"approvals":desk_cards::inbox(&tx,&p)?})))
    })
}

async fn status(
    State(state): State<AppState>,
    session: Session,
    Path((desk, id)): Path<(String, String)>,
) -> Result<Json<Value>, ApiError> {
    state.db.with_conn(|conn| {
        let tx = conn.unchecked_transaction()?;
        let p = requester(&tx, &session, &desk)?;
        let status: Option<String> = tx
            .query_row(
                "SELECT status FROM desk_approvals WHERE id=?1 AND desk_id=?2 AND requester_id=?3",
                params![id, desk, p.user_id],
                |row| row.get(0),
            )
            .optional()?;
        Ok(Json(
            json!({"desk_id":desk,"approval_id":id,"status":status.ok_or_else(denied)?}),
        ))
    })
}
