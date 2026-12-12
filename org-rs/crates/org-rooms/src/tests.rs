use super::*;
use axum::body::Body;
use axum::http::Request;
use org_core::{create_test_user_and_token, OrgSigningKey, Role};
use std::time::Duration;
use tower::ServiceExt;

async fn send_json(
    app: &Router,
    method: &str,
    uri: &str,
    token: Option<&str>,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let mut builder = Request::builder().method(method).uri(uri);
    if let Some(tok) = token {
        builder = builder.header("Authorization", format!("Bearer {tok}"));
    }
    let req = match body {
        Some(v) => builder
            .header("Content-Type", "application/json")
            .body(Body::from(v.to_string()))
            .expect("build req"),
        None => builder.body(Body::empty()).expect("build req"),
    };
    let resp = app.clone().oneshot(req).await.expect("oneshot");
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), 1024 * 1024)
        .await
        .expect("body");
    let val = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    (status, val)
}

#[tokio::test]
async fn rooms_acl_max_hops_stop_resume_signing_and_peer_card() {
    let state = AppState::new_in_memory("Acme Corp").expect("state");
    let (_eng_id, eng_tok) = create_test_user_and_token(
        &state,
        "eng@acme.test",
        "Eng Alice",
        Role::Member,
        &["engineering"],
        &[],
    )
    .expect("eng");
    let (_sales_id, sales_tok) = create_test_user_and_token(
        &state,
        "sales@acme.test",
        "Sales Bob",
        Role::Member,
        &["sales"],
        &[],
    )
    .expect("sales");
    let (guest_id, guest_tok) = create_test_user_and_token(
        &state,
        "guest@vendor.test",
        "Vendor Carol",
        Role::ExternalGuest,
        &[],
        &[],
    )
    .expect("guest");

    let app = router().with_state(state.clone());

    // Create engineering room with guest invited explicitly and max_hops = 2.
    let (st, room) = send_json(
        &app,
        "POST",
        "/v1/rooms",
        Some(&eng_tok),
        Some(json!({
            "name": "eng-backend",
            "kind": "group",
            "group_slug": "engineering",
            "guest_user_ids": [guest_id],
            "max_hops": 2
        })),
    )
    .await;
    assert_eq!(st, StatusCode::CREATED);
    let room_id = room["room_id"].as_str().expect("room_id").to_string();

    for (token, visible) in [(&eng_tok, true), (&sales_tok, false), (&guest_tok, true)] {
        let (st, list) = send_json(&app, "GET", "/v1/rooms", Some(token), None).await;
        assert_eq!(st, StatusCode::OK);
        let rooms = list["rooms"].as_array().expect("room list");
        assert_eq!(rooms.iter().any(|r| r["room_id"] == room_id), visible);
    }

    // Sales member (not in engineering and not explicit member) gets 403 on history & post.
    let (st, _) = send_json(
        &app,
        "GET",
        &format!("/v1/rooms/{room_id}/history?after_seq=0&limit=50"),
        Some(&sales_tok),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::FORBIDDEN);

    let (st, _) = send_json(
        &app,
        "POST",
        &format!("/v1/rooms/{room_id}/messages"),
        Some(&sales_tok),
        Some(json!({"body": "sneak in"})),
    )
    .await;
    assert_eq!(st, StatusCode::FORBIDDEN);

    // Engineering member posts internal message -> stamped & Ed25519 signed.
    let (st, m1) = send_json(
        &app,
        "POST",
        &format!("/v1/rooms/{room_id}/messages"),
        Some(&eng_tok),
        Some(json!({
            "body": "Hello team",
            "from_agent": "backend-bot",
            "mentions": ["@carol"],
            "hop_count": 0
        })),
    )
    .await;
    assert_eq!(st, StatusCode::CREATED);
    assert_eq!(m1["trust_tier"], json!("internal"));
    assert_eq!(m1["from_display_name"], json!("Eng Alice"));
    let sig = m1["org_signature"].as_str().expect("org_signature");
    let mut unsigned = m1.clone();
    unsigned
        .as_object_mut()
        .expect("obj")
        .remove("org_signature");
    assert!(OrgSigningKey::verify_b64(
        &state.signing_key.public_key_b64(),
        &canonical_json_bytes(&unsigned),
        sig
    ));

    // Guest posts -> trust_tier stamped as external_peer.
    let (st, m2) = send_json(
        &app,
        "POST",
        &format!("/v1/rooms/{room_id}/messages"),
        Some(&guest_tok),
        Some(json!({"body": "External reply", "hop_count": 2})),
    )
    .await;
    assert_eq!(st, StatusCode::CREATED);
    assert_eq!(m2["trust_tier"], json!("external_peer"));

    // Exceeding max_hops returns 409 hop_limit_exceeded.
    let (st, hop_err) = send_json(
        &app,
        "POST",
        &format!("/v1/rooms/{room_id}/messages"),
        Some(&eng_tok),
        Some(json!({"body": "looping", "hop_count": 3})),
    )
    .await;
    assert_eq!(st, StatusCode::CONFLICT);
    assert_eq!(hop_err["error"], json!("hop_limit_exceeded"));

    // Stop room -> posting returns 409 room_stopped; resume re-enables posting.
    let (st, _) = send_json(
        &app,
        "POST",
        &format!("/v1/rooms/{room_id}/stop"),
        Some(&eng_tok),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);

    let (st, stop_err) = send_json(
        &app,
        "POST",
        &format!("/v1/rooms/{room_id}/messages"),
        Some(&eng_tok),
        Some(json!({"body": "blocked while stopped"})),
    )
    .await;
    assert_eq!(st, StatusCode::CONFLICT);
    assert_eq!(stop_err["error"], json!("room_stopped"));

    let (st, _) = send_json(
        &app,
        "POST",
        &format!("/v1/rooms/{room_id}/resume"),
        Some(&eng_tok),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);

    let (st, m3) = send_json(
        &app,
        "POST",
        &format!("/v1/rooms/{room_id}/messages"),
        Some(&eng_tok),
        Some(json!({"body": "resumed!"})),
    )
    .await;
    assert_eq!(st, StatusCode::CREATED);
    assert!(m3["seq"].as_i64().unwrap_or(0) > m2["seq"].as_i64().unwrap_or(0));

    // History pagination works.
    let seq1 = m1["seq"].as_i64().expect("seq1");
    let (st, hist) = send_json(
        &app,
        "GET",
        &format!("/v1/rooms/{room_id}/history?after_seq={seq1}&limit=50"),
        Some(&eng_tok),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(hist["messages"].as_array().map(Vec::len), Some(2));

    // Peer card returns org_id, public_key, protocol_version.
    let (st, card) = send_json(
        &app,
        "GET",
        &format!("/v1/peers/{}/card", state.org_id),
        None,
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(card["org_id"], json!(state.org_id));
    assert_eq!(
        card["public_key"],
        json!(state.signing_key.public_key_b64())
    );
    assert_eq!(card["protocol_version"], json!("1"));
}

async fn read_through(response: &mut reqwest::Response, marker: &str) -> String {
    tokio::time::timeout(Duration::from_secs(5), async {
        let mut collected = String::new();
        while !collected.contains(marker) {
            let chunk = response.chunk().await.unwrap().expect("unexpected SSE EOF");
            collected.push_str(&String::from_utf8_lossy(&chunk));
        }
        collected
    })
    .await
    .expect("missing SSE event")
}

#[tokio::test]
async fn rooms_sse_live_delivery_last_event_id_catchup_and_room_stopped() {
    let state = AppState::new_in_memory("Acme SSE").expect("state");
    let (_uid, tok) = create_test_user_and_token(
        &state,
        "alice@acme.test",
        "Alice",
        Role::Member,
        &["engineering"],
        &[],
    )
    .expect("alice");

    let (other_id, other_token) = create_test_user_and_token(
        &state,
        "other@acme.test",
        "Other",
        Role::Member,
        &["engineering"],
        &[],
    )
    .expect("other member");
    let app = router().with_state(state.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let addr = listener.local_addr().expect("addr");
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    let base = format!("http://{addr}");

    // Create room.
    let room_resp: Value = client
        .post(format!("{base}/v1/rooms"))
        .bearer_auth(&tok)
        .json(&json!({"name": "sse-room", "kind": "group", "group_slug": "engineering"}))
        .send()
        .await
        .expect("create room")
        .json()
        .await
        .expect("room json");
    let room_id = room_resp["room_id"].as_str().expect("room_id").to_string();

    // Post msg 1 and msg 2 before connecting with Last-Event-ID = msg1.seq.
    let m1: Value = client
        .post(format!("{base}/v1/rooms/{room_id}/messages"))
        .bearer_auth(&tok)
        .json(&json!({"body": "first"}))
        .send()
        .await
        .expect("m1")
        .json()
        .await
        .expect("m1 json");
    let seq1 = m1["seq"].as_i64().expect("seq1");

    let _m2: Value = client
        .post(format!("{base}/v1/rooms/{room_id}/messages"))
        .bearer_auth(&tok)
        .json(&json!({"body": "second-catchup"}))
        .send()
        .await
        .expect("m2")
        .json()
        .await
        .expect("m2 json");

    // Open SSE stream with Last-Event-ID = seq1.
    let mut sse_resp = client
        .get(format!("{base}/v1/rooms/{room_id}/events"))
        .bearer_auth(&tok)
        .header("Last-Event-ID", seq1.to_string())
        .send()
        .await
        .expect("sse connect");
    assert_eq!(sse_resp.status(), reqwest::StatusCode::OK);
    let ct = sse_resp
        .headers()
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    assert!(ct.contains("text/event-stream"));

    // The second subscriber relies solely on the group. Drain one whole
    // event before removing that grant while their token remains valid.
    let mut other = client
        .get(format!("{base}/v1/rooms/{room_id}/events"))
        .bearer_auth(&other_token)
        .header("Last-Event-ID", seq1.to_string())
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
    assert!(read_through(&mut other, "\n\n")
        .await
        .contains("second-catchup"));
    state
        .db
        .write(|conn| {
            let removed =
                conn.execute("DELETE FROM group_members WHERE user_id=?1", [&other_id])?;
            assert_eq!(removed, 1);
            Ok(())
        })
        .unwrap();

    client
        .post(format!("{base}/v1/rooms/{room_id}/messages"))
        .bearer_auth(&tok)
        .json(&json!({"body": "third-live"}))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
    client
        .post(format!("{base}/v1/rooms/{room_id}/stop"))
        .bearer_auth(&tok)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();

    let collected = read_through(&mut sse_resp, "event: room-stopped").await;
    assert!(
        !collected.contains("\"body\":\"first\""),
        "msg 1 must not be re-sent when Last-Event-ID={seq1}"
    );
    assert!(collected.contains("second-catchup"), "got: {collected}");
    assert!(collected.contains("third-live"), "got: {collected}");
    assert!(collected.contains("event: message"), "got: {collected}");
    let next = tokio::time::timeout(Duration::from_secs(3), other.chunk())
        .await
        .expect("subscriber with a revoked group grant stayed open")
        .unwrap();
    assert!(next.is_none(), "removed member received another SSE frame");
}
