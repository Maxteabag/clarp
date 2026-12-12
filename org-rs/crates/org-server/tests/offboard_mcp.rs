//! Interleave retirement with the real MCP routes. Only the upstream is a fixture.
use axum::body::{to_bytes, Body};
use axum::http::Request;
use axum::{routing::post, Json, Router};
use futures_util::{poll, stream};
use org_core::{create_test_user_and_token, verify_audit_chain, AppState, Role};
use serde_json::{json, Value};
use std::future::Future;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::Duration;
use tokio::sync::{oneshot, Notify};
use tokio::time::timeout;
use tower::ServiceExt;

const GATEWAY: &str = "/v1/mcp/gateway/fixture";
const WAIT: Duration = Duration::from_secs(15);

fn call(name: &str) -> Value {
    json!({"id":1,"method":"tools/call","params":{"name":name,"arguments":{"n":1}}})
}

async fn send(app: &Router, method: &str, path: &str, token: &str, body: Body) -> (u16, Value) {
    let request = Request::builder()
        .method(method)
        .uri(path)
        .header("Authorization", format!("Bearer {token}"))
        .header("Content-Type", "application/json")
        .body(body)
        .unwrap();
    let response = app.clone().oneshot(request).await.unwrap();
    let status = response.status().as_u16();
    let bytes = to_bytes(response.into_body(), 1024 * 1024).await.unwrap();
    (status, serde_json::from_slice(&bytes).unwrap())
}

async fn upload(
    app: &Router,
    method: &str,
    path: &str,
    token: &str,
    data: Value,
    change: impl Future<Output = ()>,
) -> (u16, Value) {
    let (tx, rx) = oneshot::channel::<String>();
    let pending = send(app, method, path, token, Body::from_stream(stream::once(rx)));
    tokio::pin!(pending);
    // The header extractors have run. The JSON extractor still needs the body.
    assert!(poll!(&mut pending).is_pending());
    change.await;
    tx.send(data.to_string()).unwrap();
    pending.await
}

#[derive(Default)]
struct Upstream {
    hits: AtomicUsize,
    started: Notify,
    release: Notify,
}

struct Lab {
    app: Router,
    state: AppState,
    owner: String,
    member: String,
    member_id: String,
    admin: String,
    admin_id: String,
    upstream: Arc<Upstream>,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for Lab {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl Lab {
    async fn memory() -> Self {
        Self::new(AppState::new_in_memory("Example").unwrap(), "127.0.0.1").await
    }

    async fn new(mut state: AppState, host: &str) -> Self {
        state.host_hooks = Default::default();
        let state = state.with_test_loopback_outbound();
        let account = |name: &str, role, admins: &[&str]| {
            create_test_user_and_token(
                &state,
                &format!("{name}@example.test"),
                name,
                role,
                &["team"],
                admins,
            )
            .unwrap()
        };
        let (_, owner) = account("owner", Role::OrgOwner, &[]);
        let (member_id, member) = account("member", Role::Member, &[]);
        let (admin_id, admin) = account("admin", Role::GroupAdmin, &["team"]);
        let upstream = Arc::new(Upstream::default());
        let observed = upstream.clone();
        let mock = Router::new().route(
            "/",
            post(move |Json(request): Json<Value>| {
                let observed = observed.clone();
                async move {
                    observed.hits.fetch_add(1, Ordering::SeqCst);
                    if request["id"] == "delayed" {
                        observed.started.notify_one();
                        observed.release.notified().await;
                    }
                    Json(json!({"jsonrpc":"2.0","id":request["id"],"result":"fixture-output"}))
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let task = tokio::spawn(async move { axum::serve(listener, mock).await.unwrap() });
        let lab = Self {
            app: org_server::build_app(state.clone()),
            state,
            owner,
            member,
            member_id,
            admin,
            admin_id,
            upstream,
            task,
        };
        lab.post(
            "/v1/mcp/servers",
            &lab.owner,
            json!({
                "id":"fixture","name":"Fixture","scope":"group:team",
                "url":format!("http://{host}:{port}/"),"requires_approval_tools":["edit"]
            }),
            201,
        )
        .await;
        lab
    }

    async fn post(&self, path: &str, token: &str, body: Value, expected: u16) -> Value {
        let (status, value) = send(&self.app, "POST", path, token, Body::from(body.to_string())).await;
        assert_eq!(status, expected, "{path} {:?}", value.get("error"));
        value
    }

    async fn retire(&self, id: &str) {
        self.post(&format!("/v1/users/{id}/offboard"), &self.owner, json!({}), 200)
            .await;
    }

    async fn pending(&self, token: &str) -> String {
        let reply = self.post(GATEWAY, token, call("edit"), 200).await;
        assert_eq!(reply["result"]["status"], "approval_required");
        reply["result"]["approval_id"].as_str().unwrap().into()
    }

    async fn approve(&self, id: &str) {
        let value = self
            .post(
                &format!("/v1/approvals/{id}/resolve"),
                &self.admin,
                json!({"approved":true}),
                200,
            )
            .await;
        assert_eq!(value["status"], "approved");
    }

    fn sql(&self, sql: &str) {
        self.state.db.with_conn(|c| Ok(c.execute_batch(sql)?)).unwrap();
    }

    fn count(&self, sql: &str) -> i64 {
        self.state.db.with_conn(|c| Ok(c.query_row(sql, [], |r| r.get(0))?)).unwrap()
    }

    fn check(&self, hits: usize) {
        assert_eq!(self.upstream.hits.load(Ordering::SeqCst), hits);
        assert!(self.state.db.with_conn(verify_audit_chain).unwrap().0);
    }
}

#[tokio::test]
async fn requester_cannot_leave_a_card_after_retirement_and_reactivation() {
    let s = Lab::memory().await;
    let (status, _) = upload(&s.app, "POST", GATEWAY, &s.member, call("edit"), async {
        s.retire(&s.member_id).await;
        let path = format!("/v1/users/{}", s.member_id);
        let body = Body::from(r#"{"active":true}"#);
        assert_eq!(send(&s.app, "PATCH", &path, &s.owner, body).await.0, 200);
    })
    .await;
    assert_eq!((status, s.count("SELECT count(*) FROM mcp_approvals")), (401, 0));
    assert_eq!(s.count("SELECT count(*) FROM audit_log WHERE outcome='approval_required'"), 0);
    s.check(0);
}

#[tokio::test]
async fn retired_approver_cannot_resolve_a_pending_card() {
    let s = Lab::memory().await;
    let id = s.pending(&s.member).await;
    let path = format!("/v1/approvals/{id}/resolve");
    let (status, _) = upload(
        &s.app, "POST", &path, &s.admin, json!({"decision":"approved"}), s.retire(&s.admin_id),
    )
    .await;
    let pending = s.count("SELECT count(*) FROM mcp_approvals WHERE status='pending' AND resolved_at IS NULL");
    assert_eq!((status, pending), (401, 1));
    assert_eq!(s.count("SELECT count(*) FROM audit_log WHERE action='mcp.approval.resolve'"), 0);
    let response = s.post(&path, &s.owner, json!({"status":"approve"}), 200).await;
    assert_eq!(response["status"], "approved");
    s.check(0);
}

#[tokio::test]
async fn retired_admin_cannot_change_server_during_upload() {
    let s = Lab::memory().await;
    let (status, _) = upload(
        &s.app, "PUT", "/v1/mcp/servers/fixture", &s.admin, json!({"enabled":false}),
        s.retire(&s.admin_id),
    )
    .await;
    assert_eq!((status, s.count("SELECT enabled FROM mcp_servers")), (401, 1));
    s.check(0);
}

#[tokio::test]
async fn a_pending_card_for_an_inactive_user_cannot_be_approved() {
    let s = Lab::memory().await;
    let id = s.pending(&s.member).await;
    // Simulate an older writer that disabled the user without expiring cards.
    s.sql("UPDATE users SET active=0 WHERE role='member'");
    let path = format!("/v1/approvals/{id}/resolve");
    let (status, _) = send(&s.app, "POST", &path, &s.admin, Body::from(r#"{"approved":true}"#)).await;
    assert!((400..500).contains(&status));
    assert_eq!(s.count("SELECT count(*) FROM mcp_approvals WHERE status='approved'"), 0);
    s.check(0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn competing_resolver_cannot_replace_retirement_expiry() {
    struct Disk(std::path::PathBuf);
    impl Drop for Disk {
        fn drop(&mut self) {
            std::fs::remove_dir_all(&self.0).unwrap();
        }
    }
    let disk = Disk(std::env::temp_dir().join(format!("mcp-{}", uuid::Uuid::new_v4())));
    let open = || AppState::open(&disk.0, Some("Example"), Some("test-only")).unwrap().0;
    let s = Lab::new(open(), "127.0.0.1").await;
    let other = open();
    let id = s.pending(&s.member).await;
    let path = format!("/v1/approvals/{id}/resolve");

    // Suspend the resolver's first attempt to acquire the SQLite writer.
    // The old resolver had already read 'pending' by this point.
    static BLOCKED: Notify = Notify::const_new();
    static RESUME: Mutex<Option<mpsc::Receiver<()>>> = Mutex::new(None);
    let (go, wait) = mpsc::channel();
    *RESUME.lock().unwrap() = Some(wait);
    other.db.with_conn(|c| {
        c.busy_handler(Some(|_| {
            let Some(wait) = RESUME.lock().unwrap().take() else { return false };
            BLOCKED.notify_one();
            wait.recv_timeout(WAIT).is_ok()
        }))?;
        Ok(())
    }).unwrap();
    let app = org_mcp::router().with_state(other);
    let token = s.admin.clone();
    s.sql("BEGIN IMMEDIATE");
    let resolver = tokio::spawn(async move {
        send(&app, "POST", &path, &token, Body::from(r#"{"decision":"approve"}"#)).await
    });
    timeout(WAIT, BLOCKED.notified()).await.unwrap();
    s.sql("ROLLBACK");
    s.retire(&s.member_id).await;
    go.send(()).unwrap();
    let (status, _) = resolver.await.unwrap();
    let expired = s.count("SELECT count(*) FROM mcp_approvals WHERE status='expired' AND resolved_at IS NULL");
    assert_eq!((status, expired), (409, 1));
    assert_eq!(s.count("SELECT count(*) FROM audit_log WHERE action='mcp.approval.resolve'"), 0);
    s.check(0);
}

#[test]
fn retiring_caller_during_name_resolution_prevents_dispatch() {
    retire_during_lookup(false);
}

#[test]
fn retiring_approver_during_name_resolution_prevents_dispatch() {
    retire_during_lookup(true);
}

fn retire_during_lookup(retire_approver: bool) {
    // Hold the only blocking worker so localhost lookup cannot complete.
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .max_blocking_threads(1)
        .build()
        .unwrap()
        .block_on(async {
                let s = Lab::new(AppState::new_in_memory("Example").unwrap(), "localhost").await;
                let mut request = json!({"method":"tools/list","id":2});
                if retire_approver {
                    let id = s.pending(&s.member).await;
                    s.approve(&id).await;
                    request = call("edit");
                    request["params"]["approval_id"] = json!(id);
                }
                let (go, wait) = mpsc::channel();
                let (ready, started) = oneshot::channel();
                let hold = tokio::task::spawn_blocking(move || {
                    ready.send(()).unwrap();
                    wait.recv_timeout(WAIT).unwrap();
                });
                started.await.unwrap();
                let body = Body::from(request.to_string());
                let pending = send(&s.app, "POST", GATEWAY, &s.member, body);
                tokio::pin!(pending);
                assert!(poll!(&mut pending).is_pending());
                s.retire(if retire_approver { &s.admin_id } else { &s.member_id }).await;
                go.send(()).unwrap();
                hold.await.unwrap();
                let (status, _) = pending.await;
                assert_eq!((status, s.upstream.hits.load(Ordering::SeqCst)), (if retire_approver { 403 } else { 401 }, 0));
                if retire_approver {
                    assert_eq!(s.count("SELECT count(*) FROM mcp_approvals WHERE status='expired'"), 1);
                }
                s.check(0);
        });
}

#[tokio::test]
async fn completed_call_keeps_its_audit_but_returns_no_result_after_retirement() {
    let s = Lab::memory().await;
    let id = s.pending(&s.member).await;
    s.approve(&id).await;
    let mut request = call("edit");
    request["id"] = json!("delayed");
    request["params"]["_meta"] = json!({"approval_id": id});
    let body = Body::from(request.to_string());
    let pending = send(&s.app, "POST", GATEWAY, &s.member, body);
    tokio::pin!(pending);
    tokio::select! {
        result = timeout(WAIT, s.upstream.started.notified()) => {
            result.unwrap();
            s.retire(&s.member_id).await;
        },
        _ = &mut pending => panic!("expected a delayed upstream result"),
    }
    s.upstream.release.notify_one();
    let (status, response) = pending.await;
    assert_eq!(s.count("SELECT count(*) FROM mcp_approvals WHERE status='consumed'"), 1);
    assert_eq!(s.count("SELECT count(*) FROM audit_log WHERE action='mcp.tools.call' AND outcome='allowed' AND json_extract(metadata_json,'$.upstream_status')=200"), 1);
    assert_eq!(s.count("SELECT count(*) FROM audit_log WHERE action='user_offboarded'"), 1);
    s.check(1);
    assert_eq!(status, 401);
    assert!(!response.to_string().contains("fixture-output"));
}

#[tokio::test]
async fn enrolled_runner_can_still_request_and_use_approval() {
    let s = Lab::memory().await;
    let enrollment = s.post("/v1/runners", &s.owner, json!({"name":"test","groups":["team"]}), 201).await;
    let runner = s.post("/v1/runners/enroll", "", json!({"enrollment_token":enrollment["enrollment_token"]}), 200).await;
    let token = runner["host_token"].as_str().unwrap();
    let id = s.pending(token).await;
    s.approve(&id).await;
    let mut request = call("edit");
    request["params"]["arguments"]["approval_id"] = json!(id);
    let reply = s.post(GATEWAY, token, request, 200).await;
    assert_eq!(reply["result"], "fixture-output");
    s.check(1);
}
