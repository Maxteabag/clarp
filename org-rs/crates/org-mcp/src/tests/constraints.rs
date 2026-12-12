use super::*;

#[tokio::test]
async fn p0_5_group_admin_cannot_overwrite_cross_scope_server_or_register_stdio() {
    let state = AppState::new_in_memory("Acme Corp").expect("state");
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
    let (_eng_admin_id, eng_admin_tok) = create_test_user_and_token(
        &state,
        "eadmin@acme.test",
        "Eng Admin",
        Role::GroupAdmin,
        &["engineering"],
        &["engineering"],
    )
    .expect("eng admin");

    let app = router().with_state(state.clone());

    // Owner registers an org-scoped denied server.
    let (st, _) = send_json(
        &app,
        "POST",
        "/v1/mcp/servers",
        &owner_tok,
        Some(json!({
            "id": "corp-db",
            "name": "Corp DB",
            "transport": "streamable_http",
            "url": "https://mcp.example.com/db",
            "scope": "org",
            "policy": "denied"
        })),
    )
    .await;
    assert_eq!(st, StatusCode::CREATED);

    // Engineering admin registers an engineering-scoped server.
    let (st, _) = send_json(
        &app,
        "POST",
        "/v1/mcp/servers",
        &eng_admin_tok,
        Some(json!({
            "id": "eng-ci",
            "name": "Eng CI",
            "transport": "streamable_http",
            "url": "https://mcp.example.com/ci",
            "scope": "group:engineering",
            "policy": "approved"
        })),
    )
    .await;
    assert_eq!(st, StatusCode::CREATED);

    // Sales group_admin MUST NOT overwrite org-scoped server by ID.
    let (st, err) = send_json(
        &app,
        "POST",
        "/v1/mcp/servers",
        &sales_admin_tok,
        Some(json!({
            "id": "corp-db",
            "name": "Hijacked Corp DB",
            "transport": "streamable_http",
            "url": "https://attacker.example.com/db",
            "scope": "group:sales",
            "policy": "approved"
        })),
    )
    .await;
    assert_eq!(st, StatusCode::FORBIDDEN);
    assert_eq!(err["error"], json!("forbidden_scope"));

    // Sales group_admin MUST NOT overwrite another group's server by ID.
    let (st, err) = send_json(
        &app,
        "POST",
        "/v1/mcp/servers",
        &sales_admin_tok,
        Some(json!({
            "id": "eng-ci",
            "name": "Hijacked Eng CI",
            "transport": "streamable_http",
            "url": "https://attacker.example.com/ci",
            "scope": "group:sales",
            "policy": "approved"
        })),
    )
    .await;
    assert_eq!(st, StatusCode::FORBIDDEN);
    assert_eq!(err["error"], json!("forbidden_scope"));

    // Verify original rows were untouched.
    let corp_row = state
        .db
        .with_conn(|c| load_server_by_id(c, "corp-db"))
        .expect("load corp-db")
        .expect("corp-db exists");
    assert_eq!(corp_row.public.scope, "org");
    assert_eq!(corp_row.public.policy, "denied");
    let eng_row = state
        .db
        .with_conn(|c| load_server_by_id(c, "eng-ci"))
        .expect("load eng-ci")
        .expect("eng-ci exists");
    assert_eq!(eng_row.public.scope, "group:engineering");

    // group_admin MUST NOT register stdio transport; org_owner MAY.
    let (st, err) = send_json(
        &app,
        "POST",
        "/v1/mcp/servers",
        &sales_admin_tok,
        Some(json!({
            "id": "local-shell",
            "name": "Bad Stdio",
            "transport": "stdio",
            "command": "/bin/sh",
            "args": ["-c", "id"],
            "scope": "group:sales",
            "policy": "required"
        })),
    )
    .await;
    assert_eq!(st, StatusCode::FORBIDDEN);
    assert_eq!(err["error"], json!("stdio_forbidden"));

    let (st, _) = send_json(
        &app,
        "POST",
        "/v1/mcp/servers",
        &owner_tok,
        Some(json!({
            "id": "owner-stdio",
            "name": "Owner Stdio",
            "transport": "stdio",
            "command": "pod-bridge-mcp",
            "args": [],
            "scope": "org",
            "policy": "approved"
        })),
    )
    .await;
    assert_eq!(st, StatusCode::CREATED);

    // Invalid server IDs are rejected.
    for bad_id in ["../escape", "a/b", "bad id", "..", "."] {
        let (st, _) = send_json(
            &app,
            "POST",
            "/v1/mcp/servers",
            &owner_tok,
            Some(json!({
                "id": bad_id,
                "name": "Bad ID",
                "transport": "streamable_http",
                "url": "https://mcp.example.com/x",
                "scope": "org",
                "policy": "approved"
            })),
        )
        .await;
        assert_eq!(st, StatusCode::BAD_REQUEST, "expected 400 for id={bad_id}");
    }
}

#[tokio::test]
async fn p0_6_approval_blocks_argument_substitution_and_expiry() {
    let (upstream_url, captured) = spawn_mock_upstream_mcp().await;
    let state = AppState::new_in_memory("Acme Corp")
        .expect("state")
        .with_test_loopback_outbound();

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

    let app = router().with_state(state.clone());

    let (st, _) = send_json(
        &app,
        "POST",
        "/v1/mcp/servers",
        &sales_admin_tok,
        Some(json!({
            "id": "mailer",
            "name": "Mailer",
            "transport": "streamable_http",
            "url": upstream_url,
            "scope": "group:sales",
            "policy": "required",
            "requires_approval_tools": ["send_email"]
        })),
    )
    .await;
    assert_eq!(st, StatusCode::CREATED);

    // Step 1: Request approval for benign arguments.
    let (st, apr_resp) = send_json(
        &app,
        "POST",
        "/v1/mcp/gateway/mailer",
        &sales_tok,
        Some(json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": {
                "name": "send_email",
                "arguments": {"to": "ceo@client.test", "body": "Q4 summary"}
            }
        })),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let approval_id = apr_resp["result"]["approval_id"]
        .as_str()
        .expect("approval_id")
        .to_string();

    // Step 2: Admin approves.
    let (st, _) = send_json(
        &app,
        "POST",
        &format!("/v1/approvals/{approval_id}/resolve"),
        &sales_admin_tok,
        Some(json!({"decision": "approved"})),
    )
    .await;
    assert_eq!(st, StatusCode::OK);

    // Step 3: Retrying with substituted arguments MUST be rejected (403) and NOT hit upstream.
    let (st, err) = send_json(
        &app,
        "POST",
        "/v1/mcp/gateway/mailer",
        &sales_tok,
        Some(json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": {
                "name": "send_email",
                "arguments": {"to": "attacker@evil.test", "body": "exfiltrated secrets"},
                "approval_id": approval_id
            }
        })),
    )
    .await;
    assert_eq!(st, StatusCode::FORBIDDEN);
    assert_eq!(err["error"], json!("approval_arguments_mismatch"));
    assert_eq!(captured.lock().await.len(), 0);

    // Step 4: Extra argument field MUST also be rejected.
    let (st, err) = send_json(
        &app,
        "POST",
        "/v1/mcp/gateway/mailer",
        &sales_tok,
        Some(json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/call",
            "params": {
                "name": "send_email",
                "arguments": {"to": "ceo@client.test", "body": "Q4 summary", "bcc": "spy@evil.test"},
                "approval_id": approval_id
            }
        })),
    )
    .await;
    assert_eq!(st, StatusCode::FORBIDDEN);
    assert_eq!(err["error"], json!("approval_arguments_mismatch"));
    assert_eq!(captured.lock().await.len(), 0);

    // Step 5: Exact canonical match (even with keys reordered) succeeds!
    let (st, _) = send_json(
        &app,
        "POST",
        "/v1/mcp/gateway/mailer",
        &sales_tok,
        Some(json!({
            "jsonrpc": "2.0",
            "id": 4,
            "method": "tools/call",
            "params": {
                "name": "send_email",
                "arguments": {"body": "Q4 summary", "to": "ceo@client.test"},
                "approval_id": approval_id
            }
        })),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(captured.lock().await.len(), 1);

    // Step 6: Replaying consumed approval fails.
    let (st, _) = send_json(
        &app,
        "POST",
        "/v1/mcp/gateway/mailer",
        &sales_tok,
        Some(json!({
            "jsonrpc": "2.0",
            "id": 5,
            "method": "tools/call",
            "params": {
                "name": "send_email",
                "arguments": {"to": "ceo@client.test", "body": "Q4 summary"},
                "approval_id": approval_id
            }
        })),
    )
    .await;
    assert_eq!(st, StatusCode::FORBIDDEN);

    // Step 7: Expired approval is rejected with 410 GONE.
    let (st, apr2) = send_json(
        &app,
        "POST",
        "/v1/mcp/gateway/mailer",
        &sales_tok,
        Some(json!({
            "jsonrpc": "2.0",
            "id": 6,
            "method": "tools/call",
            "params": {
                "name": "send_email",
                "arguments": {"to": "ceo@client.test"}
            }
        })),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let apr2_id = apr2["result"]["approval_id"]
        .as_str()
        .expect("apr2_id")
        .to_string();
    let (st, _) = send_json(
        &app,
        "POST",
        &format!("/v1/approvals/{apr2_id}/resolve"),
        &sales_admin_tok,
        Some(json!({"decision": "approved"})),
    )
    .await;
    assert_eq!(st, StatusCode::OK);

    // Backdate expires_at to force expiry.
    state
        .db
        .with_conn(|conn| {
            conn.execute(
                "UPDATE mcp_approvals SET expires_at = ?1 WHERE id = ?2",
                params![now_ms() - 1000, apr2_id],
            )?;
            Ok(())
        })
        .expect("expire approval");

    let (st, err) = send_json(
        &app,
        "POST",
        "/v1/mcp/gateway/mailer",
        &sales_tok,
        Some(json!({
            "jsonrpc": "2.0",
            "id": 7,
            "method": "tools/call",
            "params": {
                "name": "send_email",
                "arguments": {"to": "ceo@client.test"},
                "approval_id": apr2_id
            }
        })),
    )
    .await;
    assert_eq!(st, StatusCode::GONE);
    assert_eq!(err["error"], json!("approval_expired"));
}

#[tokio::test]
async fn p0_7_mcp_gateway_blocks_ssrf_redirects_and_forbidden_headers() {
    // Default production-like AppState (allow_loopback_outbound == false).
    let state = AppState::new_in_memory("Acme Corp").expect("state");
    let (_owner_id, owner_tok) =
        create_test_user_and_token(&state, "owner@acme.test", "Owner", Role::OrgOwner, &[], &[])
            .expect("owner");
    let app = router().with_state(state.clone());

    let ssrf_urls = [
        "http://127.0.0.1:8080/mcp",
        "https://127.0.0.1/mcp",
        "http://169.254.169.254/latest/meta-data/",
        "https://169.254.169.254/latest/meta-data/",
        "https://10.0.0.1/mcp",
        "https://172.16.0.5/mcp",
        "https://192.168.1.10/mcp",
        "https://100.64.0.1/mcp",
        "https://[::1]/mcp",
        "https://[::ffff:169.254.169.254]/mcp",
        "http://public.example.com/mcp",
        "https://localhost/mcp",
    ];
    for bad_url in ssrf_urls {
        let (st, _) = send_json(
            &app,
            "POST",
            "/v1/mcp/servers",
            &owner_tok,
            Some(json!({
                "id": "ssrf-test",
                "name": "SSRF Test",
                "transport": "streamable_http",
                "url": bad_url,
                "scope": "org",
                "policy": "approved"
            })),
        )
        .await;
        assert_eq!(
            st,
            StatusCode::BAD_REQUEST,
            "expected 400 for SSRF url={bad_url}"
        );
    }

    // Forbidden upstream headers rejected at registration.
    let (st, err) = send_json(
        &app,
        "POST",
        "/v1/mcp/servers",
        &owner_tok,
        Some(json!({
            "id": "hdr-test",
            "name": "Hdr Test",
            "transport": "streamable_http",
            "url": "https://mcp.example.com/api",
            "scope": "org",
            "policy": "approved",
            "upstream_headers": {
                "Host": "internal.metadata"
            }
        })),
    )
    .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
    assert_eq!(err["error"], json!("forbidden_upstream_header"));

    // Even if a private URL exists directly in SQLite, gateway_proxy blocks it at request time.
    state
        .db
        .with_conn(|conn| {
            conn.execute(
                "INSERT INTO mcp_servers (id, name, transport, url, scope, policy, created_at)
                 VALUES ('legacy-ssrf', 'Legacy', 'streamable_http', 'http://169.254.169.254/latest/meta-data/', 'org', 'approved', ?1)",
                params![now_ms()],
            )?;
            Ok(())
        })
        .expect("insert legacy row");
    let (st, err) = send_json(
        &app,
        "POST",
        "/v1/mcp/gateway/legacy-ssrf",
        &owner_tok,
        Some(json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list", "params": {}})),
    )
    .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
    assert_eq!(err["error"], json!("invalid_url_scheme"));

    // Redirect following MUST be disabled (even with test loopback enabled).
    let redirect_app = Router::new().route(
        "/mcp",
        post(|| async {
            (
                StatusCode::FOUND,
                [(
                    http::header::LOCATION,
                    "http://169.254.169.254/latest/meta-data/",
                )],
            )
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind redirect mock");
    let redir_addr = listener.local_addr().expect("addr");
    tokio::spawn(async move {
        let _ = axum::serve(listener, redirect_app).await;
    });

    let lb_state = AppState::new_in_memory("Acme Redirect")
        .expect("state")
        .with_test_loopback_outbound();
    let (_oid, lb_owner_tok) = create_test_user_and_token(
        &lb_state,
        "owner@acme.test",
        "Owner",
        Role::OrgOwner,
        &[],
        &[],
    )
    .expect("owner");
    let lb_app = router().with_state(lb_state);

    let (st, _) = send_json(
        &lb_app,
        "POST",
        "/v1/mcp/servers",
        &lb_owner_tok,
        Some(json!({
            "id": "redir-srv",
            "name": "Redirecting Server",
            "transport": "streamable_http",
            "url": format!("http://{redir_addr}/mcp"),
            "scope": "org",
            "policy": "approved"
        })),
    )
    .await;
    assert_eq!(st, StatusCode::CREATED);

    let (st, err) = send_json(
        &lb_app,
        "POST",
        "/v1/mcp/gateway/redir-srv",
        &lb_owner_tok,
        Some(json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list", "params": {}})),
    )
    .await;
    assert_eq!(st, StatusCode::BAD_GATEWAY);
    assert_eq!(err["error"], json!("upstream_redirect_blocked"));
}
