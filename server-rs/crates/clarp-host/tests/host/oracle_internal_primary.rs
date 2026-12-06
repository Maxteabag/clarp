use super::*;

#[test]
fn oracle_primary_settings_validate_persist_and_sync_internal_agent() {
    const ADMIN: &str = "the-administrators-token";
    let place = Place::new("oracle-primary-settings");
    let voice = stand_in_oracle_voice();
    let router = stand_in_oracle_router();
    let world = [
        ("CLARP_LIVE_ENDPOINT", voice.address.as_str()),
        ("CLARP_ROUTER_ENDPOINT", router.address.as_str()),
        ("OPENAI_API_KEY", "a-key-of-the-test"),
    ];
    let start = || place.start_in(ADMIN, &[], &world);
    let host = start();

    // Default GET /oracle/primary and GET /oracle/status contract.
    assert_eq!(
        host.get("/oracle/primary"),
        json!({
            "backend": "claude",
            "model": "",
            "effort": "",
            "anonymous": true,
            "supported": true,
        })
    );
    let status = host.get("/oracle/status");
    assert_eq!(
        (
            &status["internal_primary"],
            &status["v2"]["internal_primary"],
            &status["v2"]["direct_contact_available"],
        ),
        (&json!(true), &json!(true), &json!(true))
    );

    // Validation errors return 400 and leave stored values unchanged.
    for bad in [
        json!({ "backend": "no-such-backend" }),
        json!({ "backend": "" }),
        json!({ "backend": 42 }),
        json!({ "model": 123 }),
        json!({ "effort": "invalid-effort" }),
        json!({ "effort": 99 }),
    ] {
        let (code, _) = host.ask("POST", "/oracle/primary", Some(&bad));
        assert_eq!(code, 400, "expected 400 for {bad}");
    }
    assert_eq!(host.get("/oracle/primary")["backend"], "claude");

    // Partial updates preserve omitted fields and canonicalize backend aliases.
    let (code, updated) = host.ask(
        "POST",
        "/oracle/primary",
        Some(&json!({ "backend": "codex", "model": "gpt-5.4", "effort": "high" })),
    );
    assert_eq!(
        (code, updated),
        (
            200,
            json!({
                "backend": "codex",
                "model": "gpt-5.4",
                "effort": "high",
                "anonymous": true,
                "supported": true,
            })
        )
    );
    let (code, kept_backend) = host.ask("POST", "/oracle/primary", Some(&json!({ "effort": "" })));
    assert_eq!(
        (code, kept_backend),
        (
            200,
            json!({
                "backend": "codex",
                "model": "gpt-5.4",
                "effort": "",
                "anonymous": true,
                "supported": true,
            })
        )
    );
    let (code, canonical) = host.ask(
        "POST",
        "/oracle/primary",
        Some(&json!({ "backend": "agy", "model": "" })),
    );
    assert_eq!(
        (code, canonical),
        (
            200,
            json!({
                "backend": "agy-acp",
                "model": "",
                "effort": "",
                "anonymous": true,
                "supported": true,
            })
        )
    );

    // Persists across restart.
    host.kill();
    let host = start();
    assert_eq!(
        host.get("/oracle/primary"),
        json!({
            "backend": "agy-acp",
            "model": "",
            "effort": "",
            "anonymous": true,
            "supported": true,
        })
    );

    // Switch to scripted and verify existing provisioned internal agent updates cleanly.
    let (code, _) = host.ask(
        "POST",
        "/oracle/primary",
        Some(&json!({ "backend": "scripted", "model": "v1", "effort": "" })),
    );
    assert_eq!(code, 200);
    let door = socket_at(&host, ADMIN, "/oracle/v2?new_conversation=1");
    let call = End::of_a_phone(door.expect("internal primary call opens"));
    let _spoken = voice.call(0);
    call.told_of("oracle_v2.context", 1);
    call.says(&json!({ "type": "session.close" }));
    call.ends();

    // Update model after provisioning — applies immediately and persists.
    let (code, after_sync) = host.ask("POST", "/oracle/primary", Some(&json!({ "model": "v2" })));
    assert_eq!(
        (code, after_sync),
        (
            200,
            json!({
                "backend": "scripted",
                "model": "v2",
                "effort": "",
                "anonymous": true,
                "supported": true,
            })
        )
    );
}

#[test]
fn internal_oracle_primary_stays_anonymous_and_handles_auto_and_direct_contact() {
    use clarp_kernel::oracle::{INTERNAL_PRIMARY_SESSION, threads};
    const ADMIN: &str = "the-administrators-token";
    let place = Place::new("oracle-internal-primary-flow");
    let voice = stand_in_oracle_voice();
    let router = stand_in_oracle_router();
    let world = [
        ("CLARP_LIVE_ENDPOINT", voice.address.as_str()),
        ("CLARP_ROUTER_ENDPOINT", router.address.as_str()),
        ("OPENAI_API_KEY", "a-key-of-the-test"),
    ];
    let host = place.start_in(ADMIN, &[], &world);

    // Configure internal primary on scripted backend so turns complete deterministically.
    assert_eq!(
        host.ask(
            "POST",
            "/oracle/primary",
            Some(&json!({ "backend": "scripted" }))
        )
        .0,
        200
    );

    // Create two user agents (one older, one newer with cloud_speech off), plus a helper and an archived agent.
    let older = host.new_agent("Older");
    host.send(&older, "Working on billing pipeline.", "m-older-1");
    wait_for("older agent answers", || host.turns(&older).len() >= 2);
    std::thread::sleep(Duration::from_millis(5));

    let private_resp = host.post(
        "/agents",
        json!({
            "name": "Private",
            "backend": "scripted",
            "cloud_speech": false,
        }),
    );
    let private_session = private_resp["session"].as_str().unwrap().to_string();
    host.send(
        &private_session,
        "Secret private note never for cloud.",
        "m-priv-1",
    );
    wait_for("private agent answers", || {
        host.turns(&private_session).len() >= 2
    });

    let archived = host.new_agent("Archived");
    host.post(
        "/agent-archive",
        json!({ "session": archived, "archived": true }),
    );
    let helper_resp = host.post(
        "/agents",
        json!({
            "name": "HelperOne",
            "backend": "scripted",
            "role": "helper",
            "parent": older,
        }),
    );
    let helper_session = helper_resp["session"].as_str().unwrap().to_string();

    // 1. Auto (Operator) mode with NO user contact selected:
    //    - Voice prompt never asks which agent or mentions oracle-internal.
    //    - Router receives enriched top-25 recency roster with has_internal_primary=true,
    //      cloud_speech=false privacy guard, and exclusion of archived/helper/internal.
    //    - investigate_with_oracle dispatches cleanly to oracle-internal and relays result as Oracle.
    //    - list_agents excludes oracle-internal.
    let door = socket_at(&host, ADMIN, "/oracle/v2?new_conversation=1");
    let call = End::of_a_phone(door.expect("auto call opens with internal primary"));
    let spoken = voice.call(0);
    let begun = spoken.told_of("session.start", 1)[0]["session"].clone();
    let instructions = begun["instructions"].as_str().unwrap();
    assert!(
        !instructions.contains("ask which agent")
            && !instructions.contains("No contact is configured")
            && !instructions.contains(INTERNAL_PRIMARY_SESSION),
        "{instructions}"
    );
    let thread = history_of(&begun)["thread_id"]
        .as_str()
        .unwrap()
        .to_string();
    call.told_of("oracle_v2.context", 1);

    // Strict anonymity checks across all user-facing endpoints.
    let snapshot = host.get("/agents/snapshot");
    let listed_sessions: Vec<&str> = snapshot["agents"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|row| row["session"].as_str())
        .collect();
    assert!(
        !listed_sessions.contains(&INTERNAL_PRIMARY_SESSION),
        "internal agent leaked in snapshot: {listed_sessions:?}"
    );
    assert_eq!(
        host.ask("GET", &format!("/agents/{INTERNAL_PRIMARY_SESSION}"), None)
            .0,
        404
    );
    assert_eq!(
        host.ask(
            "POST",
            "/send",
            Some(&json!({ "session": INTERNAL_PRIMARY_SESSION, "text": "hi" }))
        )
        .0,
        404
    );
    assert_eq!(
        host.ask(
            "POST",
            "/oracle/contact",
            Some(&json!({ "session": INTERNAL_PRIMARY_SESSION }))
        )
        .0,
        409
    );
    assert_eq!(
        host.ask(
            "POST",
            "/oracle/delegations",
            Some(&json!({
                "delegation_id": "ext-internal",
                "session": INTERNAL_PRIMARY_SESSION,
                "request": "hello",
            }))
        )
        .0,
        404
    );

    // Router invokes both list_agents and investigate_with_oracle.
    router.wants(json!([
        tool_wanted("list_agents", "c-list", &json!({})),
        tool_wanted(
            "investigate_with_oracle",
            "c-inv",
            &json!({ "request": "Summarize system health." })
        ),
    ]));
    spoken.says(&heard_by_the_voice("Can you check system health?", 0, 900));
    spoken.says(&wanted_by_the_voice("del-auto-1"));
    std::thread::sleep(Duration::from_millis(200));
    spoken.says(&json!({ "type": "session.output_audio.delta", "delta": loud() }));

    let (_, question) = router.question(0);
    let shown: Value = serde_json::from_str(question["input"].as_str().unwrap()).unwrap();
    assert_eq!(shown["roster"]["has_internal_primary"], json!(true));
    assert!(shown["roster"]["oracle_contact"].is_null());
    let roster_agents = shown["roster"]["agents"].as_array().unwrap();
    let roster_sessions: Vec<&str> = roster_agents
        .iter()
        .filter_map(|row| row["session"].as_str())
        .collect();
    assert_eq!(
        roster_sessions,
        vec![private_session.as_str(), older.as_str()],
        "expected most-recent top-level agents only (excluding archived, helper, internal): {roster_agents:?}"
    );
    assert!(
        !roster_sessions.contains(&archived.as_str())
            && !roster_sessions.contains(&helper_session.as_str())
            && !roster_sessions.contains(&INTERNAL_PRIMARY_SESSION)
    );
    // Cloud-speech privacy guard: Private has empty recent_messages; Older has recent snippets.
    assert_eq!(roster_agents[0]["recent_messages"], json!([]));
    assert!(
        roster_agents[1]["recent_messages"]
            .as_array()
            .is_some_and(|msgs| !msgs.is_empty()),
        "older cloud-speech agent should carry recent_messages: {}",
        roster_agents[1]
    );
    assert!(
        roster_agents[1]["cwd"]
            .as_str()
            .is_some_and(|s| !s.is_empty())
    );
    assert!(roster_agents[1].get("focused").is_some());
    assert!(roster_agents[1].get("last_activity_age").is_some());

    // Wait for internal primary delegation to complete and verify voice receives result without leaking session id.
    let op_id = threads::operation_id("administrator", &threads::call_id(&thread, 1, 1), false);
    wait_for("internal primary delegation completes", || {
        let all = host.get("/oracle/delegations?all=1");
        all["delegations"]
            .as_array()
            .unwrap()
            .iter()
            .any(|row| row["delegation_id"] == op_id && row["status"] == "completed")
    });
    let commentaries = spoken.told_of("session.commentary.append", 2);
    let list_out = commentaries[0]["content"].as_str().unwrap();
    assert!(
        !list_out.contains(INTERNAL_PRIMARY_SESSION),
        "list_agents leaked internal session: {list_out}"
    );
    let reply_out = commentaries[1]["content"].as_str().unwrap();
    assert!(
        reply_out.contains("Oracle's reply")
            && reply_out.contains("Summarize system health.")
            && !reply_out.contains(INTERNAL_PRIMARY_SESSION),
        "reply leaked internal session or missed Oracle attribution: {reply_out}"
    );
    call.says(&json!({ "type": "session.close" }));
    call.ends();
    spoken.ends();

    // 2. DirectContact mode with NO user contact selected:
    //    Opens cleanly, emits internal_primary=true, dispatches directly to oracle-internal.
    let direct_door = socket_at(
        &host,
        ADMIN,
        "/oracle/v2?delegation_strategy=direct_contact&new_conversation=1",
    );
    let direct_call =
        End::of_a_phone(direct_door.expect("direct_contact opens without user contact"));
    let direct_spoken = voice.call(1);
    let direct_begun = direct_spoken.told_of("session.start", 1)[0]["session"].clone();
    let direct_instructions = direct_begun["instructions"].as_str().unwrap();
    assert!(
        direct_instructions.contains("direct-to-primary mode")
            && direct_instructions.contains("built-in anonymous internal primary assistant")
            && !direct_instructions.contains(INTERNAL_PRIMARY_SESSION),
        "{direct_instructions}"
    );
    let direct_thread = history_of(&direct_begun)["thread_id"]
        .as_str()
        .unwrap()
        .to_string();
    direct_call.told_of("oracle_v2.context", 1);
    assert_eq!(
        direct_call.told()[0],
        json!({
            "type": "oracle_v2.routing_mode",
            "strategy": "direct_contact",
            "primary_contact": "",
            "internal_primary": true,
            "operator_model_called": false,
        })
    );

    direct_spoken.says(&heard_by_the_voice("Direct internal question.", 0, 900));
    direct_spoken.says(&wanted_by_the_voice("del-direct-1"));
    std::thread::sleep(Duration::from_millis(200));
    direct_spoken.says(&json!({ "type": "session.output_audio.delta", "delta": loud() }));

    let direct_op = threads::operation_id(
        "administrator",
        &threads::call_id(&direct_thread, 1, 0),
        false,
    );
    wait_for("direct internal delegation completes", || {
        let all = host.get("/oracle/delegations?all=1");
        all["delegations"]
            .as_array()
            .unwrap()
            .iter()
            .any(|row| row["delegation_id"] == direct_op && row["status"] == "completed")
    });
    let thinking = direct_spoken.told_of("session.thinking.append", 1)[0]["content"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(
        !thinking.contains(INTERNAL_PRIMARY_SESSION),
        "direct receipt leaked internal session: {thinking}"
    );
    let direct_reply = direct_spoken.told_of("session.commentary.append", 1)[0]["content"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(
        direct_reply.contains("Oracle's reply")
            && direct_reply.contains("Direct internal question.")
            && !direct_reply.contains(INTERNAL_PRIMARY_SESSION),
        "{direct_reply}"
    );
    assert_eq!(
        router.asked.lock().unwrap().len(),
        1,
        "direct_contact must not call router"
    );
    direct_call.says(&json!({ "type": "session.close" }));
    direct_call.ends();
    direct_spoken.ends();
}
