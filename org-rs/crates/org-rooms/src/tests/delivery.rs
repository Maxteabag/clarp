use super::*;
use axum::body::BodyDataStream;
use futures_util::StreamExt;

struct Fixture {
    state: AppState,
    app: Router,
    token: String,
}

impl Fixture {
    fn new() -> Self {
        let state = AppState::new_in_memory("Example").unwrap();
        let (_, token) = create_test_user_and_token(
            &state,
            "member@example.test",
            "Member",
            Role::Member,
            &["design"],
            &[],
        )
        .unwrap();
        state
            .db
            .with_conn(|conn| {
                conn.execute_batch(
                    "INSERT INTO rooms (id, name, kind, group_slug, created_at) VALUES
                    ('first', 'First', 'group', 'design', 0),
                    ('other', 'Other', 'group', 'design', 0);",
                )?;
                Ok(())
            })
            .unwrap();
        Self {
            app: router().with_state(state.clone()),
            state,
            token,
        }
    }

    fn seed(&self, count: i64, room: &str) {
        self.state.db.with_conn(|conn| {
            conn.execute(
                "WITH RECURSIVE rows(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM rows WHERE n < ?1)
                 INSERT INTO room_messages (id, room_id, from_user_id, from_display_name, trust_tier,
                                            body, ts_ms, org_signature)
                 SELECT ?2 || '-' || n, ?2, 'author', 'Author', 'internal',
                        'Row ' || n, n, 'example' FROM rows WHERE n <= ?1",
                params![count, room],
            )?;
            Ok(())
        }).unwrap();
    }

    async fn subscribe(&self, after: Option<i64>, status: bool) -> BodyDataStream {
        let mut req = Request::get("/v1/rooms/first/events")
            .header("Authorization", format!("Bearer {}", self.token));
        if let Some(seq) = after {
            req = req.header("Last-Event-ID", seq);
        }
        if status {
            req = req.header("X-Pod-Room-State", "1");
        }
        let response = self
            .app
            .clone()
            .oneshot(req.body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        response.into_body().into_data_stream()
    }

    async fn post(&self, action: &str) -> Value {
        let payload = (action == "messages").then(|| json!({"body":"Live"}));
        let (status, body) = send_json(
            &self.app,
            "POST",
            &format!("/v1/rooms/first/{action}"),
            Some(&self.token),
            payload,
        )
        .await;
        assert!(status.is_success(), "{action}: {body}");
        body
    }
}

async fn read_event(stream: &mut BodyDataStream) -> Value {
    let frame = tokio::time::timeout(Duration::from_secs(3), stream.next())
        .await
        .expect("expected room update")
        .unwrap()
        .unwrap();
    let text = std::str::from_utf8(&frame).unwrap();
    let data = text
        .lines()
        .find_map(|line| line.strip_prefix("data:"))
        .expect("data field");
    serde_json::from_str(data).unwrap()
}

#[tokio::test]
async fn catchup_crosses_multiple_pages_without_skipping_or_repeating_live_rows() {
    let fixture = Fixture::new();
    fixture.seed(1_108, "first");
    fixture.seed(17, "other");
    let mut stream = fixture.subscribe(Some(7), false).await;
    let live = fixture.post("messages").await["seq"].as_i64().unwrap();
    for seq in (8..=1_108).chain([live]) {
        let row = read_event(&mut stream).await;
        assert_eq!(row["seq"], seq);
        assert_eq!(row["room_id"], "first");
    }
}

#[tokio::test]
async fn a_slow_reader_recovers_missing_broadcasts_from_its_own_room() {
    let fixture = Fixture::new();
    fixture.seed(3, "first");
    let mut stream = fixture.subscribe(None, false).await;
    for _ in 0..300 {
        fixture.post("messages").await;
    }
    for seq in 4..=303 {
        assert_eq!(read_event(&mut stream).await["seq"], seq);
    }
}

#[tokio::test]
async fn peers_see_resume_and_existing_readers_keep_the_original_stream() {
    let fixture = Fixture::new();
    let mut old = fixture.subscribe(None, false).await;
    let mut peer = fixture.subscribe(None, true).await;
    fixture.post("stop").await;
    fixture.post("resume").await;
    fixture.post("messages").await;
    assert_eq!(read_event(&mut old).await["stopped"], true);
    assert_eq!(read_event(&mut old).await["body"], "Live");
    let first = read_event(&mut peer).await;
    let stopped = if first["snapshot"] == true {
        assert_eq!(first["stopped"], false);
        read_event(&mut peer).await
    } else {
        first
    };
    assert_eq!(stopped["stopped"], true);
    assert_eq!(read_event(&mut peer).await["stopped"], false);
    assert_eq!(read_event(&mut peer).await["body"], "Live");
}

#[tokio::test]
async fn returning_to_a_paused_room_restores_current_status_after_history() {
    let fixture = Fixture::new();
    fixture.seed(1, "first");
    fixture.post("stop").await;
    let mut stream = fixture.subscribe(Some(0), true).await;
    fixture.post("resume").await;
    fixture.post("messages").await;
    assert_eq!(read_event(&mut stream).await["seq"], 1);
    let snapshot = read_event(&mut stream).await;
    assert_eq!(snapshot["snapshot"], true);
    assert_eq!(snapshot["stopped"], true);
    assert_eq!(read_event(&mut stream).await["stopped"], false);
    assert_eq!(read_event(&mut stream).await["seq"], 2);
}

#[tokio::test]
async fn a_failed_resume_does_not_reopen_the_room() {
    let fixture = Fixture::new();
    fixture.post("stop").await;
    fixture
        .state
        .db
        .with_conn(|conn| {
            conn.execute_batch(
                "CREATE TEMP TRIGGER fail_resume BEFORE INSERT ON audit_log
             BEGIN SELECT RAISE(ABORT, 'audit unavailable'); END;",
            )?;
            Ok(())
        })
        .unwrap();
    let (status, _) = send_json(
        &fixture.app,
        "POST",
        "/v1/rooms/first/resume",
        Some(&fixture.token),
        None,
    )
    .await;
    assert!(status.is_server_error());
    let (status, _) = send_json(
        &fixture.app,
        "POST",
        "/v1/rooms/first/messages",
        Some(&fixture.token),
        Some(json!({"body":"Must wait"})),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
}

#[tokio::test]
async fn a_failed_signature_write_never_leaves_an_unsigned_history_row() {
    let fixture = Fixture::new();
    fixture
        .state
        .db
        .with_conn(|conn| {
            conn.execute_batch(
                "CREATE TEMP TRIGGER fail_signature BEFORE UPDATE OF org_signature ON room_messages
             BEGIN SELECT RAISE(ABORT, 'write refused'); END;",
            )?;
            Ok(())
        })
        .unwrap();
    let (status, _) = send_json(
        &fixture.app,
        "POST",
        "/v1/rooms/first/messages",
        Some(&fixture.token),
        Some(json!({"body":"Uncommitted"})),
    )
    .await;
    assert!(status.is_server_error());
    let (status, result) = send_json(
        &fixture.app,
        "GET",
        "/v1/rooms/first/history",
        Some(&fixture.token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(result["messages"], json!([]));
}

#[tokio::test]
async fn a_slow_catchup_rejoins_at_its_last_durable_message_and_refreshes_room_state() {
    let fixture = Fixture::new();
    fixture.seed(510, "first");
    let mut stream = fixture.subscribe(Some(0), true).await;
    assert_eq!(read_event(&mut stream).await["seq"], 1);
    for _ in 0..300 {
        fixture.post("messages").await;
    }
    fixture.post("stop").await;
    for seq in 2..=510 {
        assert_eq!(read_event(&mut stream).await["seq"], seq);
    }
    let first = read_event(&mut stream).await;
    assert_eq!(first["snapshot"], true);
    assert_eq!(first["stopped"], false);
    for seq in 511..=810 {
        assert_eq!(read_event(&mut stream).await["seq"], seq);
    }
    let latest = read_event(&mut stream).await;
    assert_eq!(latest["snapshot"], true);
    assert_eq!(latest["stopped"], true);
    fixture.post("resume").await;
    fixture.post("messages").await;
    assert_eq!(read_event(&mut stream).await["stopped"], false);
    assert_eq!(read_event(&mut stream).await["seq"], 811);
}

#[tokio::test]
async fn an_empty_history_can_resume_at_zero_and_legacy_live_only_stays_live_only() {
    let fixture = Fixture::new();
    fixture.post("messages").await;
    let mut live = fixture.subscribe(None, false).await;
    let mut after_empty = fixture.subscribe(Some(0), false).await;
    let mut future = fixture.subscribe(Some(i64::MAX), false).await;
    fixture.post("messages").await;
    assert_eq!(read_event(&mut live).await["seq"], 2);
    assert_eq!(read_event(&mut after_empty).await["seq"], 1);
    assert_eq!(read_event(&mut after_empty).await["seq"], 2);
    assert_eq!(read_event(&mut future).await["seq"], 2);
}

#[tokio::test]
async fn a_delayed_post_cannot_recreate_contributions_after_account_deletion() {
    let f = Fixture::new();
    let member = f
        .state
        .db
        .with_conn(|db| {
            let member = org_core::authenticate_token(db, &f.token)?;
            // Account removal can commit between request extraction and the
            // actual write. The extracted member still has its original groups.
            db.execute("DELETE FROM users WHERE id=?1", [&member.user_id])?;
            Ok(member)
        })
        .unwrap();
    let message = serde_json::from_value(json!({"body":"Delayed"})).unwrap();
    let result = post_message(
        State(f.state.clone()),
        member,
        Path("first".into()),
        Json(message),
    )
    .await;
    assert!(result.is_err());
    f.state
        .db
        .with_conn(|db| {
            let rows: i64 = db.query_row("SELECT COUNT(*) FROM room_messages", [], |r| r.get(0))?;
            assert_eq!(rows, 0);
            Ok(())
        })
        .unwrap();
}

#[tokio::test]
async fn undelivered_history_and_live_rows_respect_a_completed_account_removal() {
    let mut fixture = Fixture::new();
    let author = fixture.token.clone();
    let (_, reader) = create_test_user_and_token(
        &fixture.state,
        "reader@example.test",
        "Reader",
        Role::Member,
        &["design"],
        &[],
    )
    .unwrap();
    let first = fixture.post("messages").await;
    fixture.token = reader.clone();
    let mut replay = fixture.subscribe(Some(0), false).await;
    let mut live = fixture.subscribe(None, false).await;
    fixture.token = author;
    fixture.post("messages").await;
    fixture
        .state
        .db
        .with_conn(|conn| {
            let id = first["from_user_id"].as_str().unwrap();
            let tx = conn.unchecked_transaction()?;
            tx.execute("DELETE FROM room_messages WHERE from_user_id = ?1", [id])?;
            tx.execute("DELETE FROM users WHERE id = ?1", [id])?;
            tx.commit()?;
            fixture.state.room_events.account_removed();
            Ok(())
        })
        .unwrap();
    fixture.token = reader;
    let third = fixture.post("messages").await;
    assert_eq!(read_event(&mut replay).await["seq"], third["seq"]);
    assert_eq!(read_event(&mut live).await["seq"], third["seq"]);
}

#[tokio::test]
async fn replay_boundaries_and_live_events_are_identical_for_multiline_content() {
    for count in [0, 1, 31, 32, 33, 531, 532, 533] {
        let fixture = Fixture::new();
        fixture.seed(7, "other");
        fixture.seed(count, "first");
        let mut resumed = fixture.subscribe(Some(0), false).await;
        let mut live = fixture.subscribe(None, false).await;
        let mut ahead = fixture.subscribe(Some(i64::MAX), false).await;
        let (status, sent) = send_json(
            &fixture.app,
            "POST",
            "/v1/rooms/first/messages",
            Some(&fixture.token),
            Some(json!({
                "body": "First\r\nSecond\n\nThird\rFourth 🐈\n\"quoted\"",
                "mentions": ["Jo", "楓"], "artifacts": ["a", "b"],
                "from_agent": "notes", "reply_to": "m1", "hop_count": 1,
            })),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED);
        for i in 1..=count {
            assert_eq!(read_event(&mut resumed).await["seq"], 7 + i);
        }
        assert_eq!(read_event(&mut resumed).await, sent);
        assert_eq!(read_event(&mut live).await, sent);
        assert_eq!(read_event(&mut ahead).await, sent);
        let mut other = fixture.subscribe(Some(7 + count), false).await;
        assert_eq!(read_event(&mut other).await, sent);
    }
}

#[tokio::test]
async fn an_unrelated_removal_preserves_backlog_and_pause_order_for_legacy_readers() {
    let f = Fixture::new();
    let mut live = f.subscribe(None, false).await;
    let first = f.post("messages").await;
    f.post("stop").await;
    f.state.room_events.account_removed();
    f.post("resume").await;
    let next = f.post("messages").await;
    assert_eq!(read_event(&mut live).await, first);
    assert_eq!(read_event(&mut live).await["stopped"], true);
    assert_eq!(read_event(&mut live).await, next);
}

#[tokio::test]
async fn a_later_cursor_cannot_hide_prior_messages_from_other_subscribers() {
    let f = Fixture::new();
    f.seed(12, "other");
    f.seed(3, "first");
    let mut newer = f.subscribe(Some(14), false).await;
    assert_eq!(read_event(&mut newer).await["seq"], 15);
    for cursor in [Some(0), Some(3), Some(12), Some(-1)] {
        let mut from_start = f.subscribe(cursor, false).await;
        for seq in 13..=15 {
            assert_eq!(read_event(&mut from_start).await["seq"], seq);
        }
    }
    let mut only_live = f.subscribe(None, false).await;
    let next = f.post("messages").await;
    assert_eq!(read_event(&mut newer).await, next);
    assert_eq!(read_event(&mut only_live).await, next);
}

#[tokio::test]
async fn signed_replay_rejects_unreadable_lists_instead_of_substituting_empty_ones() {
    for update in [
        "UPDATE room_messages SET mentions_json = '[\"broken\"'",
        "UPDATE room_messages SET artifacts_json = '[42]'",
    ] {
        let f = Fixture::new();
        let (status, sent) = send_json(
            &f.app,
            "POST",
            "/v1/rooms/first/messages",
            Some(&f.token),
            Some(json!({"body":"Hello", "mentions":["A"], "artifacts":["B"]})),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED);
        assert_eq!(
            read_event(&mut f.subscribe(Some(0), false).await).await,
            sent
        );
        f.state
            .db
            .with_conn(|conn| {
                assert_eq!(conn.execute(update, [])?, 1);
                Ok(())
            })
            .unwrap();

        for path in ["history", "events?after_seq=0"] {
            let request = Request::get(format!("/v1/rooms/first/{path}"))
                .header("Authorization", format!("Bearer {}", f.token))
                .body(Body::empty())
                .unwrap();
            let response = f.app.clone().oneshot(request).await.unwrap();
            assert_eq!(
                response.status(),
                StatusCode::INTERNAL_SERVER_ERROR,
                "{path}"
            );
        }
    }
}
