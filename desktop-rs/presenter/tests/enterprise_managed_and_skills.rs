//! Headless unit tests for Managed Host model abstraction, Loaded Skills &
//! MCP Inspector filtering/grouping, and Organization Governance view models.

use clarp_core::host_mode::RoutingProfile;
use clarp_core::loaded_skills::{LoadedMcpServer, LoadedSkill};
use clarp_core::org_client::{OrgMcpServer, OrgSkill};
use clarp_core::protocol::Agent;
use clarp_presenter::loaded_skills::{
    FILTER_ALL, FILTER_GROUP, FILTER_MANAGED, FILTER_MCP, FILTER_ORG, FILTER_PERSONAL,
    project_loaded_inspector,
};
use clarp_presenter::mentions::{project_model_popover_for_session, short_model_label_for_session};
use clarp_presenter::org_governance::{
    can_manage_scope, default_routing_profiles, is_governance_admin, is_org_admin,
    project_governance_mcp_servers, project_governance_skills, project_routing_profiles,
};
use clarp_presenter::ports::MentionDataPort;
use serde_json::{Value, json};

struct FakeHostPort {
    managed: bool,
    profiles: Vec<RoutingProfile>,
}

impl MentionDataPort for FakeHostPort {
    fn roster_agents(&self) -> &[Agent] {
        &[]
    }
    fn selected_session(&self) -> &str {
        "alice"
    }
    fn last_backend(&self) -> String {
        if self.managed { "gateway".into() } else { "claude".into() }
    }
    fn backend_options(&self) -> Vec<Value> {
        vec![
            json!({ "id": "claude", "label": "Claude" }),
            json!({ "id": "codex", "label": "Codex" }),
        ]
    }
    fn models_for_backend(&self, _backend: &str) -> Vec<Value> {
        vec![json!({ "id": "claude-opus-4-6", "label": "Opus 4.6" })]
    }
    fn efforts_for_model(&self, _backend: &str, _model: &str) -> Vec<Value> {
        vec![json!({ "id": "high", "label": "High" })]
    }
    fn is_managed_host(&self, _session: &str) -> bool {
        self.managed
    }
    fn routing_profiles(&self, _session: &str) -> Vec<RoutingProfile> {
        self.profiles.clone()
    }
}

#[test]
fn managed_host_model_picker_hides_raw_providers_and_shows_only_routing_profiles() {
    let port = FakeHostPort {
        managed: true,
        profiles: default_routing_profiles(),
    };
    let vm = project_model_popover_for_session(&port, "alice", true, "claude", "pod-deep", "high");
    assert!(vm.managed_mode);
    assert!(!vm.can_switch_backend, "managed mode must hide raw harness switcher");
    assert!(vm.backend_labels.is_empty());
    assert!(vm.effort_labels.is_empty());
    assert_eq!(
        vm.model_ids,
        vec!["pod-fast", "pod-standard", "pod-deep", "pod-private"]
    );
    assert!(vm.model_labels.iter().all(|l| !l.contains("Claude") && !l.contains("Codex")));
    assert_eq!(vm.model_index, 2);
    assert_eq!(vm.pill_label, "Deep Analysis");

    // Only a new chat can infer the current launch default.
    assert_eq!(
        short_model_label_for_session(&port, "alice", "gateway", "", ""),
        "Tier"
    );
    assert_eq!(
        short_model_label_for_session(&port, "", "gateway", "", ""),
        "Standard"
    );
}

#[test]
fn self_hosted_model_picker_is_completely_untouched() {
    let port = FakeHostPort {
        managed: false,
        profiles: default_routing_profiles(),
    };
    let vm = project_model_popover_for_session(
        &port,
        "alice",
        true,
        "claude",
        "claude-opus-4-6",
        "high",
    );
    assert!(!vm.managed_mode);
    assert!(vm.can_switch_backend);
    assert_eq!(vm.backend_labels, vec!["Claude", "Codex"]);
    assert_eq!(vm.model_labels, vec!["Default", "Opus 4.6"]);
    assert_eq!(vm.pill_label, "Opus 4.6 · High");
}

#[test]
fn loaded_skills_inspector_filters_groups_and_badges_all_sources() {
    let skills = vec![
        LoadedSkill {
            id: "1".into(),
            name: "eu-dlp".into(),
            description: "EU data protection".into(),
            source: "org".into(),
            scope_label: "Organization".into(),
            policy: "required".into(),
            locked: true,
            enabled: true,
            version: "1.0.0".into(),
            ..Default::default()
        },
        LoadedSkill {
            id: "2".into(),
            name: "finance-audit".into(),
            description: "Quarter-end audit helper".into(),
            source: "group".into(),
            scope_label: "Group".into(),
            group_slug: Some("finance".into()),
            policy: "approved".into(),
            locked: false,
            enabled: true,
            version: "2.1.0".into(),
        },
        LoadedSkill {
            id: "3".into(),
            name: "local-notes".into(),
            description: "Personal shortcuts".into(),
            source: "personal".into(),
            scope_label: "Personal".into(),
            enabled: true,
            ..Default::default()
        },
        LoadedSkill {
            id: "4".into(),
            name: "pod-documents".into(),
            description: "Built-in Pod HTML reports".into(),
            source: "managed".into(),
            scope_label: "Pod Managed".into(),
            enabled: true,
            ..Default::default()
        },
    ];
    let mcp = vec![LoadedMcpServer {
        id: "erp".into(),
        name: "ERP Connector".into(),
        description: "Query ledger".into(),
        source: "group".into(),
        group_slug: Some("finance".into()),
        policy: "required".into(),
        locked: true,
        enabled: true,
        transport: "streamable_http".into(),
        auth_mode: "obo_entra".into(),
        ..Default::default()
    }];

    let all = project_loaded_inspector(&skills, &mcp, FILTER_ALL, "");
    assert_eq!(all.total_count, 5);
    assert_eq!(all.managed_count, 1);
    assert_eq!(all.personal_count, 1);
    assert_eq!(all.rows.len(), 5);
    assert_eq!(all.rows[0].badge_tone, "accent");
    assert!(all.rows[0].locked);
    assert_eq!(all.rows[1].badge_tone, "indigo");
    assert_eq!(all.rows[2].badge_tone, "emerald");
    assert_eq!(all.rows[3].badge_tone, "muted");
    assert_eq!(all.rows[4].kind, "mcp");

    assert_eq!(project_loaded_inspector(&skills, &mcp, FILTER_ORG, "").rows.len(), 1);
    assert_eq!(project_loaded_inspector(&skills, &mcp, FILTER_GROUP, "").rows.len(), 1);
    assert_eq!(project_loaded_inspector(&skills, &mcp, FILTER_MANAGED, "").rows.len(), 1);
    assert_eq!(project_loaded_inspector(&skills, &mcp, FILTER_PERSONAL, "").rows.len(), 1);
    assert_eq!(project_loaded_inspector(&skills, &mcp, FILTER_MCP, "ledger").rows.len(), 1);
}

#[test]
fn org_governance_view_models_and_role_gating() {
    assert!(is_org_admin("org_owner"));
    assert!(is_governance_admin("group_admin", &["finance".into()]));
    assert!(can_manage_scope("group_admin", &["finance".into()], "group:finance"));
    assert!(!can_manage_scope("group_admin", &["finance".into()], "org"));

    let skills = project_governance_skills(
        &[OrgSkill {
            id: "s1".into(),
            name: "legal-review".into(),
            description: "Contract review".into(),
            version: "1.0.0".into(),
            scope: "org".into(),
            policy: "required".into(),
            locked: true,
            enabled: true,
            ..Default::default()
        }],
        "org",
        "contract",
    );
    assert_eq!(skills.len(), 1);
    assert!(skills[0].locked);

    let servers = project_governance_mcp_servers(
        &[OrgMcpServer {
            id: "m1".into(),
            name: "SharePoint".into(),
            description: "Company docs".into(),
            transport: "streamable_http".into(),
            url: Some("https://mcp.acme.com/sp".into()),
            scope: "org".into(),
            policy: "approved".into(),
            auth_mode: "obo_entra".into(),
            allowed_tools: vec!["search_docs".into()],
            enabled: true,
            ..Default::default()
        }],
        "all",
        "sharepoint",
    );
    assert_eq!(servers.len(), 1);
    assert_eq!(servers[0].auth_mode, "obo_entra");

    let profiles = project_routing_profiles(&default_routing_profiles());
    assert_eq!(profiles.len(), 4);
    assert!(profiles[3].local_only);
}

#[test]
fn retired_tier_never_claims_the_default_or_leaks_the_transport() {
    let port = FakeHostPort { managed: true, profiles: default_routing_profiles() };
    let vm = project_model_popover_for_session(&port, "alice", false, "gateway", "retired", "high");
    assert_eq!(vm.pill_label, "Tier");
    assert_eq!(vm.model_index, -1);
    assert!(vm.effort_ids.is_empty());
    assert_eq!(vm.model_labels[2], "Deep Analysis");
}
