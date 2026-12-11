//! Wire models and lenient parsers for `GET /skills/loaded` and
//! `GET /mcp/loaded` on the connected Pod Host.

use serde_json::Value;

use crate::host_mode::HostMode;
use crate::json::{self, Object};

/// One skill currently loaded on the connected Host (with provenance & policy).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LoadedSkill {
    pub id: String,
    pub name: String,
    pub description: String,
    /// `"org"` | `"group"` | `"managed"` | `"workspace"` | `"personal"`
    pub source: String,
    pub scope_label: String,
    pub group_slug: Option<String>,
    /// `"required"` | `"approved"` | `"denied"` | `""`
    pub policy: String,
    pub locked: bool,
    pub enabled: bool,
    pub version: String,
}

/// Response payload from `GET /skills/loaded`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LoadedSkillsResponse {
    pub host_mode: HostMode,
    pub total: usize,
    pub skills: Vec<LoadedSkill>,
}

/// One active MCP server loaded on the connected Host.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LoadedMcpServer {
    pub id: String,
    pub name: String,
    pub description: String,
    /// `"org"` | `"group"` | `"personal"`
    pub source: String,
    pub scope_label: String,
    pub group_slug: Option<String>,
    /// `"required"` | `"approved"` | `"denied"` | `""`
    pub policy: String,
    pub locked: bool,
    pub enabled: bool,
    pub transport: String,
    pub auth_mode: String,
}

/// Response payload from `GET /mcp/loaded`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LoadedMcpResponse {
    pub total: usize,
    pub servers: Vec<LoadedMcpServer>,
}

fn opt_string(obj: &Object, key: &str) -> Option<String> {
    obj.get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

fn bool_or_true(obj: &Object, key: &str) -> bool {
    obj.get(key).and_then(Value::as_bool).unwrap_or(true)
}

pub fn parse_loaded_skill(obj: &Object) -> Option<LoadedSkill> {
    let name = json::string(obj, "name").trim().to_owned();
    let id_raw = json::string(obj, "id").trim().to_owned();
    let id = if id_raw.is_empty() { name.clone() } else { id_raw };
    let name = if name.is_empty() { id.clone() } else { name };
    if id.is_empty() {
        return None;
    }
    let source = json::string(obj, "source").trim().to_ascii_lowercase();
    let source = if source.is_empty() { "personal".to_owned() } else { source };
    let scope_label = json::string(obj, "scope_label").trim().to_owned();
    let policy = json::string(obj, "policy").trim().to_ascii_lowercase();
    let locked = json::boolean(obj, "locked") || policy == "required";
    Some(LoadedSkill {
        id,
        name,
        description: json::string(obj, "description").trim().to_owned(),
        source,
        scope_label,
        group_slug: opt_string(obj, "group_slug"),
        policy,
        locked,
        enabled: bool_or_true(obj, "enabled"),
        version: json::string(obj, "version").trim().to_owned(),
    })
}

pub fn parse_loaded_skills(obj: &Object) -> LoadedSkillsResponse {
    let host_mode = HostMode::from_str_lenient(&json::string(obj, "host_mode"));
    let skills: Vec<LoadedSkill> = json::array(obj, "skills")
        .into_iter()
        .filter_map(|v| v.as_object().and_then(parse_loaded_skill))
        .collect();
    let total = obj
        .get("total")
        .and_then(Value::as_u64)
        .map(|n| n as usize)
        .unwrap_or(skills.len());
    LoadedSkillsResponse { host_mode, total, skills }
}

pub fn parse_loaded_mcp_server(obj: &Object) -> Option<LoadedMcpServer> {
    let id_raw = json::string(obj, "id").trim().to_owned();
    let name_raw = json::string(obj, "name").trim().to_owned();
    let id = if id_raw.is_empty() { name_raw.clone() } else { id_raw };
    let name = if name_raw.is_empty() { id.clone() } else { name_raw };
    if id.is_empty() {
        return None;
    }
    let source = json::string(obj, "source").trim().to_ascii_lowercase();
    let source = if source.is_empty() { "personal".to_owned() } else { source };
    let policy = json::string(obj, "policy").trim().to_ascii_lowercase();
    let locked = json::boolean(obj, "locked") || policy == "required";
    Some(LoadedMcpServer {
        id,
        name,
        description: json::string(obj, "description").trim().to_owned(),
        source,
        scope_label: json::string(obj, "scope_label").trim().to_owned(),
        group_slug: opt_string(obj, "group_slug"),
        policy,
        locked,
        enabled: bool_or_true(obj, "enabled"),
        transport: json::string(obj, "transport").trim().to_owned(),
        auth_mode: json::string(obj, "auth_mode").trim().to_owned(),
    })
}

pub fn parse_loaded_mcp(obj: &Object) -> LoadedMcpResponse {
    let servers: Vec<LoadedMcpServer> = json::array(obj, "servers")
        .into_iter()
        .filter_map(|v| v.as_object().and_then(parse_loaded_mcp_server))
        .collect();
    let total = obj
        .get("total")
        .and_then(Value::as_u64)
        .map(|n| n as usize)
        .unwrap_or(servers.len());
    LoadedMcpResponse { total, servers }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn parses_loaded_skills_with_provenance_and_lock() {
        let payload = json!({
            "host_mode": "managed",
            "total": 2,
            "skills": [
                {
                    "id": "org:security-review",
                    "name": "security-review",
                    "description": "Mandatory security checklist",
                    "source": "org",
                    "scope_label": "Organization",
                    "group_slug": null,
                    "policy": "required",
                    "locked": true,
                    "enabled": true,
                    "version": "1.2.0"
                },
                {
                    "id": "group:sales:rfp",
                    "name": "sales-rfp",
                    "description": "Draft enterprise RFPs",
                    "source": "group",
                    "scope_label": "Group: sales",
                    "group_slug": "sales",
                    "policy": "approved",
                    "locked": false,
                    "version": "2.0.0"
                }
            ]
        })
        .as_object()
        .cloned()
        .unwrap();
        let parsed = parse_loaded_skills(&payload);
        assert_eq!(parsed.host_mode, HostMode::Managed);
        assert_eq!(parsed.total, 2);
        assert_eq!(parsed.skills.len(), 2);
        assert!(parsed.skills[0].locked);
        assert_eq!(parsed.skills[0].source, "org");
        assert_eq!(parsed.skills[1].group_slug.as_deref(), Some("sales"));
        assert!(parsed.skills[1].enabled);
    }

    #[test]
    fn parses_loaded_mcp_servers() {
        let payload = json!({
            "total": 1,
            "servers": [
                {
                    "id": "hubspot",
                    "name": "HubSpot CRM",
                    "description": "Read/write CRM deals",
                    "source": "org",
                    "scope_label": "Organization",
                    "policy": "required",
                    "locked": true,
                    "enabled": true,
                    "transport": "streamable_http",
                    "auth_mode": "obo_entra"
                }
            ]
        })
        .as_object()
        .cloned()
        .unwrap();
        let parsed = parse_loaded_mcp(&payload);
        assert_eq!(parsed.total, 1);
        assert_eq!(parsed.servers[0].id, "hubspot");
        assert_eq!(parsed.servers[0].auth_mode, "obo_entra");
        assert!(parsed.servers[0].locked);
    }
}
