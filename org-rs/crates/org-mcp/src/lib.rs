use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::routing::{get, post};
use axum::{Json, Router};
use org_core::{
    bump_policy_revision_conn, now_ms, record_audit, ApiError, AppState, McpServerPublic, Principal,
};
use rusqlite::{params, OptionalExtension};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::time::Instant;

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/v1/mcp/servers", post(register_server).get(list_servers))
        .route("/v1/mcp/gateway/{server_id}", post(gateway_proxy))
        .route("/v1/approvals", get(list_approvals))
        .route("/v1/approvals/{id}/resolve", post(resolve_approval))
}

#[derive(Debug, Deserialize)]
pub struct RegisterServerRequest {
    pub id: String,
    pub name: String,
    pub transport: String,
    #[serde(default)]
    pub url: Option<String>,
    #[serde(default)]
    pub command: Option<String>,
    #[serde(default)]
    pub args: Vec<String>,
    pub scope: String,
    #[serde(default = "default_policy")]
    pub policy: String,
    #[serde(default)]
    pub requires_approval_tools: Vec<String>,
    #[serde(default)]
    pub upstream_headers: BTreeMap<String, String>,
}

fn default_policy() -> String {
    "approved".to_string()
}

#[derive(Debug, Clone)]
struct McpServerRecord {
    public: McpServerPublic,
    upstream_headers: BTreeMap<String, String>,
}

#[derive(Debug, Deserialize)]
struct JsonRpcRequest {
    #[serde(default = "default_jsonrpc")]
    jsonrpc: String,
    #[serde(default)]
    id: Option<Value>,
    method: String,
    #[serde(default)]
    params: Value,
}

fn default_jsonrpc() -> String {
    "2.0".to_string()
}

#[derive(Debug, Deserialize)]
struct ResolveApprovalRequest {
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

fn valid_scope(scope: &str) -> bool {
    scope == "org" || scope.strip_prefix("group:").is_some_and(|s| !s.is_empty())
}

fn valid_transport(transport: &str) -> bool {
    matches!(transport, "streamable_http" | "stdio")
}

fn valid_policy(policy: &str) -> bool {
    matches!(policy, "required" | "approved" | "denied")
}

fn load_server_by_id(
    conn: &rusqlite::Connection,
    server_id: &str,
) -> Result<Option<McpServerRecord>, ApiError> {
    let row = conn
        .query_row(
            "SELECT id, name, transport, url, command, args_json, scope, policy,
                    requires_approval_tools_json, upstream_headers_json
             FROM mcp_servers WHERE id = ?1",
            params![server_id],
            |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, Option<String>>(3)?,
                    r.get::<_, Option<String>>(4)?,
                    r.get::<_, String>(5)?,
                    r.get::<_, String>(6)?,
                    r.get::<_, String>(7)?,
                    r.get::<_, String>(8)?,
                    r.get::<_, String>(9)?,
                ))
            },
        )
        .optional()?;

    let Some((
        id,
        name,
        transport,
        url,
        command,
        args_json,
        scope,
        policy,
        requires_approval_json,
        upstream_headers_json,
    )) = row
    else {
        return Ok(None);
    };

    let args: Vec<String> = serde_json::from_str(&args_json).unwrap_or_default();
    let requires_approval_tools: Vec<String> =
        serde_json::from_str(&requires_approval_json).unwrap_or_default();
    let upstream_headers: BTreeMap<String, String> =
        serde_json::from_str(&upstream_headers_json).unwrap_or_default();

    Ok(Some(McpServerRecord {
        public: McpServerPublic {
            id,
            name,
            transport,
            url,
            command,
            args,
            scope,
            policy,
            requires_approval_tools,
        },
        upstream_headers,
    }))
}

async fn register_server(
    State(state): State<AppState>,
    principal: Principal,
    Json(req): Json<RegisterServerRequest>,
) -> Result<(StatusCode, Json<McpServerPublic>), ApiError> {
    if req.id.trim().is_empty() || req.name.trim().is_empty() {
        return Err(ApiError::bad_request(
            "invalid_server",
            "id and name must be non-empty",
        ));
    }
    if !valid_transport(&req.transport) {
        return Err(ApiError::bad_request(
            "invalid_transport",
            "transport must be streamable_http or stdio",
        ));
    }
    if !valid_scope(&req.scope) {
        return Err(ApiError::bad_request(
            "invalid_scope",
            "scope must be 'org' or 'group:<slug>'",
        ));
    }
    if !valid_policy(&req.policy) {
        return Err(ApiError::bad_request(
            "invalid_policy",
            "policy must be required, approved, or denied",
        ));
    }
    if !principal.can_manage_scope(&req.scope) {
        return Err(ApiError::forbidden(
            "forbidden",
            "insufficient privileges to manage MCP servers for this scope",
        ));
    }

    let now = now_ms();
    let args_json = serde_json::to_string(&req.args)?;
    let requires_approval_json = serde_json::to_string(&req.requires_approval_tools)?;
    let upstream_headers_json = serde_json::to_string(&req.upstream_headers)?;

    state.db.with_conn(|conn| {
        conn.execute(
            "INSERT INTO mcp_servers (
                id, name, transport, url, command, args_json, scope, policy,
                requires_approval_tools_json, upstream_headers_json, created_by, created_at
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)
             ON CONFLICT(id) DO UPDATE SET
                name = excluded.name,
                transport = excluded.transport,
                url = excluded.url,
                command = excluded.command,
                args_json = excluded.args_json,
                scope = excluded.scope,
                policy = excluded.policy,
                requires_approval_tools_json = excluded.requires_approval_tools_json,
                upstream_headers_json = excluded.upstream_headers_json",
            params![
                req.id,
                req.name,
                req.transport,
                req.url,
                req.command,
                args_json,
                req.scope,
                req.policy,
                requires_approval_json,
                upstream_headers_json,
                principal.user_id,
                now
            ],
        )?;
        bump_policy_revision_conn(conn)?;
        record_audit(
            conn,
            Some(&principal.user_id),
            "mcp.server.register",
            &format!("mcp:{}", req.id),
            "allowed",
            &json!({
                "server_id": req.id,
                "scope": req.scope,
                "policy": req.policy,
                "transport": req.transport,
                "has_upstream_headers": !req.upstream_headers.is_empty(),
            }),
        )?;
        Ok(())
    })?;

    let public = McpServerPublic {
        id: req.id,
        name: req.name,
        transport: req.transport,
        url: req.url,
        command: req.command,
        args: req.args,
        scope: req.scope,
        policy: req.policy,
        requires_approval_tools: req.requires_approval_tools,
    };

    Ok((StatusCode::CREATED, Json(public)))
}

async fn list_servers(
    State(state): State<AppState>,
    principal: Principal,
) -> Result<Json<Value>, ApiError> {
    if principal.is_external_guest() {
        return Err(ApiError::forbidden(
            "guest_forbidden",
            "external guests cannot list the org MCP catalog",
        ));
    }

    let servers = state.db.with_conn(|conn| {
        let mut stmt = conn.prepare(
            "SELECT id, name, transport, url, command, args_json, scope, policy,
                    requires_approval_tools_json
             FROM mcp_servers
             ORDER BY created_at ASC, id ASC",
        )?;
        let mut rows = stmt.query([])?;
        let mut out = Vec::new();
        while let Some(r) = rows.next()? {
            let scope: String = r.get(6)?;
            if !principal.can_read_scope(&scope) {
                continue;
            }
            let args_json: String = r.get(5)?;
            let req_approval_json: String = r.get(8)?;
            out.push(McpServerPublic {
                id: r.get(0)?,
                name: r.get(1)?,
                transport: r.get(2)?,
                url: r.get(3)?,
                command: r.get(4)?,
                args: serde_json::from_str(&args_json).unwrap_or_default(),
                scope,
                policy: r.get(7)?,
                requires_approval_tools: serde_json::from_str(&req_approval_json)
                    .unwrap_or_default(),
            });
        }
        Ok(out)
    })?;

    Ok(Json(json!({ "servers": servers })))
}

fn extract_approval_id(headers: &HeaderMap, params: &Value) -> Option<String> {
    if let Some(val) = headers
        .get("x-pod-approval-id")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return Some(val.to_string());
    }
    if let Some(val) = params
        .get("approval_id")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        return Some(val.to_string());
    }
    if let Some(val) = params
        .get("_meta")
        .and_then(|m| m.get("approval_id"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        return Some(val.to_string());
    }
    params
        .get("arguments")
        .and_then(|a| a.get("approval_id"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
}

fn extract_agent_id(headers: &HeaderMap, params: &Value) -> Option<String> {
    if let Some(val) = headers
        .get("x-pod-agent-id")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return Some(val.to_string());
    }
    params
        .get("_meta")
        .and_then(|m| m.get("agent_id"))
        .and_then(Value::as_str)
        .or_else(|| params.get("agent_id").and_then(Value::as_str))
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
}

async fn gateway_proxy(
    State(state): State<AppState>,
    principal: Principal,
    Path(server_id): Path<String>,
    headers: HeaderMap,
    Json(req): Json<JsonRpcRequest>,
) -> Result<(StatusCode, Json<Value>), ApiError> {
    let started = Instant::now();

    if principal.is_external_guest() {
        return Err(ApiError::forbidden(
            "guest_forbidden",
            "external guests cannot invoke org MCP servers",
        ));
    }

    let server = state
        .db
        .with_conn(|conn| load_server_by_id(conn, &server_id))?
        .ok_or_else(|| ApiError::not_found("server_not_found", "MCP server not found"))?;

    let agent_id = extract_agent_id(&headers, &req.params);
    let tool_name = if req.method == "tools/call" {
        req.params
            .get("name")
            .and_then(Value::as_str)
            .map(ToString::to_string)
    } else {
        None
    };

    if !principal.can_read_scope(&server.public.scope) {
        let _ = state.db.audit(
            Some(&principal.user_id),
            "mcp.gateway.call",
            &format!("mcp:{server_id}"),
            "denied",
            json!({
                "user_id": principal.user_id,
                "agent_id": agent_id,
                "server_id": server_id,
                "tool_name": tool_name,
                "decision": "forbidden_scope",
                "latency_ms": started.elapsed().as_millis() as i64,
            }),
        );
        return Err(ApiError::forbidden(
            "forbidden_scope",
            "caller does not have access to this MCP server's scope",
        ));
    }

    if server.public.policy == "denied" {
        let _ = state.db.audit(
            Some(&principal.user_id),
            "mcp.gateway.call",
            &format!("mcp:{server_id}"),
            "denied",
            json!({
                "user_id": principal.user_id,
                "agent_id": agent_id,
                "server_id": server_id,
                "tool_name": tool_name,
                "decision": "server_denied",
                "latency_ms": started.elapsed().as_millis() as i64,
            }),
        );
        return Err(ApiError::forbidden(
            "server_denied",
            "this MCP server is denied by org policy",
        ));
    }

    let rpc_id = req.id.clone().unwrap_or(Value::Null);

    // Check requires_approval_tools gate on tools/call.
    if req.method == "tools/call" {
        let Some(ref tname) = tool_name else {
            return Err(ApiError::bad_request(
                "missing_tool_name",
                "tools/call params must include 'name'",
            ));
        };

        let needs_approval = server
            .public
            .requires_approval_tools
            .iter()
            .any(|t| t == tname);

        if needs_approval {
            let approval_id = extract_approval_id(&headers, &req.params);
            match approval_id {
                Some(ref apr_id) => {
                    state.db.with_conn(|conn| {
                        let row: Option<(String, String, String, String)> = conn
                            .query_row(
                                "SELECT server_id, tool_name, requested_by_user_id, status
                                 FROM mcp_approvals WHERE id = ?1",
                                params![apr_id],
                                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
                            )
                            .optional()?;
                        let Some((s_id, t_name, req_uid, status)) = row else {
                            return Err(ApiError::forbidden(
                                "invalid_approval",
                                "approval_id not found",
                            ));
                        };
                        if s_id != server_id || t_name != *tname {
                            return Err(ApiError::forbidden(
                                "approval_mismatch",
                                "approval_id does not match server or tool",
                            ));
                        }
                        if req_uid != principal.user_id && !principal.is_org_admin() {
                            return Err(ApiError::forbidden(
                                "approval_mismatch",
                                "approval_id belongs to another user",
                            ));
                        }
                        if status != "approved" {
                            return Err(ApiError::forbidden(
                                "approval_not_approved",
                                format!("approval status is '{status}', expected 'approved'"),
                            ));
                        }
                        conn.execute(
                            "UPDATE mcp_approvals SET status = 'consumed' WHERE id = ?1",
                            params![apr_id],
                        )?;
                        Ok(())
                    })?;
                }
                None => {
                    let apr_id = format!("apr_{}", uuid::Uuid::new_v4().simple());
                    let arguments = req
                        .params
                        .get("arguments")
                        .cloned()
                        .unwrap_or_else(|| json!({}));
                    let args_str = serde_json::to_string(&arguments)?;
                    let now = now_ms();
                    state.db.with_conn(|conn| {
                        conn.execute(
                            "INSERT INTO mcp_approvals (
                                id, server_id, tool_name, arguments_json, requested_by_user_id,
                                agent_id, status, created_at
                             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'pending', ?7)",
                            params![
                                apr_id,
                                server_id,
                                tname,
                                args_str,
                                principal.user_id,
                                agent_id,
                                now
                            ],
                        )?;
                        record_audit(
                            conn,
                            Some(&principal.user_id),
                            "mcp.tools.call",
                            &format!("mcp:{server_id}:{tname}"),
                            "approval_required",
                            &json!({
                                "user_id": principal.user_id,
                                "agent_id": agent_id,
                                "server_id": server_id,
                                "tool_name": tname,
                                "decision": "approval_required",
                                "approval_id": apr_id,
                                "latency_ms": started.elapsed().as_millis() as i64,
                            }),
                        )?;
                        Ok(())
                    })?;

                    return Ok((
                        StatusCode::OK,
                        Json(json!({
                            "jsonrpc": "2.0",
                            "id": rpc_id,
                            "result": {
                                "status": "approval_required",
                                "approval_required": true,
                                "approval_id": apr_id,
                                "server_id": server_id,
                                "tool_name": tname,
                                "message": "Admin approval is required before invoking this tool"
                            }
                        })),
                    ));
                }
            }
        }
    }

    let upstream_url = server
        .public
        .url
        .as_deref()
        .filter(|u| !u.trim().is_empty())
        .ok_or_else(|| {
            ApiError::bad_request(
                "missing_upstream_url",
                "MCP server has no streamable_http upstream url configured",
            )
        })?;

    // Build clean JSON-RPC request for upstream (never leaking client auth headers).
    let upstream_payload = json!({
        "jsonrpc": req.jsonrpc,
        "id": rpc_id,
        "method": req.method,
        "params": req.params,
    });

    let mut out_req = state
        .http_client
        .post(upstream_url)
        .header("Content-Type", "application/json")
        .header("Accept", "application/json, text/event-stream");

    for (k, v) in &server.upstream_headers {
        out_req = out_req.header(k.as_str(), v.as_str());
    }

    let upstream_resp = out_req.json(&upstream_payload).send().await.map_err(|e| {
        ApiError::new(
            StatusCode::BAD_GATEWAY,
            "upstream_unreachable",
            format!("failed to reach upstream MCP server: {e}"),
        )
    })?;

    let upstream_status = upstream_resp.status().as_u16();
    let resp_body: Value = upstream_resp.json().await.map_err(|e| {
        ApiError::new(
            StatusCode::BAD_GATEWAY,
            "upstream_invalid_json",
            format!("upstream MCP server returned invalid JSON: {e}"),
        )
    })?;

    let latency_ms = started.elapsed().as_millis() as i64;
    let audit_action = if req.method == "tools/call" {
        "mcp.tools.call"
    } else {
        "mcp.gateway.forward"
    };
    let resource = match &tool_name {
        Some(t) => format!("mcp:{server_id}:{t}"),
        None => format!("mcp:{server_id}"),
    };

    state.db.audit(
        Some(&principal.user_id),
        audit_action,
        &resource,
        "allowed",
        json!({
            "user_id": principal.user_id,
            "agent_id": agent_id,
            "server_id": server_id,
            "tool_name": tool_name,
            "method": req.method,
            "decision": "allowed",
            "upstream_status": upstream_status,
            "latency_ms": latency_ms,
        }),
    )?;

    let status = StatusCode::from_u16(upstream_status).unwrap_or(StatusCode::OK);
    Ok((status, Json(resp_body)))
}

async fn list_approvals(
    State(state): State<AppState>,
    principal: Principal,
) -> Result<Json<Value>, ApiError> {
    if principal.is_external_guest() {
        return Err(ApiError::forbidden(
            "guest_forbidden",
            "external guests cannot list approvals",
        ));
    }

    let items = state.db.with_conn(|conn| {
        let mut stmt = conn.prepare(
            "SELECT a.id, a.server_id, a.tool_name, a.arguments_json, a.requested_by_user_id,
                    a.agent_id, a.status, a.resolved_by_user_id, a.resolved_at, a.created_at,
                    s.scope
             FROM mcp_approvals a
             JOIN mcp_servers s ON s.id = a.server_id
             ORDER BY a.created_at DESC",
        )?;
        let mut rows = stmt.query([])?;
        let mut out = Vec::new();
        while let Some(r) = rows.next()? {
            let scope: String = r.get(10)?;
            let req_uid: String = r.get(4)?;
            if !principal.can_manage_scope(&scope) && req_uid != principal.user_id {
                continue;
            }
            let args_json: String = r.get(3)?;
            out.push(ApprovalCardView {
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
            });
        }
        Ok(out)
    })?;

    Ok(Json(json!({ "approvals": items })))
}

async fn resolve_approval(
    State(state): State<AppState>,
    principal: Principal,
    Path(id): Path<String>,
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
    let (server_id, tool_name) = state.db.with_conn(|conn| {
        let row: Option<(String, String, String, String)> = conn
            .query_row(
                "SELECT a.server_id, a.tool_name, a.status, s.scope
                 FROM mcp_approvals a
                 JOIN mcp_servers s ON s.id = a.server_id
                 WHERE a.id = ?1",
                params![id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .optional()?;
        let Some((server_id, tool_name, current_status, scope)) = row else {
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
        conn.execute(
            "UPDATE mcp_approvals
             SET status = ?1, resolved_by_user_id = ?2, resolved_at = ?3
             WHERE id = ?4",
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
        Ok((server_id, tool_name))
    })?;

    Ok(Json(json!({
        "approval_id": id,
        "server_id": server_id,
        "tool_name": tool_name,
        "status": normalized,
        "resolved_by_user_id": principal.user_id,
        "resolved_at": now,
    })))
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::Request;
    use org_core::{create_test_user_and_token, verify_audit_chain, Role};
    use std::sync::Arc;
    use tokio::sync::Mutex;
    use tower::ServiceExt;

    async fn spawn_mock_upstream_mcp() -> (String, Arc<Mutex<Vec<(String, Value)>>>) {
        let captured: Arc<Mutex<Vec<(String, Value)>>> = Arc::new(Mutex::new(Vec::new()));
        let cap_clone = Arc::clone(&captured);

        let mock_app = Router::new().route(
            "/mcp",
            post(move |headers: HeaderMap, Json(body): Json<Value>| {
                let cap = Arc::clone(&cap_clone);
                async move {
                    let auth = headers
                        .get("authorization")
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or("")
                        .to_string();
                    cap.lock().await.push((auth.clone(), body.clone()));
                    let id = body.get("id").cloned().unwrap_or(json!(1));
                    let method = body
                        .get("method")
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    let resp = match method {
                        "tools/list" => json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": {
                                "tools": [
                                    {"name": "list_deals"},
                                    {"name": "send_email"}
                                ]
                            }
                        }),
                        "tools/call" => {
                            let tool = body["params"]["name"].as_str().unwrap_or("unknown");
                            json!({
                                "jsonrpc": "2.0",
                                "id": id,
                                "result": {
                                    "content": [{
                                        "type": "text",
                                        "text": format!("executed {tool} with auth={auth}")
                                    }]
                                }
                            })
                        }
                        _ => json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "error": {"code": -32601, "message": "method not found"}
                        }),
                    };
                    Json(resp)
                }
            }),
        );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind mock upstream");
        let addr = listener.local_addr().expect("local addr");
        tokio::spawn(async move {
            let _ = axum::serve(listener, mock_app).await;
        });
        (format!("http://{addr}/mcp"), captured)
    }

    async fn send_json(
        app: &Router,
        method: &str,
        uri: &str,
        token: &str,
        body: Option<Value>,
    ) -> (StatusCode, Value) {
        let mut builder = Request::builder()
            .method(method)
            .uri(uri)
            .header("Authorization", format!("Bearer {token}"));
        let req = match body {
            Some(v) => builder
                .header("Content-Type", "application/json")
                .body(Body::from(v.to_string()))
                .expect("build request"),
            None => {
                builder = builder.header("Accept", "application/json");
                builder.body(Body::empty()).expect("build request")
            }
        };
        let resp = app.clone().oneshot(req).await.expect("oneshot");
        let status = resp.status();
        let bytes = axum::body::to_bytes(resp.into_body(), 1024 * 1024)
            .await
            .expect("read body");
        let val = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
        (status, val)
    }

    #[tokio::test]
    async fn mcp_registry_hides_secrets_enforces_rbac_and_runs_approval_workflow() {
        let (upstream_url, captured) = spawn_mock_upstream_mcp().await;
        let state = AppState::new_in_memory("Acme Corp").expect("state");

        let (_owner_id, owner_tok) = create_test_user_and_token(
            &state,
            "owner@acme.test",
            "Owner",
            Role::OrgOwner,
            &[],
            &[],
        )
        .expect("owner");
        let (_sales_admin_id, sales_admin_tok) = create_test_user_and_token(
            &state,
            "sadmin@acme.test",
            "Sales Admin",
            Role::GroupAdmin,
            &["sales"],
            &["sales"],
        )
        .expect("sales admin");
        let (_sales_member_id, sales_tok) = create_test_user_and_token(
            &state,
            "alice@acme.test",
            "Alice",
            Role::Member,
            &["sales"],
            &[],
        )
        .expect("sales member");
        let (_eng_member_id, eng_tok) = create_test_user_and_token(
            &state,
            "bob@acme.test",
            "Bob",
            Role::Member,
            &["engineering"],
            &[],
        )
        .expect("eng member");
        let (_guest_id, guest_tok) = create_test_user_and_token(
            &state,
            "guest@vendor.test",
            "Guest",
            Role::ExternalGuest,
            &[],
            &[],
        )
        .expect("guest");

        let app = router().with_state(state.clone());

        // Member cannot register MCP server.
        let (st, _) = send_json(
            &app,
            "POST",
            "/v1/mcp/servers",
            &sales_tok,
            Some(json!({
                "id": "hubspot",
                "name": "HubSpot",
                "transport": "streamable_http",
                "url": upstream_url,
                "scope": "group:sales",
                "policy": "required"
            })),
        )
        .await;
        assert_eq!(st, StatusCode::FORBIDDEN);

        // Sales group_admin registers HubSpot with secret upstream_headers.
        let (st, created) = send_json(
            &app,
            "POST",
            "/v1/mcp/servers",
            &sales_admin_tok,
            Some(json!({
                "id": "hubspot",
                "name": "HubSpot CRM",
                "transport": "streamable_http",
                "url": upstream_url,
                "scope": "group:sales",
                "policy": "required",
                "requires_approval_tools": ["send_email"],
                "upstream_headers": {
                    "Authorization": "Bearer super-secret-hubspot-key"
                }
            })),
        )
        .await;
        assert_eq!(st, StatusCode::CREATED);
        assert!(!created.to_string().contains("super-secret-hubspot-key"));
        assert!(!created.to_string().contains("upstream_headers"));

        // Owner registers a denied server.
        let (st, _) = send_json(
            &app,
            "POST",
            "/v1/mcp/servers",
            &owner_tok,
            Some(json!({
                "id": "banned",
                "name": "Banned",
                "transport": "streamable_http",
                "url": upstream_url,
                "scope": "org",
                "policy": "denied"
            })),
        )
        .await;
        assert_eq!(st, StatusCode::CREATED);

        // GET /v1/mcp/servers hides secrets and respects group ACL; guest gets 403.
        let (st, sales_list) = send_json(&app, "GET", "/v1/mcp/servers", &sales_tok, None).await;
        assert_eq!(st, StatusCode::OK);
        assert!(!sales_list.to_string().contains("super-secret-hubspot-key"));
        assert_eq!(sales_list["servers"].as_array().map(Vec::len), Some(2));

        let (st, eng_list) = send_json(&app, "GET", "/v1/mcp/servers", &eng_tok, None).await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(eng_list["servers"].as_array().map(Vec::len), Some(1)); // only org-scoped banned

        let (st, _) = send_json(&app, "GET", "/v1/mcp/servers", &guest_tok, None).await;
        assert_eq!(st, StatusCode::FORBIDDEN);

        // Wrong group cannot call sales server via gateway.
        let (st, _) = send_json(
            &app,
            "POST",
            "/v1/mcp/gateway/hubspot",
            &eng_tok,
            Some(json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list", "params": {}})),
        )
        .await;
        assert_eq!(st, StatusCode::FORBIDDEN);

        // Denied server returns 403.
        let (st, _) = send_json(
            &app,
            "POST",
            "/v1/mcp/gateway/banned",
            &sales_tok,
            Some(json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list", "params": {}})),
        )
        .await;
        assert_eq!(st, StatusCode::FORBIDDEN);

        // Allowed sales member calls tools/list and non-approval tool; upstream receives injected secret.
        let (st, list_resp) = send_json(
            &app,
            "POST",
            "/v1/mcp/gateway/hubspot",
            &sales_tok,
            Some(json!({"jsonrpc": "2.0", "id": 3, "method": "tools/list", "params": {}})),
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(list_resp["result"]["tools"][0]["name"], json!("list_deals"));

        let (st, call_resp) = send_json(
            &app,
            "POST",
            "/v1/mcp/gateway/hubspot",
            &sales_tok,
            Some(json!({
                "jsonrpc": "2.0",
                "id": 4,
                "method": "tools/call",
                "params": {"name": "list_deals", "arguments": {"limit": 5}}
            })),
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        assert!(call_resp["result"]["content"][0]["text"]
            .as_str()
            .unwrap_or("")
            .contains("Bearer super-secret-hubspot-key"));

        // Calling requires_approval tool returns structured approval_required + approval_id.
        let (st, apr_resp) = send_json(
            &app,
            "POST",
            "/v1/mcp/gateway/hubspot",
            &sales_tok,
            Some(json!({
                "jsonrpc": "2.0",
                "id": 5,
                "method": "tools/call",
                "params": {"name": "send_email", "arguments": {"to": "ceo@client.test"}}
            })),
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(apr_resp["result"]["status"], json!("approval_required"));
        let approval_id = apr_resp["result"]["approval_id"]
            .as_str()
            .expect("approval_id")
            .to_string();

        // Regular member cannot approve their own card.
        let (st, _) = send_json(
            &app,
            "POST",
            &format!("/v1/approvals/{approval_id}/resolve"),
            &sales_tok,
            Some(json!({"decision": "approved"})),
        )
        .await;
        assert_eq!(st, StatusCode::FORBIDDEN);

        // Sales group_admin approves the card.
        let (st, resolved) = send_json(
            &app,
            "POST",
            &format!("/v1/approvals/{approval_id}/resolve"),
            &sales_admin_tok,
            Some(json!({"decision": "approved"})),
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(resolved["status"], json!("approved"));

        // Retrying tools/call with approval_id succeeds and proxies with secret header!
        let (st, approved_call) = send_json(
            &app,
            "POST",
            "/v1/mcp/gateway/hubspot",
            &sales_tok,
            Some(json!({
                "jsonrpc": "2.0",
                "id": 6,
                "method": "tools/call",
                "params": {
                    "name": "send_email",
                    "arguments": {"to": "ceo@client.test"},
                    "approval_id": approval_id
                }
            })),
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        assert!(approved_call["result"]["content"][0]["text"]
            .as_str()
            .unwrap_or("")
            .contains("executed send_email"));

        // Verify upstream received server-side secret header on all 3 forwarded requests.
        let cap = captured.lock().await;
        assert_eq!(cap.len(), 3);
        for (auth, _) in cap.iter() {
            assert_eq!(auth, "Bearer super-secret-hubspot-key");
        }

        // Verify immutable audit chain is unbroken and contains tools/call entries.
        let (ok, checked) = state
            .db
            .with_conn(verify_audit_chain)
            .expect("verify audit");
        assert!(ok);
        assert!(checked >= 7);
    }
}
