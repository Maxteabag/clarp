use super::*;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn competing_owner_changes_across_servers_leave_one_active_owner() {
    let disk = Disk::new();
    let a = disk.open().await;
    let (id, first) = a.account("first", Role::OrgOwner);
    let (uid, second) = a.account("second", Role::Member);
    a.patch(&first, &uid, json!({"role":"org_owner"}), 200)
        .await;
    let b = disk.open().await;
    let path_a = format!("/v1/users/{id}");
    let path_b = format!("/v1/users/{uid}");
    let (left, right) = tokio::join!(
        a.request(Method::PATCH, &path_a, &first, json!({"active":false})),
        b.request(Method::PATCH, &path_b, &second, json!({"role":"member"}))
    );
    let mut statuses = [left.0.as_u16(), right.0.as_u16()];
    statuses.sort();
    assert_eq!(statuses, [200, 409]);
    assert_eq!(
        a.count("SELECT count(*) FROM users WHERE role='org_owner' AND active=1"),
        1
    );
    assert_eq!(
        b.count("SELECT count(*) FROM audit_log WHERE action='user.patch'"),
        2
    );
    b.audit();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn one_winner_for_redemption_replay_and_revoke() {
    let disk = Disk::new();
    let a = disk.open().await;
    let (_, owner) = a.account("owner", Role::OrgOwner);
    let b = disk.open().await;
    let invite = a.invite(&owner, "single", "member", &["team"]).await;
    let (left, right) = tokio::join!(
        a.request(Method::POST, "/v1/auth/join", "", join_body(&invite)),
        b.request(Method::POST, "/v1/auth/join", "", join_body(&invite))
    );
    let mut statuses = [left.0.as_u16(), right.0.as_u16()];
    statuses.sort();
    assert_eq!(statuses, [200, 409]);
    let invite = a.invite(&owner, "race", "member", &["team"]).await;
    let path = invite_path(&invite);
    let (join, delete) = tokio::join!(
        a.request(Method::POST, "/v1/auth/join", "", join_body(&invite)),
        b.request(Method::DELETE, &path, &owner, Value::Null)
    );
    let (expected, devices) = match (join.0.as_u16(), delete.0.as_u16()) {
        (200, 409) => ("accepted", 3),
        (410, 204) => ("revoked", 2),
        outcome => panic!("unexpected lifecycle outcome: {outcome:?}"),
    };
    let list = b.list("invites", &owner).await;
    assert_eq!(find(&list, &invite["invite_id"])["status"], expected);
    assert_eq!(a.count("SELECT count(*) FROM devices"), devices);
    assert_eq!(a.count("SELECT count(*) FROM tokens"), 2 * devices);
    assert_eq!(
        a.count(
            "SELECT count(*) FROM audit_log WHERE action IN ('auth.join','auth.invite_revoke')"
        ),
        2
    );
    a.audit();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn refresh_racing_disable_cannot_restore_access() {
    let disk = Disk::new();
    let a = disk.open().await;
    let (_, owner) = a.account("owner", Role::OrgOwner);
    let b = disk.open().await;
    let invite = a.invite(&owner, "race", "member", &[]).await;
    let join = a.join(&invite, 200).await;
    let id = join["user"]["id"].as_str().unwrap();
    let (refresh, _) = tokio::join!(
        a.request(
            Method::POST,
            "/v1/auth/refresh",
            "",
            json!({"refresh_token":join["refresh_token"]})
        ),
        b.patch(&owner, id, json!({"active":false}), 200),
    );
    a.patch(&owner, id, json!({"active":true}), 200).await;
    assert!(matches!(refresh.0.as_u16(), 200 | 401));
    if refresh.0 == StatusCode::OK {
        b.expect(
            Method::GET,
            "/v1/me",
            refresh.1["access_token"].as_str().unwrap(),
            Value::Null,
            401,
        )
        .await;
        b.expect(
            Method::POST,
            "/v1/auth/refresh",
            "",
            json!({"refresh_token":refresh.1["refresh_token"]}),
            401,
        )
        .await;
    }
    assert_eq!(b.count("SELECT count(*) FROM tokens WHERE revoked=0"), 2);
    b.audit();
}

#[tokio::test]
async fn revoked_authority_while_reading_a_request_body_is_rechecked() {
    let s = Server::memory().await;
    let (_, owner) = s.account("owner", Role::OrgOwner);
    let (admin_id, admin) = s.account("admin", Role::OrgAdmin);
    let (target, _) = s.account("member", Role::Member);
    let mut stream = tokio::net::TcpStream::connect(s.base.trim_start_matches("http://"))
        .await
        .unwrap();
    let body = r#"{"role":"org_admin"}"#;
    // 100 Continue confirms the handler has started reading the body.
    let header = format!("PATCH /v1/users/{target} HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer {admin}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nExpect: 100-continue\r\nConnection: close\r\n\r\n",body.len());
    stream.write_all(header.as_bytes()).await.unwrap();
    let mut interim = [0u8; 25];
    stream.read_exact(&mut interim).await.unwrap();
    assert_eq!(&interim, b"HTTP/1.1 100 Continue\r\n\r\n");
    s.patch(&owner, &admin_id, json!({"role":"member"}), 200)
        .await;
    stream.write_all(body.as_bytes()).await.unwrap();
    let mut response = String::new();
    stream.read_to_string(&mut response).await.unwrap();
    assert!(response.starts_with("HTTP/1.1 403"));
    assert_eq!(
        s.count("SELECT count(*) FROM users WHERE role='org_admin'"),
        0
    );
    s.audit();
}
