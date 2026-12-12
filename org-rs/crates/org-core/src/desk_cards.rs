//! Durable front-desk opinions shown in the Org approval inbox. No gateway
//! credential, tool request or chat delivery is created by either choice.
use crate::{now_ms, record_audit, ApiError, Principal};
use rusqlite::{params, Connection, OptionalExtension};
use serde_json::{json, Value};

pub const PREFIX: &str = "desk_apr_";

const SELECT: &str = "SELECT a.id,a.desk_id,d.owner_user_id,a.requester_id,a.question,
    a.status,a.created_at,a.resolved_at FROM desk_approvals a
    JOIN front_desks d ON d.id=a.desk_id WHERE d.accepted=1";

fn card(row: &rusqlite::Row<'_>) -> rusqlite::Result<Value> {
    let id: String = row.get(0)?;
    let desk: String = row.get(1)?;
    let owner: String = row.get(2)?;
    let requester: String = row.get(3)?;
    let question: String = row.get(4)?;
    let status: String = row.get(5)?;
    let created_at: i64 = row.get(6)?;
    let resolved_at: Option<i64> = row.get(7)?;
    let path = format!("/v1/approvals/{id}/resolve");
    let actions = if status == "pending" {
        json!([
            {"label":"Yes","method":"POST","path":path,"body":{"decision":"approved"}},
            {"label":"No","method":"POST","path":path,"body":{"decision":"rejected"}}
        ])
    } else {
        json!([])
    };
    // Older Org clients show only the server and tool lines. The question
    // itself must be legible before either of the two buttons is tapped.
    Ok(json!({
        "approval_id":id, "server_id":format!("Front desk · {desk}"), "tool_name":question,
        "arguments":{"desk_id":desk,"question":question,"effect":"opinion_only"},
        "requested_by_user_id":requester,"agent_id":null,"status":status,
        "created_at":created_at,"resolved_at":resolved_at,
        "resolved_by_user_id":resolved_at.map(|_| &owner),
        "owner_user_id":owner, "desk_id":desk, "kind":"decision", "decision_id":id,
        "response_type":"approval", "title":format!("Review for {desk}"),
        "question":question, "context":"This records your judgment. No action will run.",
        "yes_label":"Yes","no_label":"No","urgency":"normal","blocks_progress":false,
        "response_effort":"review","revision":if resolved_at.is_some() {2} else {1},
        "actions":actions
    }))
}

fn by_id(conn: &Connection, id: &str) -> Result<Value, ApiError> {
    conn.query_row(&format!("{SELECT} AND a.id=?1"), [id], card)
        .optional()?
        .ok_or_else(|| ApiError::not_found("approval_not_found", "approval not found"))
}

/// Called only after checking the requester's membership under the same
/// writer reservation. A retry reuses the pending card and its audit record.
pub fn open(
    conn: &Connection,
    desk: &str,
    requester: &str,
    question: &str,
) -> Result<Value, ApiError> {
    let id = format!("{PREFIX}{}", uuid::Uuid::new_v4().simple());
    let inserted = conn.execute(
        "INSERT INTO desk_approvals(id,desk_id,group_id,requester_id,question,created_at)
         SELECT ?1,d.id,d.group_id,?3,?4,?5 FROM front_desks d WHERE d.id=?2 AND d.accepted=1
         ON CONFLICT(desk_id,requester_id,question) WHERE status='pending' DO NOTHING",
        params![id, desk, requester, question, now_ms()],
    )?;
    if inserted == 1 {
        record_audit(
            conn,
            Some(requester),
            "front_desk.escalate",
            &id,
            "pending",
            &json!({"desk_id":desk}),
        )?;
        return by_id(conn, &id);
    }
    Ok(conn.query_row(
        &format!(
            "{SELECT} AND a.desk_id=?1 AND a.requester_id=?2
        AND a.question=?3 AND a.status='pending'"
        ),
        params![desk, requester, question],
        card,
    )?)
}

pub fn inbox(conn: &Connection, principal: &Principal) -> Result<Vec<Value>, ApiError> {
    if !principal.is_human() || principal.is_external_guest() {
        return Ok(Vec::new());
    }
    let mut stmt = conn.prepare(&format!(
        "{SELECT} AND d.owner_user_id=?1 AND a.status='pending' ORDER BY a.created_at DESC,a.id"
    ))?;
    let cards = stmt
        .query_map([&principal.user_id], card)?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(cards)
}

pub fn resolve(
    conn: &Connection,
    p: &Principal,
    id: &str,
    decision: &str,
) -> Result<Value, ApiError> {
    let forbidden = || ApiError::forbidden("forbidden", "only the designated owner can answer");
    if !p.is_human() || p.is_external_guest() {
        return Err(forbidden());
    }
    if !matches!(decision, "approved" | "rejected") {
        return Err(ApiError::bad_request(
            "invalid_decision",
            "expected approved or rejected",
        ));
    }
    let owner: Option<String> = conn
        .query_row(
            "SELECT d.owner_user_id FROM front_desks d JOIN desk_approvals a ON d.id=a.desk_id
         WHERE a.id=?1 AND d.accepted=1",
            [id],
            |row| row.get(0),
        )
        .optional()?;
    if owner.as_deref() != Some(&p.user_id) {
        return Err(forbidden());
    }
    let changed = conn.execute(
        "UPDATE desk_approvals SET status=?2,resolved_at=?3 WHERE id=?1 AND status='pending'",
        params![id, decision, now_ms()],
    )?;
    if changed != 1 {
        return Err(ApiError::conflict(
            "approval_already_resolved",
            "approval is no longer pending",
        ));
    }
    record_audit(
        conn,
        Some(&p.user_id),
        "front_desk.resolve",
        id,
        decision,
        &json!({}),
    )?;
    by_id(conn, id)
}
