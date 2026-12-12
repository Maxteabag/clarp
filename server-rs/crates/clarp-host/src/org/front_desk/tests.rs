//! Real Host router and tool dispatch with a loopback Org transport.
#![allow(clippy::unwrap_used, clippy::expect_used)]
use super::*;
use axum::body::Body;
use axum::extract::ConnectInfo;
use axum::http::Request;
use axum::routing::post;
use std::net::SocketAddr;
use std::sync::Arc;
use tokio::sync::mpsc;
use tower::ServiceExt;

const HOST: &str = "local-fixture";
const TOKEN: &str = "pod_ht_synthetic";
const ASK: &str = "/v1/front-desk/team/ask";

fn fixture() -> super::super::PolicyBundle {
    serde_json::from_value(json!({
        "org_id":"org_test","user_id":"usr_test","groups":["team"],
        "signature":"verified-fixture","revision":1,"issued_at":1,"effective_classification":"internal"
    })).unwrap()
}

async fn post_json(app: &App, token: &str, data: Value) -> (StatusCode, Value) {
    let payload = serde_json::to_vec(&data).unwrap();
    let request = Request::post(ASK)
        .header("host", "127.0.0.1:7690")
        .header("authorization", format!("Bearer {token}"))
        .header("content-type", "application/json")
        .header("content-length", payload.len())
        .extension(ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 54321))))
        .body(Body::from(payload))
        .unwrap();
    let response = crate::edge::router(app.clone())
        .oneshot(request)
        .await
        .unwrap();
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), 1024 * 1024)
        .await
        .unwrap();
    (status, serde_json::from_slice(&bytes).unwrap())
}

#[tokio::test]
async fn only_a_verified_enrollment_forwards_the_single_question() {
    let place = crate::unkept::at_the_port::place("desk-transport");
    let mut app = place.app().await;
    Arc::make_mut(&mut app.config).auth_token = HOST.to_owned();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let (tx, mut rx) = mpsc::unbounded_channel();
    let upstream = axum::Router::new().route(
        ASK,
        post(
            move |headers: HeaderMap, Json(body): Json<Value>| async move {
                tx.send((headers, body.clone())).unwrap();
                match body["question"].as_str() {
                    Some("denied") => (StatusCode::FORBIDDEN, Json(json!({"error":TOKEN}))),
                    Some("echo") => (StatusCode::OK, Json(json!({"token":TOKEN}))),
                    _ => (
                        StatusCode::OK,
                        Json(json!({"status":"answered","answer":"Review the guide."})),
                    ),
                }
            },
        ),
    );
    let worker = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
    let request = json!({"question":"Which guide?","escalate":false});
    assert_eq!(post_json(&app, HOST, request.clone()).await.0, 503);
    assert!(app.org.desk.set(Client::new(&url, TOKEN).unwrap()).is_ok());
    assert!(!app.org.front_desk_available());
    assert_eq!(post_json(&app, HOST, request.clone()).await.0, 403);
    let mut denied = fixture();
    denied.denied_tools = vec!["front-desk".into()];
    app.org.set_verified(denied);
    assert_eq!(post_json(&app, HOST, request.clone()).await.0, 403);
    app.org.set_verified(fixture());
    assert!(app.org.front_desk_available());
    assert_eq!(
        post_json(&app, &crate::tool_token(HOST), request.clone())
            .await
            .0,
        403
    );
    for data in [
        json!({"question":"read","session":"private"}),
        json!({"question":"read","source":"file:///private"}),
        json!({"question":"member@example.test"}),
        json!({"question":"pod_ht_private"}),
    ] {
        assert_eq!(post_json(&app, HOST, data).await.0, 400);
    }
    assert!(rx.try_recv().is_err());
    let (status, answer) = post_json(&app, HOST, request.clone()).await;
    assert_eq!(status, 200);
    assert_eq!(answer["answer"], "Review the guide.");
    let (headers, body) = rx.recv().await.unwrap();
    assert_eq!(headers["authorization"], format!("Bearer {TOKEN}"));
    assert!(!headers.contains_key(crate::turn_identity::HEADER));
    assert_eq!(body, request);

    let call = ToolCall {
        tool: "pod-admin".into(),
        argv: [
            "front-desk",
            "ask",
            "team",
            "--question",
            "Which guide?",
            "--read-only",
            "--json",
        ]
        .map(String::from)
        .to_vec(),
        cwd: "/not/a/source".into(),
        ..ToolCall::default()
    };
    let tool = crate::tools::run(&app, &call, true).await;
    assert_eq!(tool.exit, 0);
    assert_eq!(serde_json::from_str::<Value>(&tool.stdout).unwrap(), answer);
    assert_eq!(rx.recv().await.unwrap().1, request);
    let unverified = crate::tools::run(&app, &call, false).await;
    assert_eq!(unverified.exit, 1);
    assert!(rx.try_recv().is_err());
    for (question, expected) in [("denied", 403), ("echo", 502)] {
        let (status, error) = post_json(&app, HOST, json!({"question":question})).await;
        assert_eq!(status, expected);
        assert!(!error.to_string().contains(TOKEN));
    }
    app.org.clear();
    assert!(!app.org.front_desk_available());
    assert_eq!(post_json(&app, HOST, request).await.0, 403);
    worker.abort();
}

#[test]
fn forwarding_has_no_caller_selected_destination_or_write_commands() {
    for endpoint in [
        "file:///private",
        "http://org.example.test",
        "https://u:p@example.test",
    ] {
        assert!(Client::new(endpoint, TOKEN).is_none());
    }
    for token in ["", "pod_at_access", "pod_rtk_runner"] {
        assert!(Client::new("https://org.example.test", token).is_none());
    }
    for desk in ["..", "a/b", "a?target=x", "other%2Fdesk", "#fragment", ""] {
        assert!(
            parse(&["ask", desk, "--question", "read"])
                .unwrap()
                .validate()
                .is_err()
        );
    }
    assert!(parse(&["approve", "id"]).is_err());
    assert!(
        parse(&["status", "desk", "../admin"])
            .unwrap()
            .validate()
            .is_err()
    );
    assert!(
        parse(&[
            "ask",
            "desk",
            "--question",
            "text",
            "--read-only",
            "--escalate"
        ])
        .is_err()
    );
}

#[test]
fn private_skill_metadata_is_never_labeled_as_an_org_publication() {
    let mut bundle = fixture();
    let body = "Private workflow";
    bundle.skills.push(super::super::OrgSkill {
        name: "check".into(),
        scope: "personal".into(),
        content: body.into(),
        sha256: clarp_org::sha256_hex(body.as_bytes()),
        version: "1.0.0".into(),
        description: "Check builds".into(),
        policy: "approved".into(),
        locked: false,
        enabled: true,
    });
    let rows = crate::loaded_skills::collect_loaded_skills(
        std::path::Path::new("/nonexistent-fixture"),
        None,
        &[],
        None,
        Some(&bundle),
    );
    assert_eq!(rows[0].source, "personal");
    assert_eq!(rows[0].scope_label, "Personal");
    assert!(rows[0].group_slug.is_none());
}
