use std::collections::HashSet;

use serde_json::json;

use crate::{
    About, AgentPrivacy, Asked, Binding, CLASSES, Change, Class, Names, Reader, Withheld,
    apply_reader_list, binding_card, class_of, effective_class, evaluate_named, may_read, must_ask,
    path_segments, percent_decode_segment, read_with, reader_card, reads_about, withheld_message,
    withheld_update,
};

fn bound_agent<'a>(
    id: &'a str,
    session: &'a str,
    persona: &'a str,
    home: &'a str,
    provider: &'a str,
    readers: &'a [String],
) -> AgentPrivacy<'a> {
    AgentPrivacy {
        agent_id: id,
        session,
        persona,
        bound: true,
        kind: "codex",
        home,
        provider,
        readers,
    }
}

fn unbound_agent<'a>(id: &'a str, session: &'a str, persona: &'a str) -> AgentPrivacy<'a> {
    AgentPrivacy {
        agent_id: id,
        session,
        persona,
        bound: false,
        kind: "",
        home: "",
        provider: "",
        readers: &[],
    }
}

#[test]
fn may_read_enforces_owner_same_binding_explicit_reader_and_fail_closed() {
    let readers = vec!["allowed-1".to_string()];
    let secret = bound_agent("b1", "vault", "Vault", "/h/a", "acme", &readers);
    let peer_same = bound_agent("b2", "vault-helper", "Helper", "/h/a", "acme", &[]);
    let peer_other = bound_agent("b3", "other", "Other", "/h/b", "acme", &[]);
    let allowed = unbound_agent("allowed-1", "guest", "Guest");
    let stranger = unbound_agent("s1", "stranger", "Stranger");

    assert!(may_read(&Reader::Owner, &secret));
    assert!(may_read(&Reader::from_agent(&secret), &secret));
    assert!(may_read(&Reader::from_agent(&peer_same), &secret));
    assert!(may_read(&Reader::from_agent(&allowed), &secret));
    assert!(!may_read(&Reader::from_agent(&peer_other), &secret));
    assert!(!may_read(&Reader::from_agent(&stranger), &secret));
    assert!(!may_read(&Reader::Unknown, &secret));
    assert!(!may_read(&Reader::Elsewhere, &secret));
    // Unbound agents are readable by anyone.
    assert!(may_read(&Reader::Unknown, &stranger));
}

#[test]
fn read_with_requires_helper_to_match_maker_binding_and_readers() {
    let maker_readers = vec!["r1".to_string(), "h1".to_string()];
    let helper_readers_ok = vec!["r1".to_string()];
    let maker = bound_agent("m1", "maker", "Maker", "/h/a", "acme", &maker_readers);
    let helper_ok = bound_agent("h1", "helper", "Helper", "/h/a", "acme", &helper_readers_ok);
    let helper_missing_reader = bound_agent("h2", "helper2", "Helper2", "/h/a", "acme", &[]);
    let helper_unbound = unbound_agent("h3", "helper3", "Helper3");

    assert!(read_with(&helper_ok, &maker));
    assert!(!read_with(&helper_missing_reader, &maker));
    assert!(read_with(&helper_unbound, &maker));
}

#[test]
fn withheld_walk_redacts_bound_objects_strips_carried_and_keeps_metadata() {
    let secret = bound_agent("b1", "vault", "Vault", "/h/a", "acme", &[]);
    let open = unbound_agent("u1", "public", "Public");
    let withheld = Withheld::among([secret, open], &Reader::Unknown).unwrap();

    let mut payload = json!({
        "agents": [
            {
                "agent_id": "b1",
                "session": "vault",
                "persona": "Vault",
                "state": "idle",
                "last_message": "confidential text",
                "last_message_preview": {"kind": "text", "text": "secret"},
                "preview_parts": {"kind": "text"},
                "pending_decision_ids": ["d1", "d2"],
                "pending_decision_count": 2,
                "reference_id": "secret-ref",
                "rows": [{"text": "carried row"}],
                "rows_latest": 99
            },
            {
                "agent_id": "u1",
                "session": "public",
                "persona": "Public",
                "last_message": "hello world"
            }
        ]
    });

    assert!(withheld.walk(&mut payload));
    let b = &payload["agents"][0];
    assert_eq!(b["words_withheld"], json!(true));
    assert_eq!(b["persona"], json!("Vault"));
    assert_eq!(b["state"], json!("idle"));
    assert_eq!(b["last_message"], json!(""));
    assert_eq!(b["reference_id"], json!(""));
    assert!(b["last_message_preview"].is_null());
    assert!(b["preview_parts"].is_null());
    assert_eq!(b["pending_decision_ids"], json!([]));
    assert_eq!(b["pending_decision_count"], json!(0));
    assert!(b.get("rows").is_none());
    assert!(b.get("rows_latest").is_none());

    let u = &payload["agents"][1];
    assert_eq!(u["last_message"], json!("hello world"));
    assert!(u.get("words_withheld").is_none());
}

#[test]
fn withheld_sse_frame_and_tool_stdout_redaction() {
    let secret = bound_agent("b1", "vault", "Vault", "/h/a", "acme", &[]);
    let withheld = Withheld::among([secret], &Reader::Unknown).unwrap();

    let frame = b"id: 7\nevent: msg\ndata: {\"session\":\"vault\",\"text\":\"top secret\"}\n\n";
    let filtered = String::from_utf8(withheld.frame(frame)).unwrap();
    assert!(filtered.starts_with("id: 7\nevent: msg\ndata: "));
    assert!(!filtered.contains("top secret"));
    assert!(filtered.contains("\"words_withheld\":true"));

    let stdout = r#"{"session":"vault","summary":"hidden plan"}"#;
    let blanked = withheld.blank_json_stdout(stdout).unwrap();
    assert!(!blanked.contains("hidden plan"));
    assert!(blanked.contains("\"words_withheld\": true"));
}

#[test]
fn route_classes_are_unique_and_fail_closed_on_unknown_routes() {
    let mut seen = HashSet::new();
    for (path, _) in CLASSES {
        assert!(seen.insert(*path), "duplicate route class entry: {path}");
    }
    assert_eq!(class_of("/server-info"), Some(Class::NoWords));
    assert_eq!(class_of("/events"), Some(Class::Stream));
    assert_eq!(class_of("/log"), Some(Class::Words(Names::Query)));
    assert_eq!(
        effective_class("/never-declared-route"),
        Class::OwnerOnly(Names::Nobody)
    );
}

#[test]
fn operator_status_routes_explicitly_keep_the_restricted_read_policy() {
    for route in ["/audio-central/status", "/host/activity"] {
        assert_eq!(
            class_of(route),
            Some(Class::OwnerOnly(Names::Nobody)),
            "{route}"
        );
    }
}

#[test]
fn path_decoding_and_evaluate_named_classify_targets() {
    assert_eq!(percent_decode_segment("a+b%20c%2Fd"), "a+b c/d");
    assert_eq!(path_segments("/agents/my%20agent/diff"), vec!["agents", "my agent", "diff"]);

    let secret = bound_agent("b1", "vault", "Vault", "/h/a", "acme", &[]);
    let withheld = Withheld::among([secret], &Reader::Unknown).unwrap();

    assert_eq!(
        evaluate_named(&["vault".into()], &withheld, |_| Some("Vault".into())),
        About::Withheld("Vault".into())
    );
    assert_eq!(
        evaluate_named(&["public".into()], &withheld, |_| Some("Public".into())),
        About::Readable
    );
    assert_eq!(evaluate_named(&[], &withheld, |_| None), About::Nobody);
}

#[test]
fn policy_cards_binding_must_ask_and_serde_roundtrip() {
    let current = Binding {
        codex_home: "/h/a".into(),
        codex_provider: "acme".into(),
        agy_home: String::new(),
        agy_provider: String::new(),
        cloud_speech: Some(false),
    };
    let unbind = Binding {
        codex_home: String::new(),
        codex_provider: String::new(),
        agy_home: String::new(),
        agy_provider: String::new(),
        cloud_speech: None,
    };
    assert!(unbind.is_unbound());
    assert!(!must_ask(&Reader::Owner, true, &current, &unbind));
    assert!(must_ask(&Reader::Unknown, true, &current, &unbind));
    assert!(!must_ask(&Reader::Unknown, true, &current, &current));

    let rc = reader_card("ask", "Asker", "Vault", "Guest", "");
    assert_eq!(rc["title"], "Let Guest read Vault's conversation?");
    assert!(rc["question"].as_str().unwrap().contains("machine's own provider"));

    let bc = binding_card("ask", "Asker", "Vault", "acme", &unbind);
    assert_eq!(bc["title"], "Unbind Vault from its provider?");

    let asked = Asked {
        decision_id: "d1".into(),
        asker_id: "a1".into(),
        bound_id: "b1".into(),
        change: Change::Reader {
            reader_id: "r1".into(),
        },
    };
    let encoded = serde_json::to_string(&asked).unwrap();
    let decoded: Asked = serde_json::from_str(&encoded).unwrap();
    assert_eq!(decoded, asked);

    let updated = apply_reader_list(&["a".into(), "b".into()], &["b", "c"], true);
    assert_eq!(updated, vec!["a", "b", "c"]);
    let removed = apply_reader_list(&updated, &["b"], false);
    assert_eq!(removed, vec!["a", "c"]);
}

#[test]
fn withheld_messages_updates_and_tool_verb_classification() {
    let secret = bound_agent("b1", "vault", "Vault", "/h/a", "acme", &[]);
    let stranger = unbound_agent("s1", "stranger", "Stranger");
    assert!(withheld_message(&secret, &stranger).unwrap().contains("Vault sent you a message"));
    assert!(withheld_message(&stranger, &secret).is_none());
    assert!(withheld_update(&secret, &stranger).unwrap().contains("words withheld"));
    for tool in ["pod-goal", "clarp-goal", "pod-agent-tasks", "clarp-agent-tasks"] {
        assert!(reads_about(tool, "status"));
    }
    for tool in ["pod-agent-artifacts", "clarp-agent-artifacts"] {
        assert!(reads_about(tool, "list"));
        assert!(!reads_about(tool, "publish"));
    }
    for tool in ["pod-story", "clarp-story"] {
        assert!(reads_about(tool, "delete"));
        assert!(!reads_about(tool, "publish"));
    }
}
