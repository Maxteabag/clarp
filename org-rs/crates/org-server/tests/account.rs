//! The iOS account settings use the authenticated /me route. All data here
//! belongs to a fresh in-memory organization discarded at the end of the test.
use org_core::{
    create_test_user_and_token, issue_device_tokens, verify_audit_chain, AppState, Role,
};
use reqwest::{Client, StatusCode};
use serde_json::{json, Value};

struct Example {
    state: AppState,
    base: String,
    client: Client,
    owner: String,
    member: String,
    member_id: String,
}

impl Example {
    async fn new() -> Self {
        let state = AppState::new_in_memory("Example").unwrap();
        let (_, owner) = create_test_user_and_token(
            &state,
            "owner@example.test",
            "Owner",
            Role::OrgOwner,
            &[],
            &[],
        )
        .unwrap();
        let (member_id, member) = create_test_user_and_token(
            &state,
            "user@example.test",
            "Member",
            Role::Member,
            &["design"],
            &[],
        )
        .unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let app = org_server::build_app(state.clone());
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        Self {
            state,
            base,
            client: Client::new(),
            owner,
            member,
            member_id,
        }
    }

    async fn delete(&self, token: &str) -> StatusCode {
        self.client
            .delete(format!("{}/v1/me", self.base))
            .bearer_auth(token)
            .send()
            .await
            .unwrap()
            .status()
    }

    async fn profile(&self, token: &str) -> StatusCode {
        self.client
            .get(format!("{}/v1/me", self.base))
            .bearer_auth(token)
            .send()
            .await
            .unwrap()
            .status()
    }

    async fn post(&self, path: &str, token: &str, payload: Value) -> Value {
        self.client
            .post(format!("{}{path}", self.base))
            .bearer_auth(token)
            .json(&payload)
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json()
            .await
            .unwrap()
    }

    async fn room(&self) -> String {
        self.post(
            "/v1/rooms",
            &self.member,
            json!({"name":"Design","group_slug":"design"}),
        )
        .await["room_id"]
            .as_str()
            .unwrap()
            .to_owned()
    }
}

#[tokio::test]
async fn deletion_removes_personal_records_and_sessions_but_keeps_other_members_and_the_audit_chain(
) {
    let f = Example::new().await;
    let id = &f.member_id;
    let room = f.room().await;
    let path = format!("/v1/rooms/{room}/messages");
    f.post(&path, &f.member, json!({"body":"Member contribution"}))
        .await;
    f.post(&path, &f.owner, json!({"body":"Owner contribution"}))
        .await;
    let (second, refresh) = f.state.db.with_conn(|db| {
        db.execute("INSERT INTO devices (id,user_id,name,created_at) VALUES ('second',?1,'Tablet',0)",[id])?;
        db.execute("INSERT INTO artifacts (id,title,summary,content_type,content,sha256,scope,owner_user_id,created_at)
                    VALUES ('mine','Mine','Example','text/plain','Sample','test','org',?1,0)",[id])?;
        db.execute("INSERT INTO artifact_grants (artifact_id,user_id) VALUES ('mine',?1)",[id])?;
        db.execute("INSERT INTO managed_hosts (id,org_id,user_id,host_name,host_url,created_at_ms,updated_at_ms)
                    VALUES ('assigned','example',?1,'Work','https://example.test',0,0)",[id])?;
        db.execute("INSERT INTO invites (id,code_hash,email,display_name,role,expires_at,created_at)
                    VALUES ('invite','used-example','USER@example.test','Member','member',1,0)",[])?;
        db.execute("INSERT INTO device_auth_sessions (device_code,user_code,host_name,mode,status,approved_by_user_id,expires_at,created_at)
                    VALUES ('device','code','Test','personal','approved',?1,1,0)",[id])?;
        issue_device_tokens(db,id,"second")
    }).unwrap();
    assert_eq!(f.profile(&second).await, StatusCode::OK);
    assert_eq!(f.delete(&f.member).await, StatusCode::NO_CONTENT);
    assert_eq!(f.profile(&f.owner).await, StatusCode::OK);
    assert_eq!(f.profile(&second).await, StatusCode::UNAUTHORIZED);
    assert_eq!(f.delete(&f.member).await, StatusCode::UNAUTHORIZED);
    let refresh = f
        .client
        .post(format!("{}/v1/auth/refresh", f.base))
        .json(&json!({"refresh_token":refresh}))
        .send()
        .await
        .unwrap();
    assert!(refresh.status().is_client_error());
    let history: Value = f
        .client
        .get(format!("{}/v1/rooms/{room}/history", f.base))
        .bearer_auth(&f.owner)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(history["messages"].as_array().unwrap().len(), 1);
    assert_eq!(history["messages"][0]["body"], "Owner contribution");
    f.state
        .db
        .with_conn(|db| {
            for (table, column) in [
                ("users", "id"),
                ("tokens", "user_id"),
                ("devices", "user_id"),
                ("room_members", "user_id"),
                ("group_members", "user_id"),
                ("room_messages", "from_user_id"),
                ("artifact_grants", "user_id"),
                ("artifacts", "owner_user_id"),
                ("managed_hosts", "user_id"),
                ("device_auth_sessions", "approved_by_user_id"),
            ] {
                let count: i64 = db.query_row(
                    &format!("SELECT COUNT(*) FROM {table} WHERE {column}=?1"),
                    [id],
                    |r| r.get(0),
                )?;
                assert_eq!(count, 0, "{table}");
            }
            assert_eq!(
                db.query_row("SELECT COUNT(*) FROM invites", [], |row| row
                    .get::<_, i64>(0))?,
                0
            );
            assert!(verify_audit_chain(db)?.0);
            Ok(())
        })
        .unwrap();
}

#[tokio::test]
async fn a_last_owner_cannot_orphan_other_members() {
    let f = Example::new().await;
    assert_eq!(f.delete(&f.owner).await, StatusCode::CONFLICT);
    assert_eq!(f.profile(&f.owner).await, StatusCode::OK);
    assert_eq!(f.profile(&f.member).await, StatusCode::OK);
}

#[tokio::test]
async fn an_audit_failure_keeps_the_account_and_contributions() {
    let f = Example::new().await;
    let room = f.room().await;
    f.post(
        &format!("/v1/rooms/{room}/messages"),
        &f.member,
        json!({"body":"Keep"}),
    )
    .await;
    f.state
        .db
        .with_conn(|db| {
            db.execute_batch(
                "CREATE TEMP TRIGGER fail_account_audit BEFORE INSERT ON audit_log
                          BEGIN SELECT RAISE(ABORT,'write unavailable'); END;",
            )?;
            Ok(())
        })
        .unwrap();
    assert!(f.delete(&f.member).await.is_server_error());
    assert_eq!(f.profile(&f.member).await, StatusCode::OK);
    f.state
        .db
        .with_conn(|db| {
            assert_eq!(
                db.query_row("SELECT body FROM room_messages", [], |row| row
                    .get::<_, String>(0))?,
                "Keep"
            );
            Ok(())
        })
        .unwrap();
}

#[tokio::test]
async fn the_removed_member_loses_the_live_subscription_without_interrupting_another_reader() {
    let f = Example::new().await;
    let room = f.room().await;
    let url = format!("{}/v1/rooms/{room}/events", f.base);
    let mut gone = f
        .client
        .get(&url)
        .bearer_auth(&f.member)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
    let mut stays = f
        .client
        .get(&url)
        .bearer_auth(&f.owner)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
    assert_eq!(f.delete(&f.member).await, StatusCode::NO_CONTENT);
    let wait = std::time::Duration::from_secs(2);
    assert!(tokio::time::timeout(wait, gone.chunk())
        .await
        .unwrap()
        .unwrap()
        .is_none());
    f.post(
        &format!("/v1/rooms/{room}/messages"),
        &f.owner,
        json!({"body":"Remaining member"}),
    )
    .await;
    let next = tokio::time::timeout(wait, stays.chunk())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(String::from_utf8_lossy(&next).contains("Remaining member"));
}

#[tokio::test]
async fn concurrent_requests_record_one_deletion_and_leave_the_successor_in_charge() {
    let f = Example::new().await;
    let (_, successor) = create_test_user_and_token(
        &f.state,
        "next@example.test",
        "Successor",
        Role::OrgOwner,
        &[],
        &[],
    )
    .unwrap();
    let (a, b) = tokio::join!(f.delete(&f.owner), f.delete(&f.owner));
    let mut results = [a.as_u16(), b.as_u16()];
    results.sort_unstable();
    assert_eq!(results, [204, 401]);
    assert_eq!(f.profile(&successor).await, StatusCode::OK);
    assert_eq!(f.profile(&f.member).await, StatusCode::OK);
    f.state
        .db
        .with_conn(|db| {
            let count: i64 = db.query_row(
                "SELECT COUNT(*) FROM audit_log WHERE action = 'account.delete'",
                [],
                |r| r.get(0),
            )?;
            assert_eq!(count, 1);
            assert!(verify_audit_chain(db)?.0);
            Ok(())
        })
        .unwrap();
}

#[tokio::test]
async fn shared_work_survives_but_the_departing_members_turns_are_removed() {
    let f = Example::new().await;
    let id = &f.member_id;
    f.state.db.with_conn(|db| {
        db.execute(
            "INSERT INTO routing_policies (scope,policy_json,updated_by,updated_at_ms)
             VALUES ('group:design','{}',?1,0)", [id],
        )?;
        db.execute(
            "INSERT INTO shared_agents (id,name,group_slug,mode,summary,created_by,created_at)
             VALUES ('agent','Shared','design','clean_handoff','Team work',?1,0)", [id],
        )?;
        db.execute(
            "INSERT INTO agent_turns (id,agent_id,from_user_id,from_display_name,body,attributed_prompt,ts_ms)
             SELECT id,'agent',id,display_name,'Test','Test',0 FROM users", [],
        )?;
        db.execute(
            "INSERT INTO mcp_servers (id,name,transport,scope,policy,auth_mode,created_by,created_at)
             VALUES ('server','Example','http','org','optional','none',?1,0)", [id],
        )?;
        db.execute(
            "INSERT INTO mcp_approvals (id,server_id,tool_name,arguments_json,requested_by_user_id,status,resolved_by_user_id,created_at)
             SELECT id,'server','report','{}',id,'approved',?1,0 FROM users", [id],
        )?;
        db.execute(
            "INSERT INTO managed_hosts (id,org_id,group_slug,host_name,host_url,created_at_ms,updated_at_ms)
             VALUES ('team','example','design','Design','https://design.example.test',0,0)", [],
        )?;
        Ok(())
    }).unwrap();
    assert_eq!(f.delete(&f.member).await, StatusCode::NO_CONTENT);
    f.state
        .db
        .with_conn(|db| {
            assert_eq!(
                db.query_row("SELECT created_by FROM shared_agents", [], |r| r
                    .get::<_, String>(0))?,
                ""
            );
            let kept: Vec<String> = db
                .prepare("SELECT from_display_name FROM agent_turns")?
                .query_map([], |r| r.get(0))?
                .collect::<Result<_, _>>()?;
            assert_eq!(kept, ["Owner"]);
            for sql in [
                "SELECT COUNT(*) FROM routing_policies WHERE updated_by IS NULL",
                "SELECT COUNT(*) FROM mcp_servers WHERE created_by IS NULL",
                "SELECT COUNT(*) FROM mcp_approvals WHERE resolved_by_user_id IS NULL",
                "SELECT COUNT(*) FROM managed_hosts WHERE group_slug = 'design'",
            ] {
                assert_eq!(db.query_row(sql, [], |r| r.get::<_, i64>(0))?, 1);
            }
            Ok(())
        })
        .unwrap();
}
