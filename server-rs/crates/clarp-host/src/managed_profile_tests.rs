//! Real loopback calls through the HTTP router, fleet, actor, launch payload and model lane.
use super::*;
use axum::Json;
use std::net::SocketAddr;
use std::time::Duration;
use tokio::sync::mpsc;

async fn serve(app: axum::Router) -> (String, tokio::task::JoinHandle<()>) {
    let socket = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", socket.local_addr().unwrap());
    let task = tokio::spawn(async move {
        axum::serve(
            socket,
            app.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await
        .unwrap();
    });
    (url, task)
}

async fn request(url: &str, path: &str, body: Value, status: u16) -> Value {
    let url = format!("{url}{path}");
    tokio::task::spawn_blocking(move || {
        let agent: ureq::Agent = ureq::Agent::config_builder()
            .http_status_as_error(false)
            .timeout_global(Some(Duration::from_secs(15)))
            .build()
            .into();
        let auth = "Bearer synthetic-test-owner";
        let mut reply = if body.is_null() {
            agent
                .get(&url)
                .header("Authorization", auth)
                .call()
                .unwrap()
        } else {
            agent
                .post(&url)
                .header("Authorization", auth)
                .send_json(body)
                .unwrap()
        };
        let got = reply.status().as_u16();
        let bytes = reply.body_mut().read_to_vec().unwrap();
        assert_eq!(got, status, "{url}: {}", String::from_utf8_lossy(&bytes));
        serde_json::from_slice(&bytes).unwrap()
    })
    .await
    .unwrap()
}

fn install(app: &crate::edge::App, endpoint: &str, allow_raw: bool, label: &str) {
    let (_, _, mut bundle) = make_signed_managed_bundle(allow_raw);
    bundle.mcp_servers.clear();
    let routing = bundle.routing.as_mut().unwrap();
    routing.gateway_url = format!("{endpoint}/v1");
    routing.dlp_fallback_profile = Some("vault".into());
    routing.profiles = serde_json::from_value(json!([
        {"id":"research","label":label,"default":true,"supports_effort":true,
         "upstream_model":"private/engine"},
        {"id":"vault","label":"Lokalt","local_only":true}
    ]))
    .unwrap();
    let pair = Ed25519KeyPair::from_seed_unchecked(&[42; 32]).unwrap();
    let mut signed = json!(bundle);
    let data = clarp_org::canonical_bundle_payload(&signed).unwrap();
    signed["signature"] = json!(encode_base64(pair.sign(&data).as_ref()));
    app.org
        .install_verified(&signed, &encode_base64(pair.public_key().as_ref()))
        .unwrap();
}

#[tokio::test]
async fn signed_profiles_control_selection_snapshot_and_backend_http() {
    let place = crate::unkept::at_the_port::place("managed-profile");
    let mut app = place.app().await;
    std::sync::Arc::make_mut(&mut app.config).auth_token = "synthetic-test-owner".into();
    let (tx, mut requests) = mpsc::unbounded_channel();
    let mock = axum::Router::new().route(
        "/v1/chat/completions",
        axum::routing::post(
            move |headers: axum::http::HeaderMap, Json(body): Json<Value>| async move {
                tx.send((headers, body)).unwrap();
                Json(json!({"choices":[{"message":{"content":"ok"}}]}))
            },
        ),
    );
    let (endpoint, upstream) = serve(mock).await;
    app.org.require_bundle();
    let (host, server) = serve(router(app.clone())).await;
    assert_eq!(request(&host, "/peers", Value::Null, 200).await, json!([]));
    let get = |path: &'static str| request(&host, path, Value::Null, 200);
    assert_eq!(
        get("/agent-model-options").await["providers"]
            .as_object()
            .unwrap()
            .len(),
        1
    );
    install(&app, &endpoint, false, "研究");
    assert_eq!(
        get("/server-info").await["routing_profiles"][0]["label"],
        "研究"
    );
    let opts = get("/agent-model-options").await;
    assert_eq!(opts["providers"].as_object().unwrap().len(), 1);
    assert_eq!(
        opts["providers"]["gateway"]["models"][0]["supports_effort"],
        true
    );

    for (backend, model) in [
        ("codex", "research"),
        ("gateway", "private/engine"),
        ("gateway", "研究"),
    ] {
        request(
            &host,
            "/agents",
            json!({"name":"Denied","backend":backend,"model":model}),
            400,
        )
        .await;
    }
    let made = request(
        &host,
        "/agents",
        json!({"name":"Scholar","session":"scholar","effort":"high"}),
        200,
    )
    .await;
    let scoped = get("/agent-model-options?session=scholar").await;
    assert_eq!(scoped["providers"], opts["providers"]);
    assert_eq!(made["agent"]["backend"], "gateway");
    assert_eq!(made["agent"]["model"], "research");
    assert_eq!(made["agent"]["model_label"], "研究");
    for (path, fields) in [
        ("/agent-llm", json!({"session":"scholar","model":"raw"})),
        (
            "/agent-llm",
            json!({"session":"scholar","model":"vault","effort":"low"}),
        ),
        (
            "/agent-transit",
            json!({"session":"scholar","backend":"codex"}),
        ),
        (
            "/agents",
            json!({"name":"Scholar","replace_sid":"scholar","backend":"codex"}),
        ),
    ] {
        request(&host, path, fields, 400).await;
    }
    assert_eq!(get("/agents/scholar").await["model_label"], "研究");
    let snapshot = get("/agents/snapshot").await;
    let row = snapshot["agents"]
        .as_array()
        .unwrap()
        .iter()
        .find(|v| v["session"] == "scholar")
        .unwrap();
    assert_eq!(row["model_label"], "研究");
    assert_eq!(row["effort"], "high");

    for (text, profile, effort) in [
        ("List the seasons", "research", Some("high")),
        ("Contact synthetic@example.test", "vault", None),
    ] {
        request(
            &host,
            "/send",
            json!({"session":"scholar","text":text}),
            200,
        )
        .await;
        let (headers, body) = tokio::time::timeout(Duration::from_secs(15), requests.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(headers["x-pod-profile"], profile);
        assert_eq!(body["model"], profile);
        assert_eq!(
            body.get("reasoning_effort"),
            effort.map(Value::from).as_ref()
        );
        assert!(!body.to_string().contains("synthetic@example.test"));
    }

    install(&app, &endpoint, true, "Étude");
    assert_eq!(get("/agents/scholar").await["model_label"], "Étude");
    assert!(
        get("/agent-model-options").await["providers"]
            .get("codex")
            .is_some()
    );
    let approved = get("/agent-model-options?session=scholar").await;
    assert!(approved["providers"].get("codex").is_some());
    let raw = request(
        &host,
        "/agents",
        json!({"name":"Developer","backend":"codex","model":"custom-deployment"}),
        200,
    )
    .await;
    assert_eq!(raw["agent"]["model"], "custom-deployment");
    assert!(raw["agent"].get("model_label").is_none());
    install(&app, &endpoint, false, "Étude");
    assert!(
        get("/agent-model-options").await["providers"]
            .get("codex")
            .is_none()
    );
    request(
        &host,
        "/send",
        json!({"session":raw["session"],"text":"revoked"}),
        403,
    )
    .await;
    request(
        &host,
        "/agent-llm",
        json!({"session":raw["session"],"model":"custom"}),
        400,
    )
    .await;
    let restricted = get("/agent-model-options?session=scholar").await;
    assert_eq!(restricted["providers"].as_object().unwrap().len(), 1);
    assert!(restricted["providers"].get("gateway").is_some());
    assert!(!restricted.to_string().contains("codex"));
    let changed = request(
        &host,
        "/agent-llm",
        json!({"session":"scholar","model":"vault"}),
        200,
    )
    .await;
    assert_eq!(changed["effort"], "");
    assert_eq!(get("/agents/scholar").await["model_label"], "Lokalt");
    server.abort();
    upstream.abort();
    let _ = tokio::join!(server, upstream);
}
