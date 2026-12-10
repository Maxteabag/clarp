//! Pure headless presenter for the Organization surface (governance, policy
//! bundles, MCP servers, approvals, and audit log rows).

use std::collections::BTreeMap;

use chrono::{Local, TimeZone};
use clarp_core::org_client::{
    OrgApprovalCard, OrgAuditEntry, OrgMcpServer, OrgSignedBundle, OrgSkill,
};

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OrgBundleVm {
    pub revision: String,
    pub classification: String,
    pub local_stt_label: String,
    pub signature: String,
    pub etag: String,
    pub summary: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OrgSkillVm {
    pub name: String,
    pub version: String,
    pub scope: String,
    pub sha_short: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OrgMcpServerVm {
    pub id: String,
    pub name: String,
    pub transport: String,
    pub endpoint_label: String,
    pub scope: String,
    pub policy: String,
    pub approval_tools: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OrgApprovalVm {
    pub approval_id: String,
    pub server_id: String,
    pub tool_name: String,
    pub arguments_json: String,
    pub requested_by: String,
    pub status: String,
    pub created_label: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OrgAuditRowVm {
    pub seq: i32,
    pub time_label: String,
    pub member: String,
    pub action: String,
    pub resource: String,
    pub outcome: String,
    pub hash_short: String,
}

pub fn split_csv(raw: &str) -> Vec<String> {
    raw.split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .collect()
}

pub fn parse_role_map(raw: &str) -> BTreeMap<String, String> {
    let mut map = BTreeMap::new();
    for entry in raw.split(',') {
        if let Some((k, v)) = entry.split_once('=') {
            let k = k.trim();
            let v = v.trim();
            if !k.is_empty() && !v.is_empty() {
                map.insert(k.to_owned(), v.to_owned());
            }
        }
    }
    map
}

pub fn format_role_map(map: &BTreeMap<String, String>) -> String {
    map.iter()
        .map(|(k, v)| format!("{k}={v}"))
        .collect::<Vec<_>>()
        .join(", ")
}

pub fn short_hash(hash: &str) -> String {
    if hash.len() <= 12 {
        hash.to_owned()
    } else {
        hash[..12].to_owned()
    }
}

pub fn format_ts_ms(ts_ms: i64) -> String {
    if ts_ms <= 0 {
        return String::new();
    }
    match Local.timestamp_millis_opt(ts_ms).single() {
        Some(dt) => dt.format("%Y-%m-%d %H:%M:%S").to_string(),
        None => ts_ms.to_string(),
    }
}

pub fn project_bundle(bundle: &OrgSignedBundle) -> OrgBundleVm {
    let summary = format!(
        "Org rules: {} · Group rules: {} · Denied tools: {} · Denied domains: {} · Skills: {} · MCP servers: {}",
        bundle.org_rules.len(),
        bundle.group_rules.len(),
        if bundle.denied_tools.is_empty() {
            "none".to_owned()
        } else {
            bundle.denied_tools.join(", ")
        },
        if bundle.denied_domains.is_empty() {
            "none".to_owned()
        } else {
            bundle.denied_domains.join(", ")
        },
        bundle.skills.len(),
        bundle.mcp_servers.len(),
    );
    OrgBundleVm {
        revision: bundle.revision.to_string(),
        classification: bundle.effective_classification.clone(),
        local_stt_label: if bundle.require_local_stt {
            "Local STT required".to_owned()
        } else {
            "Local STT optional".to_owned()
        },
        signature: bundle.signature.clone(),
        etag: bundle.etag.clone().unwrap_or_default(),
        summary,
    }
}

pub fn project_skills(skills: Vec<OrgSkill>) -> Vec<OrgSkillVm> {
    skills
        .into_iter()
        .map(|sk| OrgSkillVm {
            name: sk.name,
            version: sk.version,
            scope: sk.scope,
            sha_short: short_hash(&sk.sha256),
        })
        .collect()
}

pub fn project_mcp_servers(servers: Vec<OrgMcpServer>) -> Vec<OrgMcpServerVm> {
    servers
        .into_iter()
        .map(|s| {
            let endpoint = s
                .url
                .or(s.command)
                .unwrap_or_else(|| "configured".to_owned());
            OrgMcpServerVm {
                id: s.id,
                name: s.name,
                transport: s.transport,
                endpoint_label: endpoint,
                scope: s.scope,
                policy: s.policy,
                approval_tools: s.requires_approval_tools.join(", "),
            }
        })
        .collect()
}

pub fn project_approvals(approvals: Vec<OrgApprovalCard>) -> Vec<OrgApprovalVm> {
    approvals
        .into_iter()
        .map(|a| OrgApprovalVm {
            approval_id: a.approval_id,
            server_id: a.server_id,
            tool_name: a.tool_name,
            arguments_json: a.arguments_json,
            requested_by: a.requested_by_user_id,
            status: a.status,
            created_label: format_ts_ms(a.created_at),
        })
        .collect()
}

pub fn project_audit_rows(entries: Vec<OrgAuditEntry>) -> Vec<OrgAuditRowVm> {
    entries
        .into_iter()
        .rev()
        .map(|e| OrgAuditRowVm {
            seq: e.seq as i32,
            time_label: format_ts_ms(e.ts_ms),
            member: if e.actor_user_id.is_empty() {
                "system".to_owned()
            } else {
                e.actor_user_id
            },
            action: e.action,
            resource: e.resource,
            outcome: e.outcome,
            hash_short: short_hash(&e.entry_hash),
        })
        .collect()
}
