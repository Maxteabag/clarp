use super::*;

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
