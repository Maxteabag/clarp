use std::borrow::Cow;
use std::collections::HashMap;

use crate::*;

#[test]
fn normalize_query_validates_q_limit_session_and_positions() {
    assert_eq!(
        normalize_query(&Asking::default()).unwrap_err().message,
        "q is required"
    );
    assert_eq!(
        normalize_query(&Asking {
            q: Some("   ".into()),
            ..Asking::default()
        })
        .unwrap_err()
        .message,
        "q is required"
    );
    assert_eq!(
        normalize_query(&Asking {
            q: Some("hello".into()),
            positions: Some("maybe".into()),
            ..Asking::default()
        })
        .unwrap_err()
        .message,
        "positions must be 1 or 0"
    );
    assert_eq!(
        normalize_query(&Asking {
            q: Some("hello".into()),
            positions: Some("1".into()),
            ..Asking::default()
        })
        .unwrap_err()
        .message,
        "positions needs session"
    );

    let normalized = normalize_query(&Asking {
        q: Some("hello world".into()),
        session: Some("  kai  ".into()),
        limit: Some(500),
        before: Some("42".into()),
        positions: Some("true".into()),
    })
    .unwrap();
    assert_eq!(normalized.limit, MAX_LIMIT);
    assert_eq!(normalized.session.as_deref(), Some("kai"));
    assert_eq!(normalized.whole, Whole::Positions);
    assert_eq!(normalized.before.as_deref(), Some("42"));

    let count_only = normalize_query(&Asking {
        q: Some("hello".into()),
        session: Some("kai".into()),
        limit: Some(0),
        before: None,
        positions: Some("0".into()),
    })
    .unwrap();
    assert_eq!(count_only.limit, 1);
    assert_eq!(count_only.whole, Whole::Count);
}

#[test]
fn fts_query_escapes_quotes_drops_punctuation_and_preserves_unicode() {
    assert_eq!(fts_query("hello world").as_deref(), Some("\"hello\"* \"world\"*"));
    assert_eq!(fts_query("  møte \"Oslo\" !?  ").as_deref(), Some("\"møte\"* \"Oslo\"*"));
    assert_eq!(fts_query("--- ??? \"\"\""), None);
    assert_eq!(fts_query("   "), None);
}

#[test]
fn parse_cursor_accepts_only_positive_integers() {
    assert_eq!(parse_cursor(" 12345 "), Ok(12345));
    assert_eq!(parse_cursor("0"), Err("unknown search cursor"));
    assert_eq!(parse_cursor("-5"), Err("unknown search cursor"));
    assert_eq!(parse_cursor("abc"), Err("unknown search cursor"));
}

#[test]
fn strip_snippet_sentinels_borrows_clean_text_and_replaces_markers() {
    let clean = strip_snippet_sentinels("plain message text");
    assert!(matches!(clean, Cow::Borrowed("plain message text")));

    let dirty = strip_snippet_sentinels("a\u{1}hit\u{2}b");
    assert!(matches!(dirty, Cow::Owned(_)));
    assert_eq!(dirty.as_ref(), "a hit b");
}

#[test]
fn parse_snippet_parts_and_render_roundtrip() {
    let parts = parse_snippet_parts("before \u{1}match\u{2} middle \u{1}two\u{2} after");
    assert_eq!(
        parts,
        vec![
            ("before ".into(), false),
            ("match".into(), true),
            (" middle ".into(), false),
            ("two".into(), true),
            (" after".into(), false),
        ]
    );
    let (plain, wire_parts) = render_snippet_and_parts(&parts);
    assert_eq!(plain, "before match middle two after");
    assert_eq!(wire_parts.len(), 5);
    assert!(wire_parts[1].matched);
    assert!(!wire_parts[0].matched);
}

#[test]
fn cap_indexed_text_truncates_on_utf8_boundary() {
    let short = "hello".to_string();
    assert_eq!(cap_indexed_text(short.clone()), short);

    // 4-byte emoji repeated past MAX_INDEXED_TEXT_BYTES.
    let huge = "🚀".repeat(MAX_INDEXED_TEXT_BYTES / 4 + 10);
    let capped = cap_indexed_text(huge);
    assert!(capped.len() <= MAX_INDEXED_TEXT_BYTES);
    assert_eq!(capped.len() % 4, 0);
}

#[test]
fn json_string_list_escapes_quotes_backslashes_and_control_chars() {
    let list = json_string_list(&[
        "a".into(),
        "b\"c\\d".into(),
        "e\nf".into(),
    ]);
    let parsed: Vec<String> = serde_json::from_str(&list).unwrap();
    assert_eq!(parsed, vec!["a", "b\"c\\d", "e\nf"]);
}

#[test]
fn indexability_session_filter_resting_and_hub_signal_policies() {
    assert!(is_agent_indexable(false, false, false, false));
    assert!(is_agent_indexable(false, true, false, false)); // archived primary stays searchable
    assert!(is_agent_indexable(false, false, true, false)); // active helper stays searchable
    assert!(!is_agent_indexable(true, false, false, false)); // janitor skipped
    assert!(!is_agent_indexable(false, true, true, false)); // archived helper skipped
    assert!(!is_agent_indexable(false, false, false, true)); // moved agent skipped

    assert!(matches_session_filter(None, "kai", "agent-1"));
    assert!(matches_session_filter(Some("kai"), "kai", "agent-1"));
    assert!(matches_session_filter(Some("agent-1"), "kai", "agent-1"));
    assert!(!matches_session_filter(Some("other"), "kai", "agent-1"));

    assert!(is_agent_resting(false, true, false));
    assert!(is_agent_resting(false, false, true));
    assert!(!is_agent_resting(true, true, true));
    assert!(!is_agent_resting(false, false, false));

    assert_eq!(
        parse_hub_signal(r#"{"type":"transcript-updated","agent_id":"a-1"}"#),
        HubSearchSignal::TranscriptUpdated("a-1".into())
    );
    assert_eq!(
        parse_hub_signal(r#"{"type":"agent-roster","kind":"created"}"#),
        HubSearchSignal::RosterChanged
    );
    assert_eq!(
        parse_hub_signal(r#"{"type":"heartbeat"}"#),
        HubSearchSignal::Ignore
    );
}

#[test]
fn format_search_response_shapes_hits_totals_and_positions_accurately() {
    let meta = SearchAgentMeta {
        agent_id: "agent-1".into(),
        session: "kai".into(),
        name: "Kai".into(),
    };
    let mut agents = HashMap::new();
    agents.insert(meta.agent_id.as_str(), &meta);

    let hits = vec![
        SearchHitInput {
            agent_id: "agent-1".into(),
            row_id: "m1".into(),
            role: "assistant".into(),
            ts_ms: 1_700_000_000_000,
            revision: 7,
            parts: vec![("hello ".into(), false), ("world".into(), true)],
        },
        SearchHitInput {
            agent_id: "missing-agent".into(),
            row_id: "m2".into(),
            role: "user".into(),
            ts_ms: 1_700_000_000_500,
            revision: 8,
            parts: vec![("ignored".into(), true)],
        },
    ];
    let matched = SearchMatchedWire::Positions {
        total: 3,
        newest: vec![SearchPositionInput {
            row_id: "m1".into(),
            revision: 7,
            ts_ms: 1_700_000_000_000,
        }],
    };
    assert!(matched.truncated());

    let out = format_search_response(
        "world",
        &hits,
        Some("cursor-9"),
        true,
        Whole::Positions,
        &matched,
        &agents,
        |ts| format!("ts:{ts}"),
    );
    assert_eq!(out["q"], "world");
    assert_eq!(out["next_before"], "cursor-9");
    assert_eq!(out["partial"], true);
    assert_eq!(out["total"], 3);
    assert_eq!(out["positions_truncated"], true);
    assert_eq!(out["hits"].as_array().unwrap().len(), 1);
    assert_eq!(out["hits"][0]["snippet"], "hello world");
    assert_eq!(out["hits"][0]["timestamp"], "ts:1700000000000");
    assert_eq!(out["positions"][0]["message_id"], "m1");
}
