//! Drive the Org router in memory so offboarding can commit between individual
//! response frames, including frames already queued for a slow consumer.
use axum::body::{to_bytes, Body, BodyDataStream};
use axum::http::{Request, StatusCode};
use axum::response::Response;
use axum::Router;
use futures_util::{stream, FutureExt, StreamExt};
use org_core::{create_test_user_and_token, sha256_hex, AppState, Role};
use serde_json::{json, Value};
use std::convert::Infallible;
use std::time::Duration;
use tokio::time::timeout;
use tower::ServiceExt;

#[derive(Clone)]
struct Lab {
    state: AppState,
    app: Router,
    owner: String,
}

impl Lab {
    fn new() -> Self {
        let mut state = AppState::new_in_memory("Room tests").unwrap();
        state.host_hooks = Default::default();
        let (_, owner) = create_test_user_and_token(
            &state,
            "owner@example.test",
            "Owner",
            Role::OrgOwner,
            &[],
            &[],
        )
        .unwrap();
        let app = org_server::build_app(state.clone());
        Self { state, app, owner }
    }

    fn account(&self, name: &str, role: Role) -> (String, String) {
        create_test_user_and_token(
            &self.state,
            &format!("{name}@example.test"),
            name,
            role,
            &[],
            &[],
        )
        .unwrap()
    }

    async fn request(&self, method: &str, path: &str, token: &str, body: Body) -> Response {
        let request = Request::builder()
            .method(method)
            .uri(path)
            .header("Authorization", format!("Bearer {token}"))
            .header("Content-Type", "application/json")
            .body(body)
            .unwrap();
        self.app.clone().oneshot(request).await.unwrap()
    }

    async fn post(&self, path: &str, token: &str, body: Value, status: u16) -> Value {
        let response = self
            .request("POST", path, token, Body::from(body.to_string()))
            .await;
        assert_eq!(response.status().as_u16(), status, "POST {path}");
        let bytes = to_bytes(response.into_body(), 1024 * 1024).await.unwrap();
        serde_json::from_slice(&bytes).unwrap()
    }

    async fn room(&self, token: &str, body: Value) -> String {
        let room = self.post("/v1/rooms", token, body, 201).await;
        format!("/v1/rooms/{}", room["room_id"].as_str().unwrap())
    }

    async fn message(&self, room: &str, token: &str, body: &str) -> Value {
        self.post(
            &format!("{room}/messages"),
            token,
            json!({"body":body}),
            201,
        )
        .await
    }

    async fn events(&self, room: &str, token: &str, query: &str) -> BodyDataStream {
        let path = format!("{room}/events{query}");
        let response = self.request("GET", &path, token, Body::empty()).await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()["content-type"], "text/event-stream");
        response.into_body().into_data_stream()
    }

    async fn offboard(&self, id: &str) {
        let path = format!("/v1/users/{id}/offboard");
        let receipt = self.post(&path, &self.owner, json!({}), 200).await;
        assert_eq!(receipt["user"]["active"], false);
    }

    // Body polling happens after the request-parts extractors. Commit the
    // disable at that exact boundary, without a sleep or a second listener.
    fn delayed_body(&self, id: String, body: Value) -> Body {
        let lab = self.clone();
        Body::from_stream(stream::once(async move {
            lab.offboard(&id).await;
            Ok::<_, Infallible>(body.to_string())
        }))
    }

    fn assert_no_room_created(&self) {
        self.state
            .db
            .with_conn(|conn| {
                let counts: (i64, i64, i64) = conn.query_row(
                    "SELECT (SELECT COUNT(*) FROM rooms),
                            (SELECT COUNT(*) FROM room_members),
                            (SELECT COUNT(*) FROM audit_log WHERE action='room.create')",
                    [],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                )?;
                assert_eq!(counts, (0, 0, 0));
                Ok(())
            })
            .unwrap();
    }
}

async fn frame(events: &mut BodyDataStream) -> String {
    let item = timeout(Duration::from_secs(3), events.next())
        .await
        .expect("missing room event");
    String::from_utf8(item.unwrap().unwrap().to_vec()).unwrap()
}

async fn closed(events: &mut BodyDataStream) {
    let item = timeout(Duration::from_secs(3), events.next())
        .await
        .expect("revoked subscription stayed open");
    assert!(item.is_none(), "expected EOF, got {item:?}");
}

#[tokio::test]
async fn offboarding_closes_only_the_departing_members_subscription() {
    let lab = Lab::new();
    let (_, healthy) = lab.account("healthy", Role::Member);
    let (id, leaving) = lab.account("leaving", Role::Member);
    let room = lab
        .room(&healthy, json!({"name":"shared","member_user_ids":[id]}))
        .await;
    let mut departed = lab.events(&room, &leaving, "").await;
    let mut survivor = lab.events(&room, &healthy, "").await;
    lab.message(&room, &healthy, "before").await;
    assert!(frame(&mut departed).await.contains("before"));
    assert!(frame(&mut survivor).await.contains("before"));

    lab.offboard(&id).await;
    for action in ["stop", "resume"] {
        lab.post(&format!("{room}/{action}"), &leaving, json!({}), 401)
            .await;
    }
    let message = lab.message(&room, &healthy, "after").await;
    lab.post(&format!("{room}/stop"), &healthy, json!({}), 200)
        .await;
    let live = frame(&mut survivor).await;
    assert!(live.contains("event: message") && live.contains("after"));
    let stop = frame(&mut survivor).await;
    assert!(stop.contains("event: room-stopped"));
    assert!(stop.contains(&format!("id: {}\n", message["seq"])));
    closed(&mut departed).await;
}

#[tokio::test]
async fn idle_guest_subscription_ends_without_a_publish() {
    let lab = Lab::new();
    let (id, guest) = lab.account("guest", Role::ExternalGuest);
    let room = lab
        .room(&lab.owner, json!({"name":"guest","guest_user_ids":[id]}))
        .await;
    let mut survivor = lab.events(&room, &lab.owner, "").await;
    let mut events = lab.events(&room, &guest, "").await;
    assert!(survivor.next().now_or_never().is_none());
    assert!(events.next().now_or_never().is_none());
    lab.offboard(&id).await;
    closed(&mut events).await;
    assert!(survivor.next().now_or_never().is_none());
    lab.message(&room, &lab.owner, "after idle").await;
    assert!(frame(&mut survivor).await.contains("after idle"));
}

#[tokio::test]
async fn reactivation_does_not_revive_an_admins_catch_up_or_live_queue() {
    let lab = Lab::new();
    let (id, admin) = lab.account("admin", Role::OrgAdmin);
    let room = lab.room(&lab.owner, json!({"name":"history"})).await;
    lab.message(&room, &lab.owner, "first").await;
    lab.message(&room, &lab.owner, "second").await;
    let mut history = lab.events(&room, &admin, "?after_seq=0").await;
    assert!(frame(&mut history).await.contains("first"));
    let mut live = lab.events(&room, &admin, "").await;
    lab.message(&room, &lab.owner, "queued").await;
    lab.offboard(&id).await;
    let response = lab
        .request(
            "PATCH",
            &format!("/v1/users/{id}"),
            &lab.owner,
            Body::from(r#"{"active":true}"#),
        )
        .await;
    assert_eq!(response.status(), StatusCode::OK);
    closed(&mut history).await;
    closed(&mut live).await;
}

#[tokio::test]
async fn losing_only_the_room_grant_drops_a_queued_stop() {
    let lab = Lab::new();
    let (id, guest) = lab.account("guest", Role::ExternalGuest);
    let room = lab
        .room(&lab.owner, json!({"name":"shared","guest_user_ids":[id]}))
        .await;
    let mut events = lab.events(&room, &guest, "").await;
    lab.post(&format!("{room}/stop"), &lab.owner, json!({}), 200)
        .await;
    lab.state
        .db
        .write(|conn| {
            assert_eq!(
                conn.execute("DELETE FROM room_members WHERE user_id=?1", [&id])?,
                1
            );
            assert!(org_core::authenticate_token(conn, &guest).is_ok());
            Ok(())
        })
        .unwrap();
    closed(&mut events).await;
}

#[tokio::test]
async fn revoking_only_the_bearer_blocks_the_first_catch_up_frame() {
    let lab = Lab::new();
    let (_, token) = lab.account("member", Role::Member);
    let room = lab.room(&token, json!({"name":"history"})).await;
    lab.message(&room, &token, "pending").await;
    let mut events = lab.events(&room, &token, "?after_seq=0").await;
    lab.state
        .db
        .write(|conn| {
            let changed = conn.execute(
                "UPDATE tokens SET revoked=1 WHERE token_hash=?1",
                [sha256_hex(token.as_bytes())],
            )?;
            assert_eq!(changed, 1);
            Ok(())
        })
        .unwrap();
    closed(&mut events).await;
}

#[tokio::test]
async fn inactive_members_and_guests_cannot_be_added_even_after_a_valid_recipient() {
    let lab = Lab::new();
    let (valid, _) = lab.account("valid", Role::Member);
    let (member, _) = lab.account("leaving", Role::Member);
    let (guest, _) = lab.account("guest", Role::ExternalGuest);
    lab.offboard(&member).await;
    lab.offboard(&guest).await;
    for body in [
        json!({"name":"one","member_user_ids":[valid,member]}),
        json!({"name":"two","member_user_ids":[valid],"guest_user_ids":[guest]}),
        json!({"name":"three","guest_user_ids":["missing"]}),
    ] {
        let error = lab.post("/v1/rooms", &lab.owner, body, 400).await;
        assert_eq!(error["error"], "invalid_room_member");
        lab.assert_no_room_created();
    }
}

#[tokio::test]
async fn recipient_offboarded_during_upload_aborts_the_whole_room() {
    let lab = Lab::new();
    let (id, _) = lab.account("recipient", Role::Member);
    let body = lab.delayed_body(
        id.clone(),
        json!({"name":"stale invitation","member_user_ids":[id]}),
    );
    let response = lab.request("POST", "/v1/rooms", &lab.owner, body).await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    lab.assert_no_room_created();
}

#[tokio::test]
async fn creator_offboarded_during_upload_cannot_recreate_membership() {
    let lab = Lab::new();
    let (id, token) = lab.account("creator", Role::Member);
    let body = lab.delayed_body(id, json!({"name":"stale"}));
    let response = lab.request("POST", "/v1/rooms", &token, body).await;
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    lab.assert_no_room_created();
}

#[tokio::test]
async fn admin_offboarded_during_upload_cannot_publish() {
    let lab = Lab::new();
    let (id, admin) = lab.account("admin", Role::OrgAdmin);
    let room = lab.room(&lab.owner, json!({"name":"shared"})).await;
    let mut events = lab.events(&room, &lab.owner, "").await;
    let body = lab.delayed_body(id, json!({"body":"stale"}));
    let response = lab
        .request("POST", &format!("{room}/messages"), &admin, body)
        .await;
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    let message = lab.message(&room, &lab.owner, "healthy").await;
    assert_eq!(message["seq"], 1);
    assert!(frame(&mut events).await.contains("healthy"));
}

#[tokio::test]
async fn losing_room_access_during_upload_blocks_even_a_valid_bearer() {
    let lab = Lab::new();
    let (id, admin) = lab.account("admin", Role::OrgAdmin);
    let room = lab.room(&lab.owner, json!({"name":"private"})).await;
    let other = lab.clone();
    let body = Body::from_stream(stream::once(async move {
        let demotion = other
            .request(
                "PATCH",
                &format!("/v1/users/{id}"),
                &other.owner,
                Body::from(r#"{"role":"member"}"#),
            )
            .await;
        assert_eq!(demotion.status(), StatusCode::OK);
        Ok::<_, Infallible>(r#"{"body":"stale"}"#)
    }));
    let response = lab
        .request("POST", &format!("{room}/messages"), &admin, body)
        .await;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    assert_eq!(lab.message(&room, &lab.owner, "allowed").await["seq"], 1);
}

#[tokio::test]
async fn enrolled_runner_retains_group_access_and_guests_stay_external() {
    let lab = Lab::new();
    let (id, guest) = lab.account("guest", Role::ExternalGuest);
    let enrollment = lab
        .post(
            "/v1/runners",
            &lab.owner,
            json!({"name":"worker","groups":["team"]}),
            201,
        )
        .await;
    let enrolled = lab
        .post(
            "/v1/runners/enroll",
            &lab.owner,
            json!({"enrollment_token":enrollment["enrollment_token"]}),
            200,
        )
        .await;
    let runner = enrolled["host_token"].as_str().unwrap();
    lab.post("/v1/rooms", &guest, json!({"name":"guest"}), 403)
        .await;
    lab.post(
        "/v1/rooms",
        runner,
        json!({"name":"unrelated","group_slug":"other"}),
        403,
    )
    .await;
    let room = lab
        .room(
            runner,
            json!({"name":"team","group_slug":"team","guest_user_ids":[id]}),
        )
        .await;
    let mut events = lab.events(&room, runner, "").await;
    let message = lab.message(&room, &guest, "guest message").await;
    assert_eq!(message["trust_tier"], "external_peer");
    assert!(frame(&mut events).await.contains("guest message"));
    lab.offboard(&id).await;
    lab.message(&room, runner, "still here").await;
    assert!(frame(&mut events).await.contains("still here"));
}
