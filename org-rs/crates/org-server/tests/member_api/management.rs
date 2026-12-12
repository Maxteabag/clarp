use super::*;

async fn authorize_host(s: &Server, token: &str) -> (String, Value) {
    let start = s
        .expect(
            Method::POST,
            "/v1/auth/device/start",
            "",
            json!({"host_name":"test"}),
            200,
        )
        .await;
    s.expect(
        Method::POST,
        "/v1/auth/device/approve",
        token,
        json!({"user_code":start["user_code"]}),
        200,
    )
    .await;
    let body = json!({"device_code":start["device_code"]});
    let poll = s
        .expect(Method::POST, "/v1/auth/device/poll", "", body.clone(), 200)
        .await;
    (poll["host_token"].as_str().unwrap().to_string(), body)
}

#[tokio::test]
async fn only_signed_in_admins_manage_invites_and_see_the_full_directory() {
    let s = Server::memory().await;
    let (owner_id, owner) = s.account("owner", Role::OrgOwner);
    let (_, admin) = s.account("admin", Role::OrgAdmin);
    let (id, member) = s.account("member", Role::Member);
    let (_, group) = s.account("group", Role::GroupAdmin);
    let (_, guest) = s.account("guest", Role::ExternalGuest);
    let (host, _) = authorize_host(&s, &owner).await;
    let (disabled, _) = s.account("disabled", Role::Member);
    s.patch(&admin, &disabled, json!({"active":false}), 200)
        .await;
    let invite = s.invite(&admin, "new", "member", &[]).await;
    let runner = s
        .expect(
            Method::POST,
            "/v1/runners",
            &owner,
            json!({"name":"runner"}),
            201,
        )
        .await;
    let enrolled = s
        .expect(
            Method::POST,
            "/v1/runners/enroll",
            "",
            json!({"enrollment_token":runner["enrollment_token"]}),
            200,
        )
        .await;
    let runner = enrolled["host_token"].as_str().unwrap();
    for token in [&member[..], &group, &guest, &host, runner, ""] {
        let status = if token.is_empty() { 401 } else { 403 };
        s.expect(Method::GET, "/v1/invites", token, Value::Null, status)
            .await;
        s.expect(
            Method::POST,
            "/v1/invites",
            token,
            json!({"email":"other@example.test","display_name":"Other"}),
            status,
        )
        .await;
        s.expect(
            Method::DELETE,
            &invite_path(&invite),
            token,
            Value::Null,
            status,
        )
        .await;
        s.patch(token, &id, json!({"role":"org_admin"}), status)
            .await;
        if token == guest || token.is_empty() {
            s.expect(Method::GET, "/v1/users", token, Value::Null, status)
                .await;
        } else {
            let users = s.list("users", token).await;
            assert_eq!(users.len(), 5);
            for row in users {
                assert_eq!(row.as_object().unwrap().len(), 5);
                for field in ["id", "email", "display_name", "role", "active"] {
                    assert!(row.get(field).is_some());
                }
                assert_eq!(row["active"], true);
            }
        }
    }
    for token in [&admin, &owner] {
        let users = s.list("users", token).await;
        assert_eq!(users.len(), 6);
        let row = find(&users, &json!(disabled));
        assert_eq!(row["active"], false);
        assert_eq!(row["groups"], json!([]));
        assert!(row["created_at"].as_i64().unwrap() > 0);
        assert_eq!(row.get("managed_host_id"), Some(&Value::Null));
        assert_eq!(row.get("managed_host_name"), Some(&Value::Null));
        assert_eq!(row.as_object().unwrap().len(), 9);
        for body in [
            json!({"role":"org_owner"}),
            json!({"role":"bad"}),
            json!({"groups":[""]}),
            json!({"ttl_seconds":i64::MAX}),
            json!({"role":"external_guest","groups":["private"]}),
        ] {
            let mut req = body;
            req["email"] = json!("example@example.test");
            req["display_name"] = json!("Example");
            s.expect(Method::POST, "/v1/invites", token, req, 400).await;
        }
        s.expect(
            Method::POST,
            "/v1/invites",
            token,
            json!({"email":" OWNER@example.test ","display_name":"Owner"}),
            403,
        )
        .await;
    }
    s.patch(&admin, &id, json!({"role":"org_owner"}), 403).await;
    s.patch(&admin, &owner_id, json!({"active":false}), 403)
        .await;
    s.patch(&admin, &owner_id, json!({"role":"member"}), 403)
        .await;
    s.patch(&owner, &id, json!({}), 400).await;
    s.patch(&owner, &id, json!({"role":"bad","active":false}), 400)
        .await;
    s.patch(&owner, &id, json!({"group":"a"}), 422).await;
    s.patch(&owner, "missing", json!({"active":true}), 404)
        .await;
    s.expect(
        Method::POST,
        "/v1/users",
        &admin,
        json!({"role":"org_owner"}),
        405,
    )
    .await;
    assert_eq!(s.count("SELECT count(*) FROM invites"), 1);
    s.join(&invite, 200).await;
}

#[tokio::test]
async fn ownership_and_scoped_group_privileges_follow_transitions() {
    let s = Server::memory().await;
    let (oid, owner) = s.account("owner", Role::OrgOwner);
    let (_, admin) = s.account("admin", Role::OrgAdmin);
    let invite = s.invite(&admin, "team", "group_admin", &["example"]).await;
    let join = s.join(&invite, 200).await;
    let id = join["user"]["id"].as_str().unwrap();
    let user = join["access_token"].as_str().unwrap();
    let path = "/v1/groups/example/members";
    for actor in [&admin[..], user] {
        s.expect(
            Method::POST,
            path,
            actor,
            json!({"user_id":oid,"is_group_admin":true}),
            403,
        )
        .await;
    }
    let scim = s.scim(&owner).await;
    s.expect(
        Method::POST,
        "/scim/v2/Users",
        &scim,
        json!({"userName":"OWNER@example.test"}),
        409,
    )
    .await;
    s.expect(
        Method::POST,
        "/scim/v2/Groups",
        &scim,
        json!({"displayName":"Bad","members":[{"value":oid}]}),
        403,
    )
    .await;
    assert_eq!(s.count("SELECT count(*) FROM groups"), 1);
    s.expect(Method::POST, path, &owner, json!({"user_id":oid}), 200)
        .await;
    s.expect(
        Method::PATCH,
        "/scim/v2/Groups/example",
        &scim,
        json!({"Operations":[{"op":"replace","path":"members","value":[]}]}),
        403,
    )
    .await;
    s.expect(
        Method::PATCH,
        "/scim/v2/Groups/example",
        &scim,
        json!({"remove_members":[id,oid]}),
        403,
    )
    .await;
    assert_eq!(s.count("SELECT count(*) FROM group_members"), 2);
    s.patch(&admin, id, json!({"role":"member"}), 200).await;
    s.expect(
        Method::POST,
        path,
        user,
        json!({"user_id":id,"is_group_admin":true}),
        403,
    )
    .await;
    let me = s
        .expect(Method::GET, "/v1/me", user, Value::Null, 200)
        .await;
    assert_eq!(me["admin_groups"], json!([]));
    let guest = s
        .patch(&admin, id, json!({"role":"external_guest"}), 200)
        .await;
    assert_eq!(guest["user"]["groups"], json!([]));
    s.expect(Method::GET, "/v1/users", user, Value::Null, 403)
        .await;
    s.expect(
        Method::PATCH,
        "/scim/v2/Groups/example",
        &scim,
        json!({"add_members":[id]}),
        400,
    )
    .await;
    s.patch(
        &owner,
        &oid,
        json!({"role":"org_admin","active":false}),
        409,
    )
    .await;
    s.patch(&owner, id, json!({"role":"org_owner"}), 200).await;
    s.expect(
        Method::PATCH,
        &format!("/scim/v2/Users/{id}"),
        &scim,
        json!({"active":false}),
        403,
    )
    .await;
    s.patch(user, &oid, json!({"role":"org_admin"}), 200).await;
    s.patch(&owner, id, json!({"active":false}), 403).await;
    s.patch(user, id, json!({"active":false}), 409).await;
    assert_eq!(
        s.count("SELECT count(*) FROM users WHERE active = 1 AND role = 'org_owner'"),
        1
    );
    assert!(s
        .state
        .db
        .write(|c| Ok(c.execute("DELETE FROM users WHERE id=?1", [id])?))
        .is_err());
    s.audit();
}

#[tokio::test]
async fn disabled_sessions_and_invites_stay_dead_after_reactivation() {
    let s = Server::memory().await;
    let (_, owner) = s.account("owner", Role::OrgOwner);
    let scim = s.scim(&owner).await;
    for name in ["console", "scim"] {
        let invite = s.invite(&owner, name, "member", &[]).await;
        let join = s.join(&invite, 200).await;
        let id = join["user"]["id"].as_str().unwrap();
        let access = join["access_token"].as_str().unwrap();
        let refresh = json!({"refresh_token":join["refresh_token"]});
        let (host, poll) = authorize_host(&s, access).await;
        let stale = s.invite(&owner, name, "member", &[]).await;
        if name == "scim" {
            s.expect(
                Method::PATCH,
                &format!("/scim/v2/Users/{id}"),
                &scim,
                json!({"Operations":[{"op":"replace","value":{"active":false}}]}),
                200,
            )
            .await;
        } else {
            s.patch(&owner, id, json!({"active":false}), 200).await;
        }
        for active in [false, true] {
            if active {
                s.patch(&owner, id, json!({"active":true}), 200).await;
            }
            for token in [access, &host] {
                s.expect(Method::GET, "/v1/me", token, Value::Null, 401)
                    .await;
            }
            s.expect(Method::POST, "/v1/auth/refresh", "", refresh.clone(), 401)
                .await;
            s.expect(Method::POST, "/v1/auth/device/poll", "", poll.clone(), 404)
                .await;
            s.join(&stale, if active { 410 } else { 403 }).await;
        }
    }
    s.audit();
}

#[tokio::test]
async fn host_labels_match_actual_provisioning_and_never_expose_secrets() {
    let s = Server::memory().await;
    let (oid, _owner) = s.account("owner", Role::OrgOwner);
    let (_, admin) = s.account("admin", Role::OrgAdmin);
    let invite = s.invite(&admin, "team", "member", &["zeta", "alpha"]).await;
    let join = s.join(&invite, 200).await;
    let id = join["user"]["id"].as_str().unwrap();
    let user = join["access_token"].as_str().unwrap();
    for (name, target, slug, ts) in [
        ("default", None, None, 100),
        ("later", None, Some("zeta"), 80),
        ("older", None, Some("alpha"), 10),
        ("first", None, Some("alpha"), 20),
        ("direct", Some(id), None, 1),
        ("protected", Some(&oid), None, 5),
    ] {
        s.state.db.write(|c| {
            c.execute("INSERT INTO managed_hosts (id,org_id,user_id,group_slug,host_name,host_url,host_token_enc,created_at_ms,updated_at_ms)
                       VALUES (?1,?2,?3,?4,?5,'https://hidden.example.test',?6,?7,?7)",
              rusqlite::params![name,s.state.org_id,target,slug,format!("{name} label"),s.state.signing_key.seal_secret("test-only-secret")?,ts])?;
            Ok(())
        }).unwrap();
    }
    s.sql(
        "INSERT INTO managed_hosts (id,org_id,host_name,host_url,created_at_ms,updated_at_ms)
           VALUES ('other','other-org','wrong','https://hidden.example.test',999,999)",
    );
    s.expect(
        Method::DELETE,
        "/v1/managed-hosts/protected",
        &admin,
        Value::Null,
        403,
    )
    .await;
    for name in ["direct", "first", "older", "later", "default"] {
        let users = s.list("users", &admin).await;
        let row = find(&users, &json!(id));
        assert_eq!(row["groups"], json!(["alpha", "zeta"]));
        let patch = s.patch(&admin, id, json!({"active":true}), 200).await;
        assert_eq!(&patch["user"], row);
        assert_eq!(row["managed_host_id"], name);
        assert_eq!(row["managed_host_name"], format!("{name} label"));
        let text = serde_json::to_string(&users).unwrap();
        for secret in [
            "hidden.example.test",
            "test-only-secret",
            "token",
            "host_url",
        ] {
            assert!(!text.contains(secret));
        }
        let host = s
            .expect(Method::POST, "/v1/me/host", user, Value::Null, 200)
            .await;
        assert_eq!(host["host_id"], row["managed_host_id"]);
        assert_eq!(host["host_name"], row["managed_host_name"]);
        assert_eq!(host["session_token"], "test-only-secret");
        s.expect(
            Method::DELETE,
            &format!("/v1/managed-hosts/{name}"),
            &admin,
            Value::Null,
            200,
        )
        .await;
    }
    let patch = s.patch(&admin, id, json!({"active":true}), 200).await;
    assert!(patch["user"]["managed_host_id"].is_null());
    s.expect(Method::POST, "/v1/me/host", user, Value::Null, 404)
        .await;
    s.audit();
}

#[tokio::test]
async fn owner_devices_and_admin_enrollment_are_protected() {
    let s = Server::memory().await;
    let owner = s
        .expect(
            Method::POST,
            "/v1/auth/bootstrap",
            "",
            json!({"bootstrap_token":"test-bootstrap-token","email":"owner@example.test",
               "display_name":"Owner","device_name":"Owner device"}),
            200,
        )
        .await;
    let device = format!("/v1/devices/{}", owner["device_id"].as_str().unwrap());
    let token = owner["access_token"].as_str().unwrap();
    let (_, admin) = s.account("admin", Role::OrgAdmin);
    s.expect(Method::DELETE, &device, &admin, Value::Null, 403)
        .await;
    s.expect(
        Method::POST,
        "/v1/invites",
        &admin,
        json!({"email":"admin@example.test","display_name":"Admin"}),
        403,
    )
    .await;
    let (host, _) = authorize_host(&s, token).await;
    s.expect(Method::GET, "/v1/managed-hosts", &host, Value::Null, 403)
        .await;
    s.expect(Method::POST, "/v1/auth/scim/token", &host, Value::Null, 403)
        .await;
    s.expect(Method::DELETE, &device, &host, Value::Null, 403)
        .await;
    let fresh = s.invite(token, "admin", "member", &[]).await;
    assert_eq!(s.join(&fresh, 200).await["user"]["role"], "org_admin");
    s.audit();
}

#[tokio::test]
async fn reopening_preserves_revocation_and_the_other_members_private_usage() {
    let disk = Disk::new();
    let mut server = disk.open().await;
    let (_, owner) = server.account("owner", Role::OrgOwner);
    let mut members = Vec::new();
    for (name, units) in [("departing", 7), ("remaining", 11)] {
        let invite = server.invite(&owner, name, "member", &["shared"]).await;
        let joined = server.join(&invite, 200).await;
        let id = joined["user"]["id"].as_str().unwrap().to_owned();
        let access = joined["access_token"].as_str().unwrap().to_owned();
        let (host, _) = authorize_host(&server, &access).await;
        let row = json!({"user_id":id,"group_slug":"shared","service":"llm",
                         "input_units":units,"output_units":1,"cached_units":0,
                         "cost_usd":0.01,"cost_nok":0.1});
        let mut event = row.clone();
        event["event_id"] = json!(name);
        server
            .expect(Method::POST, "/v1/usage/events", &host, event, 201)
            .await;
        let refresh = joined["refresh_token"].as_str().unwrap().to_owned();
        assert!(!refresh.is_empty());
        members.push((id, access, host, refresh, row));
    }
    let (id, access, host, refresh, former_row) = &members[0];
    let (_, other, other_host, other_refresh, own_row) = &members[1];
    let path = "/v1/usage/summary?window=1d";
    for token in [access, host] {
        let summary = server
            .expect(Method::GET, path, token, Value::Null, 200)
            .await;
        assert_eq!(summary, json!({"rows":[former_row]}));
    }
    server.patch(&owner, id, json!({"active":false}), 200).await;

    // Stop the HTTP listener and reopen the disk state both before and after
    // reactivation. The surviving member is a positive control on each boot.
    for reactivated in [false, true] {
        if reactivated {
            server.patch(&owner, id, json!({"active":true}), 200).await;
        }
        server.task.abort();
        let _ = (&mut server.task).await;
        drop(server);
        server = disk.open().await;
        let users = server.list("users", &owner).await;
        assert_eq!(find(&users, &json!(id))["active"], reactivated);
        let all = server
            .expect(Method::GET, path, &owner, Value::Null, 200)
            .await;
        let rows = all["rows"].as_array().unwrap();
        assert_eq!(rows.len(), 2);
        assert!(rows.contains(former_row) && rows.contains(own_row));
        for token in [access, host] {
            let denial = server
                .expect(Method::GET, path, token, Value::Null, 401)
                .await;
            assert!(denial.get("rows").is_none());
        }
        let denial = server
            .expect(
                Method::POST,
                "/v1/auth/refresh",
                "",
                json!({"refresh_token":refresh}),
                401,
            )
            .await;
        assert!(denial.get("access_token").is_none());
        assert!(denial.get("refresh_token").is_none());
        for token in [other, other_host] {
            let summary = server
                .expect(Method::GET, path, token, Value::Null, 200)
                .await;
            assert_eq!(summary, json!({"rows":[own_row]}));
        }
        server.audit();
    }
    let renewed = server
        .expect(
            Method::POST,
            "/v1/auth/refresh",
            "",
            json!({"refresh_token":other_refresh}),
            200,
        )
        .await;
    let fresh = renewed["access_token"].as_str().unwrap();
    let summary = server
        .expect(Method::GET, path, fresh, Value::Null, 200)
        .await;
    assert_eq!(summary, json!({"rows":[own_row]}));
    server.audit();
}
