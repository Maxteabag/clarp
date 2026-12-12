//! Agent-to-agent pair conversations (`GET /agent-conversations` and
//! `GET /log?session=pair:<low>:<high>`), including pagination and bound privacy (#822).

use super::bound_privacy::{CODEX, SECRET, agent_id, bound_agent, first_turn_token, own_home};
use super::*;

fn prompt_as(host: &Host, dir: &std::path::Path, turn: &str, to: &str, text: &str) {
    let mut command = sealed_command(dir, env!("CARGO_BIN_EXE_clarp-host"));
    command
        .args(["tool", "clarp-admin", "prompt", "--to", to, "--text", text])
        .current_dir(dir)
        .env("CLARP_HOST_ADDR", &host.address)
        .env("CLARP_HOST_TOKEN", &host.token)
        .env("CLARP_PROVIDER_TURN", turn)
        .env_remove("CLARP_SESSION")
        .env_remove("CLAUDE_PWA_SESSION");
    let out = command.ended();
    assert!(
        out.status.success(),
        "prompt failed: {} / {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

fn read_as(host: &Host, headers: &[(&str, &str)], path: &str) -> (u16, Value) {
    let answered = fetch(host, &host.token, "GET", path, headers, b"");
    let said = serde_json::from_slice(&answered.body).unwrap_or(Value::Null);
    (answered.status, said)
}

#[test]
fn pair_conversations_list_log_pagination_and_bound_privacy() {
    let place = Place::new("pair-conversations");
    let codex = place.root.join("codex");
    program(&codex, CODEX);
    let host = place.start_in(
        "pair-owner-token",
        &[],
        &[("CLARP_CODEX_PROGRAM", codex.to_str().unwrap())],
    );
    let dir = place.root.clone();

    let alice = host.new_agent("Alice");
    let bob = host.new_agent("Bob");
    let home = own_home(&place, "bound-home");
    let ada = bound_agent(&host, "Ada", &home);
    let tia = bound_agent(&host, "Tia", &home);

    // Private user chats alone never produce pair conversations.
    for (session, id) in [(&alice, "u-1"), (&bob, "u-2"), (&ada, "u-3"), (&tia, "u-4")] {
        host.send(session, "private-user-chat", id);
    }
    for session in [&alice, &bob, &ada, &tia] {
        wait_for("initial user turn done", || host.state(session) == "done");
    }
    let empty = host.get("/agent-conversations");
    assert_eq!(empty["conversations"], json!([]));

    let alice_id = agent_id(&host, &alice);
    let bob_id = agent_id(&host, &bob);
    let ada_id = agent_id(&host, &ada);
    let tia_id = agent_id(&host, &tia);

    let alice_turn = first_turn_token(&place, &alice_id);
    let bob_turn = first_turn_token(&place, &bob_id);
    let ada_turn = first_turn_token(&place, &ada_id);

    // Alice prompts Bob; Bob answers.
    let bob_before = host.get(&format!("/log?session={bob}&limit=100"))["latest_revision"]
        .as_u64()
        .unwrap();
    prompt_as(&host, &dir, &alice_turn, &bob, "ready-to-ship");
    wait_for("Bob replies to Alice", || {
        host.state(&bob) == "done"
            && host.get(&format!("/log?session={bob}&limit=100"))["latest_revision"]
                .as_u64()
                .unwrap()
                > bob_before
    });

    let (low, high) = if alice_id < bob_id {
        (alice_id.as_str(), bob_id.as_str())
    } else {
        (bob_id.as_str(), alice_id.as_str())
    };
    let pair_id = format!("pair:{low}:{high}");

    let list = host.get("/agent-conversations");
    let convs = list["conversations"].as_array().unwrap();
    assert_eq!(convs.len(), 1, "{list}");
    let conv = &convs[0];
    assert_eq!(conv["conversation_id"], pair_id);
    assert_eq!(conv["agent_ids"], json!([low, high]));
    assert_eq!(conv["participants"].as_array().unwrap().len(), 2);
    assert_eq!(conv["message_count"], 2);
    let rev1 = conv["latest_revision"].as_u64().unwrap();
    assert!(rev1 > 0);
    assert!(conv["latest_activity"].as_i64().unwrap() > 0);
    assert_eq!(conv["latest_message"]["sender_agent_id"], bob_id);
    assert_eq!(conv["latest_message"]["delivery"], "private");
    assert_eq!(conv["latest_message"]["revision"], rev1);

    // Pair /log returns the sent prompt + private reply, never private user chats.
    let log1 = host.get(&format!("/log?session={pair_id}&limit=100"));
    assert_eq!(log1["conversation_id"], pair_id);
    assert_eq!(log1["latest_revision"], rev1);
    assert_eq!(log1["has_more"], false);
    assert_eq!(log1["missing"], false);
    let turns1 = log1["turns"].as_array().unwrap();
    assert_eq!(turns1.len(), 2, "{log1}");
    assert_eq!(turns1[0]["role"], "user");
    assert_eq!(turns1[0]["delivery"], "sent");
    assert_eq!(turns1[0]["sender_agent_id"], alice_id);
    assert_eq!(turns1[0]["recipient_agent_id"], bob_id);
    assert!(
        turns1[0]["text"]
            .as_str()
            .unwrap()
            .contains("ready-to-ship")
    );
    assert_eq!(turns1[1]["role"], "assistant");
    assert_eq!(turns1[1]["delivery"], "private");
    assert_eq!(turns1[1]["sender_agent_id"], bob_id);
    assert_eq!(turns1[1]["reply_to_agent_id"], alice_id);
    assert!(!log1.to_string().contains("private-user-chat"));

    // Bob prompts Alice back; test after_revision and before pagination.
    let alice_before = host.get(&format!("/log?session={alice}&limit=100"))["latest_revision"]
        .as_u64()
        .unwrap();
    prompt_as(&host, &dir, &bob_turn, &alice, "shipped-it");
    wait_for("Alice replies to Bob", || {
        host.state(&alice) == "done"
            && host.get(&format!("/log?session={alice}&limit=100"))["latest_revision"]
                .as_u64()
                .unwrap()
                > alice_before
    });

    let delta = host.get(&format!(
        "/log?session={pair_id}&after_revision={rev1}&limit=100"
    ));
    let delta_turns = delta["turns"].as_array().unwrap();
    assert_eq!(delta_turns.len(), 2, "{delta}");
    assert_eq!(delta_turns[0]["sender_agent_id"], bob_id);
    assert_eq!(delta_turns[0]["recipient_agent_id"], alice_id);
    assert_eq!(delta_turns[1]["sender_agent_id"], alice_id);
    assert_eq!(delta_turns[1]["reply_to_agent_id"], bob_id);

    // Pair cache invalidates immediately when either participant's head_revision advances.
    let list_after_reply = host.get("/agent-conversations");
    let convs_after = list_after_reply["conversations"].as_array().unwrap();
    assert_eq!(convs_after.len(), 1, "{list_after_reply}");
    assert_eq!(convs_after[0]["message_count"], 4, "{list_after_reply}");
    assert!(
        convs_after[0]["latest_revision"].as_u64().unwrap() > rev1,
        "{list_after_reply}"
    );

    let cursor_id = delta_turns[0]["id"].as_str().unwrap();
    let older = host.get(&format!(
        "/log?session={pair_id}&before={cursor_id}&limit=1"
    ));
    assert_eq!(older["turns"].as_array().unwrap().len(), 1, "{older}");
    assert_eq!(older["turns"][0]["id"], turns1[1]["id"]);
    assert_eq!(older["has_more"], true);

    // Limited device can read pair conversations and pair log.
    let (limited_token, _) = pair(&host, "Limited reader", "limited");
    let limited_list = fetch(
        &host,
        &limited_token,
        "GET",
        "/agent-conversations",
        &[],
        b"",
    );
    assert_eq!(limited_list.status, 200, "{}", limited_list.text());
    let limited_log = fetch(
        &host,
        &limited_token,
        "GET",
        &format!("/log?session={pair_id}&limit=10"),
        &[],
        b"",
    );
    assert_eq!(limited_log.status, 200, "{}", limited_log.text());

    // Bound privacy: Ada <-> Tia pair hides words from non-reader Alice.
    let tia_before = host.get(&format!("/log?session={tia}&limit=100"))["latest_revision"]
        .as_u64()
        .unwrap();
    prompt_as(&host, &dir, &ada_turn, &tia, "secret-bound-exchange");
    wait_for("Tia replies to Ada", || {
        host.state(&tia) == "done"
            && host.get(&format!("/log?session={tia}&limit=100"))["latest_revision"]
                .as_u64()
                .unwrap()
                > tia_before
    });
    let (b_low, b_high) = if ada_id < tia_id {
        (ada_id.as_str(), tia_id.as_str())
    } else {
        (tia_id.as_str(), ada_id.as_str())
    };
    let bound_pair = format!("pair:{b_low}:{b_high}");

    // Owner sees the bound pair's words.
    let owner_bound_log = host.get(&format!("/log?session={bound_pair}&limit=100"));
    assert!(
        owner_bound_log.to_string().contains(SECRET),
        "{owner_bound_log}"
    );

    // Non-reader Alice gets 403 bound_conversation on the bound pair's /log and sees none
    // of the bound pair's words in GET /agent-conversations.
    let as_alice = [("X-Clarp-Turn", alice_turn.as_str())];
    let (code, refused) = read_as(
        &host,
        &as_alice,
        &format!("/log?session={bound_pair}&limit=100"),
    );
    assert_eq!(code, 403, "{refused}");
    assert_eq!(refused["error"], "bound_conversation", "{refused}");

    let (list_code, alice_list) = read_as(&host, &as_alice, "/agent-conversations");
    assert_eq!(list_code, 200, "{alice_list}");
    assert!(
        !alice_list.to_string().contains(SECRET),
        "withheld words leaked in /agent-conversations: {alice_list}"
    );
    assert!(
        !alice_list.to_string().contains("secret-bound-exchange"),
        "withheld prompt leaked in /agent-conversations: {alice_list}"
    );

    // After restart (dormant agents), repeated GET /agent-conversations polls return identical
    // results via PairCache without re-opening unchanged dormant log.db files.
    drop(host);
    let host = place.start_in(
        "pair-owner-token",
        &[],
        &[("CLARP_CODEX_PROGRAM", codex.to_str().unwrap())],
    );
    let cold_list = host.get("/agent-conversations");
    assert_eq!(
        cold_list["conversations"].as_array().unwrap().len(),
        2,
        "{cold_list}"
    );
    let warm_list = host.get("/agent-conversations");
    assert_eq!(warm_list, cold_list);
}
