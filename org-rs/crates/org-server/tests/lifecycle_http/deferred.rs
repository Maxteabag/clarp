use super::{hooks::Hooks, *};

#[tokio::test]
async fn preparing_is_retryable_without_publishing_a_token() {
    let hooks = Hooks::new().await;
    let s = hooks.serve().await;
    let (_, member) = s.account("member", Role::Member);
    hooks.mode("preparing");
    let reply = s.provision(&member, 503).await;
    assert_eq!(reply["error"], "host_preparing");
    assert!(reply.get("session_token").is_none());
    assert_eq!(s.count("SELECT count(*) FROM managed_hosts"), 0);
    let call = hooks.calls().remove(0);
    let bearer = string(&call, "org_token");
    s.bundle(bearer, 401).await;
    hooks.mode("");
    let connected = s.provision(&member, 200).await;
    assert_eq!(connected["host_id"], call["host_id"]);
    assert_eq!(hooks.calls(), [call.clone(), call.clone()]);
    s.bundle(bearer, 200).await;
}

#[tokio::test]
async fn a_stop_acknowledgment_does_not_prove_shutdown() {
    let hooks = Hooks::new().await;
    let s = hooks.serve().await;
    let (_, owner) = s.account("owner", Role::OrgOwner);
    let (id, member) = s.account("member", Role::Member);
    s.provision(&member, 200).await;
    hooks.mode("stopping");
    let result = s.offboard(&owner, &id, 200).await;
    assert_eq!(result["pending_stops"], 1);
    s.bundle(&member, 403).await;
    assert_eq!(
        s.count("SELECT count(*) FROM host_jobs WHERE phase='stopping'"),
        1
    );
    hooks.mode("");
    assert_eq!(s.offboard(&owner, &id, 200).await["pending_stops"], 0);
    assert_eq!(hooks.stops().len(), 1);
}

#[tokio::test]
async fn owner_can_stage_ids_without_issuing_credentials_or_contacting_provisioner() {
    let hooks = Hooks::new().await;
    let s = hooks.serve().await;
    let (_, owner) = s.account("owner", Role::OrgOwner);
    let (_, admin) = s.account("admin", Role::OrgAdmin);
    let (uid, member) = s.account("member", Role::Member);
    let path = format!("/v1/users/{uid}/host-reservation");
    for who in [&admin, &member] {
        s.call(Method::POST, &path, who, json!({}), 403).await;
    }
    let expected = s.call(Method::POST, &path, &owner, json!({}), 200).await;
    assert_eq!(
        expected,
        s.call(Method::POST, &path, &owner, json!({}), 200).await
    );
    assert_eq!(expected["user_id"], uid);
    let host = string(&expected, "host_id");
    assert_eq!(
        string(&expected, "slug"),
        &org_core::sha256_hex(host.as_bytes())[..20]
    );
    assert_eq!(s.count("SELECT count(*) FROM tokens WHERE kind='host'"), 0);
    assert!(hooks.calls().is_empty());
    s.call(
        Method::POST,
        "/v1/managed-hosts",
        &owner,
        json!({
            "id":host,"user_id":uid,"host_name":"collision","host_url":"https://example.test"
        }),
        409,
    )
    .await;
    hooks.mode("failed");
    s.provision(&member, 502).await;
    assert_eq!(
        s.call(Method::POST, &path, &owner, json!({}), 200).await,
        expected
    );
    hooks.mode("");
    assert_eq!(s.provision(&member, 200).await["host_id"], host);
    s.call(Method::POST, &path, &owner, json!({}), 409).await;
    s.audit();
}

#[tokio::test]
async fn offboarding_before_first_login_permanently_discards_the_reservation() {
    let hooks = Hooks::new().await;
    let s = hooks.serve().await;
    let (_, owner) = s.account("owner", Role::OrgOwner);
    let (id, _) = s.account("regular", Role::Member);
    let path = format!("/v1/users/{id}/host-reservation");
    let original = s.call(Method::POST, &path, &owner, json!({}), 200).await;
    s.offboard(&owner, &id, 200).await;
    s.call(Method::POST, &path, &owner, json!({}), 403).await;
    s.call(
        Method::PATCH,
        &format!("/v1/users/{id}"),
        &owner,
        json!({"active":true}),
        200,
    )
    .await;
    let fresh = s.call(Method::POST, &path, &owner, json!({}), 200).await;
    assert_ne!(original["host_id"], fresh["host_id"]);
    assert!(hooks.calls().is_empty() && hooks.stops().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pending_shutdown_drains_after_restart_without_another_user_request() {
    let hooks = Hooks::new().await;
    let s = hooks.serve().await;
    let (_, owner) = s.account("owner", Role::OrgOwner);
    let (id, member) = s.account("member", Role::Member);
    let assignment = s.provision(&member, 200).await;
    hooks.mode("stop-failed");
    assert_eq!(s.offboard(&owner, &id, 200).await["pending_stops"], 1);
    s.sql("UPDATE host_jobs SET lease_until=0 WHERE phase='stopping'");
    hooks.mode("");
    let first = tokio::spawn(org_server::activity::run(s.state.clone()));
    let second = tokio::spawn(org_server::activity::run(s.state.clone()));
    let stopped = tokio::time::timeout(std::time::Duration::from_secs(3), async {
        while s.count("SELECT count(*) FROM host_jobs WHERE phase='stopped'") != 1 {
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
    })
    .await;
    first.abort();
    second.abort();
    stopped.expect("a pending stop must not depend on a signed-out member returning");
    let stops = hooks.stops();
    assert_eq!(stops.len(), 1);
    assert_eq!(stops[0]["host_id"], assignment["host_id"]);
    s.bundle(&member, 403).await;
}
