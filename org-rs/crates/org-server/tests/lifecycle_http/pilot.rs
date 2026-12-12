use super::{hooks::Hooks, *};

#[tokio::test]
async fn owner_two_members_developer_consent_provision_revoke_and_rejoin() {
    let hooks = Hooks::new().await;
    let s = hooks.serve().await;
    let bootstrap = s
        .call(
            Method::POST,
            "/v1/auth/bootstrap",
            "",
            json!({
                "bootstrap_token":"test-bootstrap-token","display_name":"Owner",
                "email":"owner@example.test","device_name":"test"
            }),
            200,
        )
        .await;
    let owner = string(&bootstrap, "access_token");
    let oid = string(&bootstrap["user"], "id");
    s.call(
        Method::PUT,
        "/v1/routing/org",
        owner,
        json!({
            "managed_mode":true,"allow_raw_models":false
        }),
        200,
    )
    .await;
    let first = s.invite(owner, "developer", &["team"]).await;
    let second = s.invite(owner, "member", &["team"]).await;
    let dev = s.join(&first, 200).await;
    let normal = s.join(&second, 200).await;
    let uid = string(&dev["user"], "id");
    let other = string(&normal["user"], "id");
    let access = string(&dev, "access_token");
    let regular = string(&normal, "access_token");
    s.grant(owner, &[uid]).await;
    let direct = s.provision(access, 200).await;
    let standard = s
        .call(
            Method::POST,
            "/v1/me/host",
            regular,
            json!({"developer":true,"user_id":uid,"host_id":direct["host_id"]}),
            200,
        )
        .await;
    assert!(s.provision(access, 200).await == direct);
    assert_ne!(direct["host_id"], standard["host_id"]);
    assert_ne!(direct["host_url"], standard["host_url"]);
    assert!(direct["session_token"] != standard["session_token"]);
    let calls = hooks.calls();
    assert_eq!(calls.len(), 2);
    for (i, (user, response, developer)) in [(uid, &direct, true), (other, &standard, false)]
        .into_iter()
        .enumerate()
    {
        let call = &calls[i];
        let slug = string(call, "slug");
        let host = string(response, "host_id");
        assert_eq!(call.as_object().unwrap().len(), 7);
        assert_eq!(call["org_id"], s.state.org_id);
        assert_eq!(call["user_id"], user);
        assert_eq!(call["host_id"], host);
        assert_eq!(call["host_name"], response["host_name"]);
        assert_eq!(call["host_name"], format!("ca-pod-host-{slug}"));
        assert_eq!(slug, &org_core::sha256_hex(host.as_bytes())[..20]);
        assert!(string(call, "host_name").len() <= 32);
        assert_eq!(call["developer"], developer);
        let bearer = string(call, "org_token");
        assert!(bearer.starts_with("pod_ht_"));
        assert!([owner, access, regular, string(response, "session_token")]
            .iter()
            .all(|t| *t != bearer));
        assert!(response.get("org_token").is_none());
        let bundle = s.bundle(bearer, 200).await;
        assert_eq!(bundle["user_id"], user);
        assert_eq!(bundle["routing"]["allow_raw_models"], developer);
        s.usage(bearer, user, 201).await;
        s.provision(bearer, 403).await;
        s.bundle(string(response, "session_token"), 401).await;
        hooks.owner_access(&s, response, 200).await;
        s.state
            .db
            .with_conn(|conn| {
                let count: i64 = conn.query_row(
                    "SELECT count(*) FROM tokens t JOIN managed_hosts h ON h.id=t.host_id
                 WHERE t.kind='host' AND t.user_id=h.user_id AND t.user_id=?1 AND h.id=?2
                 AND t.revoked=0 AND t.token_hash=?3 AND h.host_token_enc LIKE 'enc:v1:%'",
                    rusqlite::params![user, host, org_core::sha256_hex(bearer.as_bytes())],
                    |r| r.get(0),
                )?;
                assert_eq!(count, 1);
                Ok(())
            })
            .unwrap();
    }
    let org = string(&calls[0], "org_token");
    let other_org = string(&calls[1], "org_token");
    s.usage(org, other, 403).await;
    s.usage(access, uid, 403).await;
    s.offboard(regular, uid, 403).await;
    s.offboard(org, uid, 403).await;
    let stale = s.invite(owner, "developer", &[]).await;
    let disabled = s.offboard(owner, uid, 200).await;
    assert_eq!(disabled["user"]["active"], false);
    assert!(disabled["user"]["managed_host_id"].is_null());
    assert_eq!(disabled["pending_stops"], 0);
    for (key, count) in [
        ("tokens", 3),
        ("devices", 1),
        ("invites", 1),
        ("raw_grants", 1),
        ("hosts", 1),
    ] {
        assert_eq!(disabled["counts"][key], count);
    }
    let stop = hooks.stops();
    assert_eq!(stop.len(), 1);
    for key in ["org_id", "user_id", "host_id", "slug"] {
        assert_eq!(stop[0][key], calls[0][key]);
    }
    hooks.owner_access(&s, &direct, 401).await;
    hooks.owner_access(&s, &standard, 200).await;
    s.bundle(other_org, 200).await;
    s.usage(other_org, other, 201).await;
    s.join(&stale, 403).await;
    for token in [access, org] {
        s.provision(token, 401).await;
        s.bundle(token, 401).await;
        s.usage(token, uid, 401).await;
    }
    s.call(
        Method::POST,
        "/v1/auth/refresh",
        "",
        json!({"refresh_token":dev["refresh_token"]}),
        401,
    )
    .await;
    s.state.db.with_conn(|conn| {
        let audit:String=conn.query_row(
            "SELECT metadata_json FROM audit_log WHERE actor_user_id=?1 AND resource=?2 AND action='user_offboarded'",
            (oid,uid),|r|r.get(0))?;
        let metadata:Value=serde_json::from_str(&audit)?;
        assert_eq!(metadata["actor"],oid);
        assert_eq!(metadata["target"],uid);
        assert_eq!(metadata["counts"],disabled["counts"]);
        let all:String=conn.query_row("SELECT group_concat(metadata_json) FROM audit_log",[],|r|r.get(0))?;
        for token in [org,access,string(&direct,"session_token"),s.state.host_hooks.token.as_deref().unwrap()] {
            assert!(!all.contains(token));
        }
        Ok(())
    }).unwrap();
    s.call(
        Method::PATCH,
        &format!("/v1/users/{uid}"),
        owner,
        json!({"active":true}),
        200,
    )
    .await;
    s.join(&stale, 410).await;
    let fresh = s
        .join(&s.invite(owner, "developer", &["team"]).await, 200)
        .await;
    let replacement = s.provision(string(&fresh, "access_token"), 200).await;
    assert_ne!(replacement["host_id"], direct["host_id"]);
    assert!(replacement["session_token"] != direct["session_token"]);
    assert_eq!(hooks.calls()[2]["developer"], false);
    s.bundle(org, 401).await;
    s.bundle(access, 401).await;
    assert_eq!(s.count("SELECT count(*) FROM usage_ledger"), 3);
    s.audit();
}

#[tokio::test]
async fn personal_owner_host_has_no_administrative_power() {
    let hooks = Hooks::new().await;
    let s = hooks.serve().await;
    let (owner_id, owner) = s.account("owner", Role::OrgOwner);
    let (uid, admin) = s.account("admin", Role::OrgAdmin);
    let (_, guest) = s.account("guest", Role::ExternalGuest);
    s.provision(&guest, 403).await;
    s.offboard(&admin, &owner_id, 403).await;
    s.offboard(&owner, &owner_id, 409).await;
    s.call(
        Method::POST,
        &format!("/v1/users/{uid}/offboard"),
        &owner,
        json!({"active":true}),
        422,
    )
    .await;
    let host = s.provision(&owner, 200).await;
    let calls = hooks.calls();
    let token = string(&calls[0], "org_token");
    s.offboard(token, &uid, 403).await;
    s.provision(token, 403).await;
    s.call(
        Method::PUT,
        "/v1/routing/org",
        token,
        json!({"managed_mode":true}),
        403,
    )
    .await;
    s.call(Method::GET, "/v1/usage/budgets", token, Value::Null, 403)
        .await;
    s.call(Method::POST,"/v1/managed-hosts",&admin,json!({
        "id":host["host_id"],"user_id":uid,"host_url":"https://different.example.test","host_name":"override"
    }),403).await;
    s.call(
        Method::POST,
        "/v1/managed-hosts",
        &owner,
        json!({
            "id":host["host_id"],"host_url":"https://different.example.test","host_name":"override"
        }),
        409,
    )
    .await;
    s.call(
        Method::DELETE,
        &format!("/v1/managed-hosts/{}", string(&host, "host_id")),
        &owner,
        Value::Null,
        200,
    )
    .await;
    s.bundle(token, 401).await;
    hooks.owner_access(&s, &host, 401).await;
    s.audit();
}

#[tokio::test]
async fn only_the_assigned_member_can_bind_a_precreated_host_for_gateway_and_wake() {
    let hooks = Hooks::new().await;
    let s = hooks.serve().await;
    let (_, owner) = s.account("owner", Role::OrgOwner);
    let (uid, access) = s.account("member", Role::Member);
    let path = "/v1/me/host/credential";
    let request = json!({"host_id":"dedicated"});
    s.call(
        Method::POST,
        "/v1/managed-hosts",
        &owner,
        json!({
            "id":"dedicated", "user_id":uid, "host_name":"Isolated",
            "host_url":"https://host.example.test", "host_token":"test-owner-key",
        }),
        201,
    )
    .await;
    s.call(Method::POST, path, &owner, request.clone(), 403)
        .await;
    let created = s
        .call(Method::POST, path, &access, request.clone(), 201)
        .await;
    let key = string(&created, "org_token");
    assert_ne!(key, "test-owner-key");
    assert_eq!(s.bundle(key, 200).await["user_id"], uid);
    s.call(Method::POST, path, key, request.clone(), 403).await;
    s.call(Method::POST, path, &access, request.clone(), 409)
        .await;
    let report = json!({"active_jobs":1,"active_turns":0,"keep_awake":true});
    s.call(Method::POST, "/v1/me/host/activity", key, report, 204)
        .await;
    assert_eq!(s.count("SELECT count(*) FROM host_activity"), 1);
    let rotation = json!({"host_id":"dedicated","rotate":true});
    let replaced = s.call(Method::POST, path, &access, rotation, 201).await;
    let next = string(&replaced, "org_token");
    assert_ne!(key, next);
    assert_eq!(s.count("SELECT count(*) FROM host_activity"), 0);
    s.bundle(key, 401).await;
    s.usage(next, &uid, 201).await;
    s.offboard(&owner, &uid, 200).await;
    s.bundle(next, 401).await;
    s.call(Method::POST, path, &access, request, 401).await;
    let auto = s.provision(&owner, 200).await;
    s.call(
        Method::POST,
        path,
        &owner,
        json!({"host_id":auto["host_id"],"rotate":true}),
        403,
    )
    .await;
    s.audit();
}

#[tokio::test]
async fn offboarding_evidence_is_append_only() {
    let s = Server::start(AppState::new_in_memory("Example").unwrap()).await;
    let (_, owner) = s.account("owner", Role::OrgOwner);
    let (uid, _) = s.account("member", Role::Member);
    s.offboard(&owner, &uid, 200).await;
    assert_eq!(
        s.count("SELECT count(*) FROM audit_log WHERE action='user_offboarded'"),
        1
    );
    s.state.db.with_conn(|conn| {
        for statement in [
            "UPDATE audit_log SET metadata_json='{}' WHERE action='user_offboarded'",
            "DELETE FROM audit_log WHERE action='user_offboarded'",
            "INSERT OR REPLACE INTO audit_log SELECT * FROM audit_log WHERE action='user_offboarded'",
        ] {
            assert!(conn.execute(statement, []).is_err(), "expected write rejection");
        }
        Ok(())
    }).unwrap();
    s.audit();
}
