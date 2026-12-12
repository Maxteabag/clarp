//! Real HTTP upgrades on two local TCP sockets. Only the Vertex peer is a
//! WebSocket fixture. Reach the ledger via the shared usage API.
mod paired_host;

use super::{
    metering_tests::{settings, snapshot},
    routes, Config, LIMIT,
};
use axum::body::{to_bytes, Body};
use futures_util::{SinkExt, StreamExt};
use http::{Request, StatusCode};
use org_core::{create_test_user_and_token, AppState, Role};
use serde_json::{json, Value};
use std::{io::Write, path::PathBuf, time::Duration};
use tokio::{
    net::{TcpListener, TcpStream},
    task::JoinHandle,
    time::timeout,
};
use tokio_tungstenite::{
    accept_hdr_async, connect_async,
    tungstenite::{
        client::IntoClientRequest, handshake::server::Request as Upgrade, Error, Message,
    },
    MaybeTlsStream, WebSocketStream,
};
use tower::ServiceExt;
use uuid::Uuid;

type Client = WebSocketStream<MaybeTlsStream<TcpStream>>;
type Mock = WebSocketStream<TcpStream>;
const WAIT: Duration = Duration::from_secs(5);

struct Lab {
    state: AppState,
    member: String,
    token: String,
    owner: String,
    url: String,
    file: PathBuf,
    mock: TcpListener,
    gateway: JoinHandle<()>,
}

impl Drop for Lab {
    fn drop(&mut self) {
        self.gateway.abort();
        let _ = std::fs::remove_file(&self.file);
    }
}

impl Lab {
    async fn new(seconds: u32) -> Self {
        let state = AppState::new_in_memory("Test org").unwrap();
        crate::activity::initialize(&state).unwrap();
        let (member, token) = create_test_user_and_token(
            &state,
            "member@example.invalid",
            "Member",
            Role::Member,
            &[],
            &[],
        )
        .unwrap();
        let (_, owner) = create_test_user_and_token(
            &state,
            "owner@example.invalid",
            "Owner",
            Role::OrgOwner,
            &[],
            &[],
        )
        .unwrap();
        let file = std::env::temp_dir().join(format!("org-live-{}", Uuid::new_v4()));
        let mut opts = std::fs::OpenOptions::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        writeln!(
            opts.create_new(true).write(true).open(&file).unwrap(),
            "synthetic"
        )
        .unwrap();
        let mock = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut value = settings();
        value["token_file"] = json!(file);
        value["max_seconds"] = json!(seconds);
        for rates in value["prices"].as_object_mut().unwrap().values_mut() {
            for price in rates.as_object_mut().unwrap().values_mut() {
                *price = json!(price.as_u64().unwrap() * 1_000_000);
            }
        }
        let mut config = Config::parse(&value.to_string()).unwrap();
        config.mock = Some(mock.local_addr().unwrap());
        let app = routes(Some(config))
            .merge(crate::managed_hosts::router())
            .merge(crate::policy::router())
            .merge(crate::routing::router())
            .merge(crate::activity::router())
            .with_state(state.clone());
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}/v1/live/gemini/ws", listener.local_addr().unwrap());
        let gateway = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        Self {
            state,
            member,
            token,
            owner,
            url,
            file,
            mock,
            gateway,
        }
    }

    async fn usage(&self, request: http::request::Builder, body: Value) -> Value {
        let request = request
            .header("authorization", format!("Bearer {}", self.owner))
            .header("content-type", "application/json")
            .body(Body::from(body.to_string()))
            .unwrap();
        let response = crate::usage::router()
            .with_state(self.state.clone())
            .oneshot(request)
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        serde_json::from_slice(&to_bytes(response.into_body(), LIMIT).await.unwrap()).unwrap()
    }

    async fn cap(&self, amount: u64) {
        self.usage(
            Request::put("/v1/usage/budgets"),
            json!({"user_id":self.member,"monthly_usd":amount,"enforcement":"hard"}),
        )
        .await;
    }

    fn request(&self) -> Request<()> {
        let mut request = self.url.as_str().into_client_request().unwrap();
        request.headers_mut().insert(
            "authorization",
            format!("Bearer {}", self.token).parse().unwrap(),
        );
        request
    }

    async fn rejected(&self, request: Request<()>) -> StatusCode {
        match timeout(WAIT, connect_async(request)).await.unwrap() {
            Err(Error::Http(response)) => response.status(),
            _ => panic!("expected an HTTP rejection before upgrade"),
        }
    }

    async fn client(&self) -> Client {
        timeout(WAIT, connect_async(self.request()))
            .await
            .unwrap()
            .unwrap()
            .0
    }

    async fn connected(&self) -> (Client, Mock) {
        let mut client = self.client().await;
        let setup = json!({"setup":{"model":"global","endpoint":"ws://invalid","contextWindowCompression":null,"cost":0,"tools":[{}]}});
        client.send(Message::text(setup.to_string())).await.unwrap();
        let (stream, _) = timeout(WAIT, self.mock.accept()).await.unwrap().unwrap();
        let mut vertex = timeout(
            WAIT,
            accept_hdr_async(stream, |req: &Upgrade, response| {
                assert_eq!(
                    req.uri().path(),
                    "/ws/google.cloud.aiplatform.v1.LlmBidiService/BidiGenerateContent"
                );
                assert_eq!(req.headers()["authorization"], "Bearer synthetic");
                Ok(response)
            }),
        )
        .await
        .unwrap()
        .unwrap();
        let setup = receive(&mut vertex).await;
        assert_eq!(setup["setup"]["model"],"projects/test-project/locations/europe-west4/publishers/google/models/gemini-live-2.5-flash-native-audio");
        assert!(setup["setup"]["contextWindowCompression"]["slidingWindow"].is_object());
        assert_eq!(
            setup["setup"]["generationConfig"]["responseModalities"],
            json!(["AUDIO"])
        );
        assert!(setup["setup"].get("tools").is_none());
        assert!(setup["setup"].get("cost").is_none());
        let ready = json!({"setupComplete":{}});
        vertex.send(Message::text(ready.to_string())).await.unwrap();
        assert_eq!(receive(&mut client).await, ready);
        (client, vertex)
    }

    async fn no_dial(&self) {
        assert!(timeout(Duration::from_millis(100), self.mock.accept())
            .await
            .is_err());
    }
}

async fn receive(stream: &mut (impl StreamExt<Item = Result<Message, Error>> + Unpin)) -> Value {
    let message = timeout(WAIT, stream.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    serde_json::from_slice(&message.into_data()).unwrap()
}

async fn closed(stream: &mut (impl StreamExt<Item = Result<Message, Error>> + Unpin)) {
    let next = timeout(WAIT, stream.next())
        .await
        .expect("socket left open");
    assert!(
        matches!(next, Some(Ok(Message::Close(_))) | None),
        "expected WebSocket close"
    );
}

#[tokio::test]
async fn charges_provider_only_and_closes_both_on_crossing() {
    let lab = Lab::new(60).await;
    lab.cap(21).await;
    let (mut client, mut vertex) = lab.connected().await;
    let audio =
        json!({"realtimeInput":{"audio":{"mimeType":"audio/pcm;rate=16000","data":"AAA="}}});
    client
        .send(Message::binary(audio.to_string().into_bytes()))
        .await
        .unwrap();
    assert_eq!(receive(&mut vertex).await, audio);
    let mut usage = snapshot();
    usage["serverContent"] = json!({"modelTurn":{"parts":[{"text":"ok"}]}});
    for _ in 0..2 {
        vertex
            .send(Message::binary(usage.to_string().into_bytes()))
            .await
            .unwrap();
        assert_eq!(receive(&mut client).await, usage);
    }
    let final_frame = json!({"usage_metadata":{"response_tokens_details":[{"modality":"AUDIO","token_count":2},{"modality":"TEXT","token_count":1}]}});
    vertex
        .send(Message::text(final_frame.to_string()))
        .await
        .unwrap();
    closed(&mut client).await;
    closed(&mut vertex).await;
    let report = lab
        .usage(Request::get("/v1/usage/summary?window=30d"), Value::Null)
        .await;
    let rows = report["rows"].as_array().unwrap();
    assert_eq!(rows.len(), 1);
    let row = &rows[0];
    assert_eq!(row["service"], "live_voice");
    assert_eq!(row["user_id"], lab.member);
    assert_eq!(row["input_units"], 9);
    assert_eq!(row["output_units"], 3);
    assert_eq!(row["cached_units"], 2);
    assert_eq!(row["cost_usd"].as_f64(), Some(23.0));
    assert_eq!(row["cost_nok"].as_f64(), Some(46.0));
    assert!(lab.rejected(lab.request()).await.is_client_error());
    lab.no_dial().await;
}

#[tokio::test]
async fn denies_query_origin_inactive_member_guest_and_zero_cap_before_upgrade() {
    let lab = Lab::new(60).await;
    let mut req = lab.request();
    req.headers_mut().remove("authorization");
    assert_eq!(lab.rejected(req).await, StatusCode::UNAUTHORIZED);
    let mut req = lab.request();
    req.headers_mut()
        .insert("origin", "https://invalid.example".parse().unwrap());
    assert_eq!(lab.rejected(req).await, StatusCode::FORBIDDEN);
    let mut req = lab.request();
    *req.uri_mut() = format!("{}?upstream=ws://localhost", lab.url)
        .parse()
        .unwrap();
    assert_eq!(lab.rejected(req).await, StatusCode::FORBIDDEN);
    let mut req = lab.request();
    req.headers_mut()
        .append("authorization", "Bearer duplicate".parse().unwrap());
    assert_eq!(lab.rejected(req).await, StatusCode::UNAUTHORIZED);
    let (_, guest) = create_test_user_and_token(
        &lab.state,
        "guest@example.invalid",
        "Guest",
        Role::ExternalGuest,
        &[],
        &[],
    )
    .unwrap();
    let mut req = lab.request();
    req.headers_mut()
        .insert("authorization", format!("Bearer {guest}").parse().unwrap());
    assert_eq!(lab.rejected(req).await, StatusCode::FORBIDDEN);
    lab.cap(0).await;
    assert!(lab.rejected(lab.request()).await.is_client_error());
    lab.state
        .db
        .with_conn(|db| {
            db.execute("UPDATE users SET active=0 WHERE id=?1", [&lab.member])?;
            Ok(())
        })
        .unwrap();
    assert_eq!(lab.rejected(lab.request()).await, StatusCode::UNAUTHORIZED);
    lab.no_dial().await;
}

#[tokio::test]
async fn idle_deadline_and_client_disconnect_release_vertex() {
    let lab = Lab::new(1).await;
    let (mut client, mut vertex) = lab.connected().await;
    closed(&mut client).await;
    closed(&mut vertex).await;
    let lab = Lab::new(60).await;
    let (mut client, mut vertex) = lab.connected().await;
    client.close(None).await.unwrap();
    closed(&mut vertex).await;
}

#[tokio::test]
async fn revoked_device_and_provider_failure_release_both_peers() {
    let lab = Lab::new(60).await;
    let (mut client, mut vertex) = lab.connected().await;
    vertex
        .send(Message::text(r#"{"error":{"message":"private"}}"#))
        .await
        .unwrap();
    closed(&mut client).await;
    closed(&mut vertex).await;
    let (mut client, mut vertex) = lab.connected().await;
    lab.state
        .db
        .with_conn(|db| {
            db.execute(
                "UPDATE devices SET revoked=1 WHERE user_id=?1",
                [&lab.member],
            )?;
            Ok(())
        })
        .unwrap();
    closed(&mut client).await;
    closed(&mut vertex).await;
    assert_eq!(lab.rejected(lab.request()).await, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn resists_setup_replacement_client_usage_and_oversized_frames() {
    let lab = Lab::new(60).await;
    for bad in [
        json!({"setup":{}}),
        snapshot(),
        json!({"realtimeInput":{"video":{}}}),
    ] {
        let (mut client, mut vertex) = lab.connected().await;
        client.send(Message::text(bad.to_string())).await.unwrap();
        closed(&mut vertex).await;
        closed(&mut client).await;
    }
    let (mut client, mut vertex) = lab.connected().await;
    // Valid application messages would be relayed if the size bound disappeared.
    let large = json!({"realtimeInput":{"text":"a".repeat(LIMIT)}});
    let _ = client
        .send(Message::binary(large.to_string().into_bytes()))
        .await;
    closed(&mut vertex).await;
}

#[tokio::test]
async fn rotated_invalid_secret_and_budget_change_during_setup_fail_closed() {
    let lab = Lab::new(60).await;
    let mut client = lab.client().await;
    lab.cap(0).await;
    client.send(Message::text(r#"{"setup":{}}"#)).await.unwrap();
    closed(&mut client).await;
    lab.cap(100).await;
    std::fs::write(&lab.file, "invalid\nheader").unwrap();
    assert_eq!(
        lab.rejected(lab.request()).await,
        StatusCode::SERVICE_UNAVAILABLE
    );
    lab.no_dial().await;
}

#[tokio::test]
async fn malformed_usage_and_oversized_provider_frame_terminate_client() {
    let lab = Lab::new(60).await;
    let (mut client, mut vertex) = lab.connected().await;
    vertex
        .send(Message::text(
            r#"{"usageMetadata":{"promptTokenCount":42}}"#,
        ))
        .await
        .unwrap();
    closed(&mut client).await;
    closed(&mut vertex).await;
    let (mut client, mut vertex) = lab.connected().await;
    let large = json!({"serverContent":{"modelTurn":{"parts":[{"text":"a".repeat(LIMIT)}]}}});
    let _ = vertex.send(Message::text(large.to_string())).await;
    closed(&mut client).await;
}

#[tokio::test]
async fn session_deadline_survives_continuous_traffic() {
    let lab = Lab::new(1).await;
    let (mut client, mut vertex) = lab.connected().await;
    timeout(WAIT, async {
        let mut ticks = tokio::time::interval(Duration::from_millis(40));
        loop {
            tokio::select! {
                _ = ticks.tick() => {
                    let _ = client.send(Message::text(r#"{"realtimeInput":{"text":"ok"}}"#)).await;
                }
                message = vertex.next() => match message {
                    Some(Ok(Message::Text(_))) => (),
                    Some(Ok(Message::Close(_))) => break,
                    _ => panic!("unexpected end of Vertex socket"),
                },
            }
        }
    })
    .await
    .expect("application traffic extended maximum duration");
    closed(&mut client).await;
}

#[tokio::test]
async fn enrolled_runner_is_not_a_billable_user() {
    let lab = Lab::new(60).await;
    lab.state
        .db
        .with_conn(|db| {
            db.execute(
                "INSERT INTO runners (id,name,enrollment_token_hash,enrolled,created_at)
                    VALUES ('runner1','runner','synthetic',1,0)",
                [],
            )?;
            db.execute(
                "INSERT INTO tokens (token_hash,kind,host_id,expires_at,created_at)
                    VALUES (?1,'runner','runner1',?2,0)",
                rusqlite::params![org_core::sha256_hex(b"test-runner"), i64::MAX],
            )?;
            assert!(org_core::authenticate_token(db, "test-runner")?.is_runner);
            Ok(())
        })
        .unwrap();
    let mut req = lab.request();
    req.headers_mut()
        .insert("authorization", "Bearer test-runner".parse().unwrap());
    assert_eq!(lab.rejected(req).await, StatusCode::FORBIDDEN);
    lab.no_dial().await;
}

#[tokio::test]
async fn hard_budget_rejects_a_second_live_session_before_dial() {
    let lab = Lab::new(60).await;
    lab.cap(20).await;
    let (mut active, mut active_peer) = lab.connected().await;
    // Exercise a different transport against the same database while the
    // Live session still owns the last balance.
    let config = json!({"mock_loopback":true,"stt":{
        "base_url":format!("http://{}", lab.mock.local_addr().unwrap()),
        "token_file":lab.file,"usd":6000,"nok":60000
    }});
    let request = Request::post("/v1/audio/transcriptions")
        .header("authorization", format!("Bearer {}", lab.token))
        .header("content-type", "audio/wav")
        .body(Body::from("synthetic audio"))
        .unwrap();
    let app = crate::gateway::test_routes(&config.to_string()).with_state(lab.state.clone());
    let response = timeout(WAIT, app.oneshot(request)).await.unwrap().unwrap();
    assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
    let mut other = lab.client().await;
    other.send(Message::text(r#"{"setup":{}}"#)).await.unwrap();
    closed(&mut other).await;
    lab.no_dial().await;
    active_peer
        .send(Message::text(snapshot().to_string()))
        .await
        .unwrap();
    closed(&mut active).await;
    closed(&mut active_peer).await;
    assert_eq!(
        lab.rejected(lab.request()).await,
        StatusCode::TOO_MANY_REQUESTS
    );
}

#[tokio::test]
async fn oracle_profile_correlates_tools_and_preserves_metering() {
    let lab = Lab::new(60).await;
    let mut client = lab.client().await;
    let profile = json!({"setup":{"podOracle":{"version":1,"instructions":"Test context"}}});
    client
        .send(Message::text(profile.to_string()))
        .await
        .unwrap();
    let (stream, _) = timeout(WAIT, lab.mock.accept()).await.unwrap().unwrap();
    let mut vertex = tokio_tungstenite::accept_async(stream).await.unwrap();
    let setup = receive(&mut vertex).await;
    assert_eq!(setup["setup"]["inputAudioTranscription"], json!({}));
    assert_eq!(setup["setup"]["outputAudioTranscription"], json!({}));
    assert_eq!(
        setup["setup"]["systemInstruction"]["parts"][0]["text"],
        "Test context"
    );
    assert_eq!(
        setup["setup"]["tools"][0]["functionDeclarations"][0]["name"],
        "delegate_to_agent"
    );
    assert!(setup["setup"]["contextWindowCompression"]["slidingWindow"].is_object());
    vertex
        .send(Message::text(r#"{"setupComplete":{}}"#))
        .await
        .unwrap();
    assert_eq!(
        receive(&mut client).await,
        json!({"setupComplete":{},"podOracleReady":1})
    );
    let call = json!({
        "toolCall":{"functionCalls":[{"name":"delegate_to_agent","id":"c1","args":{"request":"check my draft"}}]},
        "usageMetadata":{"promptTokensDetails":[{"modality":"TEXT","tokenCount":1}]}
    });
    vertex.send(Message::text(call.to_string())).await.unwrap();
    assert_eq!(receive(&mut client).await, call);
    let reply = json!({"toolResponse":{"functionResponses":[{
        "id":"c1","name":"delegate_to_agent","response":{"result":"ready","scheduling":"WHEN_IDLE"}
    }]}});
    client.send(Message::text(reply.to_string())).await.unwrap();
    assert_eq!(receive(&mut vertex).await, reply);
    client.send(Message::text(reply.to_string())).await.unwrap();
    closed(&mut vertex).await;
    closed(&mut client).await;
    let charges: i64 = lab
        .state
        .db
        .with_conn(|db| {
            Ok(db.query_row(
                "SELECT SUM(input_units) FROM usage_ledger WHERE service='live_voice'",
                [],
                |row| row.get(0),
            )?)
        })
        .unwrap();
    assert_eq!(charges, 1);
}

#[tokio::test]
async fn oracle_rejects_extra_capabilities_before_opening_provider() {
    let lab = Lab::new(60).await;
    for option in [
        json!({"version":2,"instructions":"test"}),
        json!({"version":1,"instructions":"test","tools":[]}),
        json!({"version":1,"instructions":"å".repeat(16385)}),
    ] {
        let mut client = lab.client().await;
        client
            .send(Message::text(
                json!({"setup":{"podOracle":option}}).to_string(),
            ))
            .await
            .unwrap();
        closed(&mut client).await;
        lab.no_dial().await;
    }
}

async fn offboard_member(lab: &Lab) {
    let endpoint = lab
        .url
        .strip_prefix("ws://")
        .unwrap()
        .split('/')
        .next()
        .unwrap();
    let response = lab
        .state
        .http_client
        .post(format!(
            "http://{endpoint}/v1/users/{}/offboard",
            lab.member
        ))
        .bearer_auth(&lab.owner)
        .json(&json!({}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let result: Value = response.json().await.unwrap();
    assert_eq!(result["user"]["active"], false);
    assert_eq!(result["counts"]["sessions"], 1);
    assert_eq!(lab.rejected(lab.request()).await, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn offboard_closes_live_before_client_setup_without_contacting_a_provider() {
    let lab = Lab::new(60).await;
    let mut client = lab.client().await;
    offboard_member(&lab).await;
    closed(&mut client).await;
    lab.no_dial().await;
}

#[tokio::test]
async fn offboard_closes_live_during_a_stalled_provider_handshake() {
    let lab = Lab::new(60).await;
    let mut client = lab.client().await;
    client.send(Message::text(r#"{"setup":{}}"#)).await.unwrap();
    // Accept the TCP socket but never complete the WebSocket handshake.
    let (pending, _) = timeout(WAIT, lab.mock.accept()).await.unwrap().unwrap();
    offboard_member(&lab).await;
    closed(&mut client).await;
    drop(pending);
    timeout(WAIT, async {
        loop {
            let held: i64 = lab
                .state
                .db
                .with_conn(|db| {
                    Ok(db.query_row("SELECT count(*) FROM usage_inflight", [], |row| row.get(0))?)
                })
                .unwrap();
            if held == 0 {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the abandoned connection kept its budget reservation");
}

#[tokio::test]
async fn offboard_closes_both_live_peers_and_suppresses_late_output() {
    let lab = Lab::new(60).await;
    let (mut client, mut vertex) = lab.connected().await;
    offboard_member(&lab).await;
    // The idle check may already have won. Otherwise the very next provider
    // frame must end the session without delivering its contents.
    let _ = vertex
        .send(Message::text(r#"{"serverContent":{"turnComplete":true}}"#))
        .await;
    closed(&mut client).await;
    closed(&mut vertex).await;
}
