use serde_json::{Map, Value, json};

use crate::cli::{
    build_ask_body, extract_connect_args, json_object, parse, photo_content_type_for_ext,
    validate_question_options,
};
use crate::model::{
    HTML_MAX_BYTES, LIST_INLINE_CONTENT_LIMIT, Representation, SAFE_INTEGER, approval_options,
    chart_is_typed, is_retired_artifact_type, parse_representation, scalar_value, shown_as_it_is,
};
use crate::origins::connect_origins;
use crate::projection::{
    PayloadWithContent, SlimPayload, clip_chars, parse_full_flag, percent_decode_path,
    plan_is_bulky, slim_plan_extras, truncate_list_text,
};
use crate::revisions::{
    ReportRevisionError, access_allows_version, catalog_version_of, report_slug,
    validate_html_content, validate_report_revision_update,
};

#[test]
fn origins_normalizes_deduplicates_and_rejects_unsafe_inputs() {
    let ok = connect_origins(&json!([
        "https://API.Example.com:443",
        "https://api.example.com",
        "https://cdn.example.com:8443",
        "https://192.0.2.10"
    ]))
    .unwrap();
    assert_eq!(
        ok,
        vec![
            "https://api.example.com",
            "https://cdn.example.com:8443",
            "https://192.0.2.10",
        ]
    );

    // Reject HTTP, paths, wildcards, >8 entries, invalid IPv4 shorthand, port 0.
    assert!(connect_origins(&json!(["http://example.com"])).is_err());
    assert!(connect_origins(&json!(["https://example.com/path"])).is_err());
    assert!(connect_origins(&json!(["https://*.example.com"])).is_err());
    assert!(connect_origins(&json!(["https://192.168.1"])).is_err());
    assert!(connect_origins(&json!(["https://example.com:0"])).is_err());
    let nine: Vec<String> = (1..=9).map(|i| format!("https://h{i}.example.com")).collect();
    assert!(connect_origins(&json!(nine)).is_err());
}

#[test]
fn model_classifiers_representations_and_approval_options_work() {
    assert_eq!(parse_representation(None), Ok(Representation::Default));
    assert_eq!(
        parse_representation(Some("flat-v1")),
        Ok(Representation::FlatV1)
    );
    assert_eq!(
        parse_representation(Some("summary-v1")),
        Ok(Representation::SummaryV1)
    );
    assert!(parse_representation(Some("v99")).is_err());

    assert!(is_retired_artifact_type("image"));
    assert!(!is_retired_artifact_type("html_form"));

    assert!(scalar_value(&json!(SAFE_INTEGER)));
    assert!(!scalar_value(&json!(SAFE_INTEGER + 1)));
    assert!(!scalar_value(&json!({"nested": 1})));

    assert!(chart_is_typed(&json!({"kind": "bar", "category_column": "x"})));
    assert!(!chart_is_typed(&json!({"kind": "pie"})));

    assert!(shown_as_it_is("progress", &json!(0.5)));
    assert!(!shown_as_it_is("progress", &json!(1.5)));
    assert!(shown_as_it_is("read_only", &json!(true)));
    assert!(shown_as_it_is("size_bytes", &json!(1024)));
    assert!(!shown_as_it_is("size_bytes", &json!("1024")));
    assert!(shown_as_it_is(
        "connect_origins",
        &json!(["https://api.example.com"])
    ));
    assert!(!shown_as_it_is(
        "connect_origins",
        &json!(["http://insecure.example.com"])
    ));

    let opts = approval_options("  Approve  ", "");
    assert_eq!(opts[0]["label"], "Approve");
    assert_eq!(opts[1]["label"], "No");
}

#[test]
fn revisions_enforce_immutability_size_limits_and_catalog_access() {
    assert!(
        validate_report_revision_update(Some("alpha"), true, Some("1"), "alpha", "2").is_ok()
    );
    assert_eq!(
        validate_report_revision_update(Some("beta"), true, Some("1"), "alpha", "2"),
        Err(ReportRevisionError::WrongOwnerOrNotReadOnly)
    );
    assert_eq!(
        validate_report_revision_update(Some("alpha"), false, Some("1"), "alpha", "2"),
        Err(ReportRevisionError::WrongOwnerOrNotReadOnly)
    );
    assert_eq!(
        validate_report_revision_update(Some("alpha"), true, Some("2"), "alpha", "2"),
        Err(ReportRevisionError::SameVersionConflict)
    );

    assert!(validate_html_content("<h1>Report</h1>", HTML_MAX_BYTES).is_ok());
    assert!(validate_html_content("   ", HTML_MAX_BYTES).is_err());
    assert!(validate_html_content("123456", 5).is_err());

    assert_eq!(report_slug("Q4 Architecture & Perf!"), "q4-architecture-perf");
    assert_eq!(report_slug("!!!"), "report");

    let mut payload = Map::new();
    assert_eq!(catalog_version_of(&payload), 1);
    payload.insert("catalog_version".into(), json!(2));
    assert_eq!(catalog_version_of(&payload), 2);
    assert!(access_allows_version(1, true, false));
    assert!(!access_allows_version(2, true, false));
    assert!(access_allows_version(2, false, true));
    assert!(!access_allows_version(3, true, true));
}

#[test]
fn projection_truncates_utf8_slims_plans_and_streams_payloads() {
    let clipped = truncate_list_text("hello 🌍 world", 8);
    assert!(clipped.starts_with("hello "));
    assert!(clipped.ends_with("… (truncated in list view)"));
    assert_eq!(truncate_list_text("short", 10), "short");

    assert_eq!(clip_chars("abcdef", 4).as_deref(), Some("abcd…"));
    assert_eq!(clip_chars("abcd", 4), None);

    let mut plan = json!({
        "history": [1, 2, 3, 4, 5, 6],
        "legacy": false,
        "completed_at": null,
        "items": [{
            "plan_id": "p1",
            "required": true,
            "parent_id": null,
            "paused": false,
            "title": "Step 1",
            "detail": "Verbose details"
        }],
        "goal": {
            "documents": ["doc.md"],
            "outcome": "Deliver clean architecture",
            "limits": "keep fast",
            "criteria": [{"text": "done", "evidence": "proof"}],
            "continuation": {"state": "blocked", "reason": "needs input", "due_at": 99}
        }
    });
    assert!(plan_is_bulky(&plan));
    slim_plan_extras(&mut plan);
    assert!(plan.get("history").is_none());
    assert!(plan.get("legacy").is_none());
    assert_eq!(plan["items"][0]["detail"], "");
    assert_eq!(plan["goal"]["limits"], "");
    assert_eq!(plan["goal"]["criteria"], json!([]));
    assert_eq!(plan["goal"]["continuation"]["state"], "blocked");
    assert_eq!(plan["goal"]["continuation"]["due_at"], 99);

    let mut payload = Map::new();
    payload.insert("version".into(), json!("1"));
    payload.insert("content".into(), json!("x".repeat(LIST_INLINE_CONTENT_LIMIT + 1)));
    let slim = serde_json::to_value(SlimPayload {
        payload: &payload,
        page_content: None,
        omit_content: false,
        omit_large_duplicates: true,
    })
    .unwrap();
    assert!(slim.get("content").is_none());
    assert_eq!(slim["version"], "1");

    let with_content = serde_json::to_value(PayloadWithContent {
        payload: &payload,
        content: "<p>fresh</p>",
    })
    .unwrap();
    assert_eq!(with_content["content"], "<p>fresh</p>");

    assert_eq!(percent_decode_path("art%2F1%20test"), "art/1 test");
    assert!(parse_full_flag(Some("1")));
    assert!(parse_full_flag(Some(" TRUE ")));
    assert!(!parse_full_flag(Some("0")));
}

#[test]
fn cli_parsing_question_options_and_ask_body_match_tool_contract() {
    let args: Vec<String> = ["--connect=https://a.example", "--connect", "https://b.example", "s1"]
        .into_iter()
        .map(String::from)
        .collect();
    let (connect, others) = extract_connect_args(&args).unwrap();
    assert_eq!(connect, vec!["https://a.example", "https://b.example"]);
    assert_eq!(others, vec!["s1"]);

    let parsed = parse(
        &["pos1".into(), "--opt=val".into(), "--flag".into()],
        &["--opt"],
        &["--flag"],
        &["req", "[opt]"],
    )
    .unwrap();
    assert_eq!(parsed.positional, vec!["pos1"]);
    assert_eq!(parsed.option("--opt"), Some("val"));
    assert!(parsed.flags.contains("--flag"));

    assert!(json_object("{}", "payload").is_ok());
    assert!(json_object("[]", "payload").is_err());

    let (opts, ids) = validate_question_options(
        r#"[{"id":"a","label":"Alpha"},{"id":"b","label":"Beta","description":"desc"}]"#,
    )
    .unwrap();
    assert_eq!(opts.len(), 2);
    assert_eq!(ids, vec!["a", "b"]);
    assert!(validate_question_options(r#"[{"id":"a","label":"Only one"}]"#).is_err());

    let (body, dry_run) = build_ask_body(
        "decision",
        &[
            "s1".into(),
            "Deploy".into(),
            "Ship now?".into(),
            "Ship".into(),
            "Hold".into(),
            "--blocks-progress".into(),
            "--priority-reason".into(),
            "release gate".into(),
            "--expires-in".into(),
            "60".into(),
            "--dry-run".into(),
        ],
        10_000,
    )
    .unwrap();
    assert!(dry_run);
    assert_eq!(body["yes_label"], "Ship");
    assert_eq!(body["expires_at"], Value::from(70_000));

    assert_eq!(photo_content_type_for_ext("PNG"), "image/png");
    assert_eq!(photo_content_type_for_ext("jpg"), "image/jpeg");
}
