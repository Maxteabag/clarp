//! Internal Oracle primary prompt, router auto-delegation guidance, and anonymous session masking.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use clarp_kernel::oracle::delegations::{Delegation, Status};
use clarp_kernel::oracle::{INTERNAL_PRIMARY_SESSION, relay, routing, threads, voice};
use serde_json::json;

#[test]
fn voice_beginning_for_internal_primary_never_asks_for_agent_or_leaks_session() {
    let roster_by_flag = json!({
        "agents": [
            { "name": "Theo", "session": "theo", "backend": "claude", "personality": "" }
        ],
        "oracle_contact": null,
        "has_internal_primary": true,
    });
    let roster_by_session = json!({
        "agents": [
            { "name": "Theo", "session": "theo", "backend": "claude", "personality": "" }
        ],
        "oracle_contact": INTERNAL_PRIMARY_SESSION,
    });

    for (roster, direct) in [
        (&roster_by_flag, false),
        (&roster_by_flag, true),
        (&roster_by_session, false),
        (&roster_by_session, true),
    ] {
        let told = voice::Beginning {
            model: voice::model(),
            roster: Some(roster),
            direct,
            vocabulary: None,
            history: &[],
            languages: &[],
        };
        let session = voice::beginning(&told);
        let instructions = session["instructions"].as_str().unwrap();
        assert!(
            instructions.contains("Roster: Theo (theo)."),
            "roster missing: {instructions}"
        );
        assert!(
            !instructions.contains("No contact is configured"),
            "legacy missing-contact prompt leaked: {instructions}"
        );
        assert!(
            !instructions.contains("ask which agent"),
            "legacy ask-which-agent prompt leaked: {instructions}"
        );
        assert!(
            !instructions.contains(INTERNAL_PRIMARY_SESSION),
            "internal session id leaked: {instructions}"
        );
        assert!(
            instructions.contains("built-in anonymous internal"),
            "internal primary guidance missing: {instructions}"
        );
    }

    // An explicit user contact still emits "Your contact: <session>." even when internal primary is supported.
    let roster_explicit = json!({
        "agents": [
            { "name": "Theo", "session": "theo", "backend": "claude", "personality": "" }
        ],
        "oracle_contact": "theo",
        "has_internal_primary": true,
    });
    let told = voice::Beginning {
        model: voice::model(),
        roster: Some(&roster_explicit),
        direct: false,
        vocabulary: None,
        history: &[],
        languages: &[],
    };
    let instructions = voice::beginning(&told)["instructions"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(
        instructions.ends_with("\nRoster: Theo (theo).\nYour contact: theo."),
        "{instructions}"
    );
}

#[test]
fn router_request_appends_auto_routing_guidance_only_when_internal_primary_is_advertised() {
    let base = voice::router()["instructions"].as_str().unwrap();
    let legacy_question = json!({
        "conversation": [],
        "roster": { "agents": [], "oracle_contact": null },
        "authoritative_tasks": [],
        "current_user_requests": [],
        "routing_boundary": 0,
    });
    let legacy_req = routing::request(&legacy_question);
    assert_eq!(legacy_req["instructions"].as_str().unwrap(), base);

    let auto_question = json!({
        "conversation": [],
        "roster": { "agents": [], "oracle_contact": null, "has_internal_primary": true },
        "authoritative_tasks": [],
        "current_user_requests": [],
        "routing_boundary": 0,
    });
    let auto_req = routing::request(&auto_question);
    let auto_instructions = auto_req["instructions"].as_str().unwrap();
    assert!(auto_instructions.starts_with(base));
    assert!(auto_instructions.contains(routing::INTERNAL_PRIMARY_ROUTER_GUIDANCE));
    assert!(auto_instructions.contains("investigate_with_oracle"));
    assert!(auto_instructions.contains("delegate_to_agent"));
}

#[test]
fn internal_primary_session_is_masked_in_relays_and_thread_payloads() {
    let row = Delegation {
        delegation_id: "op-1".to_string(),
        owner_principal: "device-1".to_string(),
        trace_id: "oracle-op-1".to_string(),
        client_msg_id: "oracle-op-1".to_string(),
        agent_id: "agent-internal".to_string(),
        session: INTERNAL_PRIMARY_SESSION.to_string(),
        backend_session_id: "bs-1".to_string(),
        request_text: "Check the weather".to_string(),
        status: Status::Completed,
        result_message_id: Some("m-1".to_string()),
        result_text: "Sunny and 18C.".to_string(),
        error: String::new(),
        created_at: 1000,
        updated_at: 2000,
        delivered_at: None,
    };
    let r = relay::result_relay(&row, None).unwrap();
    let part = r.part(
        0,
        relay::Handed {
            served: false,
            resumed: false,
            pause_after: false,
        },
    );
    assert!(
        !part.contains(INTERNAL_PRIMARY_SESSION),
        "relay leaked internal session: {part}"
    );
    assert!(
        part.contains("Oracle's reply"),
        "relay should name Oracle: {part}"
    );

    let payload = threads::result_payload(&row, 2000);
    assert_eq!(payload["agent"], json!("Oracle"));
}
