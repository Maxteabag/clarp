//! A sealed Host, scripted turn, durable job and loopback Org.
#![allow(clippy::unwrap_used, clippy::expect_used)]
#[path = "host/sealed.rs"]
#[allow(unused_imports)]
mod sealed;

use axum::http::{HeaderMap, StatusCode};
use axum::routing::{get, post};
use axum::{Json, Router};
use ring::signature::{Ed25519KeyPair, KeyPair};
use serde_json::{Value, json};
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Child, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use tokio::sync::mpsc;

const OWNER: &str = "synthetic-local";
const ALIAS: &str = "synthetic-remote";

struct Place(PathBuf);
impl Drop for Place {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

struct Host {
    child: Child,
    origin: String,
    agent: ureq::Agent,
}

impl Drop for Host {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn command(root: &Path) -> std::process::Command {
    let mut cmd = clarp_sealed::command(
        env!("CARGO_BIN_EXE_clarp-host"),
        sealed::sealed(&[], root, &[]),
    );
    cmd.current_dir(root).env("CLARP_HOST_TOKEN", OWNER);
    cmd
}

impl Host {
    fn start(root: &Path, org: &str, public_key: &str) -> Self {
        let child = command(root)
            .arg("--data")
            .arg(root.join("data"))
            .arg("--run")
            .arg(root.join("run"))
            .arg("--cwd")
            .arg(root.join("work"))
            .arg("--network-down-file")
            .arg(root.join("down"))
            .args([
                "--lane-limits-default",
                "fixed",
                "--no-lane-pressure",
                "--listen",
                "127.0.0.1:0",
            ])
            .env("CLARP_HOST_TOKEN_ALIASES", ALIAS)
            .env("POD_HOST_MODE", "managed")
            .env("POD_ORG_TOKEN", "synthetic-org")
            .env("POD_ORG_URL", org)
            .env("POD_ORG_PUBLIC_KEY", public_key)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut host = Self {
            child,
            origin: String::new(),
            agent: ureq::Agent::config_builder()
                .proxy(None)
                .max_redirects(0)
                .http_status_as_error(false)
                .timeout_global(Some(Duration::from_secs(20)))
                .build()
                .into(),
        };
        let mut lines = BufReader::new(host.child.stderr.take().unwrap()).lines();
        let addr = lines
            .find_map(|line| {
                line.unwrap()
                    .strip_prefix("clarp-host listens on ")
                    .map(str::to_owned)
            })
            .expect("sealed Host should listen");
        host.origin = format!("http://{addr}");
        std::thread::spawn(move || for _ in lines {});
        let read = |path: &str| -> Value {
            host.agent
                .get(format!("{}{path}", host.origin))
                .header("Authorization", format!("Bearer {OWNER}"))
                .call()
                .unwrap()
                .body_mut()
                .read_json()
                .unwrap()
        };
        assert_eq!(read("/peers"), json!([]));
        let deadline = Instant::now() + Duration::from_secs(15);
        while read("/server-info")["routing_profiles"][0]["id"] != "europe" {
            assert!(
                Instant::now() < deadline,
                "waiting for the signed developer policy"
            );
            std::thread::sleep(Duration::from_millis(25));
        }
        host
    }

    fn post(&self, path: &str, body: Value) -> Value {
        let mut response = self
            .agent
            .post(format!("{}{}", self.origin, path))
            .header("Authorization", format!("Bearer {OWNER}"))
            .send_json(body)
            .unwrap();
        assert!(
            response.status().is_success(),
            "{path}: {}",
            response.status()
        );
        response.body_mut().read_json().unwrap()
    }

    fn job(&self, root: &Path, session: &str, args: &[&str]) -> String {
        let out = command(root)
            .args(["tool", "clarp-agent-bg", session])
            .args(args)
            .env(
                "CLARP_HOST_ADDR",
                self.origin.strip_prefix("http://").unwrap(),
            )
            .output()
            .unwrap();
        assert!(out.status.success(), "job tool failed");
        String::from_utf8(out.stdout).unwrap().trim().to_owned()
    }

    fn activity(&self) -> Value {
        let mut response = self
            .agent
            .get(format!("{}/host/activity", self.origin))
            .header("Authorization", format!("Bearer {ALIAS}"))
            .header("X-Forwarded-For", "192.0.2.1")
            .call()
            .unwrap();
        assert_eq!(response.status(), 200);
        assert_eq!(response.headers()["cache-control"], "no-store");
        response.body_mut().read_json().unwrap()
    }

    fn expect(&self, turns: usize, jobs: usize) {
        let until = Instant::now() + Duration::from_secs(20);
        loop {
            let got = self.activity();
            if got == counts(turns, jobs) {
                return;
            }
            assert!(
                Instant::now() < until,
                "expected {turns} turns and {jobs} jobs, got {got}"
            );
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}

fn counts(turns: usize, jobs: usize) -> Value {
    json!({"active_turns":turns,"active_jobs":jobs,"keep_awake":turns+jobs>0})
}

async fn next(rx: &mut mpsc::Receiver<Value>) -> Value {
    tokio::time::timeout(Duration::from_secs(20), rx.recv())
        .await
        .unwrap()
        .unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn managed_activity_tracks_turn_and_job_overlap_and_recovers_after_restart() {
    let root = Place(std::env::temp_dir().join(format!("managed-activity-{}", std::process::id())));
    std::fs::create_dir(&root.0).unwrap();
    for dir in ["home", "work", "tmp", "user-run"] {
        std::fs::create_dir(root.0.join(dir)).unwrap();
    }
    let (tx, mut rx) = mpsc::channel(10);
    let first = Arc::new(AtomicBool::new(true));
    // Starting the scripted test agent requires a verified developer grant.
    let key = Ed25519KeyPair::generate_pkcs8(&ring::rand::SystemRandom::new()).unwrap();
    let pair = Ed25519KeyPair::from_pkcs8(key.as_ref()).unwrap();
    let public_key = clarp_org::encode_base64(pair.public_key().as_ref());
    let mut policy = json!({
        "org_id":"fixture", "revision":1, "issued_at":1, "user_id":"fixture-member",
        "effective_classification":"internal", "managed_mode":true,
        "routing":{"managed_mode":true,"allow_raw_models":true,"profiles":[
            {"id":"europe","label":"Europe","default":true}
        ]}
    });
    let data = clarp_org::canonical_bundle_payload(&policy).unwrap();
    policy["signature"] = json!(clarp_org::encode_base64(pair.sign(&data).as_ref()));
    let org = Router::new()
        .route(
            "/v1/bundle",
            get(move |headers: HeaderMap| {
                let signed = policy.clone();
                async move {
                    assert_eq!(headers["authorization"], "Bearer synthetic-org");
                    Json(signed)
                }
            }),
        )
        .route(
            "/v1/me/host/activity",
            post(
                move |headers: HeaderMap, Json(body): Json<Value>| async move {
                    assert_eq!(headers["authorization"], "Bearer synthetic-org");
                    let fail = body["keep_awake"] == true && first.swap(false, Ordering::SeqCst);
                    tx.send(body).await.unwrap();
                    if fail {
                        StatusCode::SERVICE_UNAVAILABLE
                    } else {
                        StatusCode::NO_CONTENT
                    }
                },
            ),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let mock = tokio::spawn(async move { axum::serve(listener, org).await.unwrap() });
    let host = Host::start(&root.0, &url, &public_key);
    host.expect(0, 0);
    assert_eq!(next(&mut rx).await, counts(0, 0));
    let endpoint = format!("{}/host/activity", host.origin);
    for request in [
        host.agent.get(&endpoint),
        host.agent.get(format!("{endpoint}?token={OWNER}")),
        host.agent
            .get(&endpoint)
            .header("Cookie", format!("claude_pwa_token={OWNER}")),
        host.agent.get(&endpoint).header(
            "Authorization",
            format!("Bearer {}", clarp_host::tool_token(OWNER)),
        ),
        host.agent
            .get(&endpoint)
            .header("Authorization", format!("Bearer {OWNER}"))
            .header("X-Forwarded-For", "192.0.2.1"),
    ] {
        assert!(request.call().unwrap().status().is_client_error());
    }
    let made = host.post("/agents", json!({"name":"Worker","backend":"scripted"}));
    let session = made["session"].as_str().unwrap();
    let job = host.job(
        &root.0,
        session,
        &["job-upsert", "night", "build", "Overnight"],
    );
    host.expect(0, 1);
    assert_eq!(next(&mut rx).await, counts(0, 1));
    assert_eq!(next(&mut rx).await, counts(0, 1));
    drop(host);
    let host = Host::start(&root.0, &url, &public_key);
    assert_eq!(next(&mut rx).await, counts(0, 1));
    host.post(
        "/send",
        json!({"session":session,"text":"sleep 15","client_msg_id":"overlap"}),
    );
    host.expect(1, 1);
    host.post("/stop", json!({"session":session}));
    host.expect(0, 1);
    host.job(&root.0, session, &["job-finish", &job]);
    host.expect(0, 0);
    assert_eq!(next(&mut rx).await, counts(0, 0));
    // A turn alone must also enroll a previously idle Host.
    host.post(
        "/send",
        json!({"session":session,"text":"sleep 30","client_msg_id":"turn-only"}),
    );
    host.expect(1, 0);
    assert_eq!(next(&mut rx).await, counts(1, 0));
    host.post("/stop", json!({"session":session}));
    host.expect(0, 0);
    assert_eq!(next(&mut rx).await, counts(0, 0));
    mock.abort();
    let _ = mock.await;
}
