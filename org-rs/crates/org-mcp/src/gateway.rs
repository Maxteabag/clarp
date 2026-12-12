use super::*;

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
            let approval_id = extract_approval_id(&headers, &req.params);
            match approval_id {
                Some(ref apr_id) => {
                    let incoming_args = normalized_approval_arguments(&req.params);
                    let (incoming_canonical, incoming_hash) =
                        canonical_arguments_digest(&incoming_args);
                    state.db.with_conn(|conn| {
                        type ApprovalRow = (String, String, String, String, String, i64, i64);
                        let row: Option<ApprovalRow> = conn
                            .query_row(
                                "SELECT server_id, tool_name, arguments_json, requested_by_user_id,
                                        status, created_at, expires_at
                                 FROM mcp_approvals WHERE id = ?1",
                                params![apr_id],
                                |r| {
                                    Ok((
                                        r.get(0)?,
                                        r.get(1)?,
                                        r.get(2)?,
                                        r.get(3)?,
                                        r.get(4)?,
                                        r.get(5)?,
                                        r.get(6)?,
                                    ))
                                },
                            )
                            .optional()?;
                        let Some((
                            s_id,
                            t_name,
                            stored_args_json,
                            req_uid,
                            status,
                            created_at,
                            expires_at,
                        )) = row
                        else {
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
                        let effective_expires_at = if expires_at > 0 {
                            expires_at
                        } else {
                            created_at.saturating_add(APPROVAL_TTL_MS)
                        };
                        if now_ms() > effective_expires_at {
                            let _ = conn.execute(
                                "UPDATE mcp_approvals SET status = 'expired'
                                 WHERE id = ?1 AND status = 'approved'",
                                params![apr_id],
                            );
                            return Err(ApiError::gone("approval_expired", "approval has expired"));
                        }

                        let stored_args: Value =
                            serde_json::from_str(&stored_args_json).map_err(|_| {
                                ApiError::forbidden(
                                    "approval_arguments_mismatch",
                                    "stored approval arguments are invalid",
                                )
                            })?;
                        let (stored_canonical, stored_hash) =
                            canonical_arguments_digest(&stored_args);
                        if stored_hash != incoming_hash || stored_canonical != incoming_canonical {
                            let _ = record_audit(
                                conn,
                                Some(&principal.user_id),
                                "mcp.tools.call",
                                &format!("mcp:{server_id}:{tname}"),
                                "denied",
                                &json!({
                                    "user_id": principal.user_id,
                                    "agent_id": agent_id,
                                    "server_id": server_id,
                                    "tool_name": tname,
                                    "approval_id": apr_id,
                                    "decision": "approval_arguments_mismatch",
                                    "latency_ms": started.elapsed().as_millis() as i64,
                                }),
                            );
                            return Err(ApiError::forbidden(
                                "approval_arguments_mismatch",
                                "tool arguments do not match the approved request",
                            ));
                        }

                        let consumed = conn.execute(
                            "UPDATE mcp_approvals SET status = 'consumed'
                             WHERE id = ?1 AND status = 'approved'",
                            params![apr_id],
                        )?;
                        if consumed != 1 {
                            return Err(ApiError::forbidden(
                                "approval_not_approved",
                                "approval was already consumed",
                            ));
                        }
                        Ok(())
                    })?;
                }
                None => {
                    let apr_id = format!("apr_{}", uuid::Uuid::new_v4().simple());
                    let arguments = normalized_approval_arguments(&req.params);
                    let (args_str, _) = canonical_arguments_digest(&arguments);
                    let now = now_ms();
                    let expires_at = now.saturating_add(APPROVAL_TTL_MS);
                    state.db.with_conn(|conn| {
                        conn.execute(
                            "INSERT INTO mcp_approvals (
                                id, server_id, tool_name, arguments_json, requested_by_user_id,
                                agent_id, status, expires_at, created_at
                             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'pending', ?7, ?8)",
                            params![
                                apr_id,
                                server_id,
                                tname,
                                args_str,
                                principal.user_id,
                                agent_id,
                                expires_at,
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

    let upstream_resp = out_req.json(&upstream_payload).send().await.map_err(|_| {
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
