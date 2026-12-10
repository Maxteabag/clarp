use std::path::Path;

use clarp_protocol::modules::{Module, ModulePreset};

use crate::{
    CatalogViolation, EventKinds, EventPrefixPolicy, FeatureBoundaryAudit, FeatureDescriptor,
    FeatureManifestEntry, RegistrySpec, classify_event,
};

const TEAMS_EVENTS: EventKinds = EventKinds {
    exact: &[],
    prefixes: &["team-", "teams-", "team_"],
    roster_prefixes: &["team-", "teams-"],
    artifact_types: &[],
};

const ORACLE_EVENTS: EventKinds = EventKinds {
    exact: &["orchestrator-decision"],
    prefixes: &["oracle_v2.", "oracle-", "oracle_"],
    roster_prefixes: &[],
    artifact_types: &[],
};

const STORIES_EVENTS: EventKinds = EventKinds {
    exact: &[],
    prefixes: &["story-", "stories-", "story_"],
    roster_prefixes: &[],
    artifact_types: &["story"],
};

const SAMPLE_CATALOG: &[FeatureDescriptor] = &[
    FeatureDescriptor {
        module: Module::Calls,
        capabilities: &[],
        event_kinds: &EventPrefixPolicy {
            exact: &["agent-ring", "group-call"],
            prefixes: &["call-", "call_", "agent_live."],
            roster_prefixes: &[],
            artifact_types: &[],
        },
        shared_parts: &["listen-first-generation", "speech"],
        admin_command: None,
        agent_tool: None,
    },
    FeatureDescriptor {
        module: Module::CarMode,
        capabilities: &[],
        event_kinds: &EventPrefixPolicy {
            exact: &[],
            prefixes: &["car-mode-", "car_mode-", "car_mode_"],
            roster_prefixes: &[],
            artifact_types: &[],
        },
        shared_parts: &[],
        admin_command: None,
        agent_tool: None,
    },
    FeatureDescriptor {
        module: Module::Dashboards,
        capabilities: &[],
        event_kinds: &EventPrefixPolicy {
            exact: &[],
            prefixes: &["dashboard-", "dashboards-", "dashboard_"],
            roster_prefixes: &[],
            artifact_types: &["dashboard"],
        },
        shared_parts: &[],
        admin_command: None,
        agent_tool: None,
    },
    FeatureDescriptor {
        module: Module::Flic,
        capabilities: &[],
        event_kinds: &EventPrefixPolicy {
            exact: &[],
            prefixes: &["flic-", "flic_"],
            roster_prefixes: &[],
            artifact_types: &[],
        },
        shared_parts: &[],
        admin_command: None,
        agent_tool: None,
    },
    FeatureDescriptor {
        module: Module::Goals,
        capabilities: &[],
        event_kinds: &EventPrefixPolicy {
            exact: &[],
            prefixes: &["goal-", "goals-", "goal_", "task-plan-", "task_plan_"],
            roster_prefixes: &[],
            artifact_types: &[],
        },
        shared_parts: &[],
        admin_command: None,
        agent_tool: None,
    },
    FeatureDescriptor {
        module: Module::Intentions,
        capabilities: &[],
        event_kinds: &EventPrefixPolicy {
            exact: &[],
            prefixes: &["intention-", "intentions-", "intention_"],
            roster_prefixes: &[],
            artifact_types: &[],
        },
        shared_parts: &[],
        admin_command: Some("intention"),
        agent_tool: None,
    },
    FeatureDescriptor {
        module: Module::Janitors,
        capabilities: &["janitor_scheduled_tasks", "janitor_adaptive_intervals"],
        event_kinds: &EventPrefixPolicy {
            exact: &[],
            prefixes: &["janitor-", "janitors-", "janitor_"],
            roster_prefixes: &["janitor-", "janitors-"],
            artifact_types: &[],
        },
        shared_parts: &[],
        admin_command: None,
        agent_tool: None,
    },
    FeatureDescriptor {
        module: Module::Meetings,
        capabilities: &[],
        event_kinds: &EventPrefixPolicy {
            exact: &[],
            prefixes: &["meeting-", "meetings-", "meeting_"],
            roster_prefixes: &[],
            artifact_types: &[],
        },
        shared_parts: &["speech"],
        admin_command: None,
        agent_tool: None,
    },
    FeatureDescriptor {
        module: Module::Oracle,
        capabilities: &["oracle", "oracle_handoff"],
        event_kinds: &ORACLE_EVENTS,
        shared_parts: &[],
        admin_command: None,
        agent_tool: None,
    },
    FeatureDescriptor {
        module: Module::Podcasts,
        capabilities: &[],
        event_kinds: &EventPrefixPolicy {
            exact: &[],
            prefixes: &["podcast-", "podcasts-", "podcast_"],
            roster_prefixes: &[],
            artifact_types: &["podcast"],
        },
        shared_parts: &[],
        admin_command: None,
        agent_tool: None,
    },
    FeatureDescriptor {
        module: Module::Stories,
        capabilities: &[],
        event_kinds: &STORIES_EVENTS,
        shared_parts: &[],
        admin_command: None,
        agent_tool: Some("clarp-story"),
    },
    FeatureDescriptor {
        module: Module::Teams,
        capabilities: &["teams"],
        event_kinds: &TEAMS_EVENTS,
        shared_parts: &[],
        admin_command: Some("leader-decision"),
        agent_tool: None,
    },
    FeatureDescriptor {
        module: Module::Voice,
        capabilities: &[],
        event_kinds: &EventPrefixPolicy {
            exact: &["audio", "tts-error"],
            prefixes: &["voice-", "voice_", "tts-"],
            roster_prefixes: &["voice-"],
            artifact_types: &[],
        },
        shared_parts: &["listen-first-generation", "speech"],
        admin_command: None,
        agent_tool: None,
    },
    FeatureDescriptor {
        module: Module::Watch,
        capabilities: &[],
        event_kinds: &EventPrefixPolicy {
            exact: &[],
            prefixes: &["watch-", "watch_"],
            roster_prefixes: &[],
            artifact_types: &[],
        },
        shared_parts: &[],
        admin_command: None,
        agent_tool: None,
    },
];

#[test]
fn valid_catalog_passes_boundary_audit() {
    assert_eq!(FeatureBoundaryAudit::audit_catalog(SAMPLE_CATALOG), Ok(()));
}

#[test]
fn event_classification_routes_exact_prefix_roster_and_artifact_kinds() {
    assert_eq!(
        classify_event(SAMPLE_CATALOG, "orchestrator-decision", None, None),
        Some(Module::Oracle)
    );
    assert_eq!(
        classify_event(SAMPLE_CATALOG, "oracle_v2.session", None, None),
        Some(Module::Oracle)
    );
    assert_eq!(
        classify_event(SAMPLE_CATALOG, "agent-roster", Some("teams-updated"), None),
        Some(Module::Teams)
    );
    assert_eq!(
        classify_event(SAMPLE_CATALOG, "artifact-updated", None, Some("story")),
        Some(Module::Stories)
    );
    assert_eq!(
        classify_event(SAMPLE_CATALOG, "transcript-updated", None, None),
        None
    );
    assert_eq!(
        classify_event(SAMPLE_CATALOG, "agent-roster", Some("agent-created"), None),
        None
    );
}

#[test]
fn registry_spec_deduplicates_shared_parts_withholds_disabled_capabilities_and_builds_manifest() {
    let full = RegistrySpec::resolve(SAMPLE_CATALOG, |_| true);
    assert_eq!(full.enabled_modules.len(), Module::OPTIONAL.len());
    assert_eq!(full.baseline.len(), Module::STANDARD.len());
    assert_eq!(
        full.shared_part_keys,
        vec!["listen-first-generation", "speech"]
    );
    assert!(full.advertises("teams"));
    assert!(full.advertises("oracle"));
    assert_eq!(full.modules_manifest(), ModulePreset::Full.manifest());

    let no_teams_or_calls = RegistrySpec::resolve(SAMPLE_CATALOG, |m| {
        !matches!(m, Module::Teams | Module::Calls | Module::Voice)
    });
    assert!(!no_teams_or_calls.advertises("teams"));
    assert!(no_teams_or_calls.advertises("oracle"));
    assert!(no_teams_or_calls.shares("speech"));
    assert!(!no_teams_or_calls.shares("listen-first-generation"));
    assert!(!no_teams_or_calls.modules_manifest().has(Module::Teams));
    assert!(no_teams_or_calls.modules_manifest().has(Module::Meetings));
}

#[test]
fn feature_manifest_entry_round_trips_through_serde_json() {
    let entry = SAMPLE_CATALOG
        .iter()
        .find(|d| d.module == Module::Teams)
        .unwrap()
        .to_manifest_entry(true);
    let json = serde_json::to_string(&entry).unwrap();
    let decoded: FeatureManifestEntry = serde_json::from_str(&json).unwrap();
    assert_eq!(decoded, entry);
    assert_eq!(decoded.id, "teams");
    assert_eq!(decoded.admin_command.as_deref(), Some("leader-decision"));
}

#[test]
fn catalog_audit_catches_missing_duplicate_baseline_and_overlapping_claims() {
    const BAD_EVENTS_A: EventKinds = EventKinds {
        exact: &["shared-evt"],
        prefixes: &["dup-"],
        roster_prefixes: &["r-"],
        artifact_types: &["art"],
    };
    const BAD_EVENTS_B: EventKinds = EventKinds {
        exact: &[],
        prefixes: &["dup-sub-", "shared-evt"],
        roster_prefixes: &["r-sub-"],
        artifact_types: &["art"],
    };

    let bad = [
        FeatureDescriptor {
            module: Module::Core,
            capabilities: &["cap-x"],
            event_kinds: &BAD_EVENTS_A,
            shared_parts: &[],
            admin_command: Some("cmd"),
            agent_tool: Some("tool"),
        },
        FeatureDescriptor {
            module: Module::Teams,
            capabilities: &["cap-x"],
            event_kinds: &BAD_EVENTS_B,
            shared_parts: &[],
            admin_command: Some("cmd"),
            agent_tool: Some("tool"),
        },
        FeatureDescriptor {
            module: Module::Teams,
            capabilities: &[],
            event_kinds: &EventPrefixPolicy::NONE,
            shared_parts: &[],
            admin_command: None,
            agent_tool: None,
        },
    ];

    let errors = FeatureBoundaryAudit::audit_catalog(&bad).unwrap_err();
    assert!(errors.contains(&CatalogViolation::BaselineModuleInOptionalCatalog(
        Module::Core
    )));
    assert!(errors.contains(&CatalogViolation::DuplicateModule(Module::Teams)));
    assert!(errors.contains(&CatalogViolation::MissingOptionalModule(Module::Oracle)));
    assert!(errors.iter().any(|e| matches!(
        e,
        CatalogViolation::DuplicateCapability {
            capability: "cap-x",
            ..
        }
    )));
    assert!(errors.iter().any(|e| matches!(
        e,
        CatalogViolation::DuplicateAdminCommand { command: "cmd", .. }
    )));
    assert!(errors.iter().any(|e| matches!(
        e,
        CatalogViolation::DuplicateAgentTool { tool: "tool", .. }
    )));
    assert!(errors.iter().any(|e| matches!(
        e,
        CatalogViolation::EventOverlap { .. }
    )));
}

#[test]
fn dependency_isolation_and_test_path_helpers_enforce_boundaries() {
    assert!(FeatureBoundaryAudit::is_test_source_path(Path::new(
        "tests.rs"
    )));
    assert!(FeatureBoundaryAudit::is_test_source_path(Path::new(
        "foo/bar_tests.rs"
    )));
    assert!(FeatureBoundaryAudit::is_test_source_path(Path::new(
        "foo/tests/helper.rs"
    )));
    assert!(!FeatureBoundaryAudit::is_test_source_path(Path::new(
        "foo/mod.rs"
    )));

    let deps = vec![
        "clarp-protocol".to_string(),
        "serde".to_string(),
        "tokio".to_string(),
        "axum".to_string(),
    ];
    let violations = FeatureBoundaryAudit::audit_crate_dependencies(
        "clarp-example",
        &deps,
        true,
        &["clarp-host", "axum"],
    );
    assert_eq!(violations.len(), 2);
    assert!(violations[0].contains("tokio"));
    assert!(violations[1].contains("axum"));
}

#[test]
fn empty_event_policy_reports_is_empty_and_matches_nothing() {
    assert!(EventPrefixPolicy::NONE.is_empty());
    assert!(!EventPrefixPolicy::NONE.owns_type("anything"));
    assert!(!EventPrefixPolicy::NONE.owns_roster("anything"));
    assert!(!EventPrefixPolicy::NONE.owns_artifact("anything"));
    assert!(!TEAMS_EVENTS.is_empty());
    assert!(TEAMS_EVENTS.overlaps(&ORACLE_EVENTS).is_empty());
}
