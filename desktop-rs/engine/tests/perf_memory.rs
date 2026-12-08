//! End-to-end engine tests for Wave 5 bandwidth & polling optimizations:
//! - ETag `If-None-Match` / `304 Not Modified` short-circuit on `/agents/snapshot`
//!   and `/artifacts` (zero body bytes, zero JSON re-decode, preserved across
//!   same-Host reconnects).
//! - Active-only snapshot sync (`?include_archived=false`) with lazy paginated
//!   `GET /agents/archived` loading only when the user opens Archived chats.
//! - Default `GET /intentions?include_uncaptured=false` + lazy toggle + SSE
//!   burst suppression when hidden.

use std::collections::HashMap;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use clarp_core::settings::Settings;
use clarp_engine::{Config, Engine};
use serde_json::json;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

#[derive(Debug, Clone)]
struct RecordedRequest {
    method: String,
    target: String,
    if_none_match: Option<String>,
    status: u16,
    at: Instant,
}

struct MockHostState {
    requests: Vec<RecordedRequest>,
    snapshot_etag: String,
    artifacts_etag: String,
    sse_events: Vec<String>,
    slim_plans: bool,
    host_down: bool,
    extra_agents: usize,
}

struct MockHost {
    base: String,
    state: Arc<Mutex<MockHostState>>,
    _runtime: tokio::runtime::Runtime,
}

impl MockHost {
    fn start() -> Self {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("mock runtime");
        let state = Arc::new(Mutex::new(MockHostState {
            requests: Vec::new(),
            snapshot_etag: "W/\"snap-v1\"".to_owned(),
            artifacts_etag: "W/\"art-v1\"".to_owned(),
            sse_events: Vec::new(),
            slim_plans: false,
            host_down: false,
            extra_agents: 0,
        }));
        let shared = state.clone();
        let addr = runtime.block_on(async move {
            let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
            let addr = listener.local_addr().expect("addr");
            tokio::spawn(async move {
                while let Ok((mut socket, _)) = listener.accept().await {
                    let shared = shared.clone();
                    tokio::spawn(async move {
                        let mut buf = Vec::new();
                        let mut chunk = [0u8; 4096];
                        loop {
                            match socket.read(&mut chunk).await {
                                Ok(0) | Err(_) => return,
                                Ok(n) => {
                                    buf.extend_from_slice(&chunk[..n]);
                                    if buf.windows(4).any(|w| w == b"\r\n\r\n") {
                                        break;
                                    }
                                }
                            }
                        }
                        let raw = String::from_utf8_lossy(&buf);
                        let mut lines = raw.lines();
                        let first = lines.next().unwrap_or_default();
                        let mut parts = first.split_whitespace();
                        let method = parts.next().unwrap_or_default().to_owned();
                        let target = parts.next().unwrap_or_default().to_owned();
                        let mut headers: HashMap<String, String> = HashMap::new();
                        for line in lines {
                            if line.is_empty() {
                                break;
                            }
                            if let Some((k, v)) = line.split_once(':') {
                                headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_owned());
                            }
                        }
                        let inm = headers.get("if-none-match").cloned();
                        let (path, query) = target.split_once('?').unwrap_or((target.as_str(), ""));

                        if path == "/events" {
                            let down = shared.lock().unwrap().host_down;
                            if down {
                                shared.lock().unwrap().requests.push(RecordedRequest {
                                    method,
                                    target: target.clone(),
                                    if_none_match: inm,
                                    status: 503,
                                    at: Instant::now(),
                                });
                                let resp = "HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                                let _ = socket.write_all(resp.as_bytes()).await;
                                return;
                            }
                            shared.lock().unwrap().requests.push(RecordedRequest {
                                method,
                                target: target.clone(),
                                if_none_match: inm,
                                status: 200,
                                at: Instant::now(),
                            });
                            let header = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nCache-Control: no-cache\r\nConnection: keep-alive\r\n\r\n: connected\n\n";
                            if socket.write_all(header.as_bytes()).await.is_err() {
                                return;
                            }
                            let mut sent = 0usize;
                            loop {
                                tokio::time::sleep(Duration::from_millis(20)).await;
                                let (down, pending) = {
                                    let st = shared.lock().unwrap();
                                    let slice = if sent < st.sse_events.len() {
                                        let slice = st.sse_events[sent..].to_vec();
                                        sent = st.sse_events.len();
                                        slice
                                    } else {
                                        Vec::new()
                                    };
                                    (st.host_down, slice)
                                };
                                if down {
                                    return;
                                }
                                for event in pending {
                                    let frame = format!("data: {event}\n\n");
                                    if socket.write_all(frame.as_bytes()).await.is_err() {
                                        return;
                                    }
                                }
                            }
                        }

                        let (slim_plans, host_down, extra_agents) = {
                            let st = shared.lock().unwrap();
                            (st.slim_plans, st.host_down, st.extra_agents)
                        };
                        let (status, etag_out, body) = match path {
                            "/server-info" if host_down => (503u16, None, String::new()),
                            "/server-info" => (
                                200u16,
                                None,
                                if slim_plans {
                                    json!({
                                        "name": "PerfHost",
                                        "clarp_version": "1.0.0",
                                        "server_id": "srv-perf-1",
                                        "contract": {"host": 233, "min_ios": 1, "features": {"artifact_summary_v1": 990}},
                                        "capabilities": {
                                            "version": 1,
                                            "features": ["list_etags", "snapshot_without_archived", "artifact_summary_v1"]
                                        }
                                    })
                                    .to_string()
                                } else {
                                    json!({
                                        "name": "PerfHost",
                                        "clarp_version": "1.0.0",
                                        "server_id": "srv-perf-1",
                                        "contract": {"host": 233, "min_ios": 1},
                                        "capabilities": {
                                            "version": 1,
                                            "features": ["list_etags", "snapshot_without_archived"]
                                        }
                                    })
                                    .to_string()
                                },
                            ),
                            "/agents/snapshot" => {
                                let tag = shared.lock().unwrap().snapshot_etag.clone();
                                if inm.as_deref() == Some(tag.as_str()) {
                                    (304, Some(tag), String::new())
                                } else if extra_agents > 0 {
                                    let agents: Vec<serde_json::Value> = (0..extra_agents)
                                        .map(|i| {
                                            json!({
                                                "agent_id": format!("ag-{i:02}"),
                                                "session": format!("chat-{i:02}"),
                                                "persona": format!("Agent {i:02}"),
                                                "backend": "claude",
                                                "state": "idle",
                                                "conversation_id": format!("conv-chat-{i:02}"),
                                                "head_revision": 1,
                                                "last_activity": 1_790_001_000i64 - i as i64
                                            })
                                        })
                                        .collect();
                                    (
                                        200,
                                        Some(tag),
                                        json!({
                                            "agents": agents,
                                            "archived_count": 0,
                                            "personas": [],
                                            "available_mcp_servers": []
                                        })
                                        .to_string(),
                                    )
                                } else if query.contains("include_archived=false") || query.contains("include_archived=0") {
                                    (
                                        200,
                                        Some(tag),
                                        json!({
                                            "agents": [{
                                                "agent_id": "ag-1",
                                                "session": "rachel",
                                                "persona": "Rachel",
                                                "backend": "claude",
                                                "state": "idle",
                                                "last_activity": 1_790_000_100i64
                                            }],
                                            "archived_count": 2,
                                            "personas": [],
                                            "available_mcp_servers": []
                                        })
                                        .to_string(),
                                    )
                                } else {
                                    (
                                        200,
                                        Some(tag),
                                        json!({
                                            "agents": [
                                                {
                                                    "agent_id": "ag-1",
                                                    "session": "rachel",
                                                    "persona": "Rachel",
                                                    "backend": "claude",
                                                    "state": "idle",
                                                    "last_activity": 1_790_000_100i64
                                                },
                                                {
                                                    "agent_id": "ag-2",
                                                    "session": "old-1",
                                                    "persona": "Old One",
                                                    "backend": "claude",
                                                    "state": "idle",
                                                    "archived_at": 1_790_000_050i64,
                                                    "last_activity": 1_790_000_050i64
                                                },
                                                {
                                                    "agent_id": "ag-3",
                                                    "session": "old-2",
                                                    "persona": "Old Two",
                                                    "backend": "claude",
                                                    "state": "idle",
                                                    "archived_at": 1_790_000_040i64,
                                                    "last_activity": 1_790_000_040i64
                                                }
                                            ],
                                            "personas": [],
                                            "available_mcp_servers": []
                                        })
                                        .to_string(),
                                    )
                                }
                            }
                            "/agents/archived" => {
                                if query.contains("cursor=page2") {
                                    (
                                        200,
                                        None,
                                        json!({
                                            "agents": [{
                                                "agent_id": "ag-3",
                                                "session": "old-2",
                                                "persona": "Old Two",
                                                "backend": "claude",
                                                "state": "idle",
                                                "archived_at": 1_790_000_040i64,
                                                "last_activity": 1_790_000_040i64
                                            }],
                                            "next_cursor": null,
                                            "total": 2
                                        })
                                        .to_string(),
                                    )
                                } else {
                                    (
                                        200,
                                        None,
                                        json!({
                                            "agents": [{
                                                "agent_id": "ag-2",
                                                "session": "old-1",
                                                "persona": "Old One",
                                                "backend": "claude",
                                                "state": "idle",
                                                "archived_at": 1_790_000_050i64,
                                                "last_activity": 1_790_000_050i64
                                            }],
                                            "next_cursor": "page2",
                                            "total": 2
                                        })
                                        .to_string(),
                                    )
                                }
                            }
                            "/artifacts" => {
                                let tag = shared.lock().unwrap().artifacts_etag.clone();
                                if inm.as_deref() == Some(tag.as_str()) {
                                    (304, Some(tag), String::new())
                                } else if slim_plans {
                                    (
                                        200,
                                        Some(tag),
                                        json!({
                                            "artifacts": [
                                                {
                                                    "artifact_id": "plan-goal-1",
                                                    "type": "plan",
                                                    "title": "Wave 4 Goal Plan",
                                                    "summary": "Slim goal plan",
                                                    "status": "active",
                                                    "session": "rachel",
                                                    "updated_at": 1_790_000_200i64,
                                                    "plan": {
                                                        "plan_id": "p-goal-1",
                                                        "title": "Wave 4 Goal Plan",
                                                        "status": "active",
                                                        "revision": 4,
                                                        "total_count": 2,
                                                        "completed_count": 1,
                                                        "items": [
                                                            {"id": "s1", "title": "Clipped step title…", "detail": "", "status": "completed"},
                                                            {"id": "s2", "title": "Hydrate on open", "detail": "", "status": "in_progress"}
                                                        ],
                                                        "goal": {
                                                            "outcome": "Clipped outcome…",
                                                            "limits": "",
                                                            "criteria": [],
                                                            "history_omitted": {
                                                                "reason": "summary",
                                                                "count": 2,
                                                                "last_at": 1_790_000_200i64,
                                                                "digest": "h1:1111111111111111111111111111111111111111111111111111111111111111"
                                                            }
                                                        }
                                                    }
                                                },
                                                {
                                                    "artifact_id": "plan-stripped-1",
                                                    "type": "plan",
                                                    "title": "Stripped Plan One",
                                                    "summary": "Metadata only",
                                                    "status": "active",
                                                    "session": "rachel",
                                                    "has_plan": true,
                                                    "plan": null,
                                                    "updated_at": 1_790_000_150i64
                                                },
                                                {
                                                    "artifact_id": "plan-stripped-2",
                                                    "type": "plan",
                                                    "title": "Stripped Plan Two",
                                                    "summary": "Omitted marker",
                                                    "status": "active",
                                                    "session": "rachel",
                                                    "plan_omitted": {"reason": "summary", "updated_at": 1_790_000_120i64},
                                                    "updated_at": 1_790_000_120i64
                                                }
                                            ]
                                        })
                                        .to_string(),
                                    )
                                } else {
                                    (
                                        200,
                                        Some(tag),
                                        json!({
                                            "artifacts": [{
                                                "artifact_id": "art-1",
                                                "type": "document",
                                                "title": "Report",
                                                "session": "rachel",
                                                "updated_at": 1_790_000_100i64
                                            }]
                                        })
                                        .to_string(),
                                    )
                                }
                            }
                            "/artifacts/plan-goal-1" => (
                                200,
                                None,
                                json!({
                                    "artifact": {
                                        "artifact_id": "plan-goal-1",
                                        "type": "plan",
                                        "title": "Wave 4 Goal Plan",
                                        "summary": "Slim goal plan",
                                        "status": "active",
                                        "session": "rachel",
                                        "updated_at": 1_790_000_200i64,
                                        "plan": {
                                            "plan_id": "p-goal-1",
                                            "title": "Wave 4 Goal Plan",
                                            "status": "active",
                                            "revision": 4,
                                            "total_count": 2,
                                            "completed_count": 1,
                                            "items": [
                                                {"id": "s1", "title": "Full unclipped step title for step one", "detail": "Verified end-to-end detail", "status": "completed"},
                                                {"id": "s2", "title": "Hydrate on open", "detail": "Fetch full plan from GET /artifacts/<id>", "status": "in_progress"}
                                            ],
                                            "goal": {
                                                "outcome": "Full unclipped goal outcome text",
                                                "limits": "Zero regressions allowed",
                                                "criteria": [{"id": "c1", "text": "Desktop CI green", "evidence": "All suites green"}],
                                                "history": [
                                                    {"at": 1_790_000_100i64, "kind": "created"},
                                                    {"at": 1_790_000_200i64, "kind": "checked"}
                                                ]
                                            }
                                        }
                                    }
                                })
                                .to_string(),
                            ),
                            "/artifacts/plan-stripped-1" => (
                                200,
                                None,
                                json!({
                                    "artifact": {
                                        "artifact_id": "plan-stripped-1",
                                        "type": "plan",
                                        "title": "Stripped Plan One",
                                        "status": "active",
                                        "session": "rachel",
                                        "updated_at": 1_790_000_150i64,
                                        "content": {
                                            "plan": {
                                                "plan_id": "p-stripped-1",
                                                "title": "Stripped Plan One",
                                                "status": "active",
                                                "total_count": 1,
                                                "completed_count": 0,
                                                "items": [{"id": "a1", "title": "Hydrated from content.plan", "detail": "Complete body", "status": "in_progress"}]
                                            }
                                        }
                                    }
                                })
                                .to_string(),
                            ),
                            "/artifacts/plan-stripped-2" => (
                                200,
                                None,
                                json!({
                                    "artifact": {
                                        "artifact_id": "plan-stripped-2",
                                        "type": "plan",
                                        "title": "Stripped Plan Two",
                                        "status": "active",
                                        "session": "rachel",
                                        "updated_at": 1_790_000_120i64,
                                        "plan": {
                                            "plan_id": "p-stripped-2",
                                            "title": "Stripped Plan Two",
                                            "status": "active",
                                            "total_count": 1,
                                            "completed_count": 1,
                                            "items": [{"id": "b1", "title": "Hydrated from top-level plan", "detail": "Done", "status": "completed"}]
                                        }
                                    }
                                })
                                .to_string(),
                            ),
                            "/attention" => (200, None, json!({"items": []}).to_string()),
                            "/background-jobs" => (200, None, json!({"jobs": []}).to_string()),
                            "/agent-conversations" => (200, None, json!({"conversations": []}).to_string()),
                            "/intentions" => {
                                let omit = query.contains("include_uncaptured=false");
                                let uncaptured = if omit {
                                    json!([])
                                } else {
                                    json!([{
                                        "id": "proj-1",
                                        "title": "Unlinked goal",
                                        "status": "active",
                                        "source": "projected",
                                        "updated_at": 1_790_000_100i64
                                    }])
                                };
                                (
                                    200,
                                    None,
                                    json!({
                                        "items": [{
                                            "id": "int-1",
                                            "title": "Tracked intention",
                                            "status": "active",
                                            "updated_at": 1_790_000_100i64
                                        }],
                                        "uncaptured_activity": uncaptured,
                                        "summary": {
                                            "total": 1,
                                            "active": 1,
                                            "in_flight": 1,
                                            "attention": 0,
                                            "uncaptured_count": 1
                                        },
                                        "updated_at": 1_790_000_100i64
                                    })
                                    .to_string(),
                                )
                            }
                            "/log" => {
                                let session = query
                                    .split('&')
                                    .filter_map(|p| p.split_once('='))
                                    .find(|(k, _)| *k == "session")
                                    .map(|(_, v)| v)
                                    .unwrap_or("rachel");
                                let after_rev = query
                                    .split('&')
                                    .filter_map(|p| p.split_once('='))
                                    .find(|(k, _)| *k == "after_revision")
                                    .and_then(|(_, v)| v.parse::<i64>().ok());
                                let turns = if after_rev.is_some_and(|r| r >= 1) {
                                    json!([])
                                } else {
                                    json!([{
                                        "id": format!("m-{session}-1"),
                                        "role": "assistant",
                                        "text": format!("Hello from {session}"),
                                        "revision": 1,
                                        "timestamp": "2026-12-08T00:00:00Z"
                                    }])
                                };
                                (
                                    200,
                                    None,
                                    json!({
                                        "conversation_id": format!("conv-{session}"),
                                        "turns": turns,
                                        "latest_revision": 1,
                                        "has_more": false,
                                        "missing": false
                                    })
                                    .to_string(),
                                )
                            }
                            _ => (200, None, json!({"ok": true}).to_string()),
                        };

                        shared.lock().unwrap().requests.push(RecordedRequest {
                            method,
                            target,
                            if_none_match: inm,
                            status,
                            at: Instant::now(),
                        });

                        let status_line = match status {
                            304 => "HTTP/1.1 304 Not Modified",
                            503 => "HTTP/1.1 503 Service Unavailable",
                            _ => "HTTP/1.1 200 OK",
                        };
                        let etag_header = etag_out.map(|e| format!("ETag: {e}\r\n")).unwrap_or_default();
                        let response = if status == 304 {
                            format!("{status_line}\r\n{etag_header}Content-Length: 0\r\nConnection: close\r\n\r\n")
                        } else {
                            format!(
                                "{status_line}\r\nContent-Type: application/json\r\n{etag_header}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                                body.len()
                            )
                        };
                        let _ = socket.write_all(response.as_bytes()).await;
                    });
                }
            });
            addr
        });
        Self {
            base: format!("http://{addr}"),
            state,
            _runtime: runtime,
        }
    }

    fn requests(&self, path_prefix: &str) -> Vec<RecordedRequest> {
        self.state
            .lock()
            .unwrap()
            .requests
            .iter()
            .filter(|r| r.target == path_prefix || r.target.starts_with(&format!("{path_prefix}?")))
            .cloned()
            .collect()
    }

    fn push_sse(&self, event: serde_json::Value) {
        self.state
            .lock()
            .unwrap()
            .sse_events
            .push(event.to_string());
    }

    fn set_slim_plans(&self, on: bool) {
        self.state.lock().unwrap().slim_plans = on;
    }

    fn set_host_down(&self, down: bool) {
        self.state.lock().unwrap().host_down = down;
    }

    fn set_extra_agents(&self, count: usize) {
        self.state.lock().unwrap().extra_agents = count;
    }
}

struct MiniDriver {
    engine: Engine,
    woken: Arc<(Mutex<bool>, Condvar)>,
}

impl MiniDriver {
    fn new(base: &str) -> Self {
        let woken = Arc::new((Mutex::new(false), Condvar::new()));
        let signal = woken.clone();
        let engine = Engine::new(
            Config {
                base_url: base.into(),
                token: "test-token".into(),
                settings: Settings::in_memory(),
                workspace_store: None,
                keyring: false,
                transcript_cache: None,
                form_events: None,
            },
            move || {
                let (lock, cv) = &*signal;
                *lock.lock().unwrap() = true;
                cv.notify_all();
            },
        )
        .expect("engine");
        Self { engine, woken }
    }

    fn until(&mut self, what: &str, mut done: impl FnMut(&Engine) -> bool) {
        let deadline = Instant::now() + Duration::from_secs(6);
        loop {
            let _ = self.engine.pump();
            if done(&self.engine) {
                return;
            }
            let left = deadline.saturating_duration_since(Instant::now());
            assert!(!left.is_zero(), "timed out waiting for {what}");
            let (lock, cv) = &*self.woken;
            let mut guard = lock.lock().unwrap();
            if !*guard {
                let (g, _) = cv
                    .wait_timeout(guard, left.min(Duration::from_millis(25)))
                    .unwrap();
                guard = g;
            }
            *guard = false;
        }
    }

    fn settle(&mut self, duration: Duration) {
        let deadline = Instant::now() + duration;
        while Instant::now() < deadline {
            let _ = self.engine.pump();
            std::thread::sleep(Duration::from_millis(15));
        }
        let _ = self.engine.pump();
    }
}

#[test]
fn snapshot_and_artifacts_short_circuit_on_etag_304_and_load_archived_lazily() {
    let host = MockHost::start();
    let mut d = MiniDriver::new(&host.base);
    d.engine.start();

    d.until("active-only snapshot and SSE connected", |e| {
        e.connected()
            && e.snapshot_without_archived()
            && e.roster().agents().len() == 1
            && e.archived_count() == 2
            && host.requests("/agents/snapshot").iter().any(|r| {
                r.method == "GET"
                    && r.target == "/agents/snapshot?include_archived=false"
                    && r.status == 200
            })
    });
    // Routine snapshot sync requested ?include_archived=false and did NOT load /agents/archived.
    let snaps = host.requests("/agents/snapshot");
    assert!(
        snaps.iter().any(|r| r.method == "GET"
            && r.target == "/agents/snapshot?include_archived=false"
            && r.if_none_match.is_none()
            && r.status == 200),
        "expected active-only snapshot: {snaps:?}"
    );
    assert!(
        host.requests("/agents/archived").is_empty(),
        "archived list must stay lazy until opened"
    );
    assert_eq!(d.engine.archived().agents().len(), 0);
    assert_eq!(d.engine.archived_count(), 2);

    // Wait for initial Updates /artifacts load (200 OK).
    d.engine.load_updates();
    d.until("initial artifacts loaded", |e| {
        e.update_artifacts().len() == 1 && !e.updates_loading()
    });
    let _ = d.engine.take_list_traffic();

    // Wait out SNAPSHOT_MIN_INTERVAL so refresh_agents sends immediately.
    d.settle(Duration::from_millis(750));
    let before_snap_304 = d.engine.snapshot_not_modified_count();
    d.engine.refresh_agents();
    d.until("snapshot 304 short-circuit", |e| {
        e.snapshot_not_modified_count() > before_snap_304
    });
    assert!(
        host.requests("/agents/snapshot").iter().any(|r| {
            r.method == "GET"
                && r.target == "/agents/snapshot?include_archived=false"
                && r.if_none_match.as_deref() == Some("W/\"snap-v1\"")
                && r.status == 304
        }),
        "expected conditional If-None-Match 304 on /agents/snapshot?include_archived=false"
    );

    // Artifacts refresh returns 304 Not Modified with 0 body bytes.
    let before_art_304 = d.engine.artifacts_not_modified_count();
    d.engine.load_updates();
    d.until("artifacts 304 short-circuit", |e| {
        e.artifacts_not_modified_count() > before_art_304 && !e.updates_loading()
    });
    assert!(
        host.requests("/artifacts").iter().any(|r| {
            r.method == "GET"
                && r.if_none_match.as_deref() == Some("W/\"art-v1\"")
                && r.status == 304
        }),
        "expected conditional If-None-Match 304 on /artifacts"
    );
    let traffic = d.engine.take_list_traffic();
    assert_eq!(traffic["artifacts"].requests, 1);
    assert_eq!(traffic["artifacts"].bytes, 0, "304 transfers 0 bytes");
    assert_eq!(
        d.engine.update_artifacts().len(),
        1,
        "existing artifacts stay intact on 304"
    );

    // Same-Host reconnect preserves ETag and hits 304 Not Modified.
    d.settle(Duration::from_millis(750));
    let before_reconnect_304 = d.engine.snapshot_not_modified_count();
    d.engine.reconnect();
    d.until("reconnect snapshot 304", |e| {
        e.connected() && e.snapshot_not_modified_count() > before_reconnect_304
    });

    // Opening Archived lazily loads page 1 of GET /agents/archived, then load_more fetches page 2.
    d.engine.set_archived_open(true);
    d.until("archived page 1 loaded", |e| {
        e.archived().agents().len() == 1 && e.has_more_archived()
    });
    assert_eq!(d.engine.archived().agents()[0].session, "old-1");
    assert_eq!(host.requests("/agents/archived").len(), 1);

    d.engine.load_more_archived_agents();
    d.until("archived page 2 loaded", |e| {
        e.archived().agents().len() == 2 && !e.has_more_archived()
    });
    assert_eq!(host.requests("/agents/archived").len(), 2);
}

#[test]
fn intentions_omits_uncaptured_by_default_and_suppresses_hidden_fleet_sse_storms() {
    let host = MockHost::start();
    let mut d = MiniDriver::new(&host.base);
    d.engine.start();
    d.until("connected", |e| e.connected());

    // Default load sends ?include_uncaptured=false, preserving summary.uncaptured_count.
    d.engine.set_intentions_watching(true);
    d.engine.load_intentions();
    d.until("intentions loaded", |e| {
        !e.intentions_loading() && e.intentions().len() == 1
    });
    assert_eq!(d.engine.uncaptured_intentions().len(), 0);
    assert_eq!(d.engine.intentions_summary().uncaptured_count, 1);
    assert_eq!(
        host.requests("/intentions")[0].target,
        "/intentions?include_uncaptured=false"
    );

    // Toggling uncaptured ON fetches full /intentions.
    d.engine.set_intentions_include_uncaptured(true);
    d.until("uncaptured loaded", |e| {
        !e.intentions_loading() && e.uncaptured_intentions().len() == 1
    });
    assert_eq!(
        host.requests("/intentions").last().unwrap().target,
        "/intentions"
    );

    // Leave Intentions surface: noisy fleet SSE bursts must NOT refetch /intentions.
    d.engine.set_intentions_watching(false);
    let count_before = host.requests("/intentions").len();
    for i in 0..10 {
        host.push_sse(json!({"type": "artifact-updated", "artifact_id": format!("a-{i}")}));
        host.push_sse(json!({"type": "message-sent", "session": "rachel"}));
        host.push_sse(json!({"type": "turn-completed", "session": "rachel"}));
    }
    d.settle(Duration::from_millis(300));
    assert_eq!(
        host.requests("/intentions").len(),
        count_before,
        "hidden Intentions surface must ignore noisy fleet SSE events"
    );
}

#[test]
fn slim_plan_artifacts_hydrate_on_demand_with_bounded_cache() {
    use clarp_engine::Hydration;

    let host = MockHost::start();
    host.set_slim_plans(true);
    let mut d = MiniDriver::new(&host.base);
    d.engine.start();
    d.until("connected with summary-v1", |e| {
        e.connected() && e.artifact_summary_enabled()
    });

    d.engine.load_updates();
    d.until("slim plan list loaded", |e| {
        e.update_artifacts().len() == 3 && !e.updates_loading()
    });

    // Listing slim plan artifacts must NOT eagerly fetch GET /artifacts/<id>.
    assert_eq!(host.requests("/artifacts/plan-goal-1").len(), 0);
    assert_eq!(host.requests("/artifacts/plan-stripped-1").len(), 0);
    assert_eq!(host.requests("/artifacts/plan-stripped-2").len(), 0);
    assert_eq!(
        d.engine.artifact_hydration("plan-goal-1"),
        Hydration::Omitted
    );
    assert_eq!(
        d.engine.artifact_hydration("plan-stripped-1"),
        Hydration::Omitted
    );
    assert_eq!(
        d.engine.artifact_hydration("plan-stripped-2"),
        Hydration::Omitted
    );

    // Opening a Wave 4 slimmed goal plan hydrates step details, unclipped titles,
    // goal outcome/limits/criteria, and full goal history via GET /artifacts/<id>.
    d.engine.set_artifact_in_view(Some("plan-goal-1"));
    d.until("wave 4 goal plan hydrated", |e| {
        e.artifact_hydration("plan-goal-1") == Hydration::Ready
    });
    assert_eq!(host.requests("/artifacts/plan-goal-1").len(), 1);
    let hydrated_goal = d.engine.artifact_by_id("plan-goal-1").expect("plan-goal-1");
    assert_eq!(
        hydrated_goal["plan"]["items"][0]["detail"],
        json!("Verified end-to-end detail")
    );
    assert_eq!(
        hydrated_goal["plan"]["items"][0]["title"],
        json!("Full unclipped step title for step one")
    );
    assert_eq!(
        hydrated_goal["plan"]["goal"]["limits"],
        json!("Zero regressions allowed")
    );
    assert_eq!(
        hydrated_goal["plan"]["goal"]["criteria"][0]["evidence"],
        json!("All suites green")
    );
    assert_eq!(
        hydrated_goal["plan"]["goal"]["history"]
            .as_array()
            .map(Vec::len),
        Some(2)
    );

    // Reloading the artifact list keeps the hydrated full plan from cache (0 new item GETs).
    d.engine.load_updates();
    d.until("reloaded list", |e| !e.updates_loading());
    assert_eq!(host.requests("/artifacts/plan-goal-1").len(), 1);
    assert_eq!(
        d.engine.artifact_by_id("plan-goal-1").unwrap()["plan"]["items"][0]["detail"],
        json!("Verified end-to-end detail")
    );

    // Opening a stripped `has_plan: true` plan hydrates `content.plan` on demand.
    d.engine.set_artifact_in_view(Some("plan-stripped-1"));
    d.until("stripped plan 1 hydrated", |e| {
        e.artifact_hydration("plan-stripped-1") == Hydration::Ready
    });
    assert_eq!(host.requests("/artifacts/plan-stripped-1").len(), 1);
    let stripped_1 = d
        .engine
        .artifact_by_id("plan-stripped-1")
        .expect("plan-stripped-1");
    assert_eq!(
        stripped_1["plan"]["items"][0]["title"],
        json!("Hydrated from content.plan")
    );

    // Bounded cache: cap to 1 entry and hydrate `plan-stripped-2`; older plans evict cleanly.
    d.engine.set_artifact_in_view(None);
    d.engine.set_artifact_cache_limits(1, 1 << 20);
    d.engine.need_artifact("plan-stripped-2");
    d.until("stripped plan 2 hydrated", |e| {
        e.artifact_hydration("plan-stripped-2") == Hydration::Ready
    });
    d.engine.release_artifact("plan-stripped-2");
    assert_eq!(d.engine.artifact_cache_size().0, 1);
    assert_eq!(
        d.engine.artifact_hydration("plan-goal-1"),
        Hydration::Omitted
    );
    assert_eq!(
        d.engine.artifact_hydration("plan-stripped-1"),
        Hydration::Omitted
    );
}

#[test]
fn offline_sse_backoff_caps_suppresses_list_polls_and_wakes_immediately() {
    let host = MockHost::start();
    let mut d = MiniDriver::new(&host.base);
    d.engine.set_outage_grace(Duration::from_millis(200));
    d.engine.set_sse_timing(clarp_core::endpoint::SseTiming {
        watchdog: Duration::from_secs(5),
        initial_reconnect: Duration::from_millis(20),
        maximum_reconnect: Duration::from_millis(120),
    });
    d.engine.start();
    d.until("live", |e| e.connected() && e.connection_state() == "live");

    // Initial Updates load while online.
    d.engine.load_updates();
    d.until("updates loaded", |e| {
        !e.updates_loading() && !e.update_artifacts().is_empty()
    });

    // Simulate unreachable Host / offline laptop: drop SSE and answer 503.
    host.set_host_down(true);
    d.until("outage shown", |e| {
        !e.connected() && e.outage_active() && e.connection_state() == "reconnecting"
    });

    // Periodic list polls must NOT spin /artifacts, /attention, or /background-jobs while offline.
    let artifacts_before = host.requests("/artifacts").len();
    let attention_before = host.requests("/attention").len();
    let jobs_before = host.requests("/background-jobs").len();
    for _ in 0..3 {
        d.engine.poll_updates();
    }
    d.settle(Duration::from_millis(200));
    assert_eq!(host.requests("/artifacts").len(), artifacts_before);
    assert_eq!(host.requests("/attention").len(), attention_before);
    assert_eq!(host.requests("/background-jobs").len(), jobs_before);

    // Wait until SSE has entered the escalated prolonged-outage backoff
    // (attempt >= 10 -> 960ms..1800ms sleep per attempt).
    d.until("escalated offline SSE backoff", |_| {
        host.requests("/events")
            .iter()
            .filter(|r| r.status == 503)
            .count()
            >= 11
    });
    let failed: Vec<RecordedRequest> = host
        .requests("/events")
        .into_iter()
        .filter(|r| r.status == 503)
        .collect();
    let last_gap = failed[failed.len() - 1]
        .at
        .saturating_duration_since(failed[failed.len() - 2].at);
    assert!(
        last_gap >= Duration::from_millis(400),
        "expected escalated offline backoff gap >= 400ms, got {last_gap:?}"
    );

    // Host comes back while SSE is asleep in its long (~1.4s) backoff wait:
    // wake_from_sleep() must immediately wake SSE and reset backoff.
    host.set_host_down(false);
    let wake_started = Instant::now();
    d.engine.wake_from_sleep();
    d.until("reconnected immediately after wake", |e| {
        e.connected() && e.connection_state() == "live" && !e.outage_active()
    });
    assert!(
        wake_started.elapsed() < Duration::from_millis(900),
        "expected immediate wake reconnect (<900ms), took {:?}",
        wake_started.elapsed()
    );
}

#[test]
fn inactive_conversations_evict_lru_protecting_open_panes_and_rehydrate_seamlessly() {
    let host = MockHost::start();
    host.set_extra_agents(20);
    let mut d = MiniDriver::new(&host.base);
    d.engine.start();
    d.until("live with 20 agents", |e| {
        e.connected() && e.connection_state() == "live" && e.roster().agents().len() == 20
    });

    // Open chat-00 in the first pane, then split a second pane showing chat-01.
    d.engine.select("chat-00");
    d.until("chat-00 loaded", |e| {
        e.conversation("chat-00").is_some_and(|c| c.len() == 1) && !e.log_pending("chat-00")
    });
    let pane_a = d.engine.panes().active_pane_id().to_owned();
    d.engine.with_panes(|p| p.split_active("vertical", "chat-01"));
    d.until("chat-01 loaded in split pane", |e| {
        e.conversation("chat-01").is_some_and(|c| c.len() == 1) && !e.log_pending("chat-01")
    });

    // Return focus to pane A while chat-01 stays visible in pane B, then walk
    // through chat-02 ..= chat-19 so 19 inactive chats accumulate over the cap.
    d.engine.with_panes(|p| p.focus_pane(&pane_a));
    d.until("chat-00 settled", |e| !e.log_pending("chat-00"));
    for i in 2..20 {
        let session = format!("chat-{i:02}");
        d.engine.select(&session);
        d.until("visited chat loaded", |e| {
            e.conversation(&session).is_some_and(|c| c.len() == 1) && !e.log_pending(&session)
        });
    }

    // Both shown pane sessions (chat-19 in pane A, chat-01 in pane B) stay in RAM,
    // plus exactly MAX_INACTIVE_CONVERSATIONS (12) most recently visited inactive chats.
    assert!(
        d.engine.conversation("chat-01").is_some(),
        "chat-01 shown in the second split pane must never be evicted"
    );
    assert!(
        d.engine.conversation("chat-19").is_some(),
        "selected chat-19 must stay loaded"
    );
    assert_eq!(
        d.engine.loaded_conversation_count(),
        2 + clarp_engine::MAX_INACTIVE_CONVERSATIONS,
        "2 shown panes + MAX_INACTIVE_CONVERSATIONS inactive chats"
    );
    for evicted in ["chat-00", "chat-02", "chat-03", "chat-04", "chat-05", "chat-06"] {
        assert!(
            d.engine.conversation(evicted).is_none(),
            "older inactive chat {evicted} should be evicted from RAM"
        );
    }
    for i in 7..=18 {
        let kept = format!("chat-{i:02}");
        assert!(
            d.engine.conversation(&kept).is_some(),
            "recent inactive chat {kept} should remain in LRU cache"
        );
    }

    // Revisiting an evicted chat seamlessly re-hydrates its rows from the Host.
    d.engine.select("chat-02");
    d.until("evicted chat re-hydrated", |e| {
        e.conversation("chat-02")
            .is_some_and(|c| c.rows().iter().any(|m| m.text == "Hello from chat-02"))
    });
    assert!(
        d.engine.conversation("chat-01").is_some(),
        "split pane chat-01 remains protected after re-hydration"
    );

    // Window hide / occlusion trim drops inactive conversations further while
    // still protecting both open split panes.
    d.engine.trim_memory();
    assert!(d.engine.conversation("chat-01").is_some());
    assert!(d.engine.conversation("chat-02").is_some());
    assert!(
        d.engine.loaded_conversation_count() <= 2 + 4,
        "trim_memory should tighten inactive conversations to <= 4 (got {})",
        d.engine.loaded_conversation_count()
    );
}
