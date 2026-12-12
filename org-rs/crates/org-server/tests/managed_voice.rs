//! Run with org-rs/tests/run-managed-voice in an isolated Linux container.
//! The regular suite checks each side separately. This test also starts the
//! real Host, exercises device pairing and reads the settled ledger.
#![cfg(target_os = "linux")]
#[path = "managed_voice/device.rs"]
mod device;
#[path = "managed_voice/provider.rs"]
mod provider;

use axum::{
    extract::{Request, State},
    http::{header, HeaderMap},
    middleware::{from_fn_with_state, Next},
    response::Response,
    routing::post,
    Json, Router,
};
use device::{Host, Phone};
use org_core::{random_token_hex, sha256_hex, AppState, HostHooks};
use provider::{Provider, ANSWER, BILLED_CHARS, QUESTION};
use reqwest::RequestBuilder;
use serde_json::{json, Value};
use std::{
    env, fs,
    io::Write,
    net::Ipv4Addr,
    os::unix::fs::OpenOptionsExt,
    path::Path,
    sync::{Arc, Mutex, OnceLock},
};
use tokio::net::TcpListener;

fn text<'a>(v: &'a Value, field: &str) -> &'a str {
    v[field]
        .as_str()
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| panic!("missing {field}"))
}

async fn expect_json(req: RequestBuilder, status: u16) -> Value {
    let response = req.send().await.unwrap();
    assert_eq!(
        response.status(),
        status,
        "unexpected response from {}",
        response.url().path()
    );
    response.json().await.unwrap()
}

fn fixture() -> Provider {
    // Static ports and file names are private to the disposable namespace.
    assert_eq!(env::current_exe().unwrap(), Path::new("/opt/bin/org-tests"));
    assert!(fs::read_dir("/sys/class/net")
        .unwrap()
        .all(|e| e.unwrap().file_name() == "lo"));
    assert!(!Path::new("/var/run/docker.sock").exists());
    assert_eq!(env::current_dir().unwrap(), Path::new("/tmp"));
    assert!(
        env::var("POD_ORG_GATEWAY").unwrap()
            == include_str!("managed_voice/gateway.json").trim_end()
    );
    let token = random_token_hex(32);
    let mut secret = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open("/tmp/adapter-token")
        .unwrap();
    secret.write_all(token.as_bytes()).unwrap();
    Provider::new(token)
}

// Observe, but never supply, the credential on the Host-to-Org hop.
// Keep only the expected digest and the service/status sequence in memory.
#[derive(Clone, Default)]
struct Traffic {
    grant: Arc<OnceLock<String>>,
    calls: Arc<Mutex<Vec<(&'static str, u16)>>>,
}

async fn observe(State(traffic): State<Traffic>, request: Request, next: Next) -> Response {
    let service = match request.uri().path() {
        "/v1/audio/transcriptions" => "stt",
        "/v1/chat/completions" => "llm",
        "/v1/audio/speech" => "tts",
        _ => return next.run(request).await,
    };
    let mut credentials = request.headers().get_all(header::AUTHORIZATION).iter();
    let bearer = credentials.next().expect("missing organization grant");
    assert!(credentials.next().is_none());
    assert!(traffic.grant.get() == Some(&sha256_hex(bearer.as_bytes())));
    let response = next.run(request).await;
    traffic
        .calls
        .lock()
        .unwrap()
        .push((service, response.status().as_u16()));
    response
}

struct Organization {
    traffic: Traffic,
    state: AppState,
    origin: String,
    owner: String,
}

impl Organization {
    fn post(&self, path: &str) -> RequestBuilder {
        self.state
            .http_client
            .post(format!("{}/v1/{path}", self.origin))
    }
    async fn get(&self, path: &str, token: &str) -> Value {
        expect_json(
            self.state
                .http_client
                .get(format!("{}/v1/{path}", self.origin))
                .bearer_auth(token),
            200,
        )
        .await
    }
    async fn start(provider: &Provider, hook: Router, hook_key: String) -> Self {
        let upstream = TcpListener::bind((Ipv4Addr::LOCALHOST, 19071))
            .await
            .unwrap();
        let services = provider.router().merge(hook);
        tokio::spawn(async move { axum::serve(upstream, services).await.unwrap() });
        let bootstrap = random_token_hex(32);
        let (state, _) = AppState::new_in_memory_with_bootstrap("Voice lab", &bootstrap).unwrap();
        let mut state = state.with_test_loopback_outbound();
        state.host_hooks = HostHooks {
            provision: Some("http://127.0.0.1:19071/provision".to_owned()),
            token: Some(hook_key),
            ..Default::default()
        };
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let traffic = Traffic::default();
        let routes = org_server::try_build_app(state.clone())
            .unwrap()
            .layer(from_fn_with_state(traffic.clone(), observe));
        tokio::spawn(async move { axum::serve(listener, routes).await.unwrap() });
        let http = &state.http_client;
        let signup = expect_json(
            http.post(format!("{origin}/v1/auth/bootstrap"))
                .json(&json!({
                    "email":"owner@example.invalid","display_name":"Owner",
                    "device_name":"Console","bootstrap_token":bootstrap
                })),
            200,
        )
        .await;
        let owner = text(&signup, "access_token").to_owned();
        let routing = json!({
            "managed_mode": true,
            "allow_raw_models": false,
            "gateway_url": origin,
            "profiles": [{
                "id": "europe", "label": "Europe", "upstream_model": "model-eu", "default": true
            }]
        });
        expect_json(
            http.put(format!("{origin}/v1/routing/org"))
                .bearer_auth(&owner)
                .json(&routing),
            200,
        )
        .await;
        Self {
            traffic,
            state,
            origin,
            owner,
        }
    }

    async fn join(&self, name: &str) -> (String, String) {
        let invited = json!({
            "display_name": name,
            "email": format!("{name}@example.invalid"),
            "role": "member",
            "groups": ["studio"]
        });
        let invite = expect_json(
            self.post("invites").bearer_auth(&self.owner).json(&invited),
            201,
        )
        .await;
        assert!(text(&invite, "join_url").starts_with("pod://org-join?"));
        let enroll = || {
            self.post("auth/join").json(&json!({
                "device_name":"Fresh device","code":text(&invite,"code")
            }))
        };
        let member = expect_json(enroll(), 200).await;
        assert_eq!(enroll().send().await.unwrap().status(), 409);
        let history = self.get("invites", &self.owner).await;
        let consumed = history["invites"]
            .as_array()
            .unwrap()
            .iter()
            .find(|entry| entry["id"] == invite["invite_id"])
            .unwrap();
        assert_eq!(consumed["status"], "accepted");
        assert!(consumed.get("code").is_none());
        (
            text(&member["user"], "id").to_owned(),
            text(&member, "access_token").to_owned(),
        )
    }

    async fn set_group_limit(&self, usd: u32, spent_micros: i64) {
        let budget = json!({"group_slug": "studio", "monthly_usd": usd, "enforcement": "hard"});
        let response = expect_json(
            self.state
                .http_client
                .put(format!("{}/v1/usage/budgets", self.origin))
                .bearer_auth(&self.owner)
                .json(&budget),
            200,
        )
        .await;
        assert_eq!(
            response["budget"]["spent_usd"].as_f64(),
            Some(spent_micros as f64 / 1_000_000.0)
        );
        assert_eq!(response["budget"]["exceeded"], usd == 0);
    }
}

fn provisioner(key: String, alias: String, assigned: Arc<Mutex<Option<Value>>>) -> Router {
    Router::new().route(
        "/provision",
        post(
            move |headers: HeaderMap, Json(body): Json<Value>| async move {
                assert!(headers[header::AUTHORIZATION] == format!("Bearer {key}"));
                assert_eq!(body["developer"], false);
                assert_eq!(
                    body["host_name"],
                    format!("ca-pod-host-{}", text(&body, "slug"))
                );
                assert!(
                    assigned.lock().unwrap().replace(body).is_none(),
                    "duplicate provisioning"
                );
                Json(json!({"host_url":"http://127.0.0.1:19072","host_token":alias}))
            },
        ),
    )
}

async fn connect(org: &Organization, assignment: &Value, request: &Value) -> (Host, Phone) {
    assert_eq!(assignment["host_id"], request["host_id"]);
    assert!(assignment.get("org_token").is_none());
    let grant = text(request, "org_token");
    let alias = text(assignment, "session_token");
    assert!(alias != grant && grant != org.owner);
    let digest = sha256_hex(format!("Bearer {grant}").as_bytes());
    assert!(org.traffic.grant.set(digest).is_ok());
    let bundle = org.get("bundle", grant).await;
    assert_eq!(bundle["user_id"], request["user_id"]);
    assert_eq!(bundle["routing"]["allow_raw_models"], false);
    assert_eq!(bundle["routing"]["gateway_url"], org.origin);
    let mut child = device::start(
        &org.origin,
        text(assignment, "org_public_key"),
        grant,
        alias,
    );
    let phone = Phone::pair(org.state.http_client.clone(), assignment, &mut child).await;
    (child, phone)
}

async fn verify_ledger(
    org: &Organization,
    user: &str,
    host: &Value,
    access: &str,
    provider: &Provider,
) {
    let members = org.get("users", &org.owner).await;
    let member = members["users"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["id"] == user)
        .unwrap();
    assert_eq!(member["active"], true);
    assert_eq!(member["role"], "member");
    assert_eq!(member["groups"], json!(["studio"]));
    assert_eq!(member["managed_host_id"], host["host_id"]);
    assert_eq!(member["managed_host_name"], host["host_name"]);
    let report = org.get("usage/summary", &org.owner).await;
    assert_eq!(report, org.get("usage/summary?window=30d", access).await);
    let rows = report["rows"].as_array().unwrap();
    assert_eq!(rows.len(), 3);
    let ms = provider.duration_ms;
    let chars = BILLED_CHARS;
    // Rates are synthetic. The ledger stores both currencies as integer millionths.
    let expected = [
        ("stt", ms, 0, 0, (ms + 9) / 10, ms),
        ("llm", 10, 4, 2, 33, 330),
        ("tts", chars, 0, 0, chars * 15, chars * 150),
    ];
    org.state
        .db
        .with_conn(|db| {
            let count: i64 = db.query_row("SELECT count(*) FROM usage_ledger", [], |r| r.get(0))?;
            assert_eq!(
                count, 3,
                "a cached retry or a denied recording must not be billed"
            );
            let mut charges = db.prepare(
                "SELECT input_units,output_units,cached_units,cost_usd_micros,cost_nok_micros
                 FROM usage_ledger WHERE user_id=?1 AND service=?2",
            )?;
            for (service, input, output, cached, usd, nok) in expected {
                let row = rows.iter().find(|row| row["service"] == service).unwrap();
                assert_eq!(row["user_id"], user);
                assert_eq!(row["input_units"], input);
                assert_eq!(row["output_units"], output);
                assert_eq!(row["cached_units"], cached);
                assert_eq!(row["cost_usd"].as_f64(), Some(usd as f64 / 1_000_000.0));
                assert_eq!(row["cost_nok"].as_f64(), Some(nok as f64 / 1_000_000.0));
                let actual: [i64; 5] = charges.query_row((user, service), |r| {
                    Ok([r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?])
                })?;
                assert_eq!(actual, [input, output, cached, usd, nok]);
                println!(
                    "{service} input={input} output={output} cached={cached} \
                     usd_micros={usd} nok_micros={nok}"
                );
            }
            Ok(())
        })
        .unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
#[ignore = "requires the matching Host, shim, eSpeak NG and FFmpeg in tests/run-managed-voice"]
async fn member_voice_to_voice() {
    let provider = fixture();
    let staged = Arc::new(Mutex::new(None));
    let key = random_token_hex(32);
    let alias = random_token_hex(32);
    let hooks = provisioner(key.clone(), alias.clone(), staged.clone());
    let org = Organization::start(&provider, hooks, key).await;
    let (user, access) = org.join("member").await;
    let (_, other) = org.join("unbilled").await;
    let claim = || org.post("me/host").bearer_auth(&access).json(&json!({}));
    let assignment = expect_json(claim(), 200).await;
    let request = staged.lock().unwrap().take().expect("no provision request");
    assert_eq!(request["user_id"], user);
    assert!(text(&assignment, "session_token") == alias && text(&request, "org_token") != access);
    assert!(expect_json(claim(), 200).await == assignment);
    assert!(staged.lock().unwrap().is_none());
    let (_host, phone) = connect(&org, &assignment, &request).await;
    assert!(org.get("usage/summary", &org.owner).await["rows"]
        .as_array()
        .unwrap()
        .is_empty());
    // Each step must release its reservation so the next one can use the same budget.
    org.set_group_limit(1, 0).await;
    let frames = phone.talk(&provider).await;
    let outstanding: i64 = org
        .state
        .db
        .with_conn(|db| {
            Ok(db.query_row("SELECT count(*) FROM usage_inflight", [], |row| row.get(0))?)
        })
        .unwrap();
    assert_eq!(outstanding, 0, "a settled call still holds the budget");
    let spent = (provider.duration_ms + 9) / 10 + 33 + BILLED_CHARS * 15;
    org.set_group_limit(0, spent).await;
    phone.expect_denied(&provider).await;
    assert_eq!(
        *org.traffic.calls.lock().unwrap(),
        [("stt", 200), ("llm", 200), ("tts", 200), ("stt", 429)]
    );
    assert_eq!(org.get("usage/summary", &other).await["rows"], json!([]));
    assert_eq!(*provider.calls.lock().unwrap(), ["stt", "llm", "tts"]);
    verify_ledger(&org, &user, &assignment, &access, &provider).await;
    println!(
        "active=1 paired=1 tier=Europe capped_status=429 mp3_bytes={} decoded_samples_24khz={frames}",
        provider.mp3.len()
    );
}
