use super::*;
use axum::response::{IntoResponse, Response};
use org_core::{auth::Session, desk_cards, Db};
use rusqlite::Connection;

pub(super) async fn list_approvals(
    State(state): State<AppState>,
    session: Session,
) -> Result<Response, ApiError> {
    let mut managed = std::collections::BTreeSet::new();
    let (principal, items) = state.db.with_conn(|db| {
        let tx = db.unchecked_transaction()?;
        let conn = &tx;
        let principal = session.principal(conn)?;
        if principal.is_external_guest() {
            return Err(ApiError::forbidden(
                "guest_forbidden",
                "external guests cannot list approvals",
            ));
        }

        let mut stmt = conn.prepare(
            "SELECT a.id, a.server_id, a.tool_name, a.arguments_json, a.requested_by_user_id,
                    a.agent_id, a.status, a.resolved_by_user_id, a.resolved_at, a.created_at,
                    s.scope
             FROM mcp_approvals a
             JOIN mcp_servers s ON s.id = a.server_id
             ORDER BY a.created_at DESC",
        )?;
        let mut rows = stmt.query([])?;
        let mut out = desk_cards::inbox(conn, &principal)?;
        while let Some(r) = rows.next()? {
            let scope: String = r.get(10)?;
            let req_uid: String = r.get(4)?;
            if req_uid != principal.user_id {
                if !principal.can_manage_scope(&scope) {
                    continue;
                }
                managed.insert(scope);
            }
            let args_json: String = r.get(3)?;
            out.push(serde_json::to_value(ApprovalCardView {
                approval_id: r.get(0)?,
                server_id: r.get(1)?,
                tool_name: r.get(2)?,
                arguments: serde_json::from_str(&args_json).unwrap_or(Value::Null),
                requested_by_user_id: req_uid,
                agent_id: r.get(5)?,
                status: r.get(6)?,
                resolved_by_user_id: r.get(7)?,
                resolved_at: r.get(8)?,
                created_at: r.get(9)?,
            })?);
        }
        out.sort_by_key(|v| std::cmp::Reverse(v["created_at"].as_i64().unwrap_or_default()));
        Ok((principal, out))
    })?;

    let response = Json(json!({ "approvals": items })).into_response();
    access::check_listing(&state.db, &session, &principal, |current| {
        managed.iter().all(|scope| current.can_manage_scope(scope))
    })?;
    Ok(response)
}

pub(super) async fn resolve_approval(
    State(state): State<AppState>,
    session: Session,
    Path(id): Path<String>,
    Json(req): Json<ResolveApprovalRequest>,
) -> Result<Json<Value>, ApiError> {
    if id.starts_with(desk_cards::PREFIX) {
        // The desktop console sends both fields for one tap. Require them
        // to describe exactly the same decision if both are present.
        let decision = req.decision.as_deref().unwrap_or_default();
        if req.status.is_some()
            || req
                .approved
                .is_some_and(|yes| yes != (decision == "approved"))
        {
            return Err(ApiError::bad_request(
                "invalid_decision",
                "use one explicit decision",
            ));
        }
        return state.db.write(|conn| {
            let p = session.human(conn)?;
            desk_cards::resolve(conn, &p, &id, decision).map(Json)
        });
    }
    let raw_decision = req
        .decision
        .or(req.status)
        .or_else(|| {
            req.approved
                .map(|b| if b { "approved" } else { "rejected" }.to_string())
        })
        .ok_or_else(|| {
            ApiError::bad_request(
                "missing_decision",
                "decision must be 'approved' or 'rejected'",
            )
        })?;

    let normalized = match raw_decision.to_ascii_lowercase().as_str() {
        "approved" | "approve" => "approved",
        "rejected" | "reject" | "denied" | "deny" => "rejected",
        _ => {
            return Err(ApiError::bad_request(
                "invalid_decision",
                "decision must be 'approved' or 'rejected'",
            ));
        }
    };

    let (server_id, tool_name, resolved_by, now) = state
        .db
        .write(|conn| {
            let principal = session.principal(conn)?;
            let Some(card) = Card::load(conn, &id)? else {
                return Err(ApiError::not_found(
                    "approval_not_found",
                    "approval card not found",
                ));
            };
            if !principal.can_manage_scope(&card.scope) {
                return Err(ApiError::forbidden(
                    "forbidden",
                    "only org_admin or group_admin for this server scope can resolve approvals",
                ));
            }
            if card.status != "pending" {
                return Err(ApiError::conflict(
                    "approval_already_resolved",
                    format!("approval is already '{}'", card.status),
                ));
            }
            let now = now_ms();
            if card.expired(conn, now)? {
                conn.execute(
                    "UPDATE mcp_approvals SET status='expired'
                     WHERE id=?1 AND status='pending'",
                    [&id],
                )?;
                return Ok(None);
            }
            let changed = conn.execute(
                "UPDATE mcp_approvals
                 SET status=?1, resolved_by_user_id=?2, resolved_at=?3
                 WHERE id=?4 AND status='pending'",
                params![normalized, principal.user_id, now, id],
            )?;
            if changed != 1 {
                return Err(ApiError::conflict(
                    "approval_already_resolved",
                    "approval is already resolved",
                ));
            }
            let (server_id, tool_name) = (card.server, card.tool);
            record_audit(
                conn,
                Some(&principal.user_id),
                "mcp.approval.resolve",
                &format!("approval:{id}"),
                normalized,
                &json!({
                    "approval_id": id,
                    "server_id": server_id,
                    "tool_name": tool_name,
                    "decision": normalized,
                }),
            )?;
            Ok(Some((server_id, tool_name, principal.user_id, now)))
        })?
        .ok_or_else(|| ApiError::gone("approval_expired", "approval request has expired"))?;

    Ok(Json(json!({
        "approval_id": id,
        "server_id": server_id,
        "tool_name": tool_name,
        "status": normalized,
        "resolved_by_user_id": resolved_by,
        "resolved_at": now,
    })))
}

// Runner principals have no users row. Their enrollment is independent of
// the administrator who created them.
fn active(conn: &Connection, id: &str) -> Result<bool, ApiError> {
    let (sql, key) = if let Some(runner) = id.strip_prefix("runner:") {
        (
            "SELECT EXISTS(SELECT 1 FROM runners WHERE id=?1 AND enrolled=1)",
            runner,
        )
    } else {
        (
            "SELECT EXISTS(SELECT 1 FROM users WHERE id=?1 AND active=1)",
            id,
        )
    };
    Ok(conn.query_row(sql, [key], |row| row.get(0))?)
}

struct Card {
    server: String,
    scope: String,
    tool: String,
    arguments: String,
    requester: String,
    resolver: Option<String>,
    status: String,
    expires_at: i64,
}

impl Card {
    fn load(conn: &Connection, id: &str) -> Result<Option<Self>, ApiError> {
        Ok(conn.query_row(
            "SELECT a.server_id, s.scope, a.tool_name, a.arguments_json, a.requested_by_user_id,
                    a.resolved_by_user_id, a.status, a.expires_at, a.created_at
             FROM mcp_approvals a JOIN mcp_servers s ON s.id=a.server_id
             WHERE a.id=?1",
            [id],
            |row| {
                let expires_at = row.get::<_, i64>(7)?;
                Ok(Self {
                    server: row.get(0)?,
                    scope: row.get(1)?,
                    tool: row.get(2)?,
                    arguments: row.get(3)?,
                    requester: row.get(4)?,
                    resolver: row.get(5)?,
                    status: row.get(6)?,
                    expires_at: if expires_at > 0 {
                        expires_at
                    } else {
                        row.get::<_, i64>(8)?.saturating_add(APPROVAL_TTL_MS)
                    },
                })
            },
        ).optional()?)
    }

    fn expired(&self, conn: &Connection, now: i64) -> Result<bool, ApiError> {
        if now > self.expires_at || !active(conn, &self.requester)? {
            return Ok(true);
        }
        match &self.resolver {
            Some(id) => Ok(!active(conn, id)?),
            None => Ok(false),
        }
    }
}

pub(super) struct Gateway<'a> {
    pub(super) db: &'a Db,
    pub(super) session: &'a Session,
    pub(super) initial: &'a Principal,
    pub(super) server: &'a McpServerPublic,
    pub(super) agent_id: Option<&'a str>,
    pub(super) started: Instant,
}

pub(super) struct Approval {
    id: String,
    tool: String,
    arguments: (String, String),
}

impl Approval {
    fn matches(&self, stored: &str) -> Result<bool, ApiError> {
        // New cards store canonical JSON. Reparse only a different encoding.
        if stored == self.arguments.0.as_str() {
            return Ok(true);
        }
        let value: Value = serde_json::from_str(stored).map_err(|_| {
            ApiError::forbidden(
                "approval_arguments_mismatch",
                "stored approval arguments are invalid",
            )
        })?;
        Ok(canonical_arguments_digest(&value) == self.arguments)
    }
}

impl Gateway<'_> {
    // A change in scope must not release data from the original scope to a
    // caller who has lost it, or give access to a newly restricted server.
    pub(super) fn reader(&self, conn: &Connection) -> Result<Principal, ApiError> {
        let current = access::current(conn, self.session, self.initial)?;
        let server = self.server;
        let scope: String = conn
            .query_row(
                "SELECT scope FROM mcp_servers WHERE id=?1",
                [&server.id],
                |row| row.get(0),
            )
            .optional()?
            .ok_or_else(|| ApiError::not_found("server_not_found", "MCP server not found"))?;
        if !current.can_read_scope(&server.scope) || !current.can_read_scope(&scope) {
            return Err(ApiError::forbidden(
                "forbidden_scope",
                "caller does not have access to this MCP server's scope",
            ));
        }
        Ok(current)
    }

    pub(super) fn request(&self, tool: &str, params: &Value) -> Result<String, ApiError> {
        let id = format!("apr_{}", uuid::Uuid::new_v4().simple());
        let (arguments, _) = canonical_arguments_digest(&normalized_approval_arguments(params));
        let server = &self.server.id;
        self.db.write(|conn| {
            let principal = self.reader(conn)?;
            let now = now_ms();
            conn.execute(
                "INSERT INTO mcp_approvals (
                    id, server_id, tool_name, arguments_json, requested_by_user_id,
                    agent_id, status, expires_at, created_at
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'pending', ?7, ?8)",
                params![
                    id,
                    server,
                    tool,
                    arguments,
                    principal.user_id,
                    self.agent_id,
                    now.saturating_add(APPROVAL_TTL_MS),
                    now
                ],
            )?;
            record_audit(
                conn,
                Some(&principal.user_id),
                "mcp.tools.call",
                &format!("mcp:{server}:{tool}"),
                "approval_required",
                &json!({
                    "user_id": principal.user_id,
                    "agent_id": self.agent_id,
                    "server_id": server,
                    "tool_name": tool,
                    "decision": "approval_required",
                    "approval_id": id,
                    "latency_ms": self.started.elapsed().as_millis() as i64,
                }),
            )?;
            Ok(id)
        })
    }

    pub(super) fn preview(
        &self,
        id: String,
        tool: &str,
        params: &Value,
    ) -> Result<Approval, ApiError> {
        let approval = Approval {
            id,
            tool: tool.to_owned(),
            arguments: canonical_arguments_digest(&normalized_approval_arguments(params)),
        };
        // Reject invalid retries before DNS. Keep a valid card revocable until
        // dispatch so retiring either party during lookup can still expire it.
        self.check(&approval, false)?;
        Ok(approval)
    }

    pub(super) fn before_dispatch(&self, approval: Option<&Approval>) -> Result<(), ApiError> {
        match approval {
            Some(approval) => self.check(approval, true),
            None => self.db.write(|conn| self.reader(conn).map(drop)),
        }
    }

    fn check(&self, approval: &Approval, consume: bool) -> Result<(), ApiError> {
        let server = &self.server.id;
        let tool = &approval.tool;
        let id = &approval.id;
        // Commit expiry and denial evidence before returning the client error.
        // Other failures still roll back the transaction.
        self.db.write(|conn| {
            let principal = self.reader(conn)?;
            let card = Card::load(conn, id)?
                .ok_or_else(|| ApiError::forbidden("invalid_approval", "approval_id not found"))?;
            if card.server != *server || card.tool != *tool {
                return Err(ApiError::forbidden(
                    "approval_mismatch",
                    "approval_id does not match server or tool",
                ));
            }
            if card.requester != principal.user_id
                && !(self.initial.is_org_admin() && principal.is_org_admin())
            {
                return Err(ApiError::forbidden(
                    "approval_mismatch",
                    "approval_id belongs to another user",
                ));
            }
            if card.status != "approved" {
                return Err(ApiError::forbidden(
                    "approval_not_approved",
                    format!("approval status is '{}', expected 'approved'", card.status),
                ));
            }
            if card.expired(conn, now_ms())? {
                conn.execute(
                    "UPDATE mcp_approvals SET status = 'expired' WHERE id=?1 AND status='approved'",
                    [id],
                )?;
                return Ok(Err(ApiError::gone(
                    "approval_expired",
                    "approval has expired",
                )));
            }
            if !approval.matches(&card.arguments)? {
                record_audit(
                    conn,
                    Some(&principal.user_id),
                    "mcp.tools.call",
                    &format!("mcp:{server}:{tool}"),
                    "denied",
                    &json!({
                        "user_id": principal.user_id,
                        "agent_id": self.agent_id,
                        "server_id": server,
                        "tool_name": tool,
                        "approval_id": id,
                        "decision": "approval_arguments_mismatch",
                        "latency_ms": self.started.elapsed().as_millis() as i64,
                    }),
                )?;
                return Ok(Err(ApiError::forbidden(
                    "approval_arguments_mismatch",
                    "tool arguments do not match the approved request",
                )));
            }
            if consume
                && conn.execute(
                    "UPDATE mcp_approvals SET status='consumed' WHERE id=?1 AND status='approved'",
                    [id],
                )? != 1
            {
                return Err(ApiError::forbidden(
                    "approval_not_approved",
                    "approval was already consumed",
                ));
            }
            Ok(Ok(()))
        })?
    }
}
