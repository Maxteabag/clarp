use super::*;
use axum::{
    extract::{Path, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Redirect, Response},
    routing::{get, post},
    Json, Router,
};
use std::sync::{Arc, Mutex};
use tokio::sync::Notify;

const SECRET: &str = "dedicated-test-only-provisioner-secret";

#[derive(Default)]
struct Mock {
    url: String,
    calls: Mutex<Vec<Value>>,
    stops: Mutex<Vec<Value>>,
    mode: Mutex<&'static str>,
    started: Notify,
    proceed: Notify,
}

pub(super) struct Hooks {
    mock: Arc<Mock>,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for Hooks {
    fn drop(&mut self) {
        self.task.abort();
    }
}

fn auth(headers: HeaderMap) {
    assert!(headers["authorization"] == format!("Bearer {SECRET}"));
}

async fn create(
    State(m): State<Arc<Mock>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    auth(headers);
    m.calls.lock().unwrap().push(body.clone());
    let mode = *m.mode.lock().unwrap();
    m.started.notify_one();
    let slug = string(&body, "slug");
    let mut token = format!("test-owner-{slug}");
    let mut url = format!("{}/hosts/{slug}", m.url);
    match mode {
        "block" => m.proceed.notified().await,
        "boot-personal" => {
            // The wake manager only connects to a dedicated Host origin.
            url = m.url.clone();
            m.proceed.notified().await;
        }
        "redirect" => return Redirect::temporary("/leak").into_response(),
        "preparing" => return StatusCode::ACCEPTED.into_response(),
        "failed" => return (StatusCode::BAD_GATEWAY, SECRET).into_response(),
        "private" => url = "https://169.254.169.254/metadata".into(),
        "userinfo" => url = "https://secret@host.example.test".into(),
        "query" => url.push_str("?credential=secret"),
        "echo" => token = string(&body, "org_token").to_owned(),
        "hook" => token = SECRET.into(),
        "duplicate" => token = "duplicate-test-credential".into(),
        "huge" => token = "a".repeat(70_000),
        _ => {}
    }
    Json(json!({"host_url":url,"host_token":token})).into_response()
}

async fn stop(State(m): State<Arc<Mock>>, headers: HeaderMap, Json(body): Json<Value>) -> Response {
    auth(headers);
    let mode = *m.mode.lock().unwrap();
    if mode == "created" {
        return StatusCode::CREATED.into_response();
    }
    if mode == "partial" {
        return StatusCode::PARTIAL_CONTENT.into_response();
    }
    if mode == "stopping" {
        return StatusCode::ACCEPTED.into_response();
    }
    if mode == "stop-failed" {
        return (StatusCode::SERVICE_UNAVAILABLE, SECRET).into_response();
    }
    if mode == "stop-redirect" {
        return Redirect::temporary("/leak").into_response();
    }
    assert_eq!(body.as_object().unwrap().len(), 4);
    m.stops.lock().unwrap().push(body);
    StatusCode::NO_CONTENT.into_response()
}

async fn device(
    State(m): State<Arc<Mock>>,
    Path(slug): Path<String>,
    headers: HeaderMap,
) -> StatusCode {
    if headers["authorization"] == format!("Bearer test-owner-{slug}")
        && m.calls.lock().unwrap().iter().any(|r| r["slug"] == slug)
        && !m.stops.lock().unwrap().iter().any(|r| r["slug"] == slug)
    {
        StatusCode::OK
    } else {
        StatusCode::UNAUTHORIZED
    }
}

impl Hooks {
    pub async fn new() -> Self {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mock = Arc::new(Mock {
            url: format!("http://{}", listener.local_addr().unwrap()),
            ..Mock::default()
        });
        let router = Router::new()
            .route("/create", post(create))
            .route("/stop", post(stop))
            .route("/hosts/{slug}", get(device))
            .route(
                "/leak",
                post(|State(m): State<Arc<Mock>>| async move {
                    m.calls.lock().unwrap().push(json!({"redirected":true}));
                    StatusCode::OK
                }),
            )
            .with_state(mock.clone());
        let task = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        Self { mock, task }
    }

    pub fn mode(&self, mode: &'static str) {
        *self.mock.mode.lock().unwrap() = mode;
    }
    pub fn calls(&self) -> Vec<Value> {
        self.mock.calls.lock().unwrap().clone()
    }
    pub fn stops(&self) -> Vec<Value> {
        self.mock.stops.lock().unwrap().clone()
    }
    pub async fn started(&self) {
        tokio::time::timeout(
            std::time::Duration::from_secs(10),
            self.mock.started.notified(),
        )
        .await
        .unwrap();
    }
    pub fn release(&self) {
        self.mock.proceed.notify_one();
    }

    pub fn configured(&self, mut state: AppState) -> AppState {
        state.host_hooks = org_core::HostHooks {
            private_ip: None,
            provision: Some(format!("{}/create", self.mock.url)),
            deprovision: Some(format!("{}/stop", self.mock.url)),
            token: Some(SECRET.into()),
        };
        state.with_test_loopback_outbound()
    }

    pub async fn serve(&self) -> Server {
        Server::start(self.configured(AppState::new_in_memory("Example").unwrap())).await
    }

    pub async fn owner_access(&self, s: &Server, reply: &Value, status: u16) {
        let url = string(reply, "host_url");
        assert!(url.starts_with(&format!("{}/hosts/", self.mock.url)));
        let res = s
            .state
            .http_client
            .get(url)
            .bearer_auth(string(reply, "session_token"))
            .send()
            .await
            .unwrap();
        assert_eq!(res.status().as_u16(), status);
    }
}
