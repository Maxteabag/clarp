use super::{belongs_to, member, Draft, Input};
use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::routing::{get, post};
use axum::{Json, Router};
use org_core::{
    auth::Session, bump_policy_revision_conn, now_ms, record_audit, sha256_hex, ApiError, AppState,
    Principal,
};
use rusqlite::{params, Connection, OptionalExtension};
use serde::Serialize;
use serde_json::{json, Value};

pub(super) fn router() -> Router<AppState> {
    Router::new()
        .route("/v1/skills/proposals", get(list).post(propose))
        .route("/v1/skills/proposals/{id}/approve", post(approve))
        .route("/v1/skills/proposals/{id}/reject", post(reject))
        .route("/v1/skills/proposals/{id}/withdraw", post(withdraw))
}

#[derive(Serialize)]
struct Proposal {
    id: String,
    proposer_id: String,
    scope: String,
    name: String,
    version: String,
    description: String,
    content: String,
    sha256: String,
    created_at: i64,
    status: String,
    reviewer_id: Option<String>,
    reviewed_at: Option<i64>,
    skill_id: Option<String>,
}

const SELECT: &str = "SELECT id,proposer_id,scope,name,version,description,content,sha256,
    created_at,status,reviewer_id,reviewed_at,skill_id FROM skill_proposals";

impl Proposal {
    fn read(row: &rusqlite::Row<'_>) -> rusqlite::Result<Self> {
        Ok(Self {
            id: row.get(0)?,
            proposer_id: row.get(1)?,
            scope: row.get(2)?,
            name: row.get(3)?,
            version: row.get(4)?,
            description: row.get(5)?,
            content: row.get(6)?,
            sha256: row.get(7)?,
            created_at: row.get(8)?,
            status: row.get(9)?,
            reviewer_id: row.get(10)?,
            reviewed_at: row.get(11)?,
            skill_id: row.get(12)?,
        })
    }

    fn by_id(conn: &Connection, id: &str) -> Result<Self, ApiError> {
        conn.query_row(&format!("{SELECT} WHERE id=?1"), [id], Self::read)
            .optional()?
            .ok_or_else(|| ApiError::not_found("proposal_not_found", "proposal not found"))
    }

    fn reviewer(&self, p: &Principal) -> bool {
        if self.scope == "personal" {
            return self.proposer_id == p.user_id;
        }
        p.can_manage_scope(&self.scope) && (self.proposer_id != p.user_id || p.is_org_owner())
    }

    fn revalidate(&self) -> Result<(), ApiError> {
        let candidate = Draft {
            consent: true,
            scope: self.scope.clone(),
            name: self.name.clone(),
            description: self.description.clone(),
            version: self.version.clone(),
            content: self.content.clone(),
        }
        .prepare()?;
        if candidate.content != self.content
            || candidate.description != self.description
            || sha256_hex(self.content.as_bytes()) != self.sha256
        {
            return Err(ApiError::conflict(
                "proposal_changed",
                "draft changed since submission",
            ));
        }
        Ok(())
    }
}

fn forbidden() -> ApiError {
    ApiError::forbidden("forbidden", "insufficient permissions for this queue")
}

async fn propose(
    State(state): State<AppState>,
    session: Session,
    Input(input): Input<Draft>,
) -> Result<(StatusCode, Json<Proposal>), ApiError> {
    // Authenticate before scanning and again after taking the write lock.
    state.db.with_conn(|conn| member(session.human(conn)?))?;
    let draft = input.prepare()?;
    let digest = sha256_hex(draft.content.as_bytes());
    state.db.write(|conn| {
        let p = member(session.human(conn)?)?;
        if draft.scope != "personal" && !belongs_to(&p, &draft.scope) {
            return Err(forbidden());
        }
        let id = format!("prop_{}", uuid::Uuid::new_v4().simple());
        let inserted = conn.execute(
            "INSERT INTO skill_proposals
             (id,proposer_id,scope,name,version,description,content,sha256,created_at)
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9)
             ON CONFLICT(proposer_id,scope,name,version,sha256) WHERE status='pending' DO NOTHING",
            params![
                id,
                p.user_id,
                draft.scope,
                draft.name,
                draft.version,
                draft.description,
                draft.content,
                digest,
                now_ms()
            ],
        )?;
        if inserted != 1 {
            return Err(ApiError::conflict(
                "duplicate_proposal",
                "draft already pending",
            ));
        }
        record_audit(
            conn,
            Some(&p.user_id),
            "skill.propose",
            &id,
            "pending",
            &json!({"scope":draft.scope}),
        )?;
        Ok((StatusCode::CREATED, Json(Proposal::by_id(conn, &id)?)))
    })
}

async fn list(State(state): State<AppState>, session: Session) -> Result<Json<Value>, ApiError> {
    state.db.with_conn(|conn| {
        let tx = conn.unchecked_transaction()?;
        let p = member(session.human(&tx)?)?;
        let mut stmt = tx.prepare(&format!(
            "{SELECT} WHERE proposer_id=?1 OR (scope!='personal' AND (?2 OR scope IN (
                SELECT 'group:'||g.slug FROM group_members m JOIN groups g ON m.group_id=g.id
                WHERE m.user_id=?1 AND m.is_group_admin=1
            ))) ORDER BY created_at DESC,id"
        ))?;
        let mut proposals = Vec::new();
        for item in stmt.query_map(params![p.user_id, p.is_org_admin()], Proposal::read)? {
            let proposal = item?;
            if proposal.proposer_id == p.user_id || proposal.reviewer(&p) {
                proposals.push(proposal);
            }
        }
        Ok(Json(json!({"proposals":proposals})))
    })
}

enum Review {
    Approve,
    Reject,
    Withdraw,
}

async fn approve(
    State(state): State<AppState>,
    session: Session,
    Path(id): Path<String>,
    body: Bytes,
) -> Result<Json<Value>, ApiError> {
    review(state, session, id, body, Review::Approve)
}

async fn reject(
    State(state): State<AppState>,
    session: Session,
    Path(id): Path<String>,
    body: Bytes,
) -> Result<Json<Value>, ApiError> {
    review(state, session, id, body, Review::Reject)
}

async fn withdraw(
    State(state): State<AppState>,
    session: Session,
    Path(id): Path<String>,
    body: Bytes,
) -> Result<Json<Value>, ApiError> {
    review(state, session, id, body, Review::Withdraw)
}

pub(super) fn empty(body: &Bytes) -> Result<(), ApiError> {
    if !body.is_empty() && serde_json::from_slice::<Value>(body).ok() != Some(json!({})) {
        return Err(ApiError::bad_request(
            "invalid_request",
            "empty body or {} required",
        ));
    }
    Ok(())
}

fn review(
    state: AppState,
    session: Session,
    id: String,
    body: Bytes,
    decision: Review,
) -> Result<Json<Value>, ApiError> {
    empty(&body)?;
    state.db.write(|conn| {
        let p = member(session.human(conn)?)?;
        let proposal = Proposal::by_id(conn, &id)?;
        let permitted = match decision {
            Review::Withdraw => proposal.proposer_id == p.user_id,
            Review::Approve | Review::Reject => proposal.reviewer(&p),
        };
        if !permitted {
            return Err(forbidden());
        }
        if proposal.status != "pending" {
            return Err(ApiError::conflict(
                "already_reviewed",
                "proposal is no longer pending",
            ));
        }
        let now = now_ms();
        let (status, skill_id, revision) = match decision {
            Review::Approve => {
                let skill = publish(conn, &proposal, &p, now)?;
                (
                    "approved",
                    Some(skill),
                    Some(bump_policy_revision_conn(conn)?),
                )
            }
            Review::Reject => ("rejected", None, None),
            Review::Withdraw => ("withdrawn", None, None),
        };
        let changed = conn.execute(
            "UPDATE skill_proposals SET status=?2,reviewer_id=?3,reviewed_at=?4,skill_id=?5
             WHERE id=?1 AND status='pending'",
            params![id, status, p.user_id, now, skill_id],
        )?;
        if changed != 1 {
            return Err(ApiError::conflict(
                "already_reviewed",
                "proposal is no longer pending",
            ));
        }
        record_audit(
            conn,
            Some(&p.user_id),
            "skill.review",
            &id,
            status,
            &json!({"skill_id":skill_id,"scope":proposal.scope,"policy_revision":revision}),
        )?;
        Ok(Json(
            json!({"id":id,"status":status,"skill_id":skill_id,"policy_revision":revision}),
        ))
    })
}

fn publish(
    conn: &Connection,
    draft: &Proposal,
    reviewer: &Principal,
    now: i64,
) -> Result<String, ApiError> {
    draft.revalidate()?;
    // Personal skills are namespaced internally. No request can supply the
    // owner, and the public bundle exposes just "personal".
    let scope = if draft.scope == "personal" {
        format!("personal:{}", draft.proposer_id)
    } else {
        draft.scope.clone()
    };
    // An approval must not overwrite or silently lose to an existing rule.
    let conflict: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM skills WHERE name=?1 COLLATE NOCASE AND
         ((scope=?2 AND (enabled<>0 OR version=?3)) OR (scope='org' AND enabled<>0)))",
        params![draft.name, scope, draft.version],
        |row| row.get(0),
    )?;
    if conflict {
        return Err(ApiError::conflict(
            "skill_conflict",
            "a managed skill already uses this name",
        ));
    }
    let id = format!("skl_{}", uuid::Uuid::new_v4().simple());
    conn.execute(
        "INSERT INTO skills
         (id,name,version,scope,description,policy,enabled,content,sha256,created_by,created_at,updated_at)
         VALUES (?1,?2,?3,?4,?5,'approved',1,?6,?7,?8,?9,?9)",
        params![id,draft.name,draft.version,scope,draft.description,draft.content,
                draft.sha256,reviewer.user_id,now],
    )?;
    record_audit(
        conn,
        Some(&reviewer.user_id),
        "skill.publish",
        &id,
        "success",
        &json!({"proposal_id":draft.id,"scope":draft.scope}),
    )?;
    Ok(id)
}
