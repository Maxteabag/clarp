use super::*;

#[tokio::test]
async fn lifecycle_persists_without_disclosing_or_reissuing_codes() {
    let disk = Disk::new();
    let s = disk.open().await;
    let (_, owner) = s.account("owner", Role::OrgOwner);
    let (_, admin) = s.account("admin", Role::OrgAdmin);
    let invite = s
        .invite(&admin, "new", "group_admin", &["zeta", "alpha"])
        .await;
    let code = invite["code"].as_str().unwrap();
    assert_eq!(invite.as_object().unwrap().len(), 3);
    assert_eq!(
        invite["join_url"],
        format!("pod://org-join?org_id={}&code={code}", s.state.org_id)
    );
    let other = s.invite(&owner, "other", "member", &[]).await;
    let expired = s
        .expect(
            Method::POST,
            "/v1/invites",
            &admin,
            json!({"email":"expired@example.test","display_name":"Expired","ttl_seconds":0}),
            201,
        )
        .await;
    let rows = s.list("invites", &owner).await;
    assert_eq!(rows.len(), 3);
    assert_eq!(rows, s.list("invites", &admin).await);
    let row = find(&rows, &invite["invite_id"]);
    assert_eq!(row.as_object().unwrap().len(), 7);
    assert_eq!(row["email"], "new@example.test");
    assert_eq!(row["display_name"], "new");
    assert_eq!(row["role"], "group_admin");
    assert_eq!(row["groups"], json!(["zeta", "alpha"]));
    assert!(row["expires_at"].as_i64().unwrap() > org_core::now_ms());
    assert_eq!(row["status"], "pending");
    let text = serde_json::to_string(&rows).unwrap();
    for secret in [
        code,
        &org_core::sha256_hex(code.as_bytes()),
        "code_hash",
        "join_url",
    ] {
        assert!(!text.contains(secret));
    }
    assert_eq!(find(&rows, &expired["invite_id"])["status"], "expired");
    s.join(&expired, 410).await;
    s.expect(
        Method::DELETE,
        &invite_path(&expired),
        &owner,
        Value::Null,
        410,
    )
    .await;
    for _ in 0..2 {
        let response = s
            .expect(
                Method::DELETE,
                &invite_path(&other),
                &admin,
                Value::Null,
                204,
            )
            .await;
        assert!(response.is_null());
    }
    drop(s);
    let s = disk.open().await;
    s.join(&other, 410).await;
    let accept = s.join(&invite, 200).await;
    assert_eq!(accept["user"]["role"], "group_admin");
    assert_eq!(accept["user"]["groups"], json!(["alpha", "zeta"]));
    assert_eq!(accept["user"]["admin_groups"], json!(["alpha", "zeta"]));
    s.sql("UPDATE invites SET expires_at = 0 WHERE used = 1 OR revoked = 1");
    drop(s);
    let s = disk.open().await;
    s.join(&invite, 409).await;
    s.expect(
        Method::DELETE,
        &invite_path(&invite),
        &owner,
        Value::Null,
        409,
    )
    .await;
    s.expect(
        Method::DELETE,
        "/v1/invites/missing",
        &owner,
        Value::Null,
        404,
    )
    .await;
    let rows = s.list("invites", &admin).await;
    assert_eq!(find(&rows, &invite["invite_id"])["status"], "accepted");
    assert_eq!(find(&rows, &other["invite_id"])["status"], "revoked");
    assert_eq!(
        s.count("SELECT count(*) FROM audit_log WHERE action = 'auth.invite_revoke'"),
        1
    );
    s.audit();
}

#[tokio::test]
async fn migrates_original_invite_schema_and_retains_terminal_history() {
    let disk = Disk::new();
    let s = disk.open().await;
    let (id, owner) = s.account("owner", Role::OrgOwner);
    drop(s);
    {
        // Build the pre-migration layout and rows with no lifecycle columns.
        let c = rusqlite::Connection::open(disk.0.join("org.db")).unwrap();
        c.execute_batch("DROP TABLE invites;
            CREATE TABLE invites (
              id TEXT PRIMARY KEY, code_hash TEXT NOT NULL UNIQUE, email TEXT NOT NULL,
              display_name TEXT NOT NULL, role TEXT NOT NULL, groups_json TEXT NOT NULL DEFAULT '[]',
              room_ids_json TEXT NOT NULL DEFAULT '[]', expires_at INTEGER NOT NULL,
              used INTEGER NOT NULL DEFAULT 0, created_by TEXT, created_at INTEGER NOT NULL
            );").unwrap();
        for (name, used, ttl) in [
            ("accepted", 1, 0),
            ("expired", 0, 0),
            ("pending", 0, 60000),
            ("owner", 0, 60000),
        ] {
            let now = org_core::now_ms();
            c.execute("INSERT INTO invites (id,code_hash,email,display_name,role,groups_json,expires_at,used,created_by,created_at)
                       VALUES (?1,?2,?3,?1,'member','[\"team\"]',?4,?5,?6,?7)",
                      rusqlite::params![name,org_core::sha256_hex(name.as_bytes()),format!("{name}@example.test"),now+ttl,used,id,now]).unwrap();
        }
    }
    let s = disk.open().await;
    let rows = s.list("invites", &owner).await;
    for name in ["accepted", "expired", "pending"] {
        assert_eq!(find(&rows, &json!(name))["status"], name);
    }
    assert_eq!(find(&rows, &json!("owner"))["status"], "revoked");
    let user = s.join(&json!({"code":"pending"}), 200).await;
    assert_eq!(user["user"]["groups"], json!(["team"]));
    drop(s);
    let s = disk.open().await;
    s.join(&json!({"code":"pending"}), 409).await;
    s.join(&json!({"code":"accepted"}), 409).await;
    s.join(&json!({"code":"expired"}), 410).await;
    assert_eq!(s.count("SELECT count(*) FROM invites WHERE used = 1"), 2);
}

#[tokio::test]
async fn stale_codes_cannot_create_devices_after_role_or_identity_changes() {
    let s = Server::memory().await;
    let (_, owner) = s.account("owner", Role::OrgOwner);
    let (admin_id, admin) = s.account("admin", Role::OrgAdmin);
    let (id, _) = s.account("target", Role::Member);
    let elevated = s.invite(&admin, "target", "member", &[]).await;
    s.patch(&owner, &id, json!({"role":"org_owner"}), 200).await;
    s.join(&elevated, 403).await;
    s.patch(&owner, &id, json!({"role":"member"}), 200).await;
    s.join(&elevated, 410).await;
    let revoked = s.invite(&admin, "next", "org_admin", &[]).await;
    s.patch(&owner, &admin_id, json!({"role":"member"}), 200)
        .await;
    s.patch(&owner, &admin_id, json!({"role":"org_admin"}), 200)
        .await;
    s.join(&revoked, 410).await;
    let superseded = s.invite(&admin, "duplicate", "org_admin", &[]).await;
    let current = s.invite(&owner, "DUPLICATE", "member", &[]).await;
    s.join(&superseded, 410).await;
    assert_eq!(s.join(&current, 200).await["user"]["role"], "member");
    let stale = s.invite(&admin, "provision", "member", &[]).await;
    let scim = s.scim(&owner).await;
    s.expect(
        Method::POST,
        "/scim/v2/Users",
        &scim,
        json!({"userName":"PROVISION@example.test"}),
        201,
    )
    .await;
    s.join(&stale, 410).await;
    assert_eq!(s.count("SELECT count(*) FROM devices"), 4);
    s.audit();
}

#[tokio::test]
async fn failing_audit_rolls_back_every_join_patch_and_revocation_side_effect() {
    let s = Server::memory().await;
    let (_, owner) = s.account("owner", Role::OrgOwner);
    let (id, member) = s.account("member", Role::Member);
    let invite = s.invite(&owner, "example", "group_admin", &["team"]).await;
    let bound = s.invite(&owner, "member", "member", &[]).await;
    let revision = s.state.current_policy_revision().unwrap();
    s.sql("CREATE TRIGGER reject_audit BEFORE INSERT ON audit_log BEGIN SELECT RAISE(ABORT,'test'); END;");
    s.join(&invite, 500).await;
    s.expect(
        Method::DELETE,
        &invite_path(&invite),
        &owner,
        Value::Null,
        500,
    )
    .await;
    s.patch(&owner, &id, json!({"role":"org_admin","active":false}), 500)
        .await;
    s.expect(
        Method::POST,
        "/v1/invites",
        &owner,
        json!({"email":"member@example.test","display_name":"Replacement"}),
        500,
    )
    .await;
    assert_eq!(s.state.current_policy_revision().unwrap(), revision);
    assert_eq!(s.count("SELECT count(*) FROM users"), 2);
    assert_eq!(s.count("SELECT count(*) FROM devices WHERE revoked=0"), 2);
    assert_eq!(s.count("SELECT count(*) FROM tokens WHERE revoked=0"), 4);
    assert_eq!(s.count("SELECT count(*) FROM groups"), 0);
    assert_eq!(
        s.count("SELECT count(*) FROM invites WHERE used=0 AND revoked=0"),
        2
    );
    let me = s
        .expect(Method::GET, "/v1/me", &member, Value::Null, 200)
        .await;
    assert_eq!(me["role"], "member");
    s.sql("DROP TRIGGER reject_audit;");
    s.join(&invite, 200).await;
    s.join(&bound, 200).await;
    s.audit();
}
