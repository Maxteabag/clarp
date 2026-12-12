use super::*;
use axum::body::Body;
use axum::http::Request;
use org_core::{create_test_user_and_token, verify_audit_chain, Role};
use std::sync::Arc;
use tokio::sync::Mutex;
use tower::ServiceExt;

async fn spawn_mock_upstream_mcp() -> (String, Arc<Mutex<Vec<(String, Value)>>>) {
    let captured: Arc<Mutex<Vec<(String, Value)>>> = Arc::new(Mutex::new(Vec::new()));
    let cap_clone = Arc::clone(&captured);

    let mock_app = Router::new().route(
        "/mcp",
        post(move |headers: HeaderMap, Json(body): Json<Value>| {
            let cap = Arc::clone(&cap_clone);
            async move {
                let auth = headers
                    .get("authorization")
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or("")
                    .to_string();
                cap.lock().await.push((auth.clone(), body.clone()));
                let id = body.get("id").cloned().unwrap_or(json!(1));
                let method = body
                    .get("method")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let resp = match method {
                    "tools/list" => json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {
                            "tools": [
                                {"name": "list_deals"},
                                {"name": "send_email"}
                            ]
                        }
                    }),
                    "tools/call" => {
                        let tool = body["params"]["name"].as_str().unwrap_or("unknown");
                        json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": {
                                "content": [{
                                    "type": "text",
                                    "text": format!("executed {tool} with auth={auth}")
                                }]
                            }
                        })
                    }
                    _ => json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "error": {"code": -32601, "message": "method not found"}
                    }),
                };
                Json(resp)
            }
        }),
    );

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind mock upstream");
    let addr = listener.local_addr().expect("local addr");
    tokio::spawn(async move {
        let _ = axum::serve(listener, mock_app).await;
    });
    (format!("http://{addr}/mcp"), captured)
}

async fn send_json(
    app: &Router,
    method: &str,
    uri: &str,
    token: &str,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let mut builder = Request::builder()
        .method(method)
        .uri(uri)
        .header("Authorization", format!("Bearer {token}"));
    let req = match body {
        Some(v) => builder
            .header("Content-Type", "application/json")
            .body(Body::from(v.to_string()))
            .expect("build request"),
        None => {
            builder = builder.header("Accept", "application/json");
            builder.body(Body::empty()).expect("build request")
        }
    };
    let resp = app.clone().oneshot(req).await.expect("oneshot");
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), 1024 * 1024)
        .await
        .expect("read body");
    let val = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    (status, val)
}

#[tokio::test]
async fn mcp_registry_hides_secrets_enforces_rbac_and_runs_approval_workflow() {
    let (upstream_url, captured) = spawn_mock_upstream_mcp().await;
    let state = AppState::new_in_memory("Acme Corp")
        .expect("state")
        .with_test_loopback_outbound();

    let (_owner_id, owner_tok) =
        create_test_user_and_token(&state, "owner@acme.test", "Owner", Role::OrgOwner, &[], &[])
            .expect("owner");
    let (_sales_admin_id, sales_admin_tok) = create_test_user_and_token(
        &state,
        "sadmin@acme.test",
        "Sales Admin",
        Role::GroupAdmin,
        &["sales"],
        &["sales"],
    )
    .expect("sales admin");
    let (_sales_member_id, sales_tok) = create_test_user_and_token(
        &state,
        "alice@acme.test",
        "Alice",
        Role::Member,
        &["sales"],
        &[],
    )
    .expect("sales member");
    let (_eng_member_id, eng_tok) = create_test_user_and_token(
        &state,
        "bob@acme.test",
        "Bob",
        Role::Member,
        &["engineering"],
        &[],
    )
    .expect("eng member");
    let (_guest_id, guest_tok) = create_test_user_and_token(
        &state,
        "guest@vendor.test",
        "Guest",
        Role::ExternalGuest,
        &[],
        &[],
    )
    .expect("guest");

    let app = router().with_state(state.clone());

    // Member cannot register MCP server.
    let (st, _) = send_json(
        &app,
        "POST",
        "/v1/mcp/servers",
        &sales_tok,
        Some(json!({
            "id": "hubspot",
            "name": "HubSpot",
            "transport": "streamable_http",
            "url": upstream_url,
            "scope": "group:sales",
            "policy": "required"
        })),
    )
    .await;
    assert_eq!(st, StatusCode::FORBIDDEN);

    // Sales group_admin registers HubSpot with secret upstream_headers.
    let (st, created) = send_json(
        &app,
        "POST",
        "/v1/mcp/servers",
        &sales_admin_tok,
        Some(json!({
            "id": "hubspot",
            "name": "HubSpot CRM",
            "transport": "streamable_http",
            "url": upstream_url,
            "scope": "group:sales",
            "policy": "required",
            "requires_approval_tools": ["send_email"],
            "upstream_headers": {
                "Authorization": "Bearer super-secret-hubspot-key"
            }
        })),
    )
    .await;
    assert_eq!(st, StatusCode::CREATED);
    assert!(!created.to_string().contains("super-secret-hubspot-key"));
    assert!(!created.to_string().contains("upstream_headers"));

    // Owner registers a denied server.
    let (st, _) = send_json(
        &app,
        "POST",
        "/v1/mcp/servers",
        &owner_tok,
        Some(json!({
            "id": "banned",
            "name": "Banned",
            "transport": "streamable_http",
            "url": upstream_url,
            "scope": "org",
            "policy": "denied"
        })),
    )
    .await;
    assert_eq!(st, StatusCode::CREATED);

    // GET /v1/mcp/servers hides secrets and respects group ACL; guest gets 403.
    let (st, sales_list) = send_json(&app, "GET", "/v1/mcp/servers", &sales_tok, None).await;
    assert_eq!(st, StatusCode::OK);
    assert!(!sales_list.to_string().contains("super-secret-hubspot-key"));
    assert_eq!(sales_list["servers"].as_array().map(Vec::len), Some(2));

    let (st, eng_list) = send_json(&app, "GET", "/v1/mcp/servers", &eng_tok, None).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(eng_list["servers"].as_array().map(Vec::len), Some(1)); // only org-scoped banned

    let (st, _) = send_json(&app, "GET", "/v1/mcp/servers", &guest_tok, None).await;
    assert_eq!(st, StatusCode::FORBIDDEN);

    // Wrong group cannot call sales server via gateway.
    let (st, _) = send_json(
        &app,
        "POST",
        "/v1/mcp/gateway/hubspot",
        &eng_tok,
        Some(json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list", "params": {}})),
    )
    .await;
    assert_eq!(st, StatusCode::FORBIDDEN);

    // Denied server returns 403.
    let (st, _) = send_json(
        &app,
        "POST",
        "/v1/mcp/gateway/banned",
        &sales_tok,
        Some(json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list", "params": {}})),
    )
    .await;
    assert_eq!(st, StatusCode::FORBIDDEN);

    // Allowed sales member calls tools/list and non-approval tool; upstream receives injected secret.
    let (st, list_resp) = send_json(
        &app,
        "POST",
        "/v1/mcp/gateway/hubspot",
        &sales_tok,
        Some(json!({"jsonrpc": "2.0", "id": 3, "method": "tools/list", "params": {}})),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(list_resp["result"]["tools"][0]["name"], json!("list_deals"));

    let (st, call_resp) = send_json(
        &app,
        "POST",
        "/v1/mcp/gateway/hubspot",
        &sales_tok,
        Some(json!({
            "jsonrpc": "2.0",
            "id": 4,
            "method": "tools/call",
            "params": {"name": "list_deals", "arguments": {"limit": 5}}
        })),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert!(call_resp["result"]["content"][0]["text"]
        .as_str()
        .unwrap_or("")
        .contains("Bearer super-secret-hubspot-key"));

    // Calling requires_approval tool returns structured approval_required + approval_id.
    let (st, apr_resp) = send_json(
        &app,
        "POST",
        "/v1/mcp/gateway/hubspot",
        &sales_tok,
        Some(json!({
            "jsonrpc": "2.0",
            "id": 5,
            "method": "tools/call",
            "params": {"name": "send_email", "arguments": {"to": "ceo@client.test"}}
        })),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(apr_resp["result"]["status"], json!("approval_required"));
    let approval_id = apr_resp["result"]["approval_id"]
        .as_str()
        .expect("approval_id")
        .to_string();

    // Regular member cannot approve their own card.
    let (st, _) = send_json(
        &app,
        "POST",
        &format!("/v1/approvals/{approval_id}/resolve"),
        &sales_tok,
        Some(json!({"decision": "approved"})),
    )
    .await;
    assert_eq!(st, StatusCode::FORBIDDEN);

    // Sales group_admin approves the card.
    let (st, resolved) = send_json(
        &app,
        "POST",
        &format!("/v1/approvals/{approval_id}/resolve"),
        &sales_admin_tok,
        Some(json!({"decision": "approved"})),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(resolved["status"], json!("approved"));

    // Retrying tools/call with approval_id succeeds and proxies with secret header!
    let (st, approved_call) = send_json(
        &app,
        "POST",
        "/v1/mcp/gateway/hubspot",
        &sales_tok,
        Some(json!({
            "jsonrpc": "2.0",
            "id": 6,
            "method": "tools/call",
            "params": {
                "name": "send_email",
                "arguments": {"to": "ceo@client.test"},
                "approval_id": approval_id
            }
        })),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert!(approved_call["result"]["content"][0]["text"]
        .as_str()
        .unwrap_or("")
        .contains("executed send_email"));

    // Verify upstream received server-side secret header on all 3 forwarded requests.
    let cap = captured.lock().await;
    assert_eq!(cap.len(), 3);
    for (auth, _) in cap.iter() {
        assert_eq!(auth, "Bearer super-secret-hubspot-key");
    }

    // Verify immutable audit chain is unbroken and contains tools/call entries.
    let (ok, checked) = state
        .db
        .with_conn(verify_audit_chain)
        .expect("verify audit");
    assert!(ok);
    assert!(checked >= 7);
}

mod constraints;
