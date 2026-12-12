//! Native Org approval cards for the gateway and member-owned OAuth grants.
use super::*;

#[derive(Debug, Deserialize)]
pub(super) struct ResolveApprovalRequest {
    #[serde(default)]
    decision: Option<String>,
    #[serde(default)]
    status: Option<String>,
    #[serde(default)]
    approved: Option<bool>,
}

#[derive(Debug, Serialize)]
struct ApprovalCardView {
    approval_id: String,
    server_id: String,
    tool_name: String,
    arguments: Value,
    requested_by_user_id: String,
    agent_id: Option<String>,
    status: String,
    resolved_by_user_id: Option<String>,
    resolved_at: Option<i64>,
    created_at: i64,
}

pub(super) async fn list_approvals(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<Value>, ApiError> {
    let bearer = org_core::auth::bearer_from_headers(&headers)?;
    let items = state.db.with_conn(|conn| {
        let principal = org_core::authenticate_token(conn, &bearer)?;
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
             UNION ALL SELECT id,server_id,tool_name,arguments_json,requested_by_user_id,
                    agent_id,status,resolved_by_user_id,resolved_at,created_at,'org'
             FROM connector_approvals WHERE expires_at > ?1 ORDER BY 10 DESC",
        )?;
        let mut rows = stmt.query([now_ms()])?;
        let mut out = Vec::new();
        while let Some(r) = rows.next()? {
            let scope: String = r.get(10)?;
            let req_uid: String = r.get(4)?;
            let approval_id: String = r.get(0)?;
            let human = principal.device_id.is_some()
                && principal.host_id.is_none()
                && !principal.is_runner;
            let manager =
                principal.can_manage_scope(&scope) && (!approval_id.starts_with("oauth_") || human);
            if !manager && req_uid != principal.user_id {
                continue;
            }
            let args_json: String = r.get(3)?;
            out.push(ApprovalCardView {
                approval_id,
                server_id: r.get(1)?,
                tool_name: r.get(2)?,
                arguments: serde_json::from_str(&args_json).unwrap_or(Value::Null),
                requested_by_user_id: req_uid,
                agent_id: r.get(5)?,
                status: r.get(6)?,
                resolved_by_user_id: r.get(7)?,
                resolved_at: r.get(8)?,
                created_at: r.get(9)?,
            });
        }
        Ok(out)
    })?;

    Ok(Json(json!({ "approvals": items })))
}

pub(super) async fn resolve_approval(
    State(state): State<AppState>,
    principal: Principal,
    Path(id): Path<String>,
    headers: HeaderMap,
    Json(req): Json<ResolveApprovalRequest>,
) -> Result<Json<Value>, ApiError> {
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

    let now = now_ms();
    let resolution = state.db.write(|conn| {
        let connector = id.starts_with("oauth_");
        if connector {
            let bearer = org_core::auth::bearer_from_headers(&headers)?;
            let fresh = org_core::authenticate_token(conn, &bearer)?;
            if !fresh.is_org_admin() || fresh.host_id.is_some() || fresh.device_id.is_none()
                || fresh.user_id != principal.user_id {
                return Err(ApiError::forbidden("forbidden", "signed-in administrator required"));
            }
        }
        type ResolveRow = (String, String, String, String, i64, i64);
        let row: Option<ResolveRow> = conn
            .query_row(
                "SELECT a.server_id, a.tool_name, a.status, s.scope, a.created_at, a.expires_at
                 FROM mcp_approvals a
                 JOIN mcp_servers s ON s.id = a.server_id
                 WHERE a.id = ?1
                 UNION ALL SELECT server_id,tool_name,status,'org',created_at,expires_at
                 FROM connector_approvals WHERE id=?1",
                params![id],
                |r| {
                    Ok((
                        r.get(0)?,
                        r.get(1)?,
                        r.get(2)?,
                        r.get(3)?,
                        r.get(4)?,
                        r.get(5)?,
                    ))
                },
            )
            .optional()?;
        let Some((server_id, tool_name, current_status, scope, created_at, expires_at)) = row
        else {
            return Err(ApiError::not_found(
                "approval_not_found",
                "approval card not found",
            ));
        };
        if !principal.can_manage_scope(&scope) {
            return Err(ApiError::forbidden(
                "forbidden",
                "only org_admin or group_admin for this server scope can resolve approvals",
            ));
        }
        if current_status != "pending" {
            return Err(ApiError::conflict(
                "approval_already_resolved",
                format!("approval is already '{current_status}'"),
            ));
        }
        let effective_expires_at = if expires_at > 0 {
            expires_at
        } else {
            created_at.saturating_add(APPROVAL_TTL_MS)
        };
        if now > effective_expires_at {
            conn.execute(
                if connector {
                    "UPDATE connector_approvals SET status='expired' WHERE id=?1 AND status='pending'"
                } else {
                    "UPDATE mcp_approvals SET status='expired' WHERE id=?1 AND status='pending'"
                },
                params![id],
            )?;
            return Ok(None);
        }
        conn.execute(
            if connector {
                "UPDATE connector_approvals SET status=?1,resolved_by_user_id=?2,resolved_at=?3 WHERE id=?4"
            } else {
                "UPDATE mcp_approvals SET status=?1,resolved_by_user_id=?2,resolved_at=?3 WHERE id=?4"
            },
            params![normalized, principal.user_id, now, id],
        )?;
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
        Ok(Some((server_id, tool_name)))
    })?;
    let (server_id, tool_name) = resolution
        .ok_or_else(|| ApiError::gone("approval_expired", "approval request has expired"))?;

    Ok(Json(json!({
        "approval_id": id,
        "server_id": server_id,
        "tool_name": tool_name,
        "status": normalized,
        "resolved_by_user_id": principal.user_id,
        "resolved_at": now,
    })))
}
