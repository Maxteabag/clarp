//! Pure headless presenter for the Loaded Skills & MCP Tools inspector.
//!
//! Filters and projects `LoadedSkill` and `LoadedMcpServer` rows returned by
//! `GET /skills/loaded` and `GET /mcp/loaded` with color-coded provenance
//! badges (`Organization`, `Group`, `Managed`, `Workspace`, `Personal`),
//! lock/required indicators, and instant search.

use clarp_core::loaded_skills::{LoadedMcpServer, LoadedSkill};

/// Active filter tab in the Loaded Skills & Tools inspector.
pub const FILTER_ALL: &str = "all";
pub const FILTER_ORG: &str = "org";
pub const FILTER_GROUP: &str = "group";
pub const FILTER_MANAGED: &str = "managed";
pub const FILTER_PERSONAL: &str = "personal";
pub const FILTER_MCP: &str = "mcp";

/// Projected display row for either a loaded skill or an active MCP server.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct InspectorRowVm {
    pub id: String,
    /// `"skill"` or `"mcp"`
    pub kind: String,
    pub name: String,
    pub description: String,
    pub version: String,
    /// Normalized source: `"org"`, `"group"`, `"managed"`, `"workspace"`, `"personal"`
    pub source: String,
    /// Original Host scope label (e.g. `"Pod Managed"`, `"Group: sales"`, `"Personal"`).
    pub scope_label: String,
    /// Human-readable provenance badge label (`Organization`, `Group · sales`, `Managed`, `Workspace`, `Personal`).
    pub badge_label: String,
    /// Color tone token: `"accent"` (Org), `"indigo"` (Group), `"emerald"` (Managed), `"amber"` (Workspace), `"muted"` (Personal).
    pub badge_tone: String,
    pub locked: bool,
    pub policy: String,
    /// Extra compact metadata for MCP servers (e.g. `"streamable_http · obo_entra"`).
    pub meta: String,
}

/// Complete projected view-model for the Loaded Skills & Tools inspector.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LoadedSkillsInspectorVm {
    pub rows: Vec<InspectorRowVm>,
    pub all_count: usize,
    pub org_count: usize,
    pub group_count: usize,
    pub managed_count: usize,
    pub personal_count: usize,
    pub mcp_count: usize,
    pub total_count: usize,
}

/// Maps a skill/MCP provenance source to its canonical `(badge_label, badge_tone)`.
pub fn provenance_badge(source: &str, scope_label: &str, group_slug: Option<&str>) -> (String, &'static str) {
    match source.trim().to_ascii_lowercase().as_str() {
        "org" | "organization" => ("Organization".to_owned(), "accent"),
        "group" => {
            let label = match group_slug.map(str::trim).filter(|s| !s.is_empty()) {
                Some(slug) => format!("Group · {slug}"),
                None if !scope_label.trim().is_empty() => scope_label.trim().to_owned(),
                None => "Group".to_owned(),
            };
            (label, "indigo")
        }
        "managed" => ("Managed".to_owned(), "emerald"),
        "workspace" => ("Workspace".to_owned(), "amber"),
        _ => ("Personal".to_owned(), "muted"),
    }
}

fn source_rank(source: &str) -> u8 {
    match source.trim().to_ascii_lowercase().as_str() {
        "org" | "organization" => 0,
        "group" => 1,
        "managed" => 2,
        "workspace" => 3,
        _ => 4,
    }
}

fn project_skill(sk: &LoadedSkill) -> InspectorRowVm {
    let (badge_label, badge_tone) =
        provenance_badge(&sk.source, &sk.scope_label, sk.group_slug.as_deref());
    InspectorRowVm {
        id: sk.id.clone(),
        kind: "skill".to_owned(),
        name: sk.name.clone(),
        description: sk.description.clone(),
        version: sk.version.clone(),
        source: sk.source.clone(),
        scope_label: if sk.scope_label.trim().is_empty() {
            badge_label.clone()
        } else {
            sk.scope_label.trim().to_owned()
        },
        badge_label,
        badge_tone: badge_tone.to_owned(),
        locked: sk.locked || sk.policy == "required",
        policy: sk.policy.clone(),
        meta: String::new(),
    }
}

fn project_mcp(srv: &LoadedMcpServer) -> InspectorRowVm {
    let (badge_label, badge_tone) =
        provenance_badge(&srv.source, &srv.scope_label, srv.group_slug.as_deref());
    let meta = match (srv.transport.is_empty(), srv.auth_mode.is_empty()) {
        (false, false) => format!("{} · {}", srv.transport, srv.auth_mode),
        (false, true) => srv.transport.clone(),
        (true, false) => srv.auth_mode.clone(),
        (true, true) => String::new(),
    };
    InspectorRowVm {
        id: srv.id.clone(),
        kind: "mcp".to_owned(),
        name: srv.name.clone(),
        description: srv.description.clone(),
        version: String::new(),
        source: srv.source.clone(),
        scope_label: if srv.scope_label.trim().is_empty() {
            badge_label.clone()
        } else {
            srv.scope_label.trim().to_owned()
        },
        badge_label,
        badge_tone: badge_tone.to_owned(),
        locked: srv.locked || srv.policy == "required",
        policy: srv.policy.clone(),
        meta,
    }
}

fn matches_query(row: &InspectorRowVm, needle: &str) -> bool {
    if needle.is_empty() {
        return true;
    }
    row.name.to_lowercase().contains(needle)
        || row.description.to_lowercase().contains(needle)
        || row.badge_label.to_lowercase().contains(needle)
        || row.version.to_lowercase().contains(needle)
        || row.meta.to_lowercase().contains(needle)
        || row.policy.to_lowercase().contains(needle)
}

/// Projects loaded skills and MCP servers with filter chip (`all`, `org`,
/// `group`, `managed`, `personal`, `mcp`) and instant case-insensitive search.
pub fn project_loaded_inspector(
    skills: &[LoadedSkill],
    mcp_servers: &[LoadedMcpServer],
    filter: &str,
    query: &str,
) -> LoadedSkillsInspectorVm {
    let mut skill_rows: Vec<InspectorRowVm> = skills
        .iter()
        .filter(|s| s.enabled)
        .map(project_skill)
        .collect();
    skill_rows.sort_by(|a, b| {
        source_rank(&a.source)
            .cmp(&source_rank(&b.source))
            .then(b.locked.cmp(&a.locked))
            .then(a.name.to_lowercase().cmp(&b.name.to_lowercase()))
    });

    let mut mcp_rows: Vec<InspectorRowVm> = mcp_servers
        .iter()
        .filter(|m| m.enabled)
        .map(project_mcp)
        .collect();
    mcp_rows.sort_by(|a, b| {
        source_rank(&a.source)
            .cmp(&source_rank(&b.source))
            .then(b.locked.cmp(&a.locked))
            .then(a.name.to_lowercase().cmp(&b.name.to_lowercase()))
    });

    let org_count = skill_rows.iter().filter(|r| r.source == "org").count();
    let group_count = skill_rows.iter().filter(|r| r.source == "group").count();
    let managed_count = skill_rows.iter().filter(|r| r.source == "managed").count();
    let personal_count = skill_rows
        .iter()
        .filter(|r| matches!(r.source.as_str(), "personal" | "workspace"))
        .count();
    let mcp_count = mcp_rows.len();
    let total_count = skill_rows.len() + mcp_count;

    let needle = query.trim().to_lowercase();
    let filter = filter.trim().to_ascii_lowercase();
    let rows: Vec<InspectorRowVm> = match filter.as_str() {
        FILTER_ORG => skill_rows
            .into_iter()
            .filter(|r| r.source == "org" && matches_query(r, &needle))
            .collect(),
        FILTER_GROUP => skill_rows
            .into_iter()
            .filter(|r| r.source == "group" && matches_query(r, &needle))
            .collect(),
        FILTER_MANAGED => skill_rows
            .into_iter()
            .filter(|r| r.source == "managed" && matches_query(r, &needle))
            .collect(),
        FILTER_PERSONAL => skill_rows
            .into_iter()
            .filter(|r| {
                matches!(r.source.as_str(), "personal" | "workspace")
                    && matches_query(r, &needle)
            })
            .collect(),
        FILTER_MCP => mcp_rows
            .into_iter()
            .filter(|r| matches_query(r, &needle))
            .collect(),
        _ => skill_rows
            .into_iter()
            .chain(mcp_rows)
            .filter(|r| matches_query(r, &needle))
            .collect(),
    };

    LoadedSkillsInspectorVm {
        rows,
        all_count: total_count,
        org_count,
        group_count,
        managed_count,
        personal_count,
        mcp_count,
        total_count,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_skills() -> Vec<LoadedSkill> {
        vec![
            LoadedSkill {
                id: "sk_pers".into(),
                name: "git-helper".into(),
                description: "Personal git aliases".into(),
                source: "personal".into(),
                scope_label: "Personal".into(),
                group_slug: None,
                policy: String::new(),
                locked: false,
                enabled: true,
                version: "0.1.0".into(),
            },
            LoadedSkill {
                id: "sk_org".into(),
                name: "gdpr-guard".into(),
                description: "EU privacy checklist".into(),
                source: "org".into(),
                scope_label: "Organization".into(),
                group_slug: None,
                policy: "required".into(),
                locked: true,
                enabled: true,
                version: "2.0.0".into(),
            },
            LoadedSkill {
                id: "sk_grp".into(),
                name: "sales-rfp".into(),
                description: "RFP drafting playbook".into(),
                source: "group".into(),
                scope_label: "Group: sales".into(),
                group_slug: Some("sales".into()),
                policy: "approved".into(),
                locked: false,
                enabled: true,
                version: "1.4.0".into(),
            },
            LoadedSkill {
                id: "sk_ws".into(),
                name: "repo-style".into(),
                description: "Workspace code conventions".into(),
                source: "workspace".into(),
                scope_label: "Workspace".into(),
                group_slug: None,
                policy: String::new(),
                locked: false,
                enabled: true,
                version: String::new(),
            },
            LoadedSkill {
                id: "sk_mng".into(),
                name: "pod-documents".into(),
                description: "Publish HTML reports".into(),
                source: "managed".into(),
                scope_label: "Pod Managed".into(),
                group_slug: None,
                policy: String::new(),
                locked: false,
                enabled: true,
                version: "1.0.0".into(),
            },
        ]
    }

    fn sample_mcp() -> Vec<LoadedMcpServer> {
        vec![LoadedMcpServer {
            id: "hubspot".into(),
            name: "HubSpot CRM".into(),
            description: "Deal pipeline tools".into(),
            source: "org".into(),
            scope_label: "Organization".into(),
            group_slug: None,
            policy: "required".into(),
            locked: true,
            enabled: true,
            transport: "streamable_http".into(),
            auth_mode: "obo_entra".into(),
        }]
    }

    #[test]
    fn groups_orders_and_badges_provenance_correctly() {
        let vm = project_loaded_inspector(&sample_skills(), &sample_mcp(), FILTER_ALL, "");
        assert_eq!(vm.total_count, 6);
        assert_eq!(vm.org_count, 1);
        assert_eq!(vm.group_count, 1);
        assert_eq!(vm.managed_count, 1);
        assert_eq!(vm.personal_count, 2);
        assert_eq!(vm.mcp_count, 1);
        // Ordering: Org -> Group -> Managed -> Workspace -> Personal -> MCP
        let names: Vec<&str> = vm.rows.iter().map(|r| r.name.as_str()).collect();
        assert_eq!(
            names,
            vec!["gdpr-guard", "sales-rfp", "pod-documents", "repo-style", "git-helper", "HubSpot CRM"]
        );
        assert_eq!(vm.rows[0].badge_tone, "accent");
        assert!(vm.rows[0].locked);
        assert_eq!(vm.rows[1].badge_tone, "indigo");
        assert_eq!(vm.rows[1].badge_label, "Group · sales");
        assert_eq!(vm.rows[2].badge_tone, "emerald");
        assert_eq!(vm.rows[3].badge_tone, "amber");
        assert_eq!(vm.rows[4].badge_tone, "muted");
        assert_eq!(vm.rows[5].kind, "mcp");
        assert_eq!(vm.rows[5].meta, "streamable_http · obo_entra");
    }

    #[test]
    fn filters_by_chip_and_instant_search() {
        let skills = sample_skills();
        let mcp = sample_mcp();
        let org_only = project_loaded_inspector(&skills, &mcp, FILTER_ORG, "");
        assert_eq!(org_only.rows.len(), 1);
        assert_eq!(org_only.rows[0].name, "gdpr-guard");

        let grp_only = project_loaded_inspector(&skills, &mcp, FILTER_GROUP, "");
        assert_eq!(grp_only.rows.len(), 1);
        assert_eq!(grp_only.rows[0].name, "sales-rfp");

        let mng_only = project_loaded_inspector(&skills, &mcp, FILTER_MANAGED, "");
        assert_eq!(mng_only.rows.len(), 1);
        assert_eq!(mng_only.rows[0].name, "pod-documents");

        let personal_only = project_loaded_inspector(&skills, &mcp, FILTER_PERSONAL, "");
        assert_eq!(personal_only.rows.len(), 2);
        assert!(personal_only.rows.iter().all(|r| r.source != "managed"));

        let mcp_only = project_loaded_inspector(&skills, &mcp, FILTER_MCP, "entra");
        assert_eq!(mcp_only.rows.len(), 1);
        assert_eq!(mcp_only.rows[0].name, "HubSpot CRM");

        let search_all = project_loaded_inspector(&skills, &mcp, FILTER_ALL, "playbook");
        assert_eq!(search_all.rows.len(), 1);
        assert_eq!(search_all.rows[0].name, "sales-rfp");
    }
}
