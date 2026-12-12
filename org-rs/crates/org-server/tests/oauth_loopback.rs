//! Real TCP listeners and a temporary on-disk Org. No production credentials.
use org_core::{create_test_user_and_token, AppState, Role};
use std::process::Command;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn oauth_loopback() {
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
        .args(["-B", "../../../tests/oauth_loopback.py", "org"])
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
