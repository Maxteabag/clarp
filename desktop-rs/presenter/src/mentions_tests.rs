use super::*;
use clarp_core::protocol::Agent;
use serde_json::json;

#[derive(Default)]
struct FakeMentionPort {
    agents: Vec<Agent>,
    selected: String,
    last_backend: String,
    backends: Vec<Value>,
    models: Vec<Value>,
    efforts: Vec<Value>,
}

impl MentionDataPort for FakeMentionPort {
    fn roster_agents(&self) -> &[Agent] {
        &self.agents
    }
    fn selected_session(&self) -> &str {
        &self.selected
    }
    fn last_backend(&self) -> String {
        self.last_backend.clone()
    }
    fn backend_options(&self) -> Vec<Value> {
        self.backends.clone()
    }
    fn models_for_backend(&self, _backend: &str) -> Vec<Value> {
        self.models.clone()
    }
    fn efforts_for_model(&self, _backend: &str, _model: &str) -> Vec<Value> {
        self.efforts.clone()
    }
}

fn sample_agent(session: &str, name: &str, janitor: bool, activity: i64) -> Agent {
    Agent {
        session: session.to_owned(),
        persona: name.to_owned(),
        janitor,
        last_activity: activity,
        ..Agent::default()
    }
}

#[test]
fn slash_skills_trigger_at_start_or_whitespace_and_ignore_urls_and_paths() {
    assert_eq!(active_skill("/", 1), Some(Active { start: 0, end: 1, query: String::new() }));
    assert_eq!(active_skill("/sec", 4), Some(Active { start: 0, end: 4, query: "sec".into() }));
    assert_eq!(active_skill("please /rev now", 11), Some(Active { start: 7, end: 11, query: "rev".into() }));
    assert_eq!(active_skill("https://example.com", 19), None);
    assert_eq!(active_skill("src/main.rs", 11), None);
    assert_eq!(active_skill("/var/tmp", 8), None);
}

#[test]
fn slash_skill_completion_inserts_trailing_space_and_places_cursor() {
    let active = active_skill("run /sec", 8).unwrap();
    let (text, cursor) = complete_skill("run /sec", &active, "security-audit");
    assert_eq!(text, "run /security-audit ");
    assert_eq!(cursor, text.len());
}

#[test]
fn org_skills_rank_above_local_and_parse_from_bundle() {
    let bundle = json!({
        "effective_classification": "confidential_local",
        "require_local_stt": true,
        "skills": [
            {"name": "sales-rfp", "description": "Org RFP review", "content": "# Sales RFP"}
        ]
    });
    let mut skills = parse_org_bundle_skills(&bundle);
    assert_eq!(skills.len(), 1);
    assert_eq!(skills[0].badge, "Org");
    skills.push(SkillItem {
        name: "sales-local".into(),
        description: "Local".into(),
        badge: "Local".into(),
        source_rank: 2,
    });
    let ranked = rank_skills(&skills, "sales", 8);
    assert_eq!(ranked[0].name, "sales-rfp");
    assert_eq!(ranked[0].badge, "Org");
}

#[test]
fn parse_skill_frontmatter_reads_yaml_and_falls_back_to_heading() {
    let yaml = "---\nname: 'deploy-check'\ndescription: \"Run pre-release checks\"\n---\n# Ignored";
    assert_eq!(
        parse_skill_frontmatter(yaml, "folder"),
        ("deploy-check".into(), "Run pre-release checks".into())
    );
    let plain = "# Quick Triage\nBody text";
    assert_eq!(
        parse_skill_frontmatter(plain, "triage"),
        ("triage".into(), "Quick Triage".into())
    );
}

#[test]
fn quiet_policy_badge_covers_all_restriction_combinations() {
    let empty = Settings::in_memory();
    assert_eq!(evaluate_policy_badge(None, &empty, None), (String::new(), String::new()));

    let bundle = json!({"effective_classification": "confidential_local", "require_local_stt": true});
    let (label, tip) = evaluate_policy_badge(Some(&bundle), &empty, None);
    assert!(label.contains("Confidential"), "{label}");
    assert!(tip.contains("local STT"), "{tip}");

    let mut both = Settings::in_memory();
    both.set("org/requireLocalStt", true);
    both.set("org/restrictExternalSharing", true);
    assert_eq!(evaluate_policy_badge(None, &both, None).0, "Local STT · Internal");

    let mut local_only = Settings::in_memory();
    local_only.set("org/requireLocalStt", true);
    assert_eq!(evaluate_policy_badge(None, &local_only, None).0, "Local STT");

    let deny_bundle = json!({"allow_external_sharing": false});
    assert_eq!(evaluate_policy_badge(Some(&deny_bundle), &empty, None).0, "Org Internal");
}

#[test]
fn mode_prefix_leaves_plain_text_untouched_and_tags_active_modes() {
    assert_eq!(format_mode_prefix("hello", false, false, false), "hello");
    let tagged = format_mode_prefix("build it", true, true, true);
    assert!(tagged.contains("Mode: Plan"));
    assert!(tagged.contains("Mode: Canvas"));
    assert!(tagged.contains("Mode: Deep Research"));
    assert!(tagged.ends_with("build it"));
}

#[test]
fn candidates_exclude_janitors_and_route_skips_self_session() {
    let port = FakeMentionPort {
        agents: vec![
            sample_agent("s1", "Alice", false, 100),
            sample_agent("s2", "Bob", false, 200),
            sample_agent("j1", "Janitor", true, 300),
        ],
        ..Default::default()
    };
    let list = candidates(&port);
    assert_eq!(list.len(), 2);
    assert!(route(&list, "s1", "@Alice hi").is_none());
    assert_eq!(route(&list, "s1", "@Bob hi").unwrap().session, "s2");
    assert_eq!(sent_to(&list, "s1", "@Alice hi"), "→ Alice");
    assert_eq!(sent_to(&list, "s1", "@Bob hi"), "");
}

#[test]
fn model_popover_projects_indices_default_row_and_effort_retention() {
    let port = FakeMentionPort {
        backends: vec![json!({"id": "claude", "label": "Claude"}), json!({"id": "codex", "label": "Codex"})],
        models: vec![json!({"id": "opus", "label": "Opus 4.6"}), json!({"id": "sonnet", "label": "Sonnet"})],
        efforts: vec![json!({"id": "high", "label": "High"}), json!({"id": "low", "label": "Low"})],
        ..Default::default()
    };
    let vm = project_model_popover(&port, true, "claude", "opus", "high");
    assert!(vm.can_switch_backend);
    assert_eq!(vm.backend_index, 0);
    assert_eq!(vm.model_index, 1);
    assert_eq!(vm.effort_index, 1);
    assert_eq!(vm.model_labels[0], "Default");
    assert_eq!(vm.pill_label, "Opus 4.6 · High");
    assert_eq!(resolve_effort_for_model(&port, "claude", "opus", "high"), "high");
    assert_eq!(resolve_effort_for_model(&port, "claude", "opus", "nonexistent"), "");
}

#[test]
fn compute_open_preserves_selection_and_respects_dismissed_offset() {
    let agents = vec![
        Candidate { session: "s1".into(), name: "Alpha".into(), activity: 10 },
        Candidate { session: "s2".into(), name: "Almanac".into(), activity: 20 },
    ];
    let active = Active { start: 0, end: 3, query: "al".into() };
    let (open, dismissed) = compute_open(None, None, Some(active.clone()), None, &agents, &[]);
    let mut open = open.expect("popover opens");
    assert_eq!(dismissed, None);
    assert_eq!(open.entries.len(), 2);
    open.current = 1;
    let selected_id = open.entries[1].id.clone();

    // Narrowing keeps the same selected entry ID if still present.
    let (open2, _) = compute_open(Some(&open), None, Some(active.clone()), None, &agents, &[]);
    let open2 = open2.expect("popover stays open");
    assert_eq!(open2.entries[open2.current as usize].id, selected_id);

    // Dismissed at the same start offset stays closed.
    let (closed, kept_dismiss) = compute_open(None, Some(0), Some(active), None, &agents, &[]);
    assert!(closed.is_none());
    assert_eq!(kept_dismiss, Some(0));
}

#[test]
fn draft_append_helpers_insert_clean_spacing() {
    assert_eq!(append_folder_to_draft("", "/tmp/a"), "/tmp/a ");
    assert_eq!(append_folder_to_draft("check ", "/tmp/a"), "check /tmp/a ");
    assert_eq!(append_folder_to_draft("check", "/tmp/a"), "check /tmp/a ");
    assert_eq!(append_slash_trigger(""), "/");
    assert_eq!(append_slash_trigger("run "), "run /");
    assert_eq!(append_slash_trigger("run"), "run /");
}
