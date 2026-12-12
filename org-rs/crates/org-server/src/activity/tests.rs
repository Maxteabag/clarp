use super::*;
use axum::body::{to_bytes, Body};
use axum::http::{HeaderMap, Request};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use org_core::create_test_user_and_token;
use serde_json::Value;
use std::time::Duration;
use tokio::sync::{mpsc, oneshot};
use tokio::time::timeout;
use tower::ServiceExt;

const REPORT: &str = "/v1/me/host/activity";
const WAKE: &str = "/v1/managed-hosts/mine/wake";
const HOST: &str = "synthetic-org-host";

fn work(active: bool) -> Value {
    json!({"active_turns":0,"active_jobs":u64::from(active),"keep_awake":active})
}

struct Fixture {
    state: AppState,
    app: Router,
    member: String,
    requests: mpsc::Receiver<(HeaderMap, oneshot::Sender<Response>)>,
    server: tokio::task::JoinHandle<()>,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.server.abort();
    }
}

async fn post(app: Router, route: &str, bearer: &str, body: Value) -> (StatusCode, Value) {
    let mut request = Request::post(route).header("Content-Type", "application/json");
    if !bearer.is_empty() {
        request = request.header("Authorization", format!("Bearer {bearer}"));
    }
    let response = app
        .oneshot(request.body(Body::from(body.to_string())).unwrap())
        .await
        .unwrap();
    let status = response.status();
    let bytes = to_bytes(response.into_body(), 4096).await.unwrap();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

impl Fixture {
    async fn new() -> Self {
        Self::with(AppState::new_in_memory("activity").unwrap()).await
    }

    async fn with(state: AppState) -> Self {
        let state = state.with_test_loopback_outbound();
        let app = crate::build_app(state.clone());
        let (tx, requests) = mpsc::channel(4);
        let mock = Router::new().route(
            "/host/activity",
            get(move |headers: HeaderMap| async move {
                let (respond, rx) = oneshot::channel();
                tx.send((headers, respond)).await.unwrap();
                rx.await.unwrap()
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, mock).await.unwrap() });
        let (user, member) = create_test_user_and_token(
            &state,
            "member@example.invalid",
            "Member",
            Role::Member,
            &[],
            &[],
        )
        .unwrap();
        let secret = state.signing_key.seal_secret("synthetic-owner").unwrap();
        state
            .db
            .write(|c| {
                c.execute(
                    "INSERT INTO managed_hosts(id,org_id,user_id,host_name,host_url,host_token_enc,
              created_at_ms,updated_at_ms) VALUES ('mine',?1,?2,'Managed',?3,?4,1,1)",
                    params![state.org_id, user, url, secret],
                )?;
                c.execute(
                    "INSERT INTO tokens(token_hash,kind,user_id,host_id,expires_at,created_at)
              VALUES (?1,'host',?2,'mine',?3,1)",
                    params![sha256_hex(HOST.as_bytes()), user, now_ms() + 3_600_000],
                )?;
                Ok(())
            })
            .unwrap();
        Self {
            state,
            app,
            member,
            requests,
            server,
        }
    }

    fn exec(&self, sql: &str) {
        self.state
            .db
            .write(|c| {
                c.execute_batch(sql)?;
                Ok(())
            })
            .unwrap()
    }

    async fn report(&self, active: bool) {
        assert_eq!(
            post(self.app.clone(), REPORT, HOST, work(active)).await.0,
            204
        );
    }

    fn due(&self) -> Option<i64> {
        self.state
            .db
            .with_conn(|c| {
                Ok(c.query_row(
                    "SELECT due_ms FROM host_activity WHERE host_id='mine'",
                    [],
                    |r| r.get(0),
                )
                .optional()?)
            })
            .unwrap()
    }

    async fn incoming(&mut self) -> oneshot::Sender<Response> {
        let (headers, response) = timeout(Duration::from_secs(5), self.requests.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(headers["authorization"], "Bearer synthetic-owner");
        response
    }

    async fn dispatch(&mut self, reply: impl IntoResponse) {
        let probe = tokio::spawn(leases::check(
            self.state.clone(),
            "mine".into(),
            self.due().unwrap(),
        ));
        self.incoming().await.send(reply.into_response()).unwrap();
        probe.await.unwrap().unwrap();
    }
}

#[tokio::test]
async fn active_jobs_enroll_once_heartbeat_does_not_postpone_ping_and_idle_stops() {
    let mut f = Fixture::new().await;
    f.report(false).await;
    assert!(leases::due(&f.state, i64::MAX, 32).unwrap().is_empty());
    leases::check(f.state.clone(), "mine".into(), now_ms())
        .await
        .unwrap();
    assert!(f.requests.try_recv().is_err());
    let began = now_ms();
    f.report(true).await;
    let due = f.due().unwrap();
    assert!((began + 90_000..=now_ms() + 90_000).contains(&due));
    f.report(true).await;
    assert_eq!(f.due(), Some(due));
    assert!(leases::due(&f.state, due - 1, 32).unwrap().is_empty());
    assert_eq!(leases::due(&f.state, due, 32).unwrap(), ["mine"]);
    f.dispatch(Json(work(true))).await;
    assert_eq!(f.due(), Some(due + 90_000));
    f.dispatch(Json(work(false))).await;
    assert_eq!(f.due(), None);
    f.report(true).await;
    f.report(false).await;
    assert_eq!(f.due(), None);
}

#[tokio::test]
async fn late_idle_and_failure_cannot_erase_a_later_report() {
    for reply in [
        Json(work(false)).into_response(),
        StatusCode::FORBIDDEN.into_response(),
    ] {
        let mut f = Fixture::new().await;
        f.report(true).await;
        let due = f.due().unwrap();
        let slow = tokio::spawn(leases::check(f.state.clone(), "mine".into(), due));
        let pending = f.incoming().await;
        // A second manager must not take the same slot. The database is free
        // for a concurrent report throughout the delayed HTTP response.
        leases::check(f.state.clone(), "mine".into(), due)
            .await
            .unwrap();
        assert!(f.requests.try_recv().is_err());
        f.report(true).await;
        pending.send(reply).unwrap();
        slow.await.unwrap().unwrap();
        assert_eq!(f.due(), Some(due + 90_000));
    }
}

#[tokio::test]
async fn old_success_cannot_resurrect_an_idle_or_revoked_lease() {
    for revoke in [true, false] {
        let mut f = Fixture::new().await;
        f.report(true).await;
        let slow = tokio::spawn(leases::check(
            f.state.clone(),
            "mine".into(),
            f.due().unwrap(),
        ));
        let pending = f.incoming().await;
        if revoke {
            f.exec("UPDATE tokens SET revoked=1 WHERE kind='host'")
        } else {
            f.report(false).await
        }
        pending.send(Json(work(true)).into_response()).unwrap();
        slow.await.unwrap().unwrap();
        assert_eq!(f.due(), None);
    }
}

#[tokio::test]
async fn manager_recovers_only_known_active_entries_after_reopen() {
    let root = std::env::temp_dir().join(format!("activity-{}", uuid::Uuid::new_v4()));
    let open = || {
        AppState::open(&root, None, Some("synthetic-bootstrap"))
            .unwrap()
            .0
    };
    let mut f = Fixture::with(open()).await;
    f.report(true).await;
    f.exec("UPDATE host_activity SET due_ms=0");
    f.state = open().with_test_loopback_outbound();
    f.app = crate::build_app(f.state.clone());
    let manager = tokio::spawn(leases::run(f.state.clone()));
    f.incoming()
        .await
        .send(Json(work(false)).into_response())
        .unwrap();
    timeout(Duration::from_secs(5), async {
        while f.due().is_some() {
            tokio::task::yield_now().await
        }
    })
    .await
    .unwrap();
    manager.abort();
    let _ = manager.await;
    drop(f);
    std::fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn only_bound_host_may_report_and_only_assignee_or_admin_may_wake() {
    let mut f = Fixture::new().await;
    let other = create_test_user_and_token(
        &f.state,
        "other@example.invalid",
        "Other",
        Role::Member,
        &[],
        &[],
    )
    .unwrap()
    .1;
    let admin = create_test_user_and_token(
        &f.state,
        "admin@example.invalid",
        "Admin",
        Role::OrgAdmin,
        &[],
        &[],
    )
    .unwrap()
    .1;
    for token in ["", &other, &admin, &f.member] {
        assert!(post(f.app.clone(), REPORT, token, work(true))
            .await
            .0
            .is_client_error());
    }
    for token in ["", &other, HOST] {
        assert!(post(f.app.clone(), WAKE, token, Value::Null)
            .await
            .0
            .is_client_error());
    }
    let mut inconsistent = work(false);
    inconsistent["keep_awake"] = json!(true);
    assert_eq!(post(f.app.clone(), REPORT, HOST, inconsistent).await.0, 400);
    let mut spoof = work(true);
    spoof["host_id"] = json!("other");
    assert!(post(f.app.clone(), REPORT, HOST, spoof)
        .await
        .0
        .is_client_error());
    assert!(f.requests.try_recv().is_err());
    for token in [f.member.clone(), admin.clone()] {
        let app = f.app.clone();
        let wake = tokio::spawn(async move {
            post(app, WAKE, &token, json!({"url":"https://ignored.invalid"})).await
        });
        f.incoming()
            .await
            .send(Json(work(false)).into_response())
            .unwrap();
        assert_eq!(wake.await.unwrap(), (StatusCode::OK, work(false)));
        assert_eq!(f.due(), None);
    }
    f.exec("UPDATE users SET role='org_owner' WHERE id=(SELECT user_id FROM managed_hosts)");
    assert_eq!(post(f.app.clone(), WAKE, &admin, Value::Null).await.0, 403);
    f.exec(
        "UPDATE tokens SET user_id=(SELECT id FROM users WHERE role='org_admin') WHERE kind='host'",
    );
    // Rebinding invalidates the principal before the activity endpoint runs.
    assert_eq!(post(f.app.clone(), REPORT, HOST, work(true)).await.0, 401);
    assert!(f.requests.try_recv().is_err());
}

#[tokio::test]
async fn inactive_unbound_and_revoked_hosts_never_receive_a_ping() {
    for sql in [
        "UPDATE managed_hosts SET disabled=1",
        "UPDATE managed_hosts SET user_id=NULL, group_slug='shared'",
        "UPDATE managed_hosts SET host_mode='personal'",
        "UPDATE managed_hosts SET host_mode='runner'",
        "UPDATE managed_hosts SET org_id='elsewhere'",
        "UPDATE managed_hosts SET host_token_enc='plaintext'",
        "UPDATE users SET active=0",
        "UPDATE users SET role='external_guest'",
        "UPDATE tokens SET revoked=1 WHERE kind='host'",
        "UPDATE tokens SET expires_at=0 WHERE kind='host'",
        "DELETE FROM managed_hosts",
    ] {
        let mut f = Fixture::new().await;
        f.report(true).await;
        let due = f.due().unwrap();
        f.exec(sql);
        leases::check(f.state.clone(), "mine".into(), due)
            .await
            .unwrap();
        assert_eq!(f.due(), None, "{sql}");
        assert!(
            post(f.app.clone(), REPORT, HOST, work(true))
                .await
                .0
                .is_client_error(),
            "{sql}"
        );
        assert!(
            post(f.app.clone(), WAKE, &f.member, Value::Null)
                .await
                .0
                .is_client_error(),
            "{sql}"
        );
        assert!(f.requests.try_recv().is_err());
    }
}

#[tokio::test]
async fn expires_without_work_and_retries_only_transient_failures_with_a_bound() {
    let mut f = Fixture::new().await;
    f.report(true).await;
    leases::check(f.state.clone(), "mine".into(), now_ms() + 270_001)
        .await
        .unwrap();
    assert_eq!(f.due(), None);
    assert!(f.requests.try_recv().is_err());
    f.report(true).await;
    let due = f.due().unwrap();
    f.dispatch(StatusCode::SERVICE_UNAVAILABLE).await;
    assert_eq!(f.due(), Some(due + 30_000));
    f.dispatch(StatusCode::SERVICE_UNAVAILABLE).await;
    assert_eq!(f.due(), Some(due + 90_000));
    f.dispatch(StatusCode::SERVICE_UNAVAILABLE).await;
    assert_eq!(f.due(), None);
    for bad in [
        StatusCode::UNAUTHORIZED.into_response(),
        "x".repeat(4097).into_response(),
        axum::response::Redirect::temporary("/host/activity").into_response(),
    ] {
        f.report(true).await;
        f.dispatch(bad).await;
        assert_eq!(f.due(), None);
    }
}

#[tokio::test]
async fn cannot_retarget_or_send_owner_credential_to_invalid_origins() {
    let mut f = Fixture::new().await;
    assert!(f
        .state
        .db
        .write(|c| {
            c.execute(
                "UPDATE managed_hosts SET host_url='https://other.invalid'",
                [],
            )?;
            Ok(())
        })
        .is_err());
    for url in [
        "https://user@example.invalid",
        "https://example.invalid/path",
        "https://example.invalid/?query",
        "https://example.invalid/#x",
        "http://remote.invalid",
        "http://169.254.169.254",
    ] {
        f.state
            .db
            .write(|c| {
                c.execute(
                    "UPDATE managed_hosts SET host_url=?1,host_token_enc=?2",
                    params![url, f.state.signing_key.seal_secret("new-credential")?],
                )?;
                Ok(())
            })
            .unwrap();
        assert!(post(f.app.clone(), REPORT, HOST, work(true))
            .await
            .0
            .is_client_error());
        assert!(post(f.app.clone(), WAKE, &f.member, Value::Null)
            .await
            .0
            .is_client_error());
    }
    assert!(f.requests.try_recv().is_err());
}

#[tokio::test]
async fn incomplete_provisioning_can_retry_but_an_org_credential_never_goes_to_the_host() {
    let mut f = Fixture::new().await;
    let enroll = || {
        let token = org_core::random_token_hex(32);
        f.state
            .db
            .write(|c| {
                c.execute(
                    "INSERT INTO tokens(token_hash,kind,user_id,host_id,expires_at,created_at)
                SELECT ?1,'host',user_id,id,?2,1 FROM managed_hosts WHERE id='mine'",
                    params![sha256_hex(token.as_bytes()), now_ms() + 3_600_000],
                )?;
                Ok(())
            })
            .unwrap();
        token
    };
    f.exec("UPDATE managed_hosts SET host_token_enc=''");
    assert_eq!(post(f.app.clone(), REPORT, HOST, work(true)).await.0, 401);
    let pending = enroll();
    assert_eq!(
        post(f.app.clone(), REPORT, &pending, work(true)).await.0,
        409
    );
    assert_eq!(f.due(), None);
    for value in [HOST, &f.member] {
        f.state
            .db
            .write(|c| {
                c.execute(
                    "UPDATE managed_hosts SET host_token_enc=?1",
                    [f.state.signing_key.seal_secret(value)?],
                )?;
                Ok(())
            })
            .unwrap();
        let token = enroll();
        assert_eq!(
            post(f.app.clone(), WAKE, &f.member, Value::Null).await.0,
            502
        );
        assert_eq!(post(f.app.clone(), REPORT, &token, work(true)).await.0, 204);
        leases::check(f.state.clone(), "mine".into(), f.due().unwrap())
            .await
            .unwrap();
        assert_eq!(f.due(), None);
        assert!(f.requests.try_recv().is_err());
    }
}

#[tokio::test]
async fn revocation_while_a_wake_is_in_flight_withholds_the_response() {
    let mut f = Fixture::new().await;
    let app = f.app.clone();
    let member = f.member.clone();
    let wake = tokio::spawn(async move { post(app, WAKE, &member, Value::Null).await });
    let response = f.incoming().await;
    f.exec("UPDATE devices SET revoked=1");
    response.send(Json(work(true)).into_response()).unwrap();
    let (status, body) = wake.await.unwrap();
    assert_eq!(status, 401);
    assert!(body.get("active_jobs").is_none());
    assert_eq!(f.due(), None);
}
