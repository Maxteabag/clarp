//! Focused edge-case unit tests for `clarp-presenter` covering sorting,
//! filtering, module-gating, diff fast-paths, citation edge cases, and
//! boundary inputs without Slint or Tokio.

use std::collections::HashSet;

use clarp_core::features::DesktopFeatureRegistry;
use clarp_core::modules::{ClarpModule, HostModuleManifest};
use clarp_core::roster::AgentRow;
use clarp_core::settings::Settings;
use clarp_engine::Change;
use clarp_presenter::artifact_panel::{
    PanelRoute, artifact_summary, compute_unified_diff, excerpt_around_offset, extract_citations,
    format_file_size, kind_badge, normalize_zoom, one_line, panel_route_for_artifact,
    parse_file_url, project_panel_artifacts,
};
use clarp_presenter::artifacts::{
    badge, clipped_cells, host_path, https_sources, is_drawn_render_spec, is_report,
    markdown_table, preview_text, project_artifact_card, scalar, table,
};
use clarp_presenter::badges::project_nav_badges;
use clarp_presenter::ports::BadgeSummaryPort;
use clarp_presenter::processes::{
    format_running_count, is_active_job, is_stoppable_job, job_title, status_word,
};
use clarp_presenter::profile::{index_of, initial_of, name_of, step_choice_index, with_current};
use clarp_presenter::refresh::{RefreshPlan, compute_compact_width};
use clarp_presenter::settings::{
    DOUBLE_PRESS_MS, activity_options, attention_numbers_choices, double_press_choices,
    in_panel_webview_choices, interaction_mode_choices, narrator_detail_choices, with_unit,
};
use clarp_presenter::teams::parse_hex_color;
use clarp_presenter::triage::{Snooze, holds, in_scope, snooze_entry};
use serde_json::{Value, json};

#[test]
fn module_gating_respects_restricted_host_manifest_for_badges() {
    struct StaticBadges;
    impl BadgeSummaryPort for StaticBadges {
        fn active_session_artifact_count(&self, _: &str) -> usize {
            7
        }
        fn attention_count(&self) -> usize {
            9
        }
        fn intentions_attention_count(&self) -> usize {
            11
        }
    }
    let mut reg = DesktopFeatureRegistry::from_catalog();
    let settings = Settings::in_memory(); // Full preset locally
    let host = HostModuleManifest::from_server_info(
        json!({
            "capabilities": { "features": ["module_manifest"] },
            "modules": ["chats", "settings", "core", "updates"]
        })
        .as_object()
        .unwrap(),
    );
    reg.reconcile_for_settings(&settings, Some(&host), &[&host]);
    assert!(reg.is_feature_active(ClarpModule::Updates));
    assert!(!reg.is_feature_active(ClarpModule::Intentions));

    let badges = project_nav_badges(&reg, &StaticBadges, "s1");
    assert_eq!(badges.artifacts, 7);
    assert_eq!(badges.attention, 9);
    assert_eq!(badges.intentions_attention, 0);
}

#[test]
fn artifact_preview_text_skips_fenced_code_and_separates_headings() {
    let md = "# Title\n\nFirst paragraph.\n```rust\nfn secret_code() {}\n```\n- Bullet one\n- Bullet two";
    let preview = preview_text(md);
    assert!(preview.contains("Title"));
    assert!(preview.contains("First paragraph."));
    assert!(!preview.contains("secret_code"));
    assert!(preview.contains("Bullet one"));
}

#[test]
fn artifact_scalar_and_markdown_table_escape_pipes_and_newlines() {
    clarp_core::i18n::set_current("en");
    assert_eq!(scalar(&Value::Null), "—");
    assert_eq!(scalar(&Value::Bool(true)), "Yes");
    assert_eq!(scalar(&Value::Bool(false)), "No");
    assert_eq!(scalar(&json!(42)), "42");

    let md = markdown_table(
        &["Col|A".into(), "Col B".into()],
        &[vec!["x|y".into(), "line1\nline2".into()]],
    );
    assert!(md.contains("Col\\|A"));
    assert!(md.contains("x\\|y"));
    assert!(md.contains("line1 line2"));

    assert_eq!(table(&json!({"columns": []})), None);
    let cells: Vec<String> = (1..=9).map(|i| format!("c{i}")).collect();
    assert_eq!(clipped_cells(&cells, |m| format!("+{m}")).last().map(String::as_str), Some("+3"));
}

#[test]
fn artifact_sources_filters_out_non_https_and_uses_url_fallback_title() {
    let art = json!({
        "sources": [
            {"title": "Insecure", "url": "http://example.com"},
            {"title": "", "url": "https://example.com/a"},
            {"title": "Named", "url": "https://example.com/b"}
        ]
    });
    let sources = https_sources(&art);
    assert_eq!(
        sources,
        vec![
            ("https://example.com/a".into(), "https://example.com/a".into()),
            ("Named".into(), "https://example.com/b".into()),
        ]
    );
}

#[test]
fn artifact_html_form_report_detection_and_render_spec_markers() {
    assert!(is_report(&json!({"read_only": true})));
    assert!(is_report(&json!({"answer_schema": {"properties": {}}})));
    assert!(is_report(&json!({"answer_schema": {"additionalProperties": false}})));
    assert!(!is_report(&json!({"answer_schema": {"properties": {"name": {"type": "string"}}}})));

    assert!(is_drawn_render_spec(&json!({"type": "render_spec", "content_omitted": true})));
    assert!(is_drawn_render_spec(&json!({"type": "render_spec", "catalog": {}})));
    assert!(!is_drawn_render_spec(&json!({"type": "render_spec"})));

    assert_eq!(host_path("/files/a.pdf"), Some("/files/a.pdf"));
    assert_eq!(host_path("//evil.example.com/a"), None);
    assert_eq!(host_path("https://example.com/a"), None);
    assert_eq!(badge("draft"), "Draft");
    assert_eq!(badge("completed"), "");
}

#[test]
fn artifact_card_handles_file_video_audio_directory_and_code_change_edge_cases() {
    clarp_core::i18n::set_current("en");
    let file_missing_url = project_artifact_card(
        &json!({"artifact_id": "1", "type": "file", "file_name": "notes.md", "size_bytes": 2048}),
        |_| false,
    );
    assert!(file_missing_url.file_info.contains("File unavailable"));
    assert!(file_missing_url.action.is_empty());

    let audio_ok = project_artifact_card(
        &json!({"artifact_id": "2", "type": "audio", "url": "/media/clip.mp3", "duration_ms": 125_000}),
        |_| false,
    );
    assert_eq!(audio_ok.media_length, "2:05");
    assert_eq!(audio_ok.media_seconds, 125);
    assert_eq!(audio_ok.action, "Play");

    let dir_bad = project_artifact_card(
        &json!({"artifact_id": "3", "type": "directory", "relative_path": "../secret", "root": "workspace"}),
        |_| false,
    );
    assert_eq!(dir_bad.file_info, "Folder unavailable");

    let change = project_artifact_card(
        &json!({"artifact_id": "4", "type": "code_change", "repository": "pod", "branch": "arch/desktop-w1", "files_changed": 3, "additions": 100, "deletions": 20, "diff": "+hi"}),
        |_| false,
    );
    assert_eq!(change.repo, "pod · arch/desktop-w1");
    assert_eq!(change.files, "3 files");
    assert_eq!(change.additions, "+100");
    assert_eq!(change.deletions, "−20");
    assert_eq!(change.action, "Open change");
}

#[test]
fn artifact_panel_large_diff_fast_path_and_edge_case_routing() {
    let old = (0..600).map(|i| format!("line {i}")).collect::<Vec<_>>().join("\n");
    let mut new_lines: Vec<String> = (0..600).map(|i| format!("line {i}")).collect();
    new_lines[300] = "changed 300".into();
    let new = new_lines.join("\n");
    let (diff, adds, dels) = compute_unified_diff(&old, &new);
    assert_eq!((adds, dels), (1, 1));
    assert_eq!(diff[0].kind, "hunk");

    assert_eq!(one_line("hello\n\t  world\n"), "hello world");
    assert_eq!(artifact_summary(&json!({"subtitle": "Line 1\nLine 2"})), "Line 1 Line 2");
    assert_eq!(kind_badge(&json!({"type": "html_form", "mode": "report"})), "REPORT");
    assert_eq!(kind_badge(&json!({"type": "html_form"})), "HTML");
    assert_eq!(format_file_size(0), "");
    assert_eq!(format_file_size(1536), "1.5 KB");
    assert_eq!(normalize_zoom(9.9), 3.0);
    assert_eq!(normalize_zoom(0.1), 0.5);
    assert_eq!(
        panel_route_for_artifact(&json!({"type": "code_change"}), true),
        PanelRoute::Report
    );
    assert_eq!(
        panel_route_for_artifact(&json!({"type": "code_change"}), false),
        PanelRoute::Summary
    );
    let skipped = project_panel_artifacts(&[json!({"type": "document"})], "");
    assert!(skipped.items.is_empty());
}

#[test]
fn artifact_panel_citation_and_excerpt_utf8_safety() {
    let utf8_src = "Første avsnitt med æøå.\n\nAndre avsnitt med 🚀 emoji og mer tekst.";
    // Byte offset inside a multi-byte UTF-8 character must not panic.
    let ex = excerpt_around_offset(utf8_src, 3);
    assert!(ex.contains("Første"));

    assert_eq!(parse_file_url("https://example.com"), None);
    assert_eq!(parse_file_url("file://"), None);
    assert_eq!(parse_file_url("file:///a/b.rs#L42").unwrap().1, Some((42, 42)));
    assert!(extract_citations("No links here.").is_empty());
}

#[test]
fn profile_helpers_handle_missing_and_malformed_inputs() {
    assert_eq!(initial_of("ada"), "A");
    assert_eq!(initial_of(""), "");
    assert_eq!(index_of("mcp:3", "mcp:"), Some(3));
    assert_eq!(index_of("mcp:bad", "mcp:"), None);
    assert_eq!(name_of(&json!("direct")), "direct");
    assert_eq!(name_of(&json!({"name": "wrapped"})), "wrapped");

    let mut opts = vec![json!({"id": "a", "label": "A"})];
    with_current(&mut opts, "a");
    assert_eq!(opts.len(), 1);
    with_current(&mut opts, "b");
    assert_eq!(opts.len(), 2);
    assert_eq!(step_choice_index(0, 0, 1, true), None);
}

#[test]
fn processes_helpers_and_status_words() {
    clarp_core::i18n::set_current("en");
    assert!(is_active_job("queued") && is_active_job("running") && !is_active_job("completed"));
    assert!(is_stoppable_job(json!({"status": "running"}).as_object().unwrap()));
    assert!(!is_stoppable_job(json!({"status": "running", "can_cancel": false}).as_object().unwrap()));
    assert!(!is_stoppable_job(json!({"status": "completed"}).as_object().unwrap()));
    assert_eq!(job_title(json!({"kind": "sub-agent"}).as_object().unwrap()), "Sub-agent");
    assert_eq!(job_title(json!({}).as_object().unwrap()), "Background job");
    assert_eq!(status_word(""), "unknown");
    assert_eq!(status_word("custom_state"), "custom_state");
    assert_eq!(format_running_count(0), "nothing running");
    assert_eq!(format_running_count(3), "3 running");
}

#[test]
fn settings_option_builders_and_unit_formatting() {
    clarp_core::i18n::set_current("en");
    assert_eq!(activity_options().len(), 4);
    assert_eq!(narrator_detail_choices().len(), 5);
    assert_eq!(interaction_mode_choices().len(), 2);
    assert_eq!(in_panel_webview_choices().len(), 3);
    assert_eq!(attention_numbers_choices().len(), 3);
    assert_eq!(double_press_choices().len(), DOUBLE_PRESS_MS.len());
    assert_eq!(with_unit("10", ""), "10");
    assert_eq!(with_unit("10", "%"), "10%");
    assert_eq!(with_unit("10", "px"), "10 px");
    assert_eq!(parse_hex_color("#12"), None);
    assert_eq!(parse_hex_color("#gggggg"), None);
}

#[test]
fn triage_snooze_entry_and_refresh_portraits_only_classification() {
    let map = json!({
        "s1": {"until": 5000, "message": "hi"},
        "s2": {"until": 0, "message": "same"}
    })
    .as_object()
    .unwrap()
    .clone();
    assert_eq!(snooze_entry(&map, "s1", "changed", 4000), Some(Snooze { until: 5000, message: "hi".into() }));
    assert_eq!(snooze_entry(&map, "s1", "hi", 5000), None);
    assert!(holds(&Snooze { until: 0, message: "same".into() }, "same", 99999));
    let helper = AgentRow {
        session: "h".into(),
        agent_role: "helper".into(),
        helper_chat: true,
        ..Default::default()
    };
    assert!(!in_scope("working", &helper, &HashSet::new(), false));

    // Avatars-only change sets portraits_only = true and skips heavy chrome.
    let avatars_plan = RefreshPlan::classify(&[Change::Avatars], "s1", false);
    assert!(avatars_plan.portraits_only);
    assert!(avatars_plan.chats_changed);
    assert!(!avatars_plan.connection_chrome);
    assert!(!avatars_plan.settings_page);

    // Compact width clamps cleanly for very long names.
    let long = "a".repeat(200);
    let wide = compute_compact_width([(long.as_str(), 1)], 16.0, 32.0);
    assert!((wide - 320.0).abs() < 1e-4);
}
