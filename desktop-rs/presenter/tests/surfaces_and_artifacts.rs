use std::collections::{BTreeMap, HashMap};

use chrono::{TimeZone, Utc};
use clarp_core::dashboards::{
    DashboardTone, NativeChartPoint, NativeDashboardAction, NativeDashboardBlock,
    NativeDashboardSection, NativeDashboardSpec, NativeListItem, NativeMetric, NativeProgress,
};
use clarp_core::intentions::{
    IntentionEvidence, IntentionFilter, IntentionItem, IntentionStatus, IntentionsSummary,
};
use clarp_core::json::Object;
use clarp_core::org_client::{
    OrgAuditEntry, OrgMcpServer, OrgSignedBundle,
};
use clarp_core::stories::AgentStoryGroup;
use clarp_engine::Hydration;
use clarp_presenter::artifact_panel::{
    PanelRoute, compute_unified_diff, excerpt_around_offset, extract_citations, format_file_size,
    format_html_export_doc, format_steer_prompt, is_image_file_artifact, is_pdf_artifact,
    kind_badge, list_fingerprint, normalize_zoom, panel_route_for_artifact, parse_file_url,
    project_panel_artifacts, step_zoom_value, zoom_label,
};
use clarp_presenter::artifacts::{
    CardHintInput, card_label, countdown, plan_steps_markdown, project_artifact_card,
    project_artifact_detail, project_card_hints, relative_ok,
};
use clarp_presenter::dashboards::{format_number, format_refresh_label, project_native_blocks};
use clarp_presenter::intentions::{IntentionsPresenter, format_relative_stamp, progress_parts};
use clarp_presenter::org::{
    format_role_map, parse_role_map, project_audit_rows, project_bundle, project_mcp_servers,
    short_hash, split_csv,
};
use clarp_presenter::ports::{
    IntentionsDataPort, Presenter, ProcessesDataPort, TeamsDataPort, UpdatesDataPort,
};
use clarp_presenter::processes::{
    OUTPUT_LINES, ProcessTarget, ProcessesPresenter, confirm_stop_message, job_timing,
    log_unavailable_message, processes_hint_line, processes_shortcut_hints,
    project_process_output, tail_log,
};
use clarp_presenter::teams::{
    RgbaColor, TeamsPresenter, ordered_teams, parse_hex_color, project_team_edit,
};
use clarp_presenter::updates::{
    UpdatesPresenter, extract_markdown_links, html_markdown, report_cache_key, updates_listed,
};
use serde_json::{Value, json};

// ---- Updates fake & tests ---------------------------------------------------

struct FakeUpdatesPort {
    attention: Vec<Value>,
    jobs: Vec<Value>,
    artifacts: Vec<Value>,
    pending_keys: Vec<(String, String)>,
}

impl UpdatesDataPort for FakeUpdatesPort {
    fn attention_items(&self) -> &[Value] {
        &self.attention
    }
    fn attention_count(&self) -> usize {
        self.attention.len()
    }
    fn background_jobs(&self) -> &[Value] {
        &self.jobs
    }
    fn update_artifacts(&self) -> &[Value] {
        &self.artifacts
    }
    fn story_groups(&self) -> Vec<AgentStoryGroup> {
        Vec::new()
    }
    fn update_action_pending(&self, kind: &str, id: &str) -> bool {
        self.pending_keys.iter().any(|(k, i)| k == kind && i == id)
    }
    fn background_job_progress(&self, job: &Object) -> f64 {
        job.get("progress").and_then(Value::as_f64).unwrap_or(-1.0)
    }
    fn artifact_is_viewable_report(&self, artifact: &Object) -> bool {
        artifact.get("type").and_then(Value::as_str) == Some("document")
    }
    fn updates_loading(&self) -> bool {
        false
    }
    fn updates_error(&self) -> &str {
        ""
    }
}

#[test]
fn updates_presenter_filters_ci_runs_and_projects_armed_delete() {
    clarp_core::i18n::set_current("en");
    let port = FakeUpdatesPort {
        attention: vec![json!({
            "decision_id": "dec-1",
            "title": "Approve deploy",
            "question": "Ship now?",
            "agent_name": "Ada",
            "session": "ada-1",
            "host": "host-a",
            "revision": 3
        })],
        jobs: vec![json!({
            "job_id": "job-1",
            "title": "Build",
            "status": "running",
            "progress": 0.5,
            "can_cancel": true
        })],
        artifacts: vec![
            json!({"artifact_id": "doc-1", "type": "document", "title": "Spec", "status": "completed"}),
            json!({"artifact_id": "ci-1", "type": "workflow_run", "status": "completed", "conclusion": "failure"}),
            json!({"artifact_id": "dec-art", "type": "decision", "title": "Choice"}),
        ],
        pending_keys: vec![("decision".into(), "dec-1".into())],
    };

    let listed: Vec<String> = updates_listed(&port.artifacts)
        .filter_map(|o| o.get("artifact_id").and_then(Value::as_str).map(str::to_owned))
        .collect();
    assert_eq!(listed, vec!["doc-1", "dec-art"]);

    let vm = UpdatesPresenter.project((&port, Some("doc-1")));
    assert_eq!(vm.attention_count, 1);
    assert!(vm.attention[0].pending);
    assert_eq!(vm.attention[0].meta, "Ada  ·  host-a");
    assert_eq!(vm.jobs[0].status, "RUNNING");
    assert!(vm.jobs[0].active);
    assert_eq!(vm.artifacts.len(), 2);
    assert!(vm.artifacts[0].can_delete && vm.artifacts[0].confirm_delete);
    assert!(vm.artifacts[0].readable);
    assert!(!vm.artifacts[1].can_delete, "decisions cannot be deleted from Updates");
}

#[test]
fn html_markdown_and_link_extraction_and_cache_key() {
    let html = "<!doctype html><html><head><title>T</title><style>h1{}</style></head><body>\
        <h1>Page</h1><p>Some <b>bold</b> &amp; <a href=\"https://example.com\">a link</a>.</p>\
        <!-- note --><ul><li>one</li><li>two</li></ul><script>alert(1)</script><pre>a  b\n c</pre><img src=\"\"></body></html>";
    let md = html_markdown(html);
    assert_eq!(
        md,
        "# Page\n\nSome **bold** & [a link](https://example.com).\n\n- one\n- two\n\n```\na  b\n c\n```"
    );

    let links = extract_markdown_links(
        "See [one](https://example.com/a), [dup](https://example.com/a), [bad](ftp://x), and [two](http://example.org/b).",
    );
    assert_eq!(links, vec!["https://example.com/a", "http://example.org/b"]);

    let k1 = report_cache_key("a1", false, "# Title\nbody");
    assert_eq!(k1, report_cache_key("a1", false, "# Title\nbody"));
    assert_ne!(k1, report_cache_key("a2", false, "# Title\nbody"));
    assert_ne!(k1, report_cache_key("a1", true, "# Title\nbody"));
    assert_ne!(k1, report_cache_key("a1", false, "# Title\nupdated"));
}

// ---- Teams fake & tests -----------------------------------------------------

struct FakeTeamsPort {
    teams: Vec<Value>,
    selected: String,
    messages: Vec<Value>,
    agents: Vec<Value>,
}

impl TeamsDataPort for FakeTeamsPort {
    fn teams(&self) -> &[Value] {
        &self.teams
    }
    fn selected_team_id(&self) -> &str {
        &self.selected
    }
    fn team(&self, team_id: &str) -> Option<&Object> {
        self.teams
            .iter()
            .filter_map(Value::as_object)
            .find(|t| t.get("team_id").and_then(Value::as_str) == Some(team_id))
    }
    fn team_messages(&self) -> &[Value] {
        &self.messages
    }
    fn agent_name_by_id(&self, agent_id: &str) -> String {
        format!("Agent-{agent_id}")
    }
    fn team_agent_choices(&self) -> Vec<Value> {
        self.agents.clone()
    }
    fn teams_loading(&self) -> bool {
        false
    }
    fn teams_error(&self) -> &str {
        ""
    }
}

#[test]
fn teams_grouping_cycle_resilience_hex_colors_and_edit_choices() {
    clarp_core::i18n::set_current("en");
    let teams = vec![
        json!({"team_id": "c", "parent_team_id": "p", "name": "Child", "color": "#102030", "member_agent_ids": ["a1"]}),
        json!({"team_id": "p", "name": "Parent", "color": "#fff", "member_agent_ids": ["a1", "a2"], "leader_agent_id": "a2", "nudge_enabled": true}),
        json!({"team_id": "x", "parent_team_id": "y", "name": "CycleX"}),
        json!({"team_id": "y", "parent_team_id": "x", "name": "CycleY"}),
    ];
    let ids = |grouped| {
        ordered_teams(&teams, grouped)
            .into_iter()
            .map(|(t, d)| format!("{}{d}", t["team_id"].as_str().unwrap()))
            .collect::<Vec<_>>()
    };
    assert_eq!(ids(true), ["p0", "c1", "x0", "y1"]);
    assert_eq!(ids(false), ["c0", "p0", "x0", "y0"]);

    assert_eq!(parse_hex_color("#fff"), Some(RgbaColor { r: 255, g: 255, b: 255, a: 255 }));
    assert_eq!(parse_hex_color("#102030"), Some(RgbaColor { r: 16, g: 32, b: 48, a: 255 }));
    assert_eq!(parse_hex_color("#10203080"), Some(RgbaColor { r: 16, g: 32, b: 48, a: 128 }));
    assert_eq!(parse_hex_color("teal"), None);

    let port = FakeTeamsPort {
        teams,
        selected: "p".into(),
        messages: vec![json!({"source_name": "Ada", "text": "Ready", "source_session": "s1"})],
        agents: vec![
            json!({"id": "a1", "name": "One"}),
            json!({"id": "a2", "name": "Two"}),
            json!({"id": "a3", "name": "Outsider"}),
        ],
    };
    let vm = TeamsPresenter.project((&port, true));
    assert_eq!(vm.title, "Parent");
    assert!(vm.subtitle.contains("2 members") && vm.subtitle.contains("Agent-a2"));
    assert!(vm.nudging);
    assert_eq!(vm.messages.len(), 1);

    let edit = project_team_edit(&port).unwrap();
    assert_eq!(edit.leader_ids, vec!["", "a1", "a2"]);
    assert_eq!(edit.leader_index, 2);
}

// ---- Processes fake & tests -------------------------------------------------

struct FakeProcessesPort {
    jobs: Vec<Value>,
    details: HashMap<String, Result<Object, String>>,
    outcomes: HashMap<String, String>,
}

impl ProcessesDataPort for FakeProcessesPort {
    fn background_jobs(&self) -> &[Value] {
        &self.jobs
    }
    fn job_detail(&self, job_id: &str) -> Option<&Result<Object, String>> {
        self.details.get(job_id)
    }
    fn agent_processes(&self, _session: &str) -> Option<Object> {
        None
    }
    fn chat_name(&self, session: &str) -> String {
        format!("Chat:{session}")
    }
    fn job_outcome(&self, job_id: &str) -> &str {
        self.outcomes.get(job_id).map(String::as_str).unwrap_or("")
    }
    fn stop_notice(&self, _session: &str) -> String {
        String::new()
    }
}

#[test]
fn processes_tail_timing_log_reasons_and_presenter() {
    clarp_core::i18n::set_current("en");
    let log: String = (1..=30).map(|i| format!("line {i}\n")).collect();
    let (lines, most) = tail_log(&log, 0);
    assert_eq!((lines.len(), lines.last().map(String::as_str), most), (OUTPUT_LINES, Some("line 30"), 30 - OUTPUT_LINES));
    assert_eq!(tail_log(&log, 5).0.last().map(String::as_str), Some("line 25"));
    assert_eq!(tail_log(&log, 1000).0.first().map(String::as_str), Some("line 1"));
    assert!(tail_log("", 0).0.is_empty());

    let running = json!({"status": "running", "started_at": 1_000, "heartbeat_at": 61_000});
    assert_eq!(job_timing(running.as_object().unwrap(), 181_000), "running 3m · ♥ 2m ago");
    let done = json!({"status": "cancelled", "started_at": 1_000, "updated_at": 841_000});
    assert_eq!(job_timing(done.as_object().unwrap(), 2_000_000), "cancelled after 14m");
    assert_eq!(log_unavailable_message("forbidden"), "This device may not read process logs.");
    assert_eq!(log_unavailable_message("odd"), "No log available (odd).");

    let mut details = HashMap::new();
    details.insert(
        "j1".into(),
        Ok(json!({"log": {"available": true, "text": "ok\n"}, "progress": {"text": "50%"}})
            .as_object()
            .unwrap()
            .clone()),
    );
    let port = FakeProcessesPort {
        jobs: vec![json!({"job_id": "j1", "title": "Indexer", "kind": "watcher", "status": "running", "session": "s1", "started_at": 1000})],
        details,
        outcomes: HashMap::new(),
    };
    let list = ProcessesPresenter.project((&port, "", 61_000));
    assert_eq!(list.jobs.len(), 1);
    assert_eq!(list.count, "1 running");
    let out = project_process_output(&port, "j1", 0, 61_000);
    assert_eq!(out.title, "Indexer");
    assert_eq!(out.lines, vec!["ok"]);
    assert_eq!(out.owner, "Chat:s1");
    assert!(confirm_stop_message(Some(&ProcessTarget::Job { id: "j1".into(), title: "Indexer".into(), generation: Some(2) })).contains("Indexer"));
    assert!(processes_hint_line(true, false, false, false, 1).contains("y/Enter"));
    assert_eq!(processes_shortcut_hints(false, true).len(), 2);
}

// ---- Artifacts & Artifact Panel tests ---------------------------------------

#[test]
fn artifacts_countdown_decisions_plans_tables_and_detail_projection() {
    clarp_core::i18n::set_current("en");
    let pair = |a: &str, b: &str| (a.to_owned(), b.to_owned());
    assert_eq!(countdown(100 + 86_400 + 3 * 3600 + 4 * 60 + 5, 100), pair("Remaining", "1d 03:04:05"));
    assert_eq!(countdown(100, 99), pair("Remaining", "00:00:01"));
    assert_eq!(countdown(100, 100), pair("Target reached", "Now"));
    assert_eq!(countdown(100, 159), pair("Target reached", "Now"));
    assert_eq!(countdown(100, 160), pair("Since target", "00:01:00"));

    assert!(relative_ok("src/main.rs"));
    assert!(!relative_ok("../etc/passwd"));
    assert!(!relative_ok("/abs/path"));
    assert_eq!(card_label("code_change"), "CODE CHANGE");
    assert_eq!(card_label("custom_kind"), "CUSTOM KIND");

    for (choice, expected) in [
        ("withdrawn", "Withdrawn by agent"),
        ("superseded", "Closed by your reply"),
        ("", "Discarded"),
    ] {
        let art = json!({"artifact_id": "d", "type": "decision", "decision": {"status": "cancelled", "resolved_choice": choice}});
        assert_eq!(project_artifact_card(&art, |_| false).resolved, expected);
    }

    let plan_art = json!({
        "artifact_id": "p1",
        "type": "plan",
        "title": "Refactor",
        "plan": {
            "title": "Desktop Wave 1",
            "total_count": 3,
            "completed_count": 1,
            "items": [
                {"title": "Step A", "status": "completed"},
                {"title": "Step B", "status": "in_progress", "subtasks": [{"title": "Sub B1", "status": "blocked"}]}
            ],
            "goal": {"outcome": "Fast builds", "history": [{"at": 1700000000000_i64, "kind": "goal_created"}]}
        }
    });
    let card = project_artifact_card(&plan_art, |_| false);
    assert_eq!(card.progress_count, "1/3");
    assert_eq!(card.current, "Step B");
    assert_eq!(
        plan_steps_markdown(&plan_art),
        "- [x] Step A\n- [~] Step B\n  - [!] Sub B1"
    );
    let detail = project_artifact_detail(&plan_art, "p1", Hydration::Ready, None, |_| false).unwrap();
    let body = detail.get("body").and_then(Value::as_str).unwrap();
    assert!(body.contains("Step A") && body.contains("Goal history"));

    let data_art = json!({
        "artifact_id": "t1",
        "type": "data",
        "title": "Bench",
        "columns": ["Crate", "Ms", "c3", "c4", "c5", "c6", "c7", "c8"],
        "rows": [["core", 120, true, false, null, "x", "y", "z"]],
        "chart": {"kind": "bar", "category_column": "Crate", "value_column": "Ms"}
    });
    let data_card = project_artifact_card(&data_art, |_| false);
    assert_eq!(data_card.head.len(), 7);
    assert_eq!(data_card.head[6], "+2");
    assert_eq!(data_card.first_row[6], "…");
    let data_detail = project_artifact_detail(&data_art, "t1", Hydration::Ready, None, |_| false).unwrap();
    assert!(data_detail["body"].as_str().unwrap().contains("━"));

    let hints = project_card_hints(
        &CardHintInput {
            id: "a1",
            kind: "audio",
            pending: false,
            approval: false,
            allow_custom: false,
            editing: false,
            chosen: -1,
            option_labels: vec![],
            action: "Play",
            browser: false,
            armed_delete: true,
        },
        |act| match act {
            "artifact-back" => "Left".into(),
            "artifact-forward" => "Right".into(),
            _ => "K".into(),
        },
    );
    assert!(hints.iter().any(|h| h.key == "←/→" && h.action == "seek"));
    assert!(hints.iter().any(|h| h.label == "Confirm delete"));
}

#[test]
fn artifact_panel_routing_diff_citations_zoom_and_export() {
    let pdf = json!({"artifact_id": "f1", "type": "file", "file_name": "report.PDF"});
    let img = json!({"artifact_id": "f2", "type": "file", "mime_type": "image/png", "file_name": "shot.png"});
    let svg = json!({"artifact_id": "f3", "type": "file", "mime_type": "image/svg+xml", "file_name": "icon.svg"});
    assert!(is_pdf_artifact(&pdf));
    assert!(is_image_file_artifact(&img));
    assert!(!is_image_file_artifact(&svg));
    assert_eq!(panel_route_for_artifact(&pdf, false), PanelRoute::Pdf);
    assert_eq!(panel_route_for_artifact(&img, false), PanelRoute::ImageFile);
    assert_eq!(panel_route_for_artifact(&svg, false), PanelRoute::Summary);
    assert_eq!(kind_badge(&pdf), "PDF");
    assert_eq!(format_file_size(2 * (1 << 20)), "2.0 MB");

    let list = vec![pdf.clone(), img.clone()];
    let fp1 = list_fingerprint("s1", "f1", &list);
    let fp2 = list_fingerprint("s1", "f2", &list);
    assert_ne!(fp1, fp2);
    let proj = project_panel_artifacts(&list, "f2");
    assert_eq!(proj.current_index, 1);
    assert!(proj.items[1].active && !proj.items[0].active);

    assert_eq!(normalize_zoom(f32::NAN), 1.0);
    assert_eq!(zoom_label(1.24), "120%");
    assert_eq!(step_zoom_value(3.0, 1), 3.0);
    assert_eq!(step_zoom_value(0.5, -1), 0.5);

    let md = "See [Docs](https://example.com/guide) and file:///src/lib.rs#L10-L20.\n```rust\nhttps://ignored.example.com\n```\nAlso https://example.com/guide.";
    let cits = extract_citations(md);
    assert_eq!(cits.len(), 2);
    assert_eq!(cits[0].kind, "web");
    assert_eq!(cits[1].label, "lib.rs:L10-L20");
    let (path, range) = parse_file_url("file:///tmp/my%20file.rs#L5-L12").unwrap();
    assert_eq!(path.to_str().unwrap(), "/tmp/my file.rs");
    assert_eq!(range, Some((5, 12)));

    let (diff, adds, dels) = compute_unified_diff("a\nb\nc\n", "a\nB\nc\nd\n");
    assert_eq!((adds, dels), (2, 1));
    assert!(diff.iter().any(|l| l.kind == "hunk"));
    assert_eq!(compute_unified_diff("same", "same").0.len(), 0);

    let src = "First para.\n\nSecond target para.\n\nThird para.";
    let ex = excerpt_around_offset(src, 18);
    assert_eq!(ex, "Second target para.");
    let prompt = format_steer_prompt("Spec", &ex, "Tighten wording");
    assert!(prompt.contains("Regarding \"Spec\":") && prompt.contains("> Second target para."));

    let wrapped = format_html_export_doc("A & B", "<tag>");
    assert!(wrapped.starts_with("<!DOCTYPE html>") && wrapped.contains("A &amp; B") && wrapped.contains("&lt;tag&gt;"));
    assert_eq!(format_html_export_doc("Raw", "<html>ok</html>"), "<html>ok</html>");
}

// ---- Dashboards, Intentions, Org tests --------------------------------------

#[test]
fn dashboards_presenter_chunks_metrics_and_indexes_actions() {
    assert_eq!(format_refresh_label(3), "");
    assert_eq!(format_refresh_label(30), "Every 30s");
    assert_eq!(format_refresh_label(120), "Every 2m");
    assert_eq!(format_number(42.0), "42");
    assert_eq!(format_number(3.26), "3.3");
    assert_eq!(format_number(f64::NAN), "0");

    let spec = NativeDashboardSpec {
        header: None,
        sections: vec![NativeDashboardSection {
            title: "Overview".into(),
            subtitle: "Live".into(),
            blocks: vec![
                NativeDashboardBlock::Metrics {
                    columns: 2,
                    items: vec![
                        NativeMetric { label: "A".into(), value: "1".into(), delta: "".into(), tone: DashboardTone::Muted, icon: String::new() },
                        NativeMetric { label: "B".into(), value: "2".into(), delta: "".into(), tone: DashboardTone::Good, icon: String::new() },
                        NativeMetric { label: "C".into(), value: "3".into(), delta: "".into(), tone: DashboardTone::Warn, icon: String::new() },
                    ],
                },
                NativeDashboardBlock::Progress {
                    items: vec![NativeProgress {
                        label: "Done".into(),
                        detail: "".into(),
                        value: 3.0,
                        max: 4.0,
                        tone: DashboardTone::Good,
                    }],
                },
                NativeDashboardBlock::Chart {
                    title: "Latency".into(),
                    style: "bar".into(),
                    items: vec![
                        NativeChartPoint { label: "p50".into(), value: 50.0, tone: DashboardTone::Accent },
                        NativeChartPoint { label: "p99".into(), value: 100.0, tone: DashboardTone::Bad },
                    ],
                },
                NativeDashboardBlock::List {
                    items: vec![NativeListItem {
                        title: "Open".into(),
                        subtitle: "".into(),
                        value: "".into(),
                        badge: "".into(),
                        tone: DashboardTone::Muted,
                        icon: String::new(),
                        action: Some(NativeDashboardAction {
                            kind: "refresh".into(),
                            ..NativeDashboardAction::default()
                        }),
                    }],
                },
            ],
        }],
    };

    let (blocks, actions) = project_native_blocks(&spec);
    assert_eq!(blocks[0].kind, "section-header");
    assert_eq!(blocks[0].title, "OVERVIEW");
    // 3 metrics in 2 columns -> 2 metric row blocks.
    assert_eq!(blocks[1].metrics.len(), 2);
    assert_eq!(blocks[2].metrics.len(), 1);
    assert_eq!(blocks[3].progress[0].percent_label, "75%");
    assert!((blocks[4].bars[0].ratio - 0.5).abs() < 1e-5);
    assert_eq!(blocks[5].rows[0].action_index, 0);
    assert_eq!(actions.len(), 1);
}

struct FakeIntentionsPort {
    items: Vec<IntentionItem>,
    summary: IntentionsSummary,
    selected: String,
}

impl IntentionsDataPort for FakeIntentionsPort {
    fn chat_name(&self, session: &str) -> String {
        format!("Agent({session})")
    }
    fn filtered_intentions(&self) -> Vec<&IntentionItem> {
        self.items.iter().collect()
    }
    fn filtered_uncaptured_intentions(&self) -> Vec<&IntentionItem> {
        Vec::new()
    }
    fn uncaptured_count(&self) -> usize {
        0
    }
    fn intentions_summary(&self) -> &IntentionsSummary {
        &self.summary
    }
    fn selected_intention_id(&self) -> &str {
        &self.selected
    }
    fn selected_intention(&self) -> Option<&IntentionItem> {
        self.items.iter().find(|i| i.id == self.selected)
    }
    fn intentions_filter(&self) -> IntentionFilter {
        IntentionFilter::Active
    }
    fn intentions_query(&self) -> &str {
        ""
    }
    fn intentions_loading(&self) -> bool {
        false
    }
    fn intentions_mutating(&self) -> bool {
        false
    }
    fn intentions_error(&self) -> &str {
        ""
    }
    fn intentions_notice(&self) -> &str {
        ""
    }
    fn intentions_evidence_gate(&self) -> Option<(&str, &str)> {
        None
    }
}

#[test]
fn intentions_and_org_presenters_format_stamps_progress_and_governance() {
    let now = Utc.with_ymd_and_hms(2026, 12, 10, 12, 0, 0).unwrap();
    assert_eq!(format_relative_stamp(now.timestamp_millis() - 20_000, now), "just now");
    assert_eq!(format_relative_stamp(now.timestamp_millis() - 5 * 60_000, now), "5m ago");
    assert_eq!(format_relative_stamp(now.timestamp_millis() - 3 * 3_600_000, now), "3h ago");
    assert_eq!(format_relative_stamp(now.timestamp_millis() - 2 * 86_400_000, now), "2d ago");

    let item = IntentionItem {
        id: "int-1".into(),
        title: "Modularize Desktop".into(),
        status: IntentionStatus::Active,
        owner_session: "s-owner".into(),
        completed_steps: 2,
        total_steps: 4,
        updated_at: now.timestamp_millis() - 120_000,
        evidence: vec![IntentionEvidence {
            kind: "url".into(),
            label: "PR".into(),
            target: "https://example.com/pr/1".into(),
        }],
        ..IntentionItem::default()
    };
    let (p, lbl) = progress_parts(&item);
    assert!((p - 0.5).abs() < 1e-5);
    assert_eq!(lbl, "2/4 · 50%");

    let port = FakeIntentionsPort {
        items: vec![item],
        summary: IntentionsSummary { total: 1, active: 1, ..Default::default() },
        selected: "int-1".into(),
    };
    let vm = IntentionsPresenter.project((&port, now));
    assert_eq!(vm.items[0].owner_label, "Agent(s-owner)");
    assert!(vm.items[0].selected);
    assert!(vm.selected.as_ref().unwrap().evidence[0].clickable);

    assert_eq!(split_csv(" a, , b , c "), vec!["a", "b", "c"]);
    let roles = parse_role_map("admins=owner, eng=member");
    assert_eq!(roles, BTreeMap::from([("admins".into(), "owner".into()), ("eng".into(), "member".into())]));
    assert_eq!(format_role_map(&roles), "admins=owner, eng=member");
    assert_eq!(short_hash("0123456789abcdef"), "0123456789ab");

    let bundle = OrgSignedBundle {
        revision: 7,
        effective_classification: "confidential".into(),
        require_local_stt: true,
        denied_tools: vec!["shell".into()],
        ..OrgSignedBundle::default()
    };
    let bvm = project_bundle(&bundle);
    assert_eq!(bvm.revision, "7");
    assert_eq!(bvm.local_stt_label, "Local STT required");
    assert!(bvm.summary.contains("Denied tools: shell"));

    let audit = project_audit_rows(vec![
        OrgAuditEntry { seq: 1, actor_user_id: String::new(), action: "boot".into(), entry_hash: "abcdef0123456789".into(), ..Default::default() },
        OrgAuditEntry { seq: 2, actor_user_id: "u1".into(), action: "login".into(), entry_hash: "short".into(), ..Default::default() },
    ]);
    assert_eq!(audit[0].seq, 2);
    assert_eq!(audit[1].member, "system");
    assert_eq!(audit[1].hash_short, "abcdef012345");

    let servers = project_mcp_servers(vec![OrgMcpServer {
        id: "m1".into(),
        name: "Docs".into(),
        transport: "http".into(),
        url: None,
        command: None,
        args: Vec::new(),
        scope: "org".into(),
        policy: "allow".into(),
        requires_approval_tools: vec!["delete".into(), "push".into()],
    }]);
    assert_eq!(servers[0].endpoint_label, "configured");
    assert_eq!(servers[0].approval_tools, "delete, push");
}
