use super::*;
use axum::response::{IntoResponse, Response};
use org_core::auth::Session;

pub(super) async fn register_server(
    State(state): State<AppState>,
    principal: Principal,
    headers: axum::http::HeaderMap,
    Json(req): Json<RegisterServerRequest>,
) -> Result<(StatusCode, Json<McpServerPublic>), ApiError> {
    if req.id.trim().is_empty() || req.name.trim().is_empty() {
        return Err(ApiError::bad_request(
            "invalid_server",
            "id and name must be non-empty",
        ));
    }
    if !valid_server_id(&req.id) {
        return Err(ApiError::bad_request(
            "invalid_server_id",
            "server id must match ^[A-Za-z0-9._-]+$ (max 128 chars)",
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
    if !is_valid_mcp_auth_mode(&req.auth_mode) {
        return Err(ApiError::bad_request(
            "invalid_auth_mode",
            "auth_mode must be obo_entra, bearer, or none",
        ));
    }
    if !principal.can_manage_scope(&req.scope) {
        return Err(ApiError::forbidden(
            "forbidden",
            "insufficient privileges to manage MCP servers for this scope",
        ));
    }
    if req.transport == "stdio" && !principal.is_org_owner() {
        return Err(ApiError::forbidden(
            "stdio_forbidden",
            "only org_owner can register stdio MCP servers",
        ));
    }

    validate_upstream_headers(&req.upstream_headers)?;

    if req.transport == "streamable_http" {
        let raw_url = req
            .url
            .as_deref()
            .filter(|u| !u.trim().is_empty())
            .ok_or_else(|| {
                ApiError::bad_request(
                    "missing_upstream_url",
                    "streamable_http MCP servers require a valid url",
                )
            })?;
        validate_outbound_url(raw_url, state.allow_loopback_outbound)?;
    } else if let Some(raw_url) = req.url.as_deref().filter(|u| !u.trim().is_empty()) {
        validate_outbound_url(raw_url, state.allow_loopback_outbound)?;
    }

    let now = now_ms();
    let args_json = serde_json::to_string(&req.args)?;
    let allowed_tools_json = serde_json::to_string(&req.allowed_tools)?;
    let requires_approval_json = serde_json::to_string(&req.requires_approval_tools)?;
    let upstream_headers_json = serde_json::to_string(&req.upstream_headers)?;

    state.db.write(|conn| {
        org_core::control::recheck(conn, &headers, &principal)?;
        // A declarative caller cannot read back private headers. Refuse
        // replacement if it would silently discard a private binding.
        if headers.contains_key(axum::http::header::IF_MATCH)
            && conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM mcp_servers WHERE id=?1 AND
                (upstream_headers_json!='{}' OR command IS NOT NULL OR args_json!='[]'))",
                [&req.id],
                |r| r.get::<_, bool>(0),
            )?
        {
            return Err(ApiError::conflict(
                "private_mcp_binding",
                "review private server configuration",
            ));
        }
        let existing_scope: Option<String> = conn
            .query_row(
                "SELECT scope FROM mcp_servers WHERE id = ?1",
                params![req.id],
                |r| r.get(0),
            )
            .optional()?;
        if let Some(ref existing_scope) = existing_scope {
            if !principal.can_manage_scope(existing_scope) {
                return Err(ApiError::forbidden(
                    "forbidden_scope",
                    "insufficient privileges to overwrite an existing MCP server in another scope",
                ));
            }
            if existing_scope != &req.scope && !principal.is_org_admin() {
                return Err(ApiError::forbidden(
                    "forbidden_scope_change",
                    "only org_owner or org_admin can change an MCP server's scope",
                ));
            }
        }

        check_org_mcp_lock(conn, &principal, &req.scope, &req.name, Some(&req.id))?;

        conn.execute(
            "INSERT INTO mcp_servers (
                id, name, description, transport, url, command, args_json, scope, policy,
                auth_mode, enabled, allowed_tools_json, requires_approval_tools_json,
                upstream_headers_json, created_by, created_at, updated_at
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17)
             ON CONFLICT(id) DO UPDATE SET
                name = excluded.name,
                description = excluded.description,
                transport = excluded.transport,
                url = excluded.url,
                command = excluded.command,
                args_json = excluded.args_json,
                scope = excluded.scope,
                policy = excluded.policy,
                auth_mode = excluded.auth_mode,
                enabled = excluded.enabled,
                allowed_tools_json = excluded.allowed_tools_json,
                requires_approval_tools_json = excluded.requires_approval_tools_json,
                upstream_headers_json = excluded.upstream_headers_json,
                updated_at = excluded.updated_at",
            params![
                req.id,
                req.name,
                req.description,
                req.transport,
                req.url,
                req.command,
                args_json,
                req.scope,
                req.policy,
                req.auth_mode,
                i64::from(req.enabled),
                allowed_tools_json,
                requires_approval_json,
                upstream_headers_json,
                principal.user_id,
                now,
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
                "auth_mode": req.auth_mode,
                "enabled": req.enabled,
                "has_upstream_headers": !req.upstream_headers.is_empty(),
            }),
        )?;
        Ok(())
    })?;

    let locked = is_policy_locked(&req.policy);
    let public = McpServerPublic {
        id: req.id,
        name: req.name,
        description: req.description,
        transport: req.transport,
        url: req.url,
        command: req.command,
        args: req.args,
        scope: req.scope,
        policy: req.policy,
        locked,
        auth_mode: req.auth_mode,
        enabled: req.enabled,
        allowed_tools: req.allowed_tools,
        requires_approval_tools: req.requires_approval_tools,
    };

    Ok((StatusCode::CREATED, Json(public)))
}

pub(super) async fn update_server(
    State(state): State<AppState>,
    initial: Principal,
    session: Session,
    Path(server_id): Path<String>,
    Json(req): Json<UpdateServerRequest>,
) -> Result<Json<McpServerPublic>, ApiError> {
    state
        .db
        .write(|conn| apply_update(conn, &state, &initial, &session, server_id, req))
}

fn apply_update(
    conn: &rusqlite::Connection,
    state: &AppState,
    initial: &Principal,
    session: &Session,
    server_id: String,
    req: UpdateServerRequest,
) -> Result<Json<McpServerPublic>, ApiError> {
    let principal = access::current(conn, session, initial)?;
    let existing = load_server_by_id(conn, &server_id)?
        .ok_or_else(|| ApiError::not_found("server_not_found", "MCP server not found"))?;

    if !initial.can_manage_scope(&existing.public.scope)
        || !principal.can_manage_scope(&existing.public.scope)
    {
        return Err(ApiError::forbidden(
            "forbidden_scope",
            "insufficient privileges to update an MCP server in this scope",
        ));
    }

    let name = req.name.unwrap_or(existing.public.name);
    if name.trim().is_empty() {
        return Err(ApiError::bad_request(
            "invalid_server",
            "name must be non-empty",
        ));
    }
    let description = req.description.unwrap_or(existing.public.description);
    let transport = req.transport.unwrap_or(existing.public.transport);
    if !valid_transport(&transport) {
        return Err(ApiError::bad_request(
            "invalid_transport",
            "transport must be streamable_http or stdio",
        ));
    }
    let scope = req.scope.unwrap_or_else(|| existing.public.scope.clone());
    if !valid_scope(&scope) {
        return Err(ApiError::bad_request(
            "invalid_scope",
            "scope must be 'org' or 'group:<slug>'",
        ));
    }
    if scope != existing.public.scope && !(initial.is_org_admin() && principal.is_org_admin()) {
        return Err(ApiError::forbidden(
            "forbidden_scope_change",
            "only org_owner or org_admin can change an MCP server's scope",
        ));
    }
    if !initial.can_manage_scope(&scope) || !principal.can_manage_scope(&scope) {
        return Err(ApiError::forbidden(
            "forbidden",
            "insufficient privileges to manage MCP servers for this scope",
        ));
    }
    if transport == "stdio" && !(initial.is_org_owner() && principal.is_org_owner()) {
        return Err(ApiError::forbidden(
            "stdio_forbidden",
            "only org_owner can configure stdio MCP servers",
        ));
    }

    let policy = req.policy.unwrap_or(existing.public.policy);
    if !valid_policy(&policy) {
        return Err(ApiError::bad_request(
            "invalid_policy",
            "policy must be required, approved, or denied",
        ));
    }
    let auth_mode = req.auth_mode.unwrap_or(existing.public.auth_mode);
    if !is_valid_mcp_auth_mode(&auth_mode) {
        return Err(ApiError::bad_request(
            "invalid_auth_mode",
            "auth_mode must be obo_entra, bearer, or none",
        ));
    }

    let url = req.url.or(existing.public.url);
    let command = req.command.or(existing.public.command);
    let args = req.args.unwrap_or(existing.public.args);
    let enabled = req.enabled.unwrap_or(existing.public.enabled);
    let allowed_tools = req.allowed_tools.unwrap_or(existing.public.allowed_tools);
    let requires_approval_tools = req
        .requires_approval_tools
        .unwrap_or(existing.public.requires_approval_tools);
    let upstream_headers = req.upstream_headers.unwrap_or(existing.upstream_headers);

    validate_upstream_headers(&upstream_headers)?;
    if transport == "streamable_http" {
        let raw_url = url
            .as_deref()
            .filter(|u| !u.trim().is_empty())
            .ok_or_else(|| {
                ApiError::bad_request(
                    "missing_upstream_url",
                    "streamable_http MCP servers require a valid url",
                )
            })?;
        validate_outbound_url(raw_url, state.allow_loopback_outbound)?;
    } else if let Some(raw_url) = url.as_deref().filter(|u| !u.trim().is_empty()) {
        validate_outbound_url(raw_url, state.allow_loopback_outbound)?;
    }

    let now = now_ms();
    let args_json = serde_json::to_string(&args)?;
    let allowed_tools_json = serde_json::to_string(&allowed_tools)?;
    let requires_approval_json = serde_json::to_string(&requires_approval_tools)?;
    let upstream_headers_json = serde_json::to_string(&upstream_headers)?;

    // An override requires organization authority both before and after upload.
    let lock_actor = if initial.is_org_admin() {
        &principal
    } else {
        initial
    };
    check_org_mcp_lock(conn, lock_actor, &scope, &name, Some(&server_id))?;
    conn.execute(
        "UPDATE mcp_servers SET
            name = ?1,
            description = ?2,
            transport = ?3,
            url = ?4,
            command = ?5,
            args_json = ?6,
            scope = ?7,
            policy = ?8,
            auth_mode = ?9,
            enabled = ?10,
            allowed_tools_json = ?11,
            requires_approval_tools_json = ?12,
            upstream_headers_json = ?13,
            updated_at = ?14
         WHERE id = ?15",
        params![
            name,
            description,
            transport,
            url,
            command,
            args_json,
            scope,
            policy,
            auth_mode,
            i64::from(enabled),
            allowed_tools_json,
            requires_approval_json,
            upstream_headers_json,
            now,
            server_id
        ],
    )?;
    bump_policy_revision_conn(conn)?;
    record_audit(
        conn,
        Some(&principal.user_id),
        "mcp.server.update",
        &format!("mcp:{server_id}"),
        "allowed",
        &json!({
            "server_id": server_id,
            "scope": scope,
            "policy": policy,
            "auth_mode": auth_mode,
            "enabled": enabled,
        }),
    )?;

    let locked = is_policy_locked(&policy);
    Ok(Json(McpServerPublic {
        id: server_id,
        name,
        description,
        transport,
        url,
        command,
        args,
        scope,
        policy,
        locked,
        auth_mode,
        enabled,
        allowed_tools,
        requires_approval_tools,
    }))
}

pub(super) async fn delete_server(
    State(state): State<AppState>,
    initial: Principal,
    session: Session,
    Path(server_id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    let rev = state.db.write(|conn| {
        let principal = access::current(conn, &session, &initial)?;
        let existing_scope: Option<String> = conn
            .query_row(
                "SELECT scope FROM mcp_servers WHERE id = ?1",
                params![server_id],
                |r| r.get(0),
            )
            .optional()?;
        let Some(existing_scope) = existing_scope else {
            return Err(ApiError::not_found(
                "server_not_found",
                "MCP server not found",
            ));
        };
        if !initial.can_manage_scope(&existing_scope)
            || !principal.can_manage_scope(&existing_scope)
        {
            return Err(ApiError::forbidden(
                "forbidden_scope",
                "insufficient privileges to delete an MCP server in this scope",
            ));
        }
        conn.execute("DELETE FROM mcp_servers WHERE id = ?1", params![server_id])?;
        let rev = bump_policy_revision_conn(conn)?;
        record_audit(
            conn,
            Some(&principal.user_id),
            "mcp.server.delete",
            &format!("mcp:{server_id}"),
            "allowed",
            &json!({"server_id": server_id, "scope": existing_scope, "policy_revision": rev}),
        )?;
        Ok(rev)
    })?;

    Ok(Json(json!({
        "ok": true,
        "id": server_id,
        "policy_revision": rev,
    })))
}

pub(super) async fn list_servers(
    State(state): State<AppState>,
    principal: Principal,
    session: Session,
    Query(query): Query<ListServersQuery>,
) -> Result<Response, ApiError> {
    if principal.is_external_guest() {
        return Err(ApiError::forbidden(
            "guest_forbidden",
            "external guests cannot list the org MCP catalog",
        ));
    }

    let scope_filter = query
        .scope
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    if let Some(filter) = scope_filter {
        if !valid_scope(filter) {
            return Err(ApiError::bad_request(
                "invalid_scope",
                "scope must be 'org' or 'group:<slug>'",
            ));
        }
        if !principal.can_read_scope(filter) {
            return Err(ApiError::forbidden(
                "forbidden_scope",
                "insufficient privileges to read MCP servers for this scope",
            ));
        }
    }

    let servers = state.db.with_conn(|conn| {
        let mut stmt = conn.prepare(
            "SELECT id, name, description, transport, url, command, args_json, scope, policy,
                    auth_mode, enabled, allowed_tools_json, requires_approval_tools_json
             FROM mcp_servers
             ORDER BY created_at ASC, id ASC",
        )?;
        let mut rows = stmt.query([])?;
        let mut out = Vec::new();
        while let Some(r) = rows.next()? {
            let scope: String = r.get(7)?;
            if !principal.can_read_scope(&scope) {
                continue;
            }
            if let Some(filter) = scope_filter {
                if scope != filter {
                    continue;
                }
            }
            let args_json: String = r.get(6)?;
            let policy: String = r.get(8)?;
            let enabled: i64 = r.get(10)?;
            let allowed_tools_json: String = r.get(11)?;
            let req_approval_json: String = r.get(12)?;
            let locked = is_policy_locked(&policy);
            out.push(McpServerPublic {
                id: r.get(0)?,
                name: r.get(1)?,
                description: r.get(2)?,
                transport: r.get(3)?,
                url: r.get(4)?,
                command: r.get(5)?,
                args: serde_json::from_str(&args_json).unwrap_or_default(),
                scope,
                policy,
                locked,
                auth_mode: r.get(9)?,
                enabled: enabled != 0,
                allowed_tools: serde_json::from_str(&allowed_tools_json).unwrap_or_default(),
                requires_approval_tools: serde_json::from_str(&req_approval_json)
                    .unwrap_or_default(),
            });
        }
        Ok(out)
    })?;

    let response = Json(json!({ "servers": servers })).into_response();
    access::check_listing(&state.db, &session, &principal, |current| {
        scope_filter.is_none_or(|scope| current.can_read_scope(scope))
            && servers
                .iter()
                .all(|server| current.can_read_scope(&server.scope))
    })?;
    Ok(response)
}
