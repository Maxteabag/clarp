use super::{hooks::Hooks, *};

struct Disk(std::path::PathBuf);
impl Disk {
    fn new() -> Self {
        Self(std::env::temp_dir().join(format!("lifecycle-{}", uuid::Uuid::new_v4())))
    }
    async fn server(&self, hooks: &Hooks) -> Server {
        let (state, _) = AppState::open(&self.0, Some("Example"), Some("test-only")).unwrap();
        Server::start(hooks.configured(state)).await
    }
}
impl Drop for Disk {
    fn drop(&mut self) {
        std::fs::remove_dir_all(&self.0).unwrap();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn parallel_servers_persist_one_scoped_host_and_retry_lost_response() {
    let disk = Disk::new();
    let hooks = Hooks::new().await;
    let a = disk.server(&hooks).await;
    let (uid, token) = a.account("member", Role::Member);
    hooks.mode("failed");
    let fail = a.provision(&token, 502).await;
    assert!(!fail
        .to_string()
        .contains(a.state.host_hooks.token.as_deref().unwrap()));
    assert_eq!(a.count("SELECT count(*) FROM managed_hosts"), 0);
    assert_eq!(
        a.count("SELECT count(*) FROM host_jobs WHERE pending_secret LIKE 'enc:v1:%'"),
        1
    );
    let first = hooks.calls().remove(0);
    a.bundle(string(&first, "org_token"), 401).await;
    drop(a);
    let a = disk.server(&hooks).await;
    let b = disk.server(&hooks).await;
    hooks.mode("");
    let (one, two, three) = tokio::join!(
        a.provision(&token, 200),
        b.provision(&token, 200),
        b.provision(&token, 200)
    );
    assert!(one == two && two == three);
    let calls = hooks.calls();
    assert_eq!(calls.len(), 2);
    assert!(calls[0] == calls[1]);
    assert_eq!(
        a.count("SELECT count(*) FROM managed_hosts WHERE disabled=0"),
        1
    );
    assert_eq!(
        b.count("SELECT count(*) FROM tokens WHERE kind='host' AND revoked=0"),
        1
    );
    assert_eq!(
        b.count("SELECT count(*) FROM host_jobs WHERE pending_secret IS NOT NULL"),
        0
    );
    drop(a);
    drop(b);
    let s = disk.server(&hooks).await;
    assert!(one == s.provision(&token, 200).await);
    assert_eq!(hooks.calls().len(), 2);
    assert_eq!(
        s.bundle(string(&first, "org_token"), 200).await["user_id"],
        uid
    );
    s.audit();
}

#[tokio::test]
async fn auth_changes_during_provision_never_publish_or_enable_tokens() {
    for change in ["device", "host", "offboard", "grant", "role", "assignment"] {
        let hooks = Hooks::new().await;
        let s = hooks.serve().await;
        let (_, owner) = s.account("owner", Role::OrgOwner);
        let member = s
            .join(&s.invite(&owner, "user", &["team"]).await, 200)
            .await;
        let uid = string(&member["user"], "id");
        let token = string(&member, "access_token");
        s.enable_managed_routing(&owner).await;
        s.grant(&owner, &[uid]).await;
        hooks.mode("block");
        let status = if matches!(change, "device" | "offboard") {
            401
        } else {
            409
        };
        let (result, ()) = tokio::join!(s.provision(token, status), async {
            hooks.started().await;
            let calls = hooks.calls();
            assert_eq!(calls[0]["developer"], true);
            s.bundle(string(&calls[0], "org_token"), 401).await;
            match change {
                "device" => {
                    s.call(
                        Method::DELETE,
                        &format!("/v1/devices/{}", string(&member, "device_id")),
                        &owner,
                        Value::Null,
                        200,
                    )
                    .await;
                }
                "host" => s.sql("UPDATE tokens SET revoked=1 WHERE kind='host'"),
                "offboard" => {
                    let reply = s.offboard(&owner, uid, 200).await;
                    assert_eq!(reply["counts"]["pending_hosts"], 1);
                    s.call(
                        Method::PATCH,
                        &format!("/v1/users/{uid}"),
                        &owner,
                        json!({"active":true}),
                        200,
                    )
                    .await;
                }
                "role" => {
                    s.call(
                        Method::PATCH,
                        &format!("/v1/users/{uid}"),
                        &owner,
                        json!({"role":"group_admin"}),
                        200,
                    )
                    .await;
                }
                "assignment" => {
                    s.call(
                        Method::POST,
                        "/v1/managed-hosts",
                        &owner,
                        json!({
                            "host_url":"https://assigned.example.test","host_name":"default"
                        }),
                        201,
                    )
                    .await;
                }
                _ => s.grant(&owner, &[]).await,
            }
            hooks.release();
        });
        assert!(result.get("session_token").is_none());
        let calls = hooks.calls();
        s.bundle(string(&calls[0], "org_token"), 401).await;
        assert_eq!(
            s.count("SELECT count(*) FROM managed_hosts WHERE user_id IS NOT NULL"),
            0
        );
        assert_eq!(
            s.count("SELECT count(*) FROM tokens WHERE kind='host' AND revoked=0"),
            0
        );
        assert!(!hooks.stops().is_empty());
        assert!(hooks
            .stops()
            .iter()
            .all(|r| r["host_id"] == calls[0]["host_id"]));
        s.audit();
    }
}

#[tokio::test]
async fn stop_failure_does_not_roll_back_disable_and_retry_survives_restart() {
    let hooks = Hooks::new().await;
    let disk = Disk::new();
    let s = disk.server(&hooks).await;
    let (_, owner) = s.account("owner", Role::OrgOwner);
    let (id, user) = s.account("member", Role::Member);
    let reply = s.provision(&user, 200).await;
    let calls = hooks.calls();
    let host = string(&calls[0], "org_token");
    hooks.mode("stop-failed");
    let result = s.offboard(&owner, &id, 200).await;
    assert_eq!(result["pending_stops"], 1);
    assert_eq!(result["user"]["active"], false);
    s.bundle(&user, 403).await;
    s.bundle(host, 403).await;
    s.usage(host, &id, 401).await;
    drop(s);
    let s = disk.server(&hooks).await;
    hooks.mode("stop-redirect");
    assert_eq!(s.offboard(&owner, &id, 200).await["pending_stops"], 1);
    assert_eq!(hooks.calls().len(), 1);
    hooks.mode("");
    for _ in 0..2 {
        let again = s.offboard(&owner, &id, 200).await;
        assert_eq!(again["pending_stops"], 0);
        assert_eq!(again["counts"]["tokens"], 0);
    }
    assert_eq!(hooks.stops().len(), 1);
    hooks.owner_access(&s, &reply, 401).await;
    s.bundle(host, 403).await;
    s.audit();
}

#[tokio::test]
async fn disabled_account_and_host_rollback_together_if_audit_fails() {
    let hooks = Hooks::new().await;
    let s = hooks.serve().await;
    let (_, owner) = s.account("owner", Role::OrgOwner);
    let member = s
        .join(&s.invite(&owner, "member", &["team"]).await, 200)
        .await;
    let uid = string(&member["user"], "id");
    let token = string(&member, "access_token");
    s.grant(&owner, &[uid]).await;
    let response = s.provision(token, 200).await;
    s.invite(&owner, "member", &[]).await;
    s.sql("CREATE TRIGGER reject_offboard BEFORE INSERT ON audit_log WHEN NEW.action='user_offboarded'
           BEGIN SELECT RAISE(ABORT,'test'); END;");
    s.offboard(&owner, uid, 500).await;
    assert!(hooks.stops().is_empty());
    assert!(response == s.provision(token, 200).await);
    s.bundle(string(&hooks.calls()[0], "org_token"), 200).await;
    assert_eq!(s.count("SELECT count(*) FROM raw_model_grants"), 1);
    assert_eq!(
        s.count("SELECT count(*) FROM invites WHERE used=0 AND revoked=0"),
        1
    );
    s.audit();
}

#[tokio::test]
async fn rejected_outputs_and_redirects_cannot_deliver_credentials() {
    let hooks = Hooks::new().await;
    let s = hooks.serve().await;
    let (_, user) = s.account("member", Role::Member);
    for mode in [
        "redirect", "private", "userinfo", "query", "echo", "hook", "huge",
    ] {
        hooks.mode(mode);
        let value = s.provision(&user, 502).await;
        assert_eq!(value["error"], "host_hook_failed");
        assert!(value.get("session_token").is_none());
        assert_eq!(s.count("SELECT count(*) FROM managed_hosts"), 0);
        s.bundle(string(&hooks.calls()[0], "org_token"), 401).await;
    }
    assert_eq!(hooks.calls().len(), 7);
    hooks.mode("duplicate");
    s.provision(&user, 200).await;
    let (_, other) = s.account("other", Role::Member);
    s.provision(&other, 502).await;
    assert_eq!(s.count("SELECT count(*) FROM managed_hosts"), 1);
    let mut state = hooks.configured(AppState::new_in_memory("Example").unwrap());
    state.allow_loopback_outbound = false;
    let prod = Server::start(state).await;
    let (_, token) = prod.account("test", Role::Member);
    prod.provision(&token, 502).await;
    assert_eq!(hooks.calls().len(), 9);
    let mut state = hooks.configured(AppState::new_in_memory("Example").unwrap());
    state.host_hooks.token = None;
    let missing = Server::start(state).await;
    let (_, token) = missing.account("test", Role::Member);
    missing.provision(&token, 502).await;
    assert_eq!(hooks.calls().len(), 9);
    s.audit();
}

#[tokio::test]
async fn initial_activity_retries_only_during_registration() {
    let hooks = Hooks::new().await;
    let s = hooks.serve().await;
    let (_, owner) = s.account("owner", Role::OrgOwner);
    let (uid, access) = s.account("member", Role::Member);
    hooks.mode("boot-personal");
    let activity = |active: bool| {
        json!({
            "active_turns": u8::from(active), "active_jobs": 0, "keep_awake": active
        })
    };
    let path = "/v1/me/host/activity";
    let (_, token) = tokio::join!(s.provision(&access, 200), async {
        hooks.started().await;
        let token = string(&hooks.calls()[0], "org_token").to_owned();
        s.call(Method::POST, path, &token, activity(true), 409)
            .await;
        s.bundle(&token, 401).await;
        assert_eq!(s.count("SELECT count(*) FROM host_activity"), 0);
        hooks.release();
        token
    });
    s.call(Method::POST, path, &token, activity(true), 204)
        .await;
    assert_eq!(s.count("SELECT count(*) FROM host_activity"), 1);
    s.offboard(&owner, &uid, 200).await;
    assert_eq!(s.count("SELECT count(*) FROM host_activity"), 0);
    s.call(Method::POST, path, &token, activity(true), 401)
        .await;
}

#[tokio::test]
async fn offboard_chain_includes_the_concurrent_standalone_append_once() {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::{Duration, Instant};

    // Hold the writer on the first connection until the second attempts to write.
    // The second must not have read a stale predecessor before that attempt.
    static WAITING: AtomicBool = AtomicBool::new(false);
    let disk = Disk::new();
    let hooks = Hooks::new().await;
    let s = disk.server(&hooks).await;
    let other = disk.server(&hooks).await;
    other
        .state
        .db
        .with_conn(|db| {
            db.busy_handler(Some(|_| {
                WAITING.store(true, Ordering::SeqCst);
                std::thread::sleep(Duration::from_millis(1));
                true
            }))?;
            Ok(())
        })
        .unwrap();
    let worker = s
        .state
        .db
        .write(|db| {
            org_core::record_audit(
                db,
                Some("actor"),
                "user_offboarded",
                "member",
                "success",
                &json!({}),
            )?;
            let publisher = other.state.db.clone();
            let thread = std::thread::spawn(move || {
                publisher.audit(None, "service.finished", "other", "success", json!({}))
            });
            let deadline = Instant::now() + Duration::from_secs(10);
            while !WAITING.load(Ordering::SeqCst) {
                assert!(Instant::now() < deadline, "second writer did not start");
                std::thread::sleep(Duration::from_millis(1));
            }
            Ok(thread)
        })
        .unwrap();
    worker.join().unwrap().unwrap();
    assert_eq!(
        s.count(
            "SELECT count(*) FROM audit_log WHERE action IN ('service.finished','user_offboarded')"
        ),
        2
    );
    s.audit();
}
