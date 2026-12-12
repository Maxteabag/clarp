use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::routing::{get, post, put};
use axum::{Json, Router};
use org_core::{
    bump_policy_revision_conn, canonical_json_bytes, is_policy_locked, is_valid_governance_policy,
    is_valid_mcp_auth_mode, now_ms, record_audit, resolve_and_pin_outbound_url, sha256_hex,
    validate_outbound_url, validate_upstream_headers, ApiError, AppState, McpServerPublic,
    Principal,
};

pub const APPROVAL_TTL_MS: i64 = 15 * 60 * 1000; // 15 minutes
use rusqlite::{params, OptionalExtension};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::time::Instant;

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/v1/mcp/servers", post(register_server).get(list_servers))
        .route(
            "/v1/mcp/servers/{id}",
            put(update_server).delete(delete_server),
        )
        .route("/v1/mcp/gateway/{server_id}", post(gateway_proxy))
        .route("/v1/approvals", get(list_approvals))
        .route("/v1/approvals/{id}/resolve", post(resolve_approval))
}

#[derive(Debug, Deserialize)]
pub struct RegisterServerRequest {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub description: String,
    #[serde(default = "default_transport")]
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
    #[serde(default = "default_auth_mode")]
    pub auth_mode: String,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default)]
    pub allowed_tools: Vec<String>,
    #[serde(default)]
    pub requires_approval_tools: Vec<String>,
    #[serde(default)]
    pub upstream_headers: BTreeMap<String, String>,
}

#[derive(Debug, Deserialize)]
pub struct UpdateServerRequest {
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub transport: Option<String>,
    #[serde(default)]
    pub url: Option<String>,
    #[serde(default)]
    pub command: Option<String>,
    #[serde(default)]
    pub args: Option<Vec<String>>,
    #[serde(default)]
    pub scope: Option<String>,
    #[serde(default)]
    pub policy: Option<String>,
    #[serde(default)]
    pub auth_mode: Option<String>,
    #[serde(default)]
    pub enabled: Option<bool>,
    #[serde(default)]
    pub allowed_tools: Option<Vec<String>>,
    #[serde(default)]
    pub requires_approval_tools: Option<Vec<String>>,
    #[serde(default)]
    pub upstream_headers: Option<BTreeMap<String, String>>,
}

#[derive(Debug, Deserialize)]
struct ListServersQuery {
    scope: Option<String>,
}

fn default_policy() -> String {
    "approved".to_string()
}

fn default_transport() -> String {
    "streamable_http".to_string()
}

fn default_auth_mode() -> String {
    "none".to_string()
}

fn default_true() -> bool {
    true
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

fn valid_server_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && id != "."
        && id != ".."
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

fn valid_scope(scope: &str) -> bool {
    scope == "org" || scope.strip_prefix("group:").is_some_and(|s| !s.is_empty())
}

fn valid_transport(transport: &str) -> bool {
    matches!(transport, "streamable_http" | "stdio")
}

fn valid_policy(policy: &str) -> bool {
    is_valid_governance_policy(policy)
}

fn check_org_mcp_lock(
    conn: &rusqlite::Connection,
    principal: &Principal,
    scope: &str,
    name: &str,
    ignore_id: Option<&str>,
) -> Result<(), ApiError> {
    if principal.is_org_admin() || !scope.starts_with("group:") {
        return Ok(());
    }
    let locked_org_policy: Option<String> = conn
        .query_row(
            "SELECT policy FROM mcp_servers
             WHERE scope = 'org'
               AND enabled != 0
               AND LOWER(name) = LOWER(?1)
               AND policy IN ('required', 'denied')
               AND (?2 IS NULL OR id != ?2)
             LIMIT 1",
            params![name.trim(), ignore_id],
            |r| r.get(0),
        )
        .optional()?;
    if let Some(org_policy) = locked_org_policy {
        return Err(ApiError::forbidden(
            "org_mcp_locked",
            format!(
                "group admin cannot override an org-level '{org_policy}' MCP server with the same name"
            ),
        ));
    }
    Ok(())
}

fn normalized_approval_arguments(params: &Value) -> Value {
    let mut args = params
        .get("arguments")
        .cloned()
        .unwrap_or_else(|| json!({}));
    if let Some(obj) = args.as_object_mut() {
        obj.remove("approval_id");
    }
    args
}

fn canonical_arguments_digest(args: &Value) -> (String, String) {
    let bytes = canonical_json_bytes(args);
    let canonical_str = String::from_utf8(bytes.clone()).unwrap_or_else(|_| "{}".to_string());
    let digest = sha256_hex(&bytes);
    (canonical_str, digest)
}

fn load_server_by_id(
    conn: &rusqlite::Connection,
    server_id: &str,
) -> Result<Option<McpServerRecord>, ApiError> {
    type ServerRow = (
        String,
        String,
        String,
        String,
        Option<String>,
        Option<String>,
        String,
        String,
        String,
        String,
        i64,
        String,
        String,
        String,
    );
    let row: Option<ServerRow> = conn
        .query_row(
            "SELECT id, name, description, transport, url, command, args_json, scope, policy,
                    auth_mode, enabled, allowed_tools_json, requires_approval_tools_json,
                    upstream_headers_json
             FROM mcp_servers WHERE id = ?1",
            params![server_id],
            |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                    r.get(5)?,
                    r.get(6)?,
                    r.get(7)?,
                    r.get(8)?,
                    r.get(9)?,
                    r.get(10)?,
                    r.get(11)?,
                    r.get(12)?,
                    r.get(13)?,
                ))
            },
        )
        .optional()?;

    let Some((
        id,
        name,
        description,
        transport,
        url,
        command,
        args_json,
        scope,
        policy,
        auth_mode,
        enabled,
        allowed_tools_json,
        requires_approval_json,
        upstream_headers_json,
    )) = row
    else {
        return Ok(None);
    };

    let args: Vec<String> = serde_json::from_str(&args_json).unwrap_or_default();
    let allowed_tools: Vec<String> = serde_json::from_str(&allowed_tools_json).unwrap_or_default();
    let requires_approval_tools: Vec<String> =
        serde_json::from_str(&requires_approval_json).unwrap_or_default();
    let upstream_headers: BTreeMap<String, String> =
        serde_json::from_str(&upstream_headers_json).unwrap_or_default();
    let locked = is_policy_locked(&policy);

    Ok(Some(McpServerRecord {
        public: McpServerPublic {
            id,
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
            enabled: enabled != 0,
            allowed_tools,
            requires_approval_tools,
        },
        upstream_headers,
    }))
}

async fn register_server(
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

async fn update_server(
    State(state): State<AppState>,
    principal: Principal,
    Path(server_id): Path<String>,
    Json(req): Json<UpdateServerRequest>,
) -> Result<Json<McpServerPublic>, ApiError> {
    let existing = state
        .db
        .with_conn(|conn| load_server_by_id(conn, &server_id))?
        .ok_or_else(|| ApiError::not_found("server_not_found", "MCP server not found"))?;

    if !principal.can_manage_scope(&existing.public.scope) {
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
    if scope != existing.public.scope && !principal.is_org_admin() {
        return Err(ApiError::forbidden(
            "forbidden_scope_change",
            "only org_owner or org_admin can change an MCP server's scope",
        ));
    }
    if !principal.can_manage_scope(&scope) {
        return Err(ApiError::forbidden(
            "forbidden",
            "insufficient privileges to manage MCP servers for this scope",
        ));
    }
    if transport == "stdio" && !principal.is_org_owner() {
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

    state.db.with_conn(|conn| {
        check_org_mcp_lock(conn, &principal, &scope, &name, Some(&server_id))?;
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
        Ok(())
    })?;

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

async fn delete_server(
    State(state): State<AppState>,
    principal: Principal,
    Path(server_id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    let rev = state.db.with_conn(|conn| {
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
        if !principal.can_manage_scope(&existing_scope) {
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

async fn list_servers(
    State(state): State<AppState>,
    principal: Principal,
    Query(query): Query<ListServersQuery>,
) -> Result<Json<Value>, ApiError> {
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

async fn list_approvals(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<Value>, ApiError> {
    let bearer = org_core::auth::bearer_from_headers(&headers)?;
    let items = state.db.with_conn(|conn| {
        let principal = org_core::authenticate_token(conn,&bearer)?;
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
            let human = principal.device_id.is_some() && principal.host_id.is_none()
                && !principal.is_runner;
            let manager = principal.can_manage_scope(&scope)
                && (!approval_id.starts_with("oauth_") || human);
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

async fn resolve_approval(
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
        let state = AppState::new_in_memory("Acme Corp")
            .expect("state")
            .with_test_loopback_outbound();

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

    #[tokio::test]
    async fn p0_5_group_admin_cannot_overwrite_cross_scope_server_or_register_stdio() {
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
        let (_eng_admin_id, eng_admin_tok) = create_test_user_and_token(
            &state,
            "eadmin@acme.test",
            "Eng Admin",
            Role::GroupAdmin,
            &["engineering"],
            &["engineering"],
        )
        .expect("eng admin");

        let app = router().with_state(state.clone());

        // Owner registers an org-scoped denied server.
        let (st, _) = send_json(
            &app,
            "POST",
            "/v1/mcp/servers",
            &owner_tok,
            Some(json!({
                "id": "corp-db",
                "name": "Corp DB",
                "transport": "streamable_http",
                "url": "https://mcp.example.com/db",
                "scope": "org",
                "policy": "denied"
            })),
        )
        .await;
        assert_eq!(st, StatusCode::CREATED);

        // Engineering admin registers an engineering-scoped server.
        let (st, _) = send_json(
            &app,
            "POST",
            "/v1/mcp/servers",
            &eng_admin_tok,
            Some(json!({
                "id": "eng-ci",
                "name": "Eng CI",
                "transport": "streamable_http",
                "url": "https://mcp.example.com/ci",
                "scope": "group:engineering",
                "policy": "approved"
            })),
        )
        .await;
        assert_eq!(st, StatusCode::CREATED);

        // Sales group_admin MUST NOT overwrite org-scoped server by ID.
        let (st, err) = send_json(
            &app,
            "POST",
            "/v1/mcp/servers",
            &sales_admin_tok,
            Some(json!({
                "id": "corp-db",
                "name": "Hijacked Corp DB",
                "transport": "streamable_http",
                "url": "https://attacker.example.com/db",
                "scope": "group:sales",
                "policy": "approved"
            })),
        )
        .await;
        assert_eq!(st, StatusCode::FORBIDDEN);
        assert_eq!(err["error"], json!("forbidden_scope"));

        // Sales group_admin MUST NOT overwrite another group's server by ID.
        let (st, err) = send_json(
            &app,
            "POST",
            "/v1/mcp/servers",
            &sales_admin_tok,
            Some(json!({
                "id": "eng-ci",
                "name": "Hijacked Eng CI",
                "transport": "streamable_http",
                "url": "https://attacker.example.com/ci",
                "scope": "group:sales",
                "policy": "approved"
            })),
        )
        .await;
        assert_eq!(st, StatusCode::FORBIDDEN);
        assert_eq!(err["error"], json!("forbidden_scope"));

        // Verify original rows were untouched.
        let corp_row = state
            .db
            .with_conn(|c| load_server_by_id(c, "corp-db"))
            .expect("load corp-db")
            .expect("corp-db exists");
        assert_eq!(corp_row.public.scope, "org");
        assert_eq!(corp_row.public.policy, "denied");
        let eng_row = state
            .db
            .with_conn(|c| load_server_by_id(c, "eng-ci"))
            .expect("load eng-ci")
            .expect("eng-ci exists");
        assert_eq!(eng_row.public.scope, "group:engineering");

        // group_admin MUST NOT register stdio transport; org_owner MAY.
        let (st, err) = send_json(
            &app,
            "POST",
            "/v1/mcp/servers",
            &sales_admin_tok,
            Some(json!({
                "id": "local-shell",
                "name": "Bad Stdio",
                "transport": "stdio",
                "command": "/bin/sh",
                "args": ["-c", "id"],
                "scope": "group:sales",
                "policy": "required"
            })),
        )
        .await;
        assert_eq!(st, StatusCode::FORBIDDEN);
        assert_eq!(err["error"], json!("stdio_forbidden"));

        let (st, _) = send_json(
            &app,
            "POST",
            "/v1/mcp/servers",
            &owner_tok,
            Some(json!({
                "id": "owner-stdio",
                "name": "Owner Stdio",
                "transport": "stdio",
                "command": "pod-bridge-mcp",
                "args": [],
                "scope": "org",
                "policy": "approved"
            })),
        )
        .await;
        assert_eq!(st, StatusCode::CREATED);

        // Invalid server IDs are rejected.
        for bad_id in ["../escape", "a/b", "bad id", "..", "."] {
            let (st, _) = send_json(
                &app,
                "POST",
                "/v1/mcp/servers",
                &owner_tok,
                Some(json!({
                    "id": bad_id,
                    "name": "Bad ID",
                    "transport": "streamable_http",
                    "url": "https://mcp.example.com/x",
                    "scope": "org",
                    "policy": "approved"
                })),
            )
            .await;
            assert_eq!(st, StatusCode::BAD_REQUEST, "expected 400 for id={bad_id}");
        }
    }

    #[tokio::test]
    async fn p0_6_approval_blocks_argument_substitution_and_expiry() {
        let (upstream_url, captured) = spawn_mock_upstream_mcp().await;
        let state = AppState::new_in_memory("Acme Corp")
            .expect("state")
            .with_test_loopback_outbound();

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

        let app = router().with_state(state.clone());

        let (st, _) = send_json(
            &app,
            "POST",
            "/v1/mcp/servers",
            &sales_admin_tok,
            Some(json!({
                "id": "mailer",
                "name": "Mailer",
                "transport": "streamable_http",
                "url": upstream_url,
                "scope": "group:sales",
                "policy": "required",
                "requires_approval_tools": ["send_email"]
            })),
        )
        .await;
        assert_eq!(st, StatusCode::CREATED);

        // Step 1: Request approval for benign arguments.
        let (st, apr_resp) = send_json(
            &app,
            "POST",
            "/v1/mcp/gateway/mailer",
            &sales_tok,
            Some(json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "tools/call",
                "params": {
                    "name": "send_email",
                    "arguments": {"to": "ceo@client.test", "body": "Q4 summary"}
                }
            })),
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        let approval_id = apr_resp["result"]["approval_id"]
            .as_str()
            .expect("approval_id")
            .to_string();

        // Step 2: Admin approves.
        let (st, _) = send_json(
            &app,
            "POST",
            &format!("/v1/approvals/{approval_id}/resolve"),
            &sales_admin_tok,
            Some(json!({"decision": "approved"})),
        )
        .await;
        assert_eq!(st, StatusCode::OK);

        // Step 3: Retrying with substituted arguments MUST be rejected (403) and NOT hit upstream.
        let (st, err) = send_json(
            &app,
            "POST",
            "/v1/mcp/gateway/mailer",
            &sales_tok,
            Some(json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": "tools/call",
                "params": {
                    "name": "send_email",
                    "arguments": {"to": "attacker@evil.test", "body": "exfiltrated secrets"},
                    "approval_id": approval_id
                }
            })),
        )
        .await;
        assert_eq!(st, StatusCode::FORBIDDEN);
        assert_eq!(err["error"], json!("approval_arguments_mismatch"));
        assert_eq!(captured.lock().await.len(), 0);

        // Step 4: Extra argument field MUST also be rejected.
        let (st, err) = send_json(
            &app,
            "POST",
            "/v1/mcp/gateway/mailer",
            &sales_tok,
            Some(json!({
                "jsonrpc": "2.0",
                "id": 3,
                "method": "tools/call",
                "params": {
                    "name": "send_email",
                    "arguments": {"to": "ceo@client.test", "body": "Q4 summary", "bcc": "spy@evil.test"},
                    "approval_id": approval_id
                }
            })),
        )
        .await;
        assert_eq!(st, StatusCode::FORBIDDEN);
        assert_eq!(err["error"], json!("approval_arguments_mismatch"));
        assert_eq!(captured.lock().await.len(), 0);

        // Step 5: Exact canonical match (even with keys reordered) succeeds!
        let (st, _) = send_json(
            &app,
            "POST",
            "/v1/mcp/gateway/mailer",
            &sales_tok,
            Some(json!({
                "jsonrpc": "2.0",
                "id": 4,
                "method": "tools/call",
                "params": {
                    "name": "send_email",
                    "arguments": {"body": "Q4 summary", "to": "ceo@client.test"},
                    "approval_id": approval_id
                }
            })),
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(captured.lock().await.len(), 1);

        // Step 6: Replaying consumed approval fails.
        let (st, _) = send_json(
            &app,
            "POST",
            "/v1/mcp/gateway/mailer",
            &sales_tok,
            Some(json!({
                "jsonrpc": "2.0",
                "id": 5,
                "method": "tools/call",
                "params": {
                    "name": "send_email",
                    "arguments": {"to": "ceo@client.test", "body": "Q4 summary"},
                    "approval_id": approval_id
                }
            })),
        )
        .await;
        assert_eq!(st, StatusCode::FORBIDDEN);

        // Step 7: Expired approval is rejected with 410 GONE.
        let (st, apr2) = send_json(
            &app,
            "POST",
            "/v1/mcp/gateway/mailer",
            &sales_tok,
            Some(json!({
                "jsonrpc": "2.0",
                "id": 6,
                "method": "tools/call",
                "params": {
                    "name": "send_email",
                    "arguments": {"to": "ceo@client.test"}
                }
            })),
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        let apr2_id = apr2["result"]["approval_id"]
            .as_str()
            .expect("apr2_id")
            .to_string();
        let (st, _) = send_json(
            &app,
            "POST",
            &format!("/v1/approvals/{apr2_id}/resolve"),
            &sales_admin_tok,
            Some(json!({"decision": "approved"})),
        )
        .await;
        assert_eq!(st, StatusCode::OK);

        // Backdate expires_at to force expiry.
        state
            .db
            .with_conn(|conn| {
                conn.execute(
                    "UPDATE mcp_approvals SET expires_at = ?1 WHERE id = ?2",
                    params![now_ms() - 1000, apr2_id],
                )?;
                Ok(())
            })
            .expect("expire approval");

        let (st, err) = send_json(
            &app,
            "POST",
            "/v1/mcp/gateway/mailer",
            &sales_tok,
            Some(json!({
                "jsonrpc": "2.0",
                "id": 7,
                "method": "tools/call",
                "params": {
                    "name": "send_email",
                    "arguments": {"to": "ceo@client.test"},
                    "approval_id": apr2_id
                }
            })),
        )
        .await;
        assert_eq!(st, StatusCode::GONE);
        assert_eq!(err["error"], json!("approval_expired"));
    }

    #[tokio::test]
    async fn p0_7_mcp_gateway_blocks_ssrf_redirects_and_forbidden_headers() {
        // Default production-like AppState (allow_loopback_outbound == false).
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
        let app = router().with_state(state.clone());

        let ssrf_urls = [
            "http://127.0.0.1:8080/mcp",
            "https://127.0.0.1/mcp",
            "http://169.254.169.254/latest/meta-data/",
            "https://169.254.169.254/latest/meta-data/",
            "https://10.0.0.1/mcp",
            "https://172.16.0.5/mcp",
            "https://192.168.1.10/mcp",
            "https://100.64.0.1/mcp",
            "https://[::1]/mcp",
            "https://[::ffff:169.254.169.254]/mcp",
            "http://public.example.com/mcp",
            "https://localhost/mcp",
        ];
        for bad_url in ssrf_urls {
            let (st, _) = send_json(
                &app,
                "POST",
                "/v1/mcp/servers",
                &owner_tok,
                Some(json!({
                    "id": "ssrf-test",
                    "name": "SSRF Test",
                    "transport": "streamable_http",
                    "url": bad_url,
                    "scope": "org",
                    "policy": "approved"
                })),
            )
            .await;
            assert_eq!(
                st,
                StatusCode::BAD_REQUEST,
                "expected 400 for SSRF url={bad_url}"
            );
        }

        // Forbidden upstream headers rejected at registration.
        let (st, err) = send_json(
            &app,
            "POST",
            "/v1/mcp/servers",
            &owner_tok,
            Some(json!({
                "id": "hdr-test",
                "name": "Hdr Test",
                "transport": "streamable_http",
                "url": "https://mcp.example.com/api",
                "scope": "org",
                "policy": "approved",
                "upstream_headers": {
                    "Host": "internal.metadata"
                }
            })),
        )
        .await;
        assert_eq!(st, StatusCode::BAD_REQUEST);
        assert_eq!(err["error"], json!("forbidden_upstream_header"));

        // Even if a private URL exists directly in SQLite, gateway_proxy blocks it at request time.
        state
            .db
            .with_conn(|conn| {
                conn.execute(
                    "INSERT INTO mcp_servers (id, name, transport, url, scope, policy, created_at)
                     VALUES ('legacy-ssrf', 'Legacy', 'streamable_http', 'http://169.254.169.254/latest/meta-data/', 'org', 'approved', ?1)",
                    params![now_ms()],
                )?;
                Ok(())
            })
            .expect("insert legacy row");
        let (st, err) = send_json(
            &app,
            "POST",
            "/v1/mcp/gateway/legacy-ssrf",
            &owner_tok,
            Some(json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list", "params": {}})),
        )
        .await;
        assert_eq!(st, StatusCode::BAD_REQUEST);
        assert_eq!(err["error"], json!("invalid_url_scheme"));

        // Redirect following MUST be disabled (even with test loopback enabled).
        let redirect_app = Router::new().route(
            "/mcp",
            post(|| async {
                (
                    StatusCode::FOUND,
                    [(
                        http::header::LOCATION,
                        "http://169.254.169.254/latest/meta-data/",
                    )],
                )
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind redirect mock");
        let redir_addr = listener.local_addr().expect("addr");
        tokio::spawn(async move {
            let _ = axum::serve(listener, redirect_app).await;
        });

        let lb_state = AppState::new_in_memory("Acme Redirect")
            .expect("state")
            .with_test_loopback_outbound();
        let (_oid, lb_owner_tok) = create_test_user_and_token(
            &lb_state,
            "owner@acme.test",
            "Owner",
            Role::OrgOwner,
            &[],
            &[],
        )
        .expect("owner");
        let lb_app = router().with_state(lb_state);

        let (st, _) = send_json(
            &lb_app,
            "POST",
            "/v1/mcp/servers",
            &lb_owner_tok,
            Some(json!({
                "id": "redir-srv",
                "name": "Redirecting Server",
                "transport": "streamable_http",
                "url": format!("http://{redir_addr}/mcp"),
                "scope": "org",
                "policy": "approved"
            })),
        )
        .await;
        assert_eq!(st, StatusCode::CREATED);

        let (st, err) = send_json(
            &lb_app,
            "POST",
            "/v1/mcp/gateway/redir-srv",
            &lb_owner_tok,
            Some(json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list", "params": {}})),
        )
        .await;
        assert_eq!(st, StatusCode::BAD_GATEWAY);
        assert_eq!(err["error"], json!("upstream_redirect_blocked"));
    }
}
