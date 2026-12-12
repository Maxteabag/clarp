use super::*;
use axum::response::{IntoResponse, Response};
use org_core::auth::Session;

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

pub(super) async fn gateway_proxy(
    State(state): State<AppState>,
    initial: Principal,
    session: Session,
    Path(server_id): Path<String>,
    headers: HeaderMap,
    Json(req): Json<JsonRpcRequest>,
) -> Result<Response, ApiError> {
    let started = Instant::now();
    let principal = state
        .db
        .with_conn(|conn| access::current(conn, &session, &initial))?;

    if initial.is_external_guest() || principal.is_external_guest() {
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

    if !initial.can_read_scope(&server.public.scope)
        || !principal.can_read_scope(&server.public.scope)
    {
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

    if !server.public.enabled {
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
                "decision": "server_disabled",
                "latency_ms": started.elapsed().as_millis() as i64,
            }),
        );
        return Err(ApiError::forbidden(
            "server_disabled",
            "this MCP server is disabled",
        ));
    }

    let org_denied_by_name = if server.public.scope != "org" {
        state.db.with_conn(|conn| {
            let count: i64 = conn.query_row(
                "SELECT COUNT(1) FROM mcp_servers
                 WHERE scope = 'org'
                   AND enabled != 0
                   AND policy = 'denied'
                   AND LOWER(name) = LOWER(?1)",
                params![server.public.name],
                |r| r.get(0),
            )?;
            Ok(count > 0)
        })?
    } else {
        false
    };

    if server.public.policy == "denied" || org_denied_by_name {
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

    let gateway = approvals::Gateway {
        db: &state.db,
        session: &session,
        initial: &initial,
        server: &server.public,
        agent_id: agent_id.as_deref(),
        started,
    };
    let mut approval = None;
    // Check allowed_tools and requires_approval_tools gate on tools/call.
    if req.method == "tools/call" {
        let Some(ref tname) = tool_name else {
            return Err(ApiError::bad_request(
                "missing_tool_name",
                "tools/call params must include 'name'",
            ));
        };

        if !server.public.allowed_tools.is_empty()
            && !server.public.allowed_tools.iter().any(|t| t == tname)
        {
            let _ = state.db.audit(
                Some(&principal.user_id),
                "mcp.tools.call",
                &format!("mcp:{server_id}:{tname}"),
                "denied",
                json!({
                    "user_id": principal.user_id,
                    "agent_id": agent_id,
                    "server_id": server_id,
                    "tool_name": tname,
                    "decision": "tool_not_allowed",
                    "latency_ms": started.elapsed().as_millis() as i64,
                }),
            );
            return Err(ApiError::forbidden(
                "tool_not_allowed",
                "tool is not in this MCP server's allowed_tools list",
            ));
        }

        let needs_approval = server
            .public
            .requires_approval_tools
            .iter()
            .any(|t| t == tname);

        if needs_approval {
            if let Some(id) = extract_approval_id(&headers, &req.params) {
                approval = Some(gateway.preview(id, tname, &req.params)?);
            } else {
                let apr_id = gateway.request(tname, &req.params)?;
                return Ok(Json(json!({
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
                }))
                .into_response());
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

    validate_upstream_headers(&server.upstream_headers)?;
    let pinned = resolve_and_pin_outbound_url(upstream_url, state.allow_loopback_outbound).await?;

    // Build clean JSON-RPC request for upstream (never leaking client auth headers).
    let upstream_payload = json!({
        "jsonrpc": req.jsonrpc,
        "id": rpc_id,
        "method": req.method,
        "params": req.params,
    });

    let mut out_req = pinned
        .client
        .post(pinned.url)
        .header("Content-Type", "application/json")
        .header("Accept", "application/json, text/event-stream");

    for (k, v) in &server.upstream_headers {
        out_req = out_req.header(k.as_str(), v.as_str());
    }

    let out_req = out_req.json(&upstream_payload);
    gateway.before_dispatch(approval.as_ref())?;
    let upstream_resp = out_req.send().await.map_err(|_| {
        ApiError::new(
            StatusCode::BAD_GATEWAY,
            "upstream_unreachable",
            "failed to reach upstream MCP server",
        )
    })?;

    if upstream_resp.status().is_redirection() {
        return Err(ApiError::new(
            StatusCode::BAD_GATEWAY,
            "upstream_redirect_blocked",
            "upstream MCP server attempted a redirect",
        ));
    }

    let upstream_status = upstream_resp.status().as_u16();
    let resp_body: Value = upstream_resp.json().await.map_err(|_| {
        ApiError::new(
            StatusCode::BAD_GATEWAY,
            "upstream_invalid_json",
            "upstream MCP server returned invalid JSON",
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

    let status = StatusCode::from_u16(upstream_status).unwrap_or(StatusCode::OK);
    let response = (status, Json(resp_body)).into_response();

    // The upstream call happened even if the caller has since lost access.
    // Commit the evidence before propagating a delivery denial.
    state.db.write(|conn| {
        record_audit(
            conn,
            Some(&principal.user_id),
            audit_action,
            &resource,
            "allowed",
            &json!({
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
        Ok(gateway.reader(conn))
    })??;
    Ok(response)
}
