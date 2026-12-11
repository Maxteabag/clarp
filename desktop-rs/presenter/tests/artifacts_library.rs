use std::collections::{HashMap, HashSet};

use chrono::{TimeZone, Utc};
use clarp_core::json::Object;
use clarp_presenter::artifacts_library::{
    ArtifactFilter, ArtifactsLibraryPresenter, artifact_timestamp_ms, classify_artifact,
    project_artifacts_library,
};
use clarp_presenter::ports::{ArtifactsLibraryDataPort, Presenter};
use serde_json::{Value, json};

#[derive(Default)]
struct FakeArtifactsPort {
    artifacts: Vec<Value>,
    names: HashMap<String, String>,
    pending: HashSet<(String, String)>,
    loading: bool,
    error: String,
}

impl ArtifactsLibraryDataPort for FakeArtifactsPort {
    fn update_artifacts(&self) -> &[Value] {
        &self.artifacts
    }

    fn chat_name(&self, session: &str) -> String {
        self.names
            .get(session)
            .cloned()
            .unwrap_or_else(|| session.to_owned())
    }

    fn update_action_pending(&self, kind: &str, id: &str) -> bool {
        self.pending.contains(&(kind.to_owned(), id.to_owned()))
    }

    fn artifact_is_viewable_report(&self, artifact: &Object) -> bool {
        clarp_core::text::artifact_is_viewable_report(artifact)
    }

    fn updates_loading(&self) -> bool {
        self.loading
    }

    fn updates_error(&self) -> &str {
        &self.error
    }
}

fn obj(val: Value) -> Object {
    val.as_object().expect("json object").clone()
}

#[test]
fn classifies_all_artifact_kinds_into_filter_buckets() {
    assert_eq!(
        classify_artifact(&obj(json!({"type": "report", "title": "Weekly"}))),
        ArtifactFilter::Reports
    );
    assert_eq!(
        classify_artifact(&obj(json!({"type": "document", "title": "Spec"}))),
        ArtifactFilter::Reports
    );
    assert_eq!(
        classify_artifact(&obj(json!({"type": "research", "title": "Audit"}))),
        ArtifactFilter::Reports
    );
    assert_eq!(
        classify_artifact(&obj(json!({"type": "code_change", "title": "Patch"}))),
        ArtifactFilter::Reports
    );
    assert_eq!(
        classify_artifact(&obj(json!({"type": "html_form", "read_only": true, "title": "HTML Report"}))),
        ArtifactFilter::Reports
    );
    assert_eq!(
        classify_artifact(&obj(json!({"type": "html_form", "mode": "report", "title": "Brief"}))),
        ArtifactFilter::Reports
    );

    assert_eq!(
        classify_artifact(&obj(json!({"type": "plan", "title": "Rollout"}))),
        ArtifactFilter::Plans
    );
    assert_eq!(
        classify_artifact(&obj(json!({
            "type": "html_form",
            "title": "Feedback form",
            "answer_schema": {"properties": {"rating": {"type": "number"}}}
        }))),
        ArtifactFilter::Plans
    );
    assert_eq!(
        classify_artifact(&obj(json!({"type": "render_spec", "title": "Intake"}))),
        ArtifactFilter::Plans
    );

    assert_eq!(
        classify_artifact(&obj(json!({"type": "decision", "title": "Approve deploy"}))),
        ArtifactFilter::Decisions
    );
    assert_eq!(
        classify_artifact(&obj(json!({"type": "question", "title": "Which region?"}))),
        ArtifactFilter::Decisions
    );

    assert_eq!(
        classify_artifact(&obj(json!({"type": "video", "title": "Demo"}))),
        ArtifactFilter::Media
    );
    assert_eq!(
        classify_artifact(&obj(json!({"type": "audio", "title": "Voice note"}))),
        ArtifactFilter::Media
    );
    assert_eq!(
        classify_artifact(&obj(json!({"type": "story", "title": "Shipped"}))),
        ArtifactFilter::Media
    );
    assert_eq!(
        classify_artifact(&obj(json!({
            "type": "file",
            "file_name": "diagram.png",
            "mime_type": "image/png"
        }))),
        ArtifactFilter::Media
    );

    assert_eq!(
        classify_artifact(&obj(json!({
            "type": "file",
            "file_name": "invoice.pdf",
            "mime_type": "application/pdf"
        }))),
        ArtifactFilter::Files
    );
    assert_eq!(
        classify_artifact(&obj(json!({"type": "directory", "relative_path": "docs"}))),
        ArtifactFilter::Files
    );
}

#[test]
fn sorts_newest_first_and_preserves_feed_order_on_ties() {
    let now = Utc.timestamp_millis_opt(1_700_000_120_000).unwrap();
    let mut port = FakeArtifactsPort::default();
    port.names.insert("rachel".into(), "Rachel".into());
    port.names.insert("mike".into(), "Mike".into());
    port.artifacts = vec![
        json!({
            "artifact_id": "old",
            "type": "document",
            "title": "Older doc",
            "session": "rachel",
            "updated_at": 1_700_000_000_000i64
        }),
        json!({
            "artifact_id": "tie-a",
            "type": "plan",
            "title": "Tie A",
            "session": "mike",
            "updated_at": 1_700_000_060_000i64
        }),
        json!({
            "artifact_id": "tie-b",
            "type": "report",
            "title": "Tie B",
            "session": "rachel",
            "updated_at": 1_700_000_060i64
        }),
        json!({
            "artifact_id": "newest",
            "type": "video",
            "title": "Latest demo",
            "session": "mike",
            "updated_at": 1_700_000_100_000i64
        }),
        // CI runs stay in their chat, excluded just like Updates.
        json!({
            "artifact_id": "ci-1",
            "type": "workflow_run",
            "title": "Build",
            "session": "mike",
            "updated_at": 1_700_000_119_000i64
        }),
    ];

    let vm = project_artifacts_library(&port, ArtifactFilter::All, "", None, now);
    let ids: Vec<&str> = vm.items.iter().map(|i| i.id.as_str()).collect();
    assert_eq!(ids, vec!["newest", "tie-a", "tie-b", "old"]);
    assert_eq!(vm.total_count, 4);
    assert_eq!(vm.count_all, 4);
    assert_eq!(vm.count_reports, 2);
    assert_eq!(vm.count_plans, 1);
    assert_eq!(vm.count_media, 1);
    assert_eq!(vm.items[0].agent_name, "Mike");
    assert_eq!(vm.items[0].updated_label, "just now");
    assert_eq!(vm.items[1].updated_label, "1m ago");
    assert_eq!(vm.items[3].updated_label, "2m ago");
}

#[test]
fn filters_by_search_query_across_title_summary_and_agent_name() {
    let now = Utc.timestamp_millis_opt(1_700_000_200_000).unwrap();
    let mut port = FakeArtifactsPort::default();
    port.names.insert("rachel".into(), "Rachel Ops".into());
    port.names.insert("theo".into(), "Theo Design".into());
    port.artifacts = vec![
        json!({
            "artifact_id": "r1",
            "type": "report",
            "title": "Q4 Budget Analysis",
            "summary": "Cloud spend breakdown",
            "session": "rachel",
            "updated_at": 1_700_000_150_000i64
        }),
        json!({
            "artifact_id": "f1",
            "type": "file",
            "file_name": "architecture.pdf",
            "mime_type": "application/pdf",
            "summary": "System topology",
            "session": "theo",
            "updated_at": 1_700_000_140_000i64
        }),
        json!({
            "artifact_id": "d1",
            "type": "decision",
            "title": "Switch billing tier",
            "question": "Approve cloud spend cap?",
            "session": "rachel",
            "updated_at": 1_700_000_130_000i64
        }),
    ];

    // Search by agent name.
    let by_agent = project_artifacts_library(&port, ArtifactFilter::All, "theo", None, now);
    assert_eq!(by_agent.items.len(), 1);
    assert_eq!(by_agent.items[0].id, "f1");
    assert_eq!(by_agent.items[0].kind, "PDF");

    // Multi-token search spanning agent name + summary.
    let multi = project_artifacts_library(&port, ArtifactFilter::All, "rachel cloud", None, now);
    let ids: Vec<&str> = multi.items.iter().map(|i| i.id.as_str()).collect();
    assert_eq!(ids, vec!["r1", "d1"]);
    assert_eq!(multi.count_reports, 1);
    assert_eq!(multi.count_decisions, 1);

    // Combine search with filter chip.
    let decisions_only =
        project_artifacts_library(&port, ArtifactFilter::Decisions, "rachel cloud", None, now);
    assert_eq!(decisions_only.items.len(), 1);
    assert_eq!(decisions_only.items[0].id, "d1");
    assert!(!decisions_only.items[0].can_delete);
}

#[test]
fn armed_delete_and_pending_discard_flags_propagate() {
    let now = Utc.timestamp_millis_opt(1_700_000_200_000).unwrap();
    let mut port = FakeArtifactsPort {
        artifacts: vec![
            json!({
                "artifact_id": "a1",
                "type": "document",
                "title": "Notes",
                "session": "rachel",
                "updated_at": 1_700_000_100_000i64
            }),
            json!({
                "artifact_id": "a2",
                "type": "document",
                "title": "Draft",
                "session": "rachel",
                "updated_at": 1_700_000_090_000i64
            }),
        ],
        ..Default::default()
    };
    port.pending
        .insert(("artifact-discard".into(), "a2".into()));

    let vm = ArtifactsLibraryPresenter.project((&port, ArtifactFilter::All, "", Some("a1"), now));
    assert!(vm.items[0].can_delete);
    assert!(vm.items[0].confirm_delete);
    assert!(!vm.items[0].deleting);
    assert!(!vm.items[1].confirm_delete);
    assert!(vm.items[1].deleting);
}

#[test]
fn parses_rfc3339_seconds_and_millis_timestamps() {
    assert_eq!(
        artifact_timestamp_ms(&obj(json!({"updated_at": 1_700_000_000i64}))),
        1_700_000_000_000
    );
    assert_eq!(
        artifact_timestamp_ms(&obj(json!({"updated_at": 1_700_000_000_500i64}))),
        1_700_000_000_500
    );
    assert_eq!(
        artifact_timestamp_ms(&obj(json!({"created_at": "2026-12-11T05:00:00Z"}))),
        Utc.with_ymd_and_hms(2026, 12, 11, 5, 0, 0)
            .unwrap()
            .timestamp_millis()
    );
}
