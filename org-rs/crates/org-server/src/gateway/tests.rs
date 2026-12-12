//! Both hops use real TCP on loopback. Each test has its own router, private
//! synthetic credential file, in-memory organization and scripted provider.
mod accounting;
mod admission;
mod contracts;
mod onboarding;
mod streaming;

use super::{routes, Config, Service};
use axum::body::{to_bytes, Body, Bytes};
use axum::extract::Request;
use axum::response::{IntoResponse, Response};
use axum::{Json, Router};
use http::{header, HeaderMap, StatusCode};
use org_core::{create_test_user_and_token, verify_audit_chain, AppState, Role};
use reqwest::RequestBuilder;
use serde_json::{json, Value};
use std::{io::Write, path::PathBuf, time::Duration};
use tokio::net::TcpListener;
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;
use tokio::time::timeout;
use uuid::Uuid;

const WAIT: Duration = Duration::from_secs(10);
const SECRET: &str = "synthetic-adapter-credential";
const PROMPT: &str = "private synthetic input";
const CLIP: &[u8] = b"RIFF\x00\xff\x01synthetic-wave";
const MP3: &[u8] = b"ID3\x04\x00\xff\x00synthetic-mp3";

fn settings(url: &str, file: &str) -> Value {
    let chat = |profile: &str, local: bool| {
        json!({
            "profile":profile, "model":format!("private-{profile}"), "local_only":local,
            "base_url":url, "token_file":file,
            "usd":{"input":2_000_000,"output":4_000_000,"cached":500_000},
            "nok":{"input":20_000_000,"output":40_000_000,"cached":5_000_000}
        })
    };
    json!({
        "mock_loopback":true,
        "stt":{"base_url":url,"token_file":file,"usd":6000,"nok":60_000},
        "tts":{"base_url":url,"token_file":file,"model":"private-tts","usd":15_000_000,"nok":150_000_000},
        "llm":[chat("europe",false),chat("local",true),chat("project",false),chat("unsafe",false)]
    })
}

fn usage() -> Value {
    json!({"prompt_tokens":10,"completion_tokens":4,
        "prompt_tokens_details":{"cached_tokens":2},"total_tokens":14})
}

fn answer() -> Value {
    json!({"id":"example","model":"private-europe",
        "choices":[{"message":{"role":"assistant","content":"synthetic output"}}],"usage":usage()})
}

fn chat(profile: &str, stream: bool) -> Value {
    json!({"model":profile,"messages":[{"role":"user","content":PROMPT}],"stream":stream})
}

fn speech() -> Value {
    json!({"input":PROMPT,"model":"speech","voice":"pilot","language":"en","response_format":"mp3"})
}

fn audio(count: &str) -> Response {
    Response::builder()
        .header(header::CONTENT_TYPE, "audio/mpeg")
        .header("x-pod-billable-characters", count)
        .header("set-cookie", SECRET)
        .body(Body::from(MP3))
        .unwrap()
}

fn transcription() -> Json<Value> {
    Json(json!({"text":"synthetic transcript","usage":{"duration_ms":1500},"cost_usd":0}))
}

struct Observed {
    headers: HeaderMap,
    path: String,
    body: Bytes,
    reply: oneshot::Sender<Response>,
}

impl Observed {
    fn check(&self, service: Service) {
        assert_eq!(self.path, service.path());
        assert_eq!(
            self.headers[header::AUTHORIZATION],
            format!("Bearer {SECRET}")
        );
        for key in [
            "x-pod-user",
            "x-pod-profile",
            "x-pod-session",
            "x-forwarded-user",
            "x-forwarded-host",
            "x-pod-billable-characters",
            "x-api-key",
            "cookie",
            "idempotency-key",
        ] {
            assert!(!self.headers.contains_key(key), "{key}");
        }
    }

    fn send(self, response: impl IntoResponse) {
        assert!(self.reply.send(response.into_response()).is_ok());
    }
}

struct Lab {
    state: AppState,
    a: String,
    b: String,
    alice: String,
    bob: String,
    owner: String,
    org: String,
    provider: String,
    file: PathBuf,
    observed: mpsc::UnboundedReceiver<Observed>,
    servers: [JoinHandle<()>; 2],
}

impl Drop for Lab {
    fn drop(&mut self) {
        for server in &self.servers {
            server.abort();
        }
        let _ = std::fs::remove_file(&self.file);
    }
}

async fn serve(app: Router) -> (String, JoinHandle<()>) {
    let socket = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", socket.local_addr().unwrap());
    let task = tokio::spawn(async move { axum::serve(socket, app).await.unwrap() });
    (url, task)
}

type Pending = JoinHandle<Result<reqwest::Response, reqwest::Error>>;

async fn finish(task: Pending, expected: u16) -> reqwest::Response {
    let result = timeout(WAIT, task).await.unwrap().unwrap().unwrap();
    assert_eq!(result.status(), expected);
    assert_eq!(result.headers()[header::CACHE_CONTROL], "no-store");
    assert!(!result.headers().contains_key("set-cookie"));
    assert!(!result.headers().contains_key("location"));
    result
}

impl Lab {
    async fn new() -> Self {
        let mut state = AppState::new_in_memory("test organization")
            .unwrap()
            .with_test_loopback_outbound();
        let person = |name: &str, role, groups: &[&str]| {
            create_test_user_and_token(
                &state,
                &format!("{name}@example.invalid"),
                name,
                role,
                groups,
                &[],
            )
            .unwrap()
        };
        let (a, alice) = person("alice", Role::Member, &["team"]);
        let (b, bob) = person("bob", Role::Member, &[]);
        let (_, owner) = person("owner", Role::OrgOwner, &[]);
        let file = std::env::temp_dir().join(format!("org-gateway-{}", Uuid::new_v4()));
        let mut opts = std::fs::OpenOptions::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        writeln!(
            opts.create_new(true).write(true).open(&file).unwrap(),
            "{SECRET}"
        )
        .unwrap();

        let (record, observed) = mpsc::unbounded_channel();
        let mock = Router::new().fallback(move |request: Request| {
            let record = record.clone();
            async move {
                assert_eq!(request.method(), "POST");
                let (parts, body) = request.into_parts();
                let (reply, receive) = oneshot::channel();
                let body = to_bytes(body, 32 * 1024 * 1024).await.unwrap();
                record
                    .send(Observed {
                        headers: parts.headers,
                        path: parts.uri.to_string(),
                        body,
                        reply,
                    })
                    .unwrap();
                receive
                    .await
                    .unwrap_or_else(|_| StatusCode::BAD_GATEWAY.into_response())
            }
        });
        let (provider, peer) = serve(mock).await;
        let raw = settings(&provider, file.to_str().unwrap()).to_string();
        state.host_hooks = org_core::HostHooks {
            private_ip: None,
            provision: Some(format!("{provider}/provision")),
            deprovision: Some(format!("{provider}/stop")),
            token: Some("fixture-hook-credential".into()),
        };
        crate::activity::initialize(&state).unwrap();
        let app = routes(Some(Config::parse(&raw).unwrap()))
            .merge(crate::managed_hosts::router())
            .merge(crate::activity::router())
            .merge(crate::auth::router())
            .merge(crate::usage::router())
            .merge(crate::routing::router())
            .merge(crate::policy::router())
            .with_state(state.clone());
        let (org, gateway) = serve(app).await;
        let lab = Self {
            state,
            a,
            b,
            alice,
            bob,
            owner,
            org,
            provider,
            file,
            observed,
            servers: [peer, gateway],
        };
        lab.put("/v1/routing/org", json!({
            "managed_mode":true,"allow_raw_models":false,
            "gateway_url":"https://not-a-provider.example.invalid",
            "profiles":[
                {"id":"europe","label":"Europe","default":true,"supports_effort":true,"upstream_model":"private-europe"},
                {"id":"local","label":"Local","local_only":true},
                {"id":"unsafe","label":"Private","local_only":true}
            ]
        })).await;
        lab
    }

    async fn put(&self, path: &str, body: Value) {
        let response = self
            .state
            .http_client
            .put(format!("{}{path}", self.org))
            .bearer_auth(&self.owner)
            .json(&body)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 200, "{path}");
    }

    async fn enroll(&self) -> String {
        let post = |name| {
            self.state
                .http_client
                .post(format!("{}/v1/auth/device/{name}", self.org))
        };
        let started: Value = post("start")
            .json(&json!({"host_name":"gateway-test"}))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let approved = post("approve")
            .bearer_auth(&self.alice)
            .json(&json!({"user_code":started["user_code"]}))
            .send()
            .await
            .unwrap();
        assert_eq!(approved.status(), 200);
        let polled: Value = post("poll")
            .json(&json!({"device_code":started["device_code"]}))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        polled["host_token"].as_str().unwrap().to_owned()
    }

    fn post(&self, service: Service, token: &str) -> RequestBuilder {
        self.state
            .http_client
            .post(format!("{}{}", self.org, service.path()))
            .bearer_auth(token)
    }

    fn stt(&self) -> RequestBuilder {
        self.post(Service::Stt, &self.alice)
            .header(header::CONTENT_TYPE, "audio/wav")
            .body(CLIP)
    }

    fn tts(&self) -> RequestBuilder {
        self.post(Service::Tts, &self.alice).json(&speech())
    }

    fn chat(&self, profile: &str, stream: bool) -> RequestBuilder {
        self.post(Service::Chat, &self.alice)
            .json(&chat(profile, stream))
    }

    async fn start(&mut self, request: RequestBuilder) -> (Observed, Pending) {
        let mut job = tokio::spawn(request.send());
        let observed = tokio::select! {
            message = self.observed.recv() => message.unwrap(),
            result = &mut job => panic!("early response: {:?}",result.unwrap().map(|r|r.status())),
            _ = tokio::time::sleep(WAIT) => panic!("provider request missing")
        };
        (observed, job)
    }

    async fn denied(&mut self, request: RequestBuilder, expected: u16) {
        tokio::select! {
            _ = self.observed.recv() => panic!("denied request reached provider"),
            result = request.send() => {
                let response = result.unwrap();
                assert_eq!(response.status(), expected);
                let message = response.text().await.unwrap();
                for forbidden in [PROMPT,SECRET,&self.alice,&self.owner,self.file.to_str().unwrap()] {
                    assert!(!message.contains(forbidden));
                }
            }
        }
    }

    async fn rows(&self, token: &str) -> Value {
        let result = self
            .state
            .http_client
            .get(format!("{}/v1/usage/summary?window=30d", self.org))
            .bearer_auth(token)
            .send()
            .await
            .unwrap();
        assert_eq!(result.status(), 200);
        result.json::<Value>().await.unwrap()["rows"].take()
    }

    async fn wait_for_charge(&self) {
        timeout(WAIT, async {
            while self.count() == 0 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert_eq!(self.count(), 1);
    }

    fn count(&self) -> i64 {
        self.state
            .db
            .with_conn(|conn| {
                assert!(verify_audit_chain(conn)?.0);
                Ok(conn.query_row("SELECT count(*) FROM usage_ledger", [], |r| r.get(0))?)
            })
            .unwrap()
    }
}
