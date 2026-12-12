//! Real TCP listeners and a temporary on-disk Org. No production credentials.
use org_core::{create_test_user_and_token, AppState, Role};
use std::process::Command;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn oauth_loopback() {
    run("../../../tests/oauth_loopback.py").await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires matching Host and shim binaries in server-rs/target/debug"]
async fn managed_connector_loopback() {
    run("../../../tests/oauth_managed.py").await
}

async fn run(script: &str) {
    let dir = std::env::temp_dir().join(format!("org-{}", uuid::Uuid::new_v4()));
    let (state, _) = AppState::open(&dir, Some("Fixture"), None).unwrap();
    let state = state.with_test_loopback_outbound();
    let (_, admin) = create_test_user_and_token(
        &state,
        "admin@example.test",
        "Admin",
        Role::OrgOwner,
        &[],
        &[],
    )
    .unwrap();
    let (id, member) = create_test_user_and_token(
        &state,
        "member@example.test",
        "Member",
        Role::Member,
        &[],
        &[],
    )
    .unwrap();
    let app = org_server::build_app(state);
    let socket = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", socket.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(socket, app).await.unwrap() });
    let result = Command::new("python3")
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .args(["-B", script, "org"])
        .env("TEST_ORG_DIR", &dir)
        .env("POD_ORG_URL", url)
        .env("POD_ORG_TOKEN", admin)
        .env("TEST_MEMBER_TOKEN", member)
        .env("TEST_MEMBER_ID", id)
        .status();
    server.abort();
    std::fs::remove_dir_all(dir).unwrap();
    assert!(result.unwrap().success());
}

#[tokio::test]
async fn shared_hosts_cannot_use_an_individuals_connector_grants() {
    let state = AppState::new_in_memory("members").unwrap();
    let (id, device) =
        create_test_user_and_token(&state, "one@example.test", "One", Role::Member, &[], &[])
            .unwrap();
    let (other, other_device) =
        create_test_user_and_token(&state, "two@example.test", "Two", Role::Member, &[], &[])
            .unwrap();
    let token = org_core::random_token_hex(32);
    state.db.write(|db|{
        db.execute("INSERT INTO managed_hosts(id,org_id,host_name,host_url,created_at_ms,updated_at_ms)
            VALUES('shared',?,'shared','https://shared.example.test',0,0)",[&state.org_id])?;
        db.execute("INSERT INTO tokens(token_hash,kind,user_id,host_id,revoked,used,expires_at,created_at)
            VALUES(?,'host',?,'shared',0,0,?,0)",(org_core::sha256_hex(token.as_bytes()),&id,org_core::now_ms()+60000))?;
        Ok(())
    }).unwrap();
    let app = org_server::build_app(state.clone());
    let socket = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/v1/connectors", socket.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(socket, app).await.unwrap() });
    let http = reqwest::Client::new();
    let forwarded = |token: &str, who: &str| {
        http.get(&url)
            .bearer_auth(token)
            .header("x-pod-connector-user", who)
            .header("x-pod-connector-agent", "alpha")
            .header("x-pod-connector-session", "first")
    };
    for user in [&id, &other] {
        assert_eq!(forwarded(&token, user).send().await.unwrap().status(), 403);
    }
    for bearer in [&device, &other_device] {
        assert_eq!(
            http.get(&url)
                .bearer_auth(bearer)
                .send()
                .await
                .unwrap()
                .status(),
            200
        );
    }
    // Assignment changes retire every existing Host credential. Verify that
    // even the old member's own bearer stays revoked after reassignment.
    let personal = org_core::random_token_hex(32);
    state
        .db
        .write(|db| {
            db.execute(
                "UPDATE managed_hosts SET user_id=? WHERE id='shared'",
                [&id],
            )?;
            db.execute(
            "INSERT INTO tokens(token_hash,kind,user_id,host_id,revoked,used,expires_at,created_at)
             VALUES(?,'host',?,'shared',0,0,?,0)",
            (org_core::sha256_hex(personal.as_bytes()), &id, org_core::now_ms() + 60_000),
        )?;
            Ok(())
        })
        .unwrap();
    assert_eq!(forwarded(&token, &id).send().await.unwrap().status(), 401);
    assert_eq!(
        forwarded(&personal, &id).send().await.unwrap().status(),
        200
    );
    assert_eq!(
        forwarded(&personal, &other).send().await.unwrap().status(),
        403
    );
    assert_eq!(
        http.get(&url)
            .bearer_auth(&personal)
            .send()
            .await
            .unwrap()
            .status(),
        403
    );
    server.abort();
}
