//! Pure headless presenter for the Organization & Group Governance Console:
//! role-based tab gating, Org vs Group Skills/MCP filtering, Model Routing
//! profile editing, and Managed Hosts inventory projection.

use clarp_core::host_mode::RoutingProfile;
use clarp_core::org_client::{OrgManagedHost, OrgMcpServer, OrgSkill};

use crate::org::{format_ts_ms, short_hash};

/// True when the caller is an organization-level administrator.
pub fn is_org_admin(role: &str) -> bool {
    matches!(role.trim(), "org_owner" | "org_admin")
}

/// True when the caller may access governance consoles (org owner/admin or any group admin).
pub fn is_governance_admin(role: &str, admin_groups: &[String]) -> bool {
    is_org_admin(role)
        || role.trim() == "group_admin"
        || admin_groups.iter().any(|g| !g.trim().is_empty())
}

/// True when the caller may mutate resources in `scope` (`"org"` or `"group:<slug>"`).
pub fn can_manage_scope(role: &str, admin_groups: &[String], scope: &str) -> bool {
    if is_org_admin(role) {
        return true;
    }
    let scope = scope.trim();
    if let Some(slug) = scope.strip_prefix("group:") {
        let slug = slug.trim();
        !slug.is_empty() && admin_groups.iter().any(|g| g.trim() == slug)
    } else {
        false
    }
}

/// Projected row for an Organization or Group skill in the Skills Governance tab.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OrgGovSkillVm {
    pub id: String,
    pub name: String,
    pub description: String,
    pub version: String,
    pub scope: String,
    pub scope_tone: String,
    pub policy: String,
    pub locked: bool,
    pub enabled: bool,
    pub content: String,
    pub sha_short: String,
}

/// Projected row for an Organization or Group MCP server in the MCP Governance tab.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OrgGovMcpVm {
    pub id: String,
    pub name: String,
    pub description: String,
    pub transport: String,
    pub url: String,
    pub command: String,
    pub endpoint_label: String,
    pub scope: String,
    pub scope_tone: String,
    pub policy: String,
    pub locked: bool,
    pub enabled: bool,
    pub auth_mode: String,
    pub allowed_tools: String,
    pub approval_tools: String,
}

/// Projected row for a Model Routing abstract profile.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OrgRoutingProfileVm {
    pub id: String,
    pub label: String,
    pub description: String,
    pub upstream_model: String,
    pub is_default: bool,
    pub local_only: bool,
}

/// Projected row for a registered Managed Host in the Managed Hosts tab.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OrgManagedHostVm {
    pub id: String,
    pub host_name: String,
    pub host_url: String,
    pub target_label: String,
    pub host_mode: String,
    pub updated_label: String,
}

fn scope_tone(scope: &str) -> &'static str {
    if scope.trim().starts_with("group:") {
        "indigo"
    } else {
        "accent"
    }
}

fn matches_scope_filter(scope: &str, scope_filter: &str) -> bool {
    let filter = scope_filter.trim().to_ascii_lowercase();
    if filter.is_empty() || filter == "all" {
        return true;
    }
    let scope_lc = scope.trim().to_ascii_lowercase();
    if filter == "org" {
        return scope_lc == "org";
    }
    if filter == "group" {
        return scope_lc.starts_with("group:");
    }
    if let Some(slug) = filter.strip_prefix("group:") {
        return scope_lc == format!("group:{}", slug.trim());
    }
    scope_lc == filter || scope_lc == format!("group:{filter}")
}

/// Projects and filters org/group skills for the Skills Governance tab.
pub fn project_governance_skills(
    skills: &[OrgSkill],
    scope_filter: &str,
    query: &str,
) -> Vec<OrgGovSkillVm> {
    let needle = query.trim().to_lowercase();
    skills
        .iter()
        .filter(|sk| matches_scope_filter(&sk.scope, scope_filter))
        .filter(|sk| {
            needle.is_empty()
                || sk.name.to_lowercase().contains(&needle)
                || sk.description.to_lowercase().contains(&needle)
                || sk.scope.to_lowercase().contains(&needle)
                || sk.policy.to_lowercase().contains(&needle)
        })
        .map(|sk| OrgGovSkillVm {
            id: if sk.id.is_empty() {
                sk.name.clone()
            } else {
                sk.id.clone()
            },
            name: sk.name.clone(),
            description: sk.description.clone(),
            version: sk.version.clone(),
            scope: sk.scope.clone(),
            scope_tone: scope_tone(&sk.scope).to_owned(),
            policy: if sk.policy.is_empty() {
                "approved".to_owned()
            } else {
                sk.policy.clone()
            },
            locked: sk.locked || sk.policy == "required",
            enabled: sk.enabled,
            content: sk.content.clone(),
            sha_short: short_hash(&sk.sha256),
        })
        .collect()
}

/// Projects and filters org/group MCP servers for the MCP Governance tab.
pub fn project_governance_mcp_servers(
    servers: &[OrgMcpServer],
    scope_filter: &str,
    query: &str,
) -> Vec<OrgGovMcpVm> {
    let needle = query.trim().to_lowercase();
    servers
        .iter()
        .filter(|s| matches_scope_filter(&s.scope, scope_filter))
        .filter(|s| {
            needle.is_empty()
                || s.name.to_lowercase().contains(&needle)
                || s.id.to_lowercase().contains(&needle)
                || s.description.to_lowercase().contains(&needle)
                || s.scope.to_lowercase().contains(&needle)
                || s.auth_mode.to_lowercase().contains(&needle)
        })
        .map(|s| {
            let url = s.url.clone().unwrap_or_default();
            let command = s.command.clone().unwrap_or_default();
            let endpoint_label = if !url.is_empty() {
                url.clone()
            } else if !command.is_empty() {
                command.clone()
            } else {
                "configured".to_owned()
            };
            OrgGovMcpVm {
                id: s.id.clone(),
                name: s.name.clone(),
                description: s.description.clone(),
                transport: s.transport.clone(),
                url,
                command,
                endpoint_label,
                scope: s.scope.clone(),
                scope_tone: scope_tone(&s.scope).to_owned(),
                policy: s.policy.clone(),
                locked: s.locked || s.policy == "required",
                enabled: s.enabled,
                auth_mode: if s.auth_mode.is_empty() {
                    "none".to_owned()
                } else {
                    s.auth_mode.clone()
                },
                allowed_tools: s.allowed_tools.join(", "),
                approval_tools: s.requires_approval_tools.join(", "),
            }
        })
        .collect()
}

/// Default abstract routing profiles offered when an org has not configured any yet.
pub fn default_routing_profiles() -> Vec<RoutingProfile> {
    vec![
        RoutingProfile {
            id: "pod-fast".into(),
            label: "Fast".into(),
            description: "Low-latency replies for quick tasks".into(),
            default: false,
            local_only: false,
            upstream_model: None,
        },
        RoutingProfile {
            id: "pod-standard".into(),
            label: "Standard".into(),
            description: "Balanced reasoning for everyday work".into(),
            default: true,
            local_only: false,
            upstream_model: None,
        },
        RoutingProfile {
            id: "pod-deep".into(),
            label: "Deep Analysis".into(),
            description: "Thorough multi-step reasoning".into(),
            default: false,
            local_only: false,
            upstream_model: None,
        },
        RoutingProfile {
            id: "pod-private".into(),
            label: "Private (Local)".into(),
            description: "On-premise model for confidential or DLP-rerouted prompts".into(),
            default: false,
            local_only: true,
            upstream_model: None,
        },
    ]
}

pub fn project_routing_profiles(profiles: &[RoutingProfile]) -> Vec<OrgRoutingProfileVm> {
    profiles
        .iter()
        .map(|p| OrgRoutingProfileVm {
            id: p.id.clone(),
            label: p.label.clone(),
            description: p.description.clone(),
            upstream_model: p.upstream_model.clone().unwrap_or_default(),
            is_default: p.default,
            local_only: p.local_only,
        })
        .collect()
}

pub fn project_managed_hosts(hosts: &[OrgManagedHost]) -> Vec<OrgManagedHostVm> {
    hosts
        .iter()
        .map(|h| {
            let target_label = match (h.user_id.as_deref(), h.group_slug.as_deref()) {
                (Some(uid), _) => format!("User · {uid}"),
                (None, Some(grp)) => format!("Group · {grp}"),
                (None, None) => "Organization default".to_owned(),
            };
            OrgManagedHostVm {
                id: h.id.clone(),
                host_name: h.host_name.clone(),
                host_url: h.host_url.clone(),
                target_label,
                host_mode: h.host_mode.as_str().to_owned(),
                updated_label: format_ts_ms(if h.updated_at_ms > 0 {
                    h.updated_at_ms
                } else {
                    h.created_at_ms
                }),
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use clarp_core::host_mode::HostMode;

    #[test]
    fn rbac_gates_org_admin_and_group_admin_correctly() {
        let groups = vec!["sales".to_owned()];
        assert!(is_org_admin("org_owner"));
        assert!(is_org_admin("org_admin"));
        assert!(!is_org_admin("group_admin"));
        assert!(!is_org_admin("member"));

        assert!(is_governance_admin("group_admin", &groups));
        assert!(is_governance_admin("member", &groups));
        assert!(!is_governance_admin("member", &[]));

        assert!(can_manage_scope("org_admin", &[], "org"));
        assert!(can_manage_scope("org_admin", &[], "group:eng"));
        assert!(!can_manage_scope("group_admin", &groups, "org"));
        assert!(can_manage_scope("group_admin", &groups, "group:sales"));
        assert!(!can_manage_scope("group_admin", &groups, "group:eng"));
    }

    #[test]
    fn filters_org_and_group_skills_and_mcp_servers() {
        let skills = vec![
            OrgSkill {
                id: "sk_1".into(),
                name: "security-baseline".into(),
                description: "Org security".into(),
                version: "1.0.0".into(),
                scope: "org".into(),
                policy: "required".into(),
                locked: true,
                enabled: true,
                ..OrgSkill::default()
            },
            OrgSkill {
                id: "sk_2".into(),
                name: "sales-pitch".into(),
                description: "Sales deck".into(),
                version: "2.0.0".into(),
                scope: "group:sales".into(),
                policy: "approved".into(),
                locked: false,
                enabled: true,
                ..OrgSkill::default()
            },
        ];
        assert_eq!(project_governance_skills(&skills, "all", "").len(), 2);
        let org = project_governance_skills(&skills, "org", "");
        assert_eq!(org.len(), 1);
        assert_eq!(org[0].scope_tone, "accent");
        assert!(org[0].locked);

        let sales = project_governance_skills(&skills, "group:sales", "");
        assert_eq!(sales.len(), 1);
        assert_eq!(sales[0].name, "sales-pitch");
        assert_eq!(sales[0].scope_tone, "indigo");

        let servers = vec![OrgMcpServer {
            id: "crm".into(),
            name: "CRM".into(),
            description: "Sales CRM".into(),
            transport: "streamable_http".into(),
            url: Some("https://mcp.acme.com/crm".into()),
            scope: "group:sales".into(),
            policy: "required".into(),
            locked: true,
            enabled: true,
            auth_mode: "obo_entra".into(),
            allowed_tools: vec!["search_deals".into(), "list_accounts".into()],
            ..OrgMcpServer::default()
        }];
        let projected = project_governance_mcp_servers(&servers, "sales", "entra");
        assert_eq!(projected.len(), 1);
        assert_eq!(projected[0].allowed_tools, "search_deals, list_accounts");
        assert!(projected[0].locked);
    }

    #[test]
    fn projects_managed_hosts_targets() {
        let hosts = vec![
            OrgManagedHost {
                id: "mh_1".into(),
                org_id: "org_1".into(),
                user_id: Some("u_alice".into()),
                group_slug: None,
                host_name: "Alice Pod".into(),
                host_url: "https://alice.acme.com".into(),
                host_mode: HostMode::Managed,
                created_at_ms: 1_700_000_000_000,
                updated_at_ms: 0,
            },
            OrgManagedHost {
                id: "mh_2".into(),
                org_id: "org_1".into(),
                user_id: None,
                group_slug: Some("finance".into()),
                host_name: "Finance EU".into(),
                host_url: "https://fin.acme.com".into(),
                host_mode: HostMode::Managed,
                created_at_ms: 1_700_000_000_000,
                updated_at_ms: 1_700_000_100_000,
            },
            OrgManagedHost {
                id: "mh_3".into(),
                org_id: "org_1".into(),
                user_id: None,
                group_slug: None,
                host_name: "Default Pool".into(),
                host_url: "https://default.acme.com".into(),
                host_mode: HostMode::Managed,
                created_at_ms: 0,
                updated_at_ms: 0,
            },
        ];
        let vms = project_managed_hosts(&hosts);
        assert_eq!(vms[0].target_label, "User · u_alice");
        assert_eq!(vms[1].target_label, "Group · finance");
        assert_eq!(vms[2].target_label, "Organization default");
    }
}
