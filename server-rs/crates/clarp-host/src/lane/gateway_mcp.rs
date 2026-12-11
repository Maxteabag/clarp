//! Streamable HTTP MCP discovery and tool execution for the native Rust `gateway` backend.
//!
//! Enforces strict `allowed_tools` allowlists, `clarp_org::EffectivePolicy` denials, and
//! unconditionally forbids raw bash/shell execution tools.

use std::collections::BTreeMap;
use std::io::BufRead as _;
use std::time::Duration;

use clarp_org::{EffectivePolicy, OrgMcpServer, PolicyBundle, ToolDecision};
use serde_json::{Value, json};

/// Maximum response bytes read from a single MCP JSON-RPC HTTP response.
const MCP_MAX_BODY_BYTES: u64 = 1024 * 1024;
/// Tool names unconditionally blocked on the native gateway lane (zero raw shell execution).
const FORBIDDEN_SHELL_TOOLS: &[&str] = &[
    "bash",
    "sh",
    "shell",
    "shell_exec",
    "exec",
    "run_command",
    "terminal",
    "cmd",
    "powershell",
];

/// A configured Streamable HTTP MCP server available to a gateway turn.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GatewayMcpEndpoint {
    pub id: String,
    pub url: String,
    pub bearer_token: Option<String>,
    pub allowed_tools: Vec<String>,
}

impl GatewayMcpEndpoint {
    /// Builds active Streamable HTTP MCP endpoints from a verified [`PolicyBundle`].
    ///
    /// When `org_url` is present, routes through `pod-org-host`'s `/v1/mcp/gateway/<id>` so
    /// upstream credentials never leave the org host. Otherwise falls back to the server's
    /// declared `url` (only when `https://` or loopback `http://`).
    pub fn from_bundle(
        bundle: &PolicyBundle,
        org_url: Option<&str>,
        host_token: Option<&str>,
    ) -> Vec<Self> {
        let org_base = org_url
            .map(|u| u.trim().trim_end_matches('/'))
            .filter(|u| !u.is_empty());
        let token = host_token
            .map(str::trim)
            .filter(|t| !t.is_empty())
            .map(str::to_owned);
        let mut out = Vec::new();
        for server in &bundle.mcp_servers {
            if let Some(ep) = Self::from_org_server(server, org_base, token.as_deref()) {
                out.push(ep);
            }
        }
        out
    }

    fn from_org_server(
        server: &OrgMcpServer,
        org_base: Option<&str>,
        host_token: Option<&str>,
    ) -> Option<Self> {
        if !server.enabled || server.policy.eq_ignore_ascii_case("denied") {
            return None;
        }
        if !server.policy.eq_ignore_ascii_case("required")
            && !server.policy.eq_ignore_ascii_case("approved")
        {
            return None;
        }
        if !server.transport.eq_ignore_ascii_case("streamable_http") {
            return None;
        }
        let url = if let Some(base) = org_base {
            format!("{base}/v1/mcp/gateway/{}", server.id)
        } else {
            let direct = server.url.as_deref()?.trim();
            if !is_safe_http_url(direct) {
                return None;
            }
            direct.to_string()
        };
        Some(Self {
            id: server.id.clone(),
            url,
            bearer_token: host_token.map(str::to_owned),
            allowed_tools: server.allowed_tools.clone(),
        })
    }

    /// Checks whether `tool_name` is allowed by this endpoint's `allowed_tools` allowlist and
    /// is never a raw shell/bash execution tool.
    pub fn permits_tool(&self, tool_name: &str) -> bool {
        let normalized = tool_name.trim().to_ascii_lowercase();
        if normalized.is_empty() || is_forbidden_shell_tool(&normalized) {
            return false;
        }
        if self.allowed_tools.is_empty() {
            return true;
        }
        self.allowed_tools
            .iter()
            .any(|allowed| allowed.trim().eq_ignore_ascii_case(&normalized))
    }
}

/// Returns `true` if `normalized_lower` is a forbidden raw shell/bash execution tool.
pub(crate) fn is_forbidden_shell_tool(normalized_lower: &str) -> bool {
    FORBIDDEN_SHELL_TOOLS.contains(&normalized_lower)
        || normalized_lower.ends_with("__bash")
        || normalized_lower.ends_with("__shell")
        || normalized_lower.ends_with("__shell_exec")
}

fn is_safe_http_url(url: &str) -> bool {
    let local = ["http://127.0.0.1:", "http://localhost:", "http://[::1]:"];
    url.starts_with("https://") || local.iter().any(|p| url.starts_with(p))
}

/// Discovered OpenAI tool definitions and dispatch table for approved MCP tools.
#[derive(Debug, Default)]
pub(crate) struct ToolCatalog {
    /// OpenAI `tools` JSON array entries (`{"type":"function","function":{...}}`).
    pub openai_tools: Vec<Value>,
    /// Maps exposed OpenAI tool name -> `(endpoint_index, remote_mcp_tool_name)`.
    routes: BTreeMap<String, (usize, String)>,
}

impl ToolCatalog {
    /// Discovers tools from all configured Streamable HTTP MCP endpoints and filters them
    /// strictly against `allowed_tools`, `EffectivePolicy`, and shell-tool prohibitions.
    pub fn discover(
        endpoints: &[GatewayMcpEndpoint],
        policy: Option<&EffectivePolicy>,
    ) -> Self {
        let mut catalog = Self::default();
        if endpoints.is_empty() {
            return catalog;
        }
        let agent = mcp_http_agent();
        for (idx, ep) in endpoints.iter().enumerate() {
            let Ok(result) = mcp_rpc(&agent, ep, 1, "tools/list", json!({})) else {
                continue;
            };
            let Some(tools) = result.get("tools").and_then(Value::as_array) else {
                continue;
            };
            for tool in tools {
                let Some(remote_name) = tool
                    .get("name")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                else {
                    continue;
                };
                if !ep.permits_tool(remote_name) {
                    continue;
                }
                if let Some(pol) = policy
                    && !matches!(pol.evaluate_tool(remote_name), ToolDecision::Allow)
                {
                    continue;
                }
                let exposed_name = if catalog.routes.contains_key(remote_name) {
                    format!("{}__{remote_name}", ep.id)
                } else {
                    remote_name.to_string()
                };
                if is_forbidden_shell_tool(&exposed_name.to_ascii_lowercase()) {
                    continue;
                }
                let description = tool
                    .get("description")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let parameters = tool
                    .get("inputSchema")
                    .cloned()
                    .filter(Value::is_object)
                    .unwrap_or_else(|| json!({"type": "object", "properties": {}}));
                catalog.routes.insert(
                    exposed_name.clone(),
                    (idx, remote_name.to_string()),
                );
                catalog.openai_tools.push(json!({
                    "type": "function",
                    "function": {
                        "name": exposed_name,
                        "description": description,
                        "parameters": parameters,
                    }
                }));
            }
        }
        catalog
    }

    /// Executes an approved MCP tool call, enforcing shell prohibition, allowlist, and policy
    /// checks a second time at execution time (defense in depth).
    pub fn execute(
        &self,
        endpoints: &[GatewayMcpEndpoint],
        policy: Option<&EffectivePolicy>,
        call_seq: u64,
        exposed_name: &str,
        arguments: Value,
    ) -> Result<String, String> {
        let lower = exposed_name.trim().to_ascii_lowercase();
        if is_forbidden_shell_tool(&lower) {
            return Err(format!(
                "tool '{exposed_name}' is blocked: shell execution is disabled on the gateway backend"
            ));
        }
        let Some(&(ep_idx, ref remote_name)) = self.routes.get(exposed_name) else {
            return Err(format!(
                "tool '{exposed_name}' is not in the approved MCP tool catalog"
            ));
        };
        let Some(ep) = endpoints.get(ep_idx) else {
            return Err(format!("MCP endpoint unavailable for tool '{exposed_name}'"));
        };
        if !ep.permits_tool(remote_name) {
            return Err(format!(
                "tool '{remote_name}' is not permitted by allowed_tools policy"
            ));
        }
        if let Some(pol) = policy {
            match pol.evaluate_tool(remote_name) {
                ToolDecision::Allow => {}
                ToolDecision::Deny { reason } => return Err(format!("tool denied: {reason}")),
                ToolDecision::ApprovalRequired { reason, .. } => {
                    return Err(format!("tool requires approval: {reason}"));
                }
            }
        }
        let agent = mcp_http_agent();
        let params = json!({
            "name": remote_name,
            "arguments": if arguments.is_object() { arguments } else { json!({}) },
        });
        let result = mcp_rpc(&agent, ep, call_seq, "tools/call", params)?;
        if result
            .get("isError")
            .and_then(Value::as_bool)
            .unwrap_or(false)
        {
            return Err(extract_mcp_text(&result));
        }
        Ok(extract_mcp_text(&result))
    }
}

fn mcp_http_agent() -> ureq::Agent {
    ureq::Agent::config_builder()
        .timeout_global(Some(Duration::from_secs(30)))
        .max_redirects(0)
        .http_status_as_error(false)
        .build()
        .into()
}

fn mcp_rpc(
    agent: &ureq::Agent,
    ep: &GatewayMcpEndpoint,
    id: u64,
    method: &str,
    params: Value,
) -> Result<Value, String> {
    if !is_safe_http_url(&ep.url) {
        return Err("MCP server URL must be https:// or loopback http://".to_string());
    }
    let body = json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": method,
        "params": params,
    });
    let mut req = agent
        .post(&ep.url)
        .header("Content-Type", "application/json")
        .header("Accept", "application/json, text/event-stream");
    if let Some(token) = ep.bearer_token.as_deref().filter(|t| !t.is_empty()) {
        req = req.header("Authorization", &format!("Bearer {token}"));
    }
    let mut resp = req
        .send_json(&body)
        .map_err(|err| format!("MCP transport error: {err}"))?;
    let status = resp.status().as_u16();
    let content_type = resp
        .headers()
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default()
        .to_ascii_lowercase();
    let raw = resp
        .body_mut()
        .with_config()
        .limit(MCP_MAX_BODY_BYTES)
        .read_to_vec()
        .map_err(|err| format!("MCP body read error: {err}"))?;
    if !(200..300).contains(&status) {
        return Err(format!("MCP HTTP status {status}"));
    }
    let envelope = if content_type.contains("text/event-stream") {
        parse_sse_jsonrpc(&raw)?
    } else {
        serde_json::from_slice::<Value>(&raw)
            .map_err(|err| format!("invalid MCP JSON response: {err}"))?
    };
    if let Some(err) = envelope.get("error") {
        let msg = err
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("MCP error");
        return Err(msg.to_string());
    }
    envelope
        .get("result")
        .cloned()
        .ok_or_else(|| "MCP response missing result field".to_string())
}

fn parse_sse_jsonrpc(raw: &[u8]) -> Result<Value, String> {
    let reader = std::io::BufReader::new(raw);
    let mut last: Option<Value> = None;
    for line in reader.lines().map_while(Result::ok) {
        if let Some(data) = line.strip_prefix("data:") {
            let trimmed = data.trim();
            if trimmed.is_empty() || trimmed == "[DONE]" {
                continue;
            }
            if let Ok(val) = serde_json::from_str::<Value>(trimmed) {
                last = Some(val);
            }
        }
    }
    last.ok_or_else(|| "MCP SSE stream contained no JSON-RPC payload".to_string())
}

fn extract_mcp_text(result: &Value) -> String {
    if let Some(items) = result.get("content").and_then(Value::as_array) {
        let parts: Vec<&str> = items
            .iter()
            .filter_map(|item| item.get("text").and_then(Value::as_str))
            .collect();
        if !parts.is_empty() {
            return parts.join("\n");
        }
    }
    if let Some(text) = result.as_str() {
        return text.to_string();
    }
    result.to_string()
}
