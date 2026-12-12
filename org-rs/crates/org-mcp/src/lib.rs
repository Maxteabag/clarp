mod access;
mod approvals;
mod gateway;
mod registry;

#[cfg(test)]
mod tests;

use approvals::{list_approvals, resolve_approval};
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::routing::{get, post, put};
use axum::{Json, Router};
use gateway::gateway_proxy;
use org_core::{
    bump_policy_revision_conn, canonical_json_bytes, is_policy_locked, is_valid_governance_policy,
    is_valid_mcp_auth_mode, now_ms, record_audit, resolve_and_pin_outbound_url, sha256_hex,
    validate_outbound_url, validate_upstream_headers, ApiError, AppState, McpServerPublic,
    Principal,
};
use registry::{delete_server, list_servers, register_server, update_server};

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
