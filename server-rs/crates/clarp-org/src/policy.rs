//! Effective policy enforcement and strict MCP configuration materialization.

use std::collections::BTreeSet;
use std::fs::OpenOptions;
#[cfg(unix)]
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::Path;

use serde_json::{Map, Value, json};

use crate::model::{OrgError, OrgRule, PolicyBundle};

/// Decision produced when evaluating a tool call against effective org/group policy.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ToolDecision {
    Allow,
    ApprovalRequired { rule_id: String, reason: String },
    Deny { reason: String },
}

/// Active policy enforcement state derived from a verified [`PolicyBundle`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EffectivePolicy {
    pub org_id: String,
    pub revision: u64,
    pub effective_classification: String,
    pub cloud_speech: bool,
    pub denied_tools: BTreeSet<String>,
    pub denied_domains: BTreeSet<String>,
    pub org_rules: Vec<OrgRule>,
    pub group_rules: Vec<OrgRule>,
    pub approval_required_mcp_tools: BTreeSet<String>,
}

impl EffectivePolicy {
    /// Compiles a verified [`PolicyBundle`] into an enforcement policy.
    ///
    /// When `effective_classification == "confidential_local"` or `require_local_stt` is true,
    /// `cloud_speech` is unconditionally forced to `false`.
    pub fn from_bundle(bundle: &PolicyBundle) -> Self {
        let confidential_local = bundle
            .effective_classification
            .eq_ignore_ascii_case("confidential_local");
        let cloud_speech = !confidential_local && !bundle.require_local_stt;
        let denied_tools = bundle
            .denied_tools
            .iter()
            .map(|t| t.trim().to_ascii_lowercase())
            .filter(|t| !t.is_empty())
            .collect();
        let denied_domains = bundle
            .denied_domains
            .iter()
            .map(|d| d.trim().trim_start_matches('.').to_ascii_lowercase())
            .filter(|d| !d.is_empty())
            .collect();
        let mut approval_required_mcp_tools = BTreeSet::new();
        for server in &bundle.mcp_servers {
            if server.policy.eq_ignore_ascii_case("denied") {
                continue;
            }
            for tool in &server.requires_approval_tools {
                let normalized = tool.trim().to_ascii_lowercase();
                if !normalized.is_empty() {
                    approval_required_mcp_tools.insert(normalized);
                }
            }
        }
        Self {
            org_id: bundle.org_id.clone(),
            revision: bundle.revision,
            effective_classification: bundle.effective_classification.clone(),
            cloud_speech,
            denied_tools,
            denied_domains,
            org_rules: bundle.org_rules.clone(),
            group_rules: bundle.group_rules.clone(),
            approval_required_mcp_tools,
        }
    }

    /// Returns whether cloud STT / cloud speech providers may be used under this policy.
    pub fn cloud_speech_allowed(&self) -> bool {
        self.cloud_speech
    }

    /// Resolves the permitted transcription engine name.
    ///
    /// Forces `"local"` whenever `cloud_speech` is disallowed (e.g. `confidential_local`).
    pub fn effective_transcription_engine(&self, requested: &str) -> String {
        if !self.cloud_speech {
            return "local".to_string();
        }
        let trimmed = requested.trim();
        if trimmed.is_empty() {
            "local".to_string()
        } else {
            trimmed.to_string()
        }
    }

    /// Evaluates whether a tool invocation is allowed, denied, or requires human approval.
    pub fn evaluate_tool(&self, tool_name: &str) -> ToolDecision {
        let normalized = tool_name.trim().to_ascii_lowercase();
        for pattern in &self.denied_tools {
            if let Some(prefix) = pattern.strip_suffix('*') {
                if normalized.starts_with(prefix) {
                    return ToolDecision::Deny {
                        reason: format!("tool '{tool_name}' blocked by org policy ({pattern})"),
                    };
                }
            } else if normalized == *pattern {
                return ToolDecision::Deny {
                    reason: format!("tool '{tool_name}' is denied by org policy"),
                };
            }
        }
        if self.approval_required_mcp_tools.contains(&normalized) {
            return ToolDecision::ApprovalRequired {
                rule_id: format!("mcp:{normalized}"),
                reason: format!("tool '{tool_name}' requires admin approval"),
            };
        }
        for rule in self.org_rules.iter().chain(self.group_rules.iter()) {
            let rule_id = rule.id.trim().to_ascii_lowercase();
            if rule_id == normalized {
                if rule.enforcement.eq_ignore_ascii_case("deny") {
                    return ToolDecision::Deny {
                        reason: rule.text.clone(),
                    };
                }
                if rule.enforcement.eq_ignore_ascii_case("approval_required") {
                    return ToolDecision::ApprovalRequired {
                        rule_id: rule.id.clone(),
                        reason: rule.text.clone(),
                    };
                }
            }
        }
        ToolDecision::Allow
    }

    /// Returns `true` if `domain` (or a parent domain) appears in `denied_domains`.
    pub fn is_domain_denied(&self, domain: &str) -> bool {
        let candidate = domain.trim().trim_end_matches('.').to_ascii_lowercase();
        if candidate.is_empty() {
            return false;
        }
        self.denied_domains.iter().any(|denied| {
            candidate == *denied
                || (candidate.len() > denied.len()
                    && candidate.ends_with(denied.as_str())
                    && candidate.as_bytes()[candidate.len() - denied.len() - 1] == b'.')
        })
    }

    /// Formats mandatory org rules followed by group rules as an ordered prompt block.
    pub fn mandatory_instructions(&self) -> String {
        let mut lines = Vec::new();
        for rule in &self.org_rules {
            lines.push(format!(
                "[ORG RULE {}:{}] {}",
                rule.id, rule.enforcement, rule.text
            ));
        }
        for rule in &self.group_rules {
            lines.push(format!(
                "[GROUP RULE {}:{}] {}",
                rule.id, rule.enforcement, rule.text
            ));
        }
        lines.join("\n")
    }
}

/// Materializes an org-approved MCP configuration JSON object (`{"mcpServers": {...}}`)
/// suitable for `--strict-mcp-config --mcp-config <file>`.
///
/// - Servers with `policy == "denied"` are omitted.
/// - `streamable_http` servers are routed through `pod-org-host`'s self-hosted
///   `pod-mcp-gateway` (`/v1/mcp/gateway/<id>`) using only the host bearer token;
///   upstream secrets never leave `pod-org-host`.
/// - `stdio` servers are included with their approved `command` and `args`.
pub fn materialize_strict_mcp_config(
    bundle: &PolicyBundle,
    org_url: &str,
    host_token: &str,
) -> Value {
    let base = org_url.trim_end_matches('/');
    let mut servers = Map::new();
    for server in &bundle.mcp_servers {
        if !server.enabled || server.policy.eq_ignore_ascii_case("denied") {
            continue;
        }
        if !server.policy.eq_ignore_ascii_case("required")
            && !server.policy.eq_ignore_ascii_case("approved")
        {
            continue;
        }
        match server.transport.as_str() {
            "streamable_http" => {
                let gateway_url = format!("{base}/v1/mcp/gateway/{}", server.id);
                let mut entry = Map::new();
                entry.insert("type".to_string(), json!("http"));
                entry.insert("url".to_string(), json!(gateway_url));
                if !host_token.is_empty() {
                    entry.insert(
                        "headers".to_string(),
                        json!({ "Authorization": format!("Bearer {host_token}") }),
                    );
                }
                servers.insert(server.id.clone(), Value::Object(entry));
            }
            "stdio" => {
                if let Some(cmd) = server.command.as_deref().filter(|c| !c.trim().is_empty()) {
                    let entry = json!({
                        "type": "stdio",
                        "command": cmd,
                        "args": server.args,
                    });
                    servers.insert(server.id.clone(), entry);
                }
            }
            _ => {}
        }
    }
    json!({ "mcpServers": servers })
}

/// Writes a mode-`0600` `--strict-mcp-config` file to `path` and returns the CLI flags
/// `["--strict-mcp-config", "--mcp-config", "<path>"]` for harness launch.
pub fn write_strict_mcp_config_file(
    path: &Path,
    bundle: &PolicyBundle,
    org_url: &str,
    host_token: &str,
) -> Result<Vec<String>, OrgError> {
    let payload = materialize_strict_mcp_config(bundle, org_url, host_token);
    let mut options = OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    options.mode(0o600);
    let file = options
        .open(path)
        .map_err(|err| OrgError::Io(err.to_string()))?;
    serde_json::to_writer_pretty(file, &payload).map_err(|err| OrgError::Io(err.to_string()))?;
    Ok(vec![
        "--strict-mcp-config".to_string(),
        "--mcp-config".to_string(),
        path.to_string_lossy().into_owned(),
    ])
}
