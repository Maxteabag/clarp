use org_core::{
    create_test_user_and_token, random_token_hex, sha256_hex, verify_audit_chain, AppState, Role,
};
use org_server::build_app;
use reqwest::{Client, RequestBuilder, StatusCode};
use serde_json::{json, Value};
use tokio::net::TcpListener;

async fn serve(state: AppState) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, build_app(state)).await.unwrap();
    });
    format!("http://{address}/v1/usage")
}

#[tokio::test]
async fn zero_is_a_hard_cap() {
    let state = AppState::new_in_memory("usage").unwrap();
    let (id, token) = create_test_user_and_token(
        &state,
        "admin@example.invalid",
        "Admin",
        Role::OrgAdmin,
        &[],
        &[],
    )
    .unwrap();
    let client = state.http_client.clone();
    let url = serve(state).await;
    let response = client
        .put(format!("{url}/budgets"))
        .bearer_auth(&token)
        .json(&json!({"user_id": id, "enforcement": "hard", "monthly_usd": 0}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = response.json::<serde_json::Value>().await.unwrap();
    assert_eq!(body["budget"]["exceeded"], true);
    let host = enroll(&client, &url, &token).await;
    let mut free = event("free", &id);
    free["cost_usd"] = json!(0);
    free["cost_nok"] = json!(0);
    let denied = send(
        client
            .post(format!("{url}/events"))
            .bearer_auth(host)
            .json(&free),
        429,
    )
    .await;
    assert_eq!(denied["error"], "budget_exceeded");
}

fn user(state: &AppState, role: Role, groups: &[&str]) -> (String, String) {
    create_test_user_and_token(
        state,
        &format!("{}@example.invalid", random_token_hex(8)),
        "Test",
        role,
        groups,
        &[],
    )
    .unwrap()
}

async fn send(request: RequestBuilder, expected: u16) -> Value {
    let response = request.send().await.unwrap();
    let status = response.status().as_u16();
    let body = response.text().await.unwrap();
    assert_eq!(status, expected, "{body}");
    serde_json::from_str(&body).unwrap()
}

async fn enroll(client: &Client, url: &str, access: &str) -> String {
    let api = url.strip_suffix("/usage").unwrap();
    let start = send(
        client
            .post(format!("{api}/auth/device/start"))
            .json(&json!({"host_name":"test-host"})),
        200,
    )
    .await;
    send(
        client
            .post(format!("{api}/auth/device/approve"))
            .bearer_auth(access)
            .json(&json!({"user_code":start["user_code"]})),
        200,
    )
    .await;
    let poll = send(
        client
            .post(format!("{api}/auth/device/poll"))
            .json(&json!({"device_code":start["device_code"]})),
        200,
    )
    .await;
    poll["host_token"].as_str().unwrap().to_owned()
}

fn event(id: &str, user: &str) -> Value {
    json!({"event_id":id, "user_id":user, "service":"llm", "input_units":5,
        "output_units":3,"cached_units":1,"cost_usd":0.1,"cost_nok":1.025})
}

#[tokio::test]
async fn host_binding_revocation_role_changes_and_private_summary() {
    let state = AppState::new_in_memory("usage").unwrap();
    let (uid, access) = user(&state, Role::Member, &["one"]);
    let (aid, admin) = user(&state, Role::OrgOwner, &["two"]);
    let (_, guest) = user(&state, Role::ExternalGuest, &[]);
    let client = state.http_client.clone();
    let url = serve(state.clone()).await;
    let host = enroll(&client, &url, &access).await;
    let owner_host = enroll(&client, &url, &admin).await;
    let post = |token: &str, body: Value| {
        client
            .post(format!("{url}/events"))
            .bearer_auth(token)
            .json(&body)
    };
    let own = event("mine", &uid);
    send(client.post(format!("{url}/events")).json(&own), 401).await;
    send(post("invalid", own.clone()), 401).await;
    send(post(&access, own.clone()), 403).await;
    send(post(&admin, own.clone()), 403).await;
    send(post(&owner_host, own.clone()), 403).await;
    send(post(&host, event("forge", &aid)), 403).await;
    send(post(&host, own.clone()), 201).await;
    send(post(&owner_host, event("other", &aid)), 201).await;
    let get = |token: &str, path: &str| client.get(format!("{url}/{path}")).bearer_auth(token);
    send(get(&guest, "summary"), 403).await;
    send(get(&access, "budgets"), 403).await;
    send(
        client
            .put(format!("{url}/budgets"))
            .bearer_auth(&access)
            .json(&json!({"user_id":uid,"monthly_usd":1,"enforcement":"hard"})),
        403,
    )
    .await;
    for invalid in [
        "0d",
        "-1d",
        "31d",
        "all",
        "999999999d",
        "30d&window=1d",
        "1d&user_id=other",
    ] {
        assert_eq!(
            get(&admin, &format!("summary?window={invalid}"))
                .send()
                .await
                .unwrap()
                .status(),
            400
        );
    }
    let rows = send(get(&admin, "summary?window=30d"), 200).await;
    assert_eq!(rows["rows"].as_array().unwrap().len(), 2);
    let own_rows = send(get(&access, "summary?window=1d"), 200).await;
    assert_eq!(
        own_rows["rows"],
        json!([{"user_id":uid,"group_slug":null,"service":"llm",
        "input_units":5,"output_units":3,"cached_units":1,"cost_usd":0.1,"cost_nok":1.025}])
    );
    let member_url = format!("{}/users/{aid}", url.trim_end_matches("/usage"));
    let demote = |token: &str| {
        client
            .patch(&member_url)
            .bearer_auth(token)
            .json(&json!({"role": "group_admin"}))
    };
    send(demote(&admin), 409).await;
    let (_, other_owner) = user(&state, Role::OrgOwner, &[]);
    send(demote(&other_owner), 200).await;
    state
        .db
        .with_conn(|conn| {
            conn.execute(
                "UPDATE tokens SET revoked=1 WHERE token_hash=?1",
                [sha256_hex(host.as_bytes())],
            )?;
            Ok(())
        })
        .unwrap();
    send(get(&admin, "budgets"), 403).await;
    let response = get(&admin, "summary").send().await.unwrap();
    assert_eq!(response.headers()["cache-control"], "no-store");
    let rows = response.json::<Value>().await.unwrap();
    assert_eq!(rows["rows"].as_array().unwrap().len(), 1);
    assert_eq!(rows["rows"][0]["user_id"], aid);
    send(post(&host, own), 401).await;
}

#[tokio::test]
async fn overlapping_groups_share_caps_but_never_multiply_rollups() {
    let state = AppState::new_in_memory("usage").unwrap();
    let (uid, access) = user(&state, Role::Member, &["a", "b"]);
    let (other, second) = user(&state, Role::Member, &["b"]);
    let (_, admin) = user(&state, Role::OrgAdmin, &[]);
    let client = state.http_client.clone();
    let url = serve(state.clone()).await;
    let host = enroll(&client, &url, &access).await;
    let peer = enroll(&client, &url, &second).await;
    let put = |body: Value| {
        client
            .put(format!("{url}/budgets"))
            .bearer_auth(&admin)
            .json(&body)
    };
    let post = |token: &str, body: Value| {
        client
            .post(format!("{url}/events"))
            .bearer_auth(token)
            .json(&body)
    };
    send(
        put(json!({"group_slug":"a","monthly_usd":0.15,"enforcement":"soft"})),
        200,
    )
    .await;
    send(
        put(json!({"group_slug":"b","monthly_usd":0.3,"enforcement":"hard"})),
        200,
    )
    .await;
    let mut one = event("one", &uid);
    one["group_slug"] = json!("a");
    let first = send(post(&host, one.clone()), 201).await;
    assert_eq!(
        first,
        json!({"duplicate":false,"exceeded":false,"hard_exhausted":false})
    );
    let mut two = one.clone();
    two["event_id"] = json!("two");
    let soft = send(post(&host, two), 201).await;
    assert_eq!(soft["exceeded"], true);
    assert_eq!(soft["hard_exhausted"], false);
    let cap = send(
        put(json!({"user_id":uid,"monthly_usd":0.21,"enforcement":"hard"})),
        200,
    )
    .await;
    assert_eq!(cap["budget"]["spent_usd"], 0.2);
    send(post(&host, event("over", &uid)), 429).await;
    let exact = send(post(&peer, event("three", &other)), 201).await;
    assert_eq!(exact["hard_exhausted"], true);
    send(post(&host, event("four", &uid)), 429).await;
    send(post(&peer, event("five", &other)), 429).await;
    let retry = send(post(&host, one.clone()), 200).await;
    assert_eq!(retry["duplicate"], true);
    assert_eq!(retry["hard_exhausted"], true);
    for (key, value) in [
        ("input_units", json!(1)),
        ("output_units", json!(1)),
        ("cached_units", json!(0)),
        ("service", json!("tts")),
        ("cost_usd", json!(0.2)),
        ("cost_nok", json!(1.1)),
        ("group_slug", json!(null)),
    ] {
        let mut altered = one.clone();
        altered[key] = value;
        send(post(&host, altered), 409).await;
    }
    send(post(&peer, event("one", &other)), 409).await;
    state
        .db
        .with_conn(|conn| {
            conn.execute("DELETE FROM group_members WHERE user_id=?1", [&uid])?;
            Ok(())
        })
        .unwrap();
    send(post(&host, one), 200).await;
    let list = send(
        client.get(format!("{url}/budgets")).bearer_auth(&admin),
        200,
    )
    .await;
    assert_eq!(list["budgets"].as_array().unwrap().len(), 3);
    assert_eq!(
        list["budgets"][0],
        json!({"user_id":null,"group_slug":"a","monthly_usd":0.15,
        "spent_usd":0.2,"exceeded":true,"enforcement":"soft"})
    );
    assert_eq!(list["budgets"][1]["spent_usd"], 0.3);
    let summary = send(
        client.get(format!("{url}/summary")).bearer_auth(&admin),
        200,
    )
    .await;
    let rows = summary["rows"].as_array().unwrap();
    assert_eq!(rows.len(), 2);
    assert!(
        rows.contains(&json!({"user_id":uid,"group_slug":"a","service":"llm",
        "input_units":10,"output_units":6,"cached_units":2,"cost_usd":0.2,"cost_nok":2.05}))
    );
    let audit = send(
        client
            .get(format!("{}/audit", url.trim_end_matches("/usage")))
            .bearer_auth(&admin),
        200,
    )
    .await;
    let entries = audit["entries"].as_array().unwrap();
    for (action, outcome) in [
        ("usage.budget.upsert", "success"),
        ("usage.event", "success"),
        ("usage.event", "denied"),
    ] {
        assert_eq!(
            entries
                .iter()
                .filter(|e| e["action"] == action && e["outcome"] == outcome)
                .count(),
            3
        );
    }
    assert!(!audit.to_string().contains(&host));
    assert!(state.db.with_conn(verify_audit_chain).unwrap().0);
}

#[tokio::test]
async fn rejects_malformed_charges_and_ambiguous_targets() {
    let state = AppState::new_in_memory("usage").unwrap();
    let (uid, access) = user(&state, Role::OrgAdmin, &["red"]);
    user(&state, Role::Member, &["blue"]);
    let client = state.http_client.clone();
    let url = serve(state.clone()).await;
    let host = enroll(&client, &url, &access).await;
    for (field, value) in [
        ("event_id", json!(" ")),
        ("group_slug", json!("blue")),
        ("group_slug", json!("missing")),
        ("service", json!("unknown")),
        ("input_units", json!(-1)),
        ("cached_units", json!(-1)),
        ("output_units", json!(-1)),
        ("cost_usd", json!(-1)),
        ("cost_nok", json!(-0.01)),
        ("cost_usd", json!("NaN")),
        ("cost_nok", json!(0.0000001)),
        ("cost_usd", json!(null)),
        ("ts_ms", json!(0)),
    ] {
        let mut body = event("bad", &uid);
        body[field] = value;
        let status = client
            .post(format!("{url}/events"))
            .bearer_auth(&host)
            .json(&body)
            .send()
            .await
            .unwrap()
            .status();
        assert!(status.is_client_error(), "{field} accepted");
    }
    for literal in [
        "NaN",
        "Infinity",
        "1e999",
        "0.1000000000000000001",
        "-1e-999",
    ] {
        let raw = event("invalid", &uid)
            .to_string()
            .replace("\"cost_usd\":0.1", &format!("\"cost_usd\":{literal}"));
        assert!(client
            .post(format!("{url}/events"))
            .bearer_auth(&host)
            .header("content-type", "application/json")
            .body(raw)
            .send()
            .await
            .unwrap()
            .status()
            .is_client_error());
    }
    for body in [
        json!({"user_id":uid,"group_slug":"red","monthly_usd":1,"enforcement":"hard"}),
        json!({"monthly_usd":1,"enforcement":"hard"}),
        json!({"user_id":"missing","monthly_usd":1,"enforcement":"hard"}),
        json!({"group_slug":"missing","monthly_usd":1,"enforcement":"hard"}),
        json!({"group_slug":"red","monthly_usd":-1,"enforcement":"soft"}),
        json!({"user_id":uid,"monthly_usd":0.0000001,"enforcement":"soft"}),
        json!({"user_id":uid,"monthly_usd":1,"enforcement":"none"}),
    ] {
        assert!(client
            .put(format!("{url}/budgets"))
            .bearer_auth(&access)
            .json(&body)
            .send()
            .await
            .unwrap()
            .status()
            .is_client_error());
    }
    for (path, key) in [("summary", "rows"), ("budgets", "budgets")] {
        let empty = send(
            client.get(format!("{url}/{path}")).bearer_auth(&access),
            200,
        )
        .await;
        assert_eq!(empty[key], json!([]));
    }
}

#[tokio::test]
async fn gateway_requires_explicit_secret() {
    // Keep environment configuration private to a child test process. Other
    // routers built concurrently in this executable must not inherit it.
    let Ok(mode) = std::env::var("USAGE_TEST_MODE") else {
        for mode in ["absent", "short", "repeated", "valid"] {
            let mut command = std::process::Command::new(std::env::current_exe().unwrap());
            command
                .args(["--exact", "gateway_requires_explicit_secret"])
                .env_clear()
                .env("USAGE_TEST_MODE", mode);
            match mode {
                "absent" => (),
                "short" => {
                    command.env("POD_ORG_USAGE_TOKEN", "short");
                }
                "repeated" => {
                    command.env("POD_ORG_USAGE_TOKEN", "x".repeat(64));
                }
                _ => {
                    command.env("POD_ORG_USAGE_TOKEN", random_token_hex(64));
                }
            }
            assert!(command.status().unwrap().success(), "{mode}");
        }
        return;
    };
    let token = std::env::var("POD_ORG_USAGE_TOKEN").unwrap_or_else(|_| random_token_hex(32));
    let state = AppState::new_in_memory("usage").unwrap();
    let (uid, access) = user(&state, Role::Member, &[]);
    let client = state.http_client.clone();
    let url = serve(state.clone()).await;
    let post = |id: &str| {
        client
            .post(format!("{url}/events"))
            .bearer_auth(&token)
            .json(&event("gw", id))
    };
    if mode != "valid" {
        send(post(&uid), 401).await;
        return;
    }
    send(post("unknown"), 404).await;
    send(post(&uid), 201).await;
    send(post(&uid), 200).await;
    send(
        client.get(format!("{url}/budgets")).bearer_auth(&token),
        401,
    )
    .await;
    send(
        client.get(format!("{url}/summary")).bearer_auth(&token),
        401,
    )
    .await;
    let rows = send(
        client.get(format!("{url}/summary")).bearer_auth(access),
        200,
    )
    .await;
    assert_eq!(rows["rows"][0]["cost_usd"], 0.1);
    state
        .db
        .with_conn(|conn| {
            let (actor, metadata): (Option<String>, String) = conn.query_row(
                "SELECT actor_user_id, metadata_json FROM audit_log WHERE action='usage.event'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )?;
            assert!(actor.is_none());
            assert!(!metadata.contains(&token));
            assert_eq!(
                serde_json::from_str::<Value>(&metadata)?["source"],
                "gateway"
            );
            Ok(())
        })
        .unwrap();
}

#[tokio::test]
async fn service_and_optional_group_are_independent_summary_keys() {
    let state = AppState::new_in_memory("usage").unwrap();
    let (uid, access) = user(&state, Role::Member, &["red", "blue"]);
    let client = state.http_client.clone();
    let url = serve(state).await;
    let host = enroll(&client, &url, &access).await;
    let mut expected = Vec::new();
    for service in ["tts", "live_voice", "stt", "llm"] {
        for group in [None, Some("red"), Some("blue")] {
            let mut payload = event(&format!("{service}-{group:?}"), &uid);
            payload["service"] = json!(service);
            payload["group_slug"] = json!(group);
            send(
                client
                    .post(format!("{url}/events"))
                    .bearer_auth(&host)
                    .json(&payload),
                201,
            )
            .await;
            payload.as_object_mut().unwrap().remove("event_id");
            expected.push(payload);
        }
    }
    let summary = send(
        client.get(format!("{url}/summary")).bearer_auth(access),
        200,
    )
    .await;
    let rows = summary["rows"].as_array().unwrap();
    assert_eq!(rows.len(), expected.len());
    assert!(expected.iter().all(|row| rows.contains(row)));
}

#[tokio::test]
async fn feedback_is_owned_idempotent_and_never_multiplies_charges() {
    let state = AppState::new_in_memory("value").unwrap();
    let (uid, access) = user(&state, Role::Member, &[]);
    let (_, other) = user(&state, Role::Member, &[]);
    let (_, owner) = user(&state, Role::OrgOwner, &[]);
    let client = state.http_client.clone();
    let url = serve(state).await;
    let host = enroll(&client, &url, &access).await;
    for id in ["paired", "unpaired"] {
        send(
            client
                .post(format!("{url}/events"))
                .bearer_auth(&host)
                .json(&event(id, &uid)),
            201,
        )
        .await;
    }
    let feedback = |token: &str, n: u16| {
        client
            .post(format!("{url}/value-feedback"))
            .bearer_auth(token)
            .json(&json!({"event_id":"paired","minutes_saved":n}))
    };
    send(feedback(&other, 90), 404).await;
    send(feedback(&host, 90), 403).await;
    send(feedback(&access, 1441), 400).await;
    assert_eq!(send(feedback(&access, 90), 200).await["duplicate"], false);
    assert_eq!(send(feedback(&access, 90), 200).await["duplicate"], true);
    send(feedback(&access, 91), 409).await;
    let list = |token: &str| {
        client
            .get(format!("{url}/value-feedback"))
            .bearer_auth(token)
    };
    assert_eq!(send(list(&other), 200).await["events"], json!([]));
    assert_eq!(
        send(list(&access), 200).await["events"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
    let roi = |token: &str| client.get(format!("{url}/roi")).bearer_auth(token);
    send(roi(&access), 403).await;
    assert_eq!(
        send(roi(&owner), 200).await["rows"],
        json!([{"service":"llm","events":2,"estimates":1,
        "cost_usd":0.2,"cost_nok":2.05,"minutes_saved":90,"hours_saved":1.5}])
    );
}

#[tokio::test]
async fn snapshot_records_revocation_and_detects_broken_chain_and_stale_writes() {
    let state = AppState::new_in_memory("controls").unwrap();
    let (uid, access) = user(&state, Role::Member, &[]);
    let (_, owner) = user(&state, Role::OrgOwner, &[]);
    let client = state.http_client.clone();
    let api = serve(state.clone()).await.replace("/usage", "");
    let snapshot = |token: &str| {
        client
            .get(format!("{api}/compliance/snapshot"))
            .bearer_auth(token)
    };
    send(snapshot(&access), 403).await;
    let tag = client
        .get(format!("{api}/groups"))
        .bearer_auth(&owner)
        .send()
        .await
        .unwrap()
        .headers()["etag"]
        .clone();
    let put = |slug: &str| {
        client
            .post(format!("{api}/groups"))
            .header("If-Match", tag.clone())
            .bearer_auth(&owner)
            .json(&json!({"slug":slug,"name":"Group"}))
    };
    let (a, b) = tokio::join!(put("alpha").send(), put("beta").send());
    let mut status = [a.unwrap().status().as_u16(), b.unwrap().status().as_u16()];
    status.sort();
    assert_eq!(status, [201, 412]);
    send(
        client
            .put(format!("{api}/usage/budgets"))
            .bearer_auth(&owner)
            .json(&json!({"user_id":uid,"monthly_usd":7,"enforcement":"hard"})),
        200,
    )
    .await;
    send(client.put(format!("{api}/routing/org")).bearer_auth(&owner)
        .json(&json!({"managed_mode":true,"profiles":[{"id":"europe","label":"Europe","upstream_model":"private-model"}]})),200).await;
    send(
        client
            .patch(format!("{api}/users/{uid}"))
            .bearer_auth(&owner)
            .json(&json!({"active":false})),
        200,
    )
    .await;
    let evidence = send(snapshot(&owner), 200).await;
    let row = evidence["users"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["user_id"] == uid)
        .unwrap();
    assert_eq!(row["active"], false);
    assert!(row["last_offboarded_ms"].is_number());
    assert_eq!(row["unrevoked_unexpired_tokens"], 0);
    assert_eq!(row["unrevoked_devices"], 0);
    assert_eq!(evidence["audit_chain"]["ok"], true);
    assert_eq!(evidence["monthly_caps"]["budgets"][0]["monthly_usd"], 7.0);
    assert_eq!(
        evidence["routing"][0]["tiers"][0]["declared_region"],
        "europe"
    );
    assert_eq!(
        evidence["signing_key_id"],
        format!(
            "sha256:{}",
            sha256_hex(state.signing_key.public_key_bytes())
        )
    );
    assert!(!evidence.to_string().contains("private-model"));
    state
        .db
        .with_conn(|c| {
            c.execute("UPDATE audit_log SET outcome='changed' WHERE seq=1", [])?;
            Ok(())
        })
        .unwrap();
    assert_eq!(
        send(snapshot(&owner), 200).await["audit_chain"]["ok"],
        false
    );
}
