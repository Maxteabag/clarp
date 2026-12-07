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
}

struct MockHostState {
    requests: Vec<RecordedRequest>,
    snapshot_etag: String,
    artifacts_etag: String,
    sse_events: Vec<String>,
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
                            shared.lock().unwrap().requests.push(RecordedRequest {
                                method,
                                target: target.clone(),
                                if_none_match: inm,
                                status: 200,
                            });
                            let header = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nCache-Control: no-cache\r\nConnection: keep-alive\r\n\r\n: connected\n\n";
                            if socket.write_all(header.as_bytes()).await.is_err() {
                                return;
                            }
                            let mut sent = 0usize;
                            loop {
                                tokio::time::sleep(Duration::from_millis(20)).await;
                                let pending: Vec<String> = {
                                    let st = shared.lock().unwrap();
                                    if sent < st.sse_events.len() {
                                        let slice = st.sse_events[sent..].to_vec();
                                        sent = st.sse_events.len();
                                        slice
                                    } else {
                                        Vec::new()
                                    }
                                };
                                for event in pending {
                                    let frame = format!("data: {event}\n\n");
                                    if socket.write_all(frame.as_bytes()).await.is_err() {
                                        return;
                                    }
                                }
                            }
                        }

                        let (status, etag_out, body) = match path {
                            "/server-info" => (
                                200u16,
                                None,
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
                                .to_string(),
                            ),
                            "/agents/snapshot" => {
                                let tag = shared.lock().unwrap().snapshot_etag.clone();
                                if inm.as_deref() == Some(tag.as_str()) {
                                    (304, Some(tag), String::new())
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
                            _ => (200, None, json!({"ok": true}).to_string()),
                        };

                        shared.lock().unwrap().requests.push(RecordedRequest {
                            method,
                            target,
                            if_none_match: inm,
                            status,
                        });

                        let status_line = match status {
                            304 => "HTTP/1.1 304 Not Modified",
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
