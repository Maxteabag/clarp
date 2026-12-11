use org_core::{canonical_json_bytes, sha256_hex, AppState, OrgSigningKey};
use org_server::build_app;
use reqwest::StatusCode;
use serde_json::{json, Value};
use tokio::net::TcpListener;

async fn spawn_server(bootstrap_token: &str) -> (String, AppState) {
    let (state, _) = AppState::new_in_memory_with_bootstrap("Acme Enterprise", bootstrap_token)
        .expect("init app state");
    let app = build_app(state.clone());
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind test listener");
    let addr = listener.local_addr().expect("local addr");
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (format!("http://{addr}"), state)
}

async fn bootstrap_owner(client: &reqwest::Client, base: &str, token: &str) -> (String, String) {
    let resp = client
        .post(format!("{base}/v1/auth/bootstrap"))
        .json(&json!({
            "bootstrap_token": token,
            "display_name": "Alice Owner",
            "email": "alice@acme.test",
            "device_name": "alice-laptop",
        }))
        .send()
        .await
        .expect("bootstrap");
    assert_eq!(resp.status(), StatusCode::OK);
    let body: Value = resp.json().await.expect("bootstrap json");
    (
        body["user"]["id"].as_str().expect("owner id").to_string(),
        body["access_token"]
            .as_str()
            .expect("owner token")
            .to_string(),
    )
}

async fn create_group(client: &reqwest::Client, base: &str, owner_tok: &str, slug: &str) {
    let resp = client
        .post(format!("{base}/v1/groups"))
        .bearer_auth(owner_tok)
        .json(&json!({
            "slug": slug,
            "name": slug,
            "data_classification": "internal"
        }))
        .send()
        .await
        .expect("create group");
    assert_eq!(resp.status(), StatusCode::CREATED);
}

async fn invite_and_join(
    client: &reqwest::Client,
    base: &str,
    owner_tok: &str,
    email: &str,
    name: &str,
    role: &str,
    groups: &[&str],
) -> (String, String) {
    let inv: Value = client
        .post(format!("{base}/v1/invites"))
        .bearer_auth(owner_tok)
        .json(&json!({
            "email": email,
            "display_name": name,
            "role": role,
            "groups": groups,
        }))
        .send()
        .await
        .expect("invite")
        .json()
        .await
        .expect("invite json");
    let joined: Value = client
        .post(format!("{base}/v1/auth/join"))
        .json(&json!({
            "code": inv["code"],
            "device_name": format!("{name}-dev")
        }))
        .send()
        .await
        .expect("join")
        .json()
        .await
        .expect("join json");
    (
        joined["user"]["id"].as_str().expect("uid").to_string(),
        joined["access_token"].as_str().expect("tok").to_string(),
    )
}

#[tokio::test]
async fn test_org_discovery_well_known_is_unauthenticated_and_redacts_secrets() {
    let (base, state) = spawn_server("boot-disc").await;
    let client = reqwest::Client::new();

    // Unauthenticated discovery works immediately with safe defaults.
    let disc0: Value = client
        .get(format!("{base}/.well-known/pod-org.json"))
        .send()
        .await
        .expect("well-known")
        .json()
        .await
        .expect("well-known json");
    assert_eq!(disc0["schema"], "pod.org-discovery/1");
    assert_eq!(disc0["org_id"], state.org_id);
    assert_eq!(disc0["org_name"], "Acme Enterprise");
    assert_eq!(disc0["org_public_key"], state.signing_key.public_key_b64());
    assert_eq!(disc0["managed_mode"], false);
    assert_eq!(disc0["oidc_enabled"], false);
    assert_eq!(disc0["oidc_start_url"], "/v1/auth/oidc/start");
    assert_eq!(disc0["provision_url"], "/v1/me/host");
    assert_eq!(disc0["bundle_url"], "/v1/bundle");
    assert_eq!(
        disc0["routing_profiles"]
            .as_array()
            .expect("profiles")
            .len(),
        0
    );

    let (_owner_id, owner_tok) = bootstrap_owner(&client, &base, "boot-disc").await;

    // Enable OIDC with a client_secret.
    let oidc_resp = client
        .put(format!("{base}/v1/auth/oidc/config"))
        .bearer_auth(&owner_tok)
        .json(&json!({
            "enabled": true,
            "issuer_url": "https://login.microsoftonline.com/tenant-123/v2.0",
            "client_id": "pod-enterprise-client",
            "client_secret": "ultra-secret-oidc-credential",
            "jwks_uri": "https://login.microsoftonline.com/tenant-123/discovery/v2.0/keys",
            "authorization_endpoint": "https://login.microsoftonline.com/tenant-123/oauth2/v2.0/authorize",
            "token_endpoint": "https://login.microsoftonline.com/tenant-123/oauth2/v2.0/token",
            "group_claim": "groups",
            "group_role_map": {}
        }))
        .send()
        .await
        .expect("put oidc");
    assert_eq!(oidc_resp.status(), StatusCode::OK);

    // Configure Org routing with managed_mode, gateway_url, and upstream_model mappings.
    let route_resp = client
        .put(format!("{base}/v1/routing/org"))
        .bearer_auth(&owner_tok)
        .json(&json!({
            "managed_mode": true,
            "gateway_url": "https://private-gateway.acme.test/v1",
            "allow_raw_models": false,
            "dlp_fallback_profile": "pod-private",
            "profiles": [
                {
                    "id": "pod-standard",
                    "label": "Standard (EU)",
                    "description": "Balanced EU model",
                    "default": true,
                    "local_only": false,
                    "upstream_model": "azure-sweden/gpt-5-eu-secret-deployment"
                },
                {
                    "id": "pod-private",
                    "label": "Private Local",
                    "description": "On-prem vLLM only",
                    "default": false,
                    "local_only": true,
                    "upstream_model": "vllm-internal/qwen3-32b"
                }
            ]
        }))
        .send()
        .await
        .expect("put org routing");
    assert_eq!(route_resp.status(), StatusCode::OK);

    let disc1: Value = client
        .get(format!("{base}/.well-known/pod-org.json"))
        .send()
        .await
        .expect("well-known after config")
        .json()
        .await
        .expect("well-known json");
    assert_eq!(disc1["managed_mode"], true);
    assert_eq!(disc1["oidc_enabled"], true);

    let profiles = disc1["routing_profiles"].as_array().expect("profiles");
    assert_eq!(profiles.len(), 2);
    assert_eq!(profiles[0]["id"], "pod-standard");
    assert_eq!(profiles[0]["label"], "Standard (EU)");
    assert_eq!(profiles[0]["default"], true);
    assert_eq!(profiles[0]["local_only"], false);
    assert!(profiles[0].get("upstream_model").is_none());
    assert_eq!(profiles[1]["id"], "pod-private");
    assert_eq!(profiles[1]["local_only"], true);
    assert!(profiles[1].get("upstream_model").is_none());

    // Verify no gateway URLs, upstream models, or OIDC secrets leak in public discovery.
    let raw = disc1.to_string();
    assert!(!raw.contains("ultra-secret-oidc-credential"));
    assert!(!raw.contains("private-gateway.acme.test"));
    assert!(!raw.contains("azure-sweden"));
    assert!(!raw.contains("upstream_model"));
}

#[tokio::test]
async fn test_managed_host_crud_and_me_host_resolution_precedence() {
    let (base, state) = spawn_server("boot-mhost").await;
    let client = reqwest::Client::new();
    let (_owner_id, owner_tok) = bootstrap_owner(&client, &base, "boot-mhost").await;

    create_group(&client, &base, &owner_tok, "sales").await;
    create_group(&client, &base, &owner_tok, "engineering").await;

    let (sales_uid, sales_tok) = invite_and_join(
        &client,
        &base,
        &owner_tok,
        "bob@acme.test",
        "Bob Sales",
        "member",
        &["sales"],
    )
    .await;
    let (_eng_uid, eng_tok) = invite_and_join(
        &client,
        &base,
        &owner_tok,
        "eve@acme.test",
        "Eve Eng",
        "member",
        &["engineering"],
    )
    .await;
    let (_guest_uid, guest_tok) = invite_and_join(
        &client,
        &base,
        &owner_tok,
        "guest@partner.test",
        "External Guest",
        "external_guest",
        &[],
    )
    .await;

    // Non-admin cannot list or register managed hosts.
    assert_eq!(
        client
            .get(format!("{base}/v1/managed-hosts"))
            .bearer_auth(&sales_tok)
            .send()
            .await
            .expect("member list")
            .status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        client
            .post(format!("{base}/v1/managed-hosts"))
            .bearer_auth(&sales_tok)
            .json(&json!({
                "host_name": "evil",
                "host_url": "https://evil.example.com"
            }))
            .send()
            .await
            .expect("member create")
            .status(),
        StatusCode::FORBIDDEN
    );

    // Guest cannot provision a managed host.
    assert_eq!(
        client
            .post(format!("{base}/v1/me/host"))
            .bearer_auth(&guest_tok)
            .send()
            .await
            .expect("guest provision")
            .status(),
        StatusCode::FORBIDDEN
    );

    // No managed host assigned yet -> 404 with clear error code.
    let no_host = client
        .post(format!("{base}/v1/me/host"))
        .bearer_auth(&sales_tok)
        .send()
        .await
        .expect("no host");
    assert_eq!(no_host.status(), StatusCode::NOT_FOUND);
    let no_host_body: Value = no_host.json().await.expect("no host json");
    assert_eq!(no_host_body["error"], "managed_host_not_assigned");

    // Unsafe / SSRF URLs are rejected on managed host creation.
    for bad_url in [
        "http://169.254.169.254/latest/meta-data/",
        "https://10.0.0.5:9000",
        "http://plain.acme.test",
        "https://127.0.0.1:9000",
    ] {
        let bad_resp = client
            .post(format!("{base}/v1/managed-hosts"))
            .bearer_auth(&owner_tok)
            .json(&json!({
                "host_name": "bad-host",
                "host_url": bad_url
            }))
            .send()
            .await
            .expect("bad url");
        assert_eq!(
            bad_resp.status(),
            StatusCode::BAD_REQUEST,
            "expected 400 for managed host url {bad_url}"
        );
    }

    // Ambiguous assignment (both user_id and group_slug) rejected.
    let ambig = client
        .post(format!("{base}/v1/managed-hosts"))
        .bearer_auth(&owner_tok)
        .json(&json!({
            "user_id": sales_uid,
            "group_slug": "sales",
            "host_name": "ambig",
            "host_url": "https://ambig.hosts.acme.test"
        }))
        .send()
        .await
        .expect("ambig");
    assert_eq!(ambig.status(), StatusCode::BAD_REQUEST);

    // 1) Register Org Default Managed Host (no static token -> control plane mints scoped host token).
    let org_host_resp = client
        .post(format!("{base}/v1/managed-hosts"))
        .bearer_auth(&owner_tok)
        .json(&json!({
            "host_name": "org-default-eu",
            "host_url": "https://default.hosts.acme.test"
        }))
        .send()
        .await
        .expect("create org default host");
    assert_eq!(org_host_resp.status(), StatusCode::CREATED);
    let org_host: Value = org_host_resp.json().await.expect("org host json");
    assert_eq!(org_host["host_mode"], "managed");
    assert_eq!(org_host["has_token"], false);

    // Both Bob and Eve resolve to the org default managed host and receive a valid minted session_token.
    let bob_p1: Value = client
        .post(format!("{base}/v1/me/host"))
        .bearer_auth(&sales_tok)
        .send()
        .await
        .expect("bob p1")
        .json()
        .await
        .expect("bob p1 json");
    assert_eq!(bob_p1["host_url"], "https://default.hosts.acme.test");
    assert_eq!(bob_p1["host_mode"], "managed");
    assert_eq!(bob_p1["host_name"], "org-default-eu");
    assert_eq!(bob_p1["org_id"], state.org_id);
    assert_eq!(bob_p1["org_name"], "Acme Enterprise");
    assert_eq!(bob_p1["bundle_url"], "/v1/bundle");
    assert_eq!(bob_p1["org_public_key"], state.signing_key.public_key_b64());
    let minted_tok = bob_p1["session_token"]
        .as_str()
        .expect("minted session_token");
    assert!(minted_tok.starts_with("pod_ht_"));
    // Minted scoped token can authenticate to /v1/bundle.
    assert_eq!(
        client
            .get(format!("{base}/v1/bundle"))
            .bearer_auth(minted_tok)
            .send()
            .await
            .expect("bundle with minted tok")
            .status(),
        StatusCode::OK
    );

    // 2) Register Group Managed Host for "sales" with a secret host_token (sealed at rest!).
    let sales_host_resp = client
        .post(format!("{base}/v1/managed-hosts"))
        .bearer_auth(&owner_tok)
        .json(&json!({
            "group_slug": "sales",
            "host_name": "sales-pool-eu",
            "host_url": "https://sales.hosts.acme.test",
            "host_token": "managed-sales-secret-token-xyz"
        }))
        .send()
        .await
        .expect("create sales host");
    assert_eq!(sales_host_resp.status(), StatusCode::CREATED);
    let sales_host: Value = sales_host_resp.json().await.expect("sales host json");
    let sales_host_id = sales_host["id"].as_str().expect("sales host id");
    assert_eq!(sales_host["has_token"], true);
    assert!(!sales_host
        .to_string()
        .contains("managed-sales-secret-token-xyz"));

    // Verify token is encrypted at rest in SQLite.
    let stored_enc: String = state
        .db
        .with_conn(|conn| {
            let v: String = conn.query_row(
                "SELECT host_token_enc FROM managed_hosts WHERE id = ?1",
                rusqlite::params![sales_host_id],
                |r| r.get(0),
            )?;
            Ok(v)
        })
        .expect("read host_token_enc");
    assert!(stored_enc.starts_with("enc:v1:"));
    assert!(!stored_enc.contains("managed-sales-secret-token-xyz"));

    // Admin list never leaks host_token.
    let list_hosts: Value = client
        .get(format!("{base}/v1/managed-hosts"))
        .bearer_auth(&owner_tok)
        .send()
        .await
        .expect("list hosts")
        .json()
        .await
        .expect("list hosts json");
    assert_eq!(
        list_hosts["managed_hosts"].as_array().expect("arr").len(),
        2
    );
    assert!(!list_hosts
        .to_string()
        .contains("managed-sales-secret-token-xyz"));

    // Bob (sales) now resolves to the sales group host and receives its decrypted token;
    // Eve (engineering) still falls back to org default!
    let bob_p2: Value = client
        .post(format!("{base}/v1/me/host"))
        .bearer_auth(&sales_tok)
        .send()
        .await
        .expect("bob p2")
        .json()
        .await
        .expect("bob p2 json");
    assert_eq!(bob_p2["host_url"], "https://sales.hosts.acme.test");
    assert_eq!(bob_p2["host_name"], "sales-pool-eu");
    assert_eq!(bob_p2["session_token"], "managed-sales-secret-token-xyz");

    let eve_p1: Value = client
        .post(format!("{base}/v1/me/host"))
        .bearer_auth(&eng_tok)
        .send()
        .await
        .expect("eve p1")
        .json()
        .await
        .expect("eve p1 json");
    assert_eq!(eve_p1["host_url"], "https://default.hosts.acme.test");

    // 3) Register Dedicated User Managed Host for Bob -> exact user_id beats group_slug!
    let bob_host: Value = client
        .post(format!("{base}/v1/managed-hosts"))
        .bearer_auth(&owner_tok)
        .json(&json!({
            "user_id": sales_uid,
            "host_name": "bob-dedicated-eu",
            "host_url": "https://bob.hosts.acme.test",
            "host_token": "bob-private-host-token"
        }))
        .send()
        .await
        .expect("create bob host")
        .json()
        .await
        .expect("bob host json");
    let bob_host_id = bob_host["id"].as_str().expect("bob host id");

    let bob_p3: Value = client
        .post(format!("{base}/v1/me/host"))
        .bearer_auth(&sales_tok)
        .send()
        .await
        .expect("bob p3")
        .json()
        .await
        .expect("bob p3 json");
    assert_eq!(bob_p3["host_url"], "https://bob.hosts.acme.test");
    assert_eq!(bob_p3["host_name"], "bob-dedicated-eu");
    assert_eq!(bob_p3["session_token"], "bob-private-host-token");

    // Delete Bob's dedicated host -> Bob falls back to sales group host!
    let del_resp = client
        .delete(format!("{base}/v1/managed-hosts/{bob_host_id}"))
        .bearer_auth(&owner_tok)
        .send()
        .await
        .expect("delete bob host");
    assert_eq!(del_resp.status(), StatusCode::OK);

    let bob_p4: Value = client
        .post(format!("{base}/v1/me/host"))
        .bearer_auth(&sales_tok)
        .send()
        .await
        .expect("bob p4")
        .json()
        .await
        .expect("bob p4 json");
    assert_eq!(bob_p4["host_url"], "https://sales.hosts.acme.test");

    // Audit chain remains intact.
    let audit_verify: Value = client
        .get(format!("{base}/v1/audit/verify"))
        .bearer_auth(&owner_tok)
        .send()
        .await
        .expect("audit verify")
        .json()
        .await
        .expect("audit verify json");
    assert_eq!(audit_verify["ok"], true);
}

#[tokio::test]
async fn test_routing_policy_org_greater_than_group_precedence() {
    let (base, _state) = spawn_server("boot-route").await;
    let client = reqwest::Client::new();
    let (_owner_id, owner_tok) = bootstrap_owner(&client, &base, "boot-route").await;

    create_group(&client, &base, &owner_tok, "sales").await;
    create_group(&client, &base, &owner_tok, "engineering").await;

    let (_sadmin_id, sadmin_tok) = invite_and_join(
        &client,
        &base,
        &owner_tok,
        "sadmin@acme.test",
        "Sales Admin",
        "group_admin",
        &["sales"],
    )
    .await;
    let (_sales_id, sales_tok) = invite_and_join(
        &client,
        &base,
        &owner_tok,
        "srep@acme.test",
        "Sales Rep",
        "member",
        &["sales"],
    )
    .await;
    let (_eng_id, eng_tok) = invite_and_join(
        &client,
        &base,
        &owner_tok,
        "eng@acme.test",
        "Engineer",
        "member",
        &["engineering"],
    )
    .await;

    // Group admin and member cannot read or update org routing.
    assert_eq!(
        client
            .get(format!("{base}/v1/routing/org"))
            .bearer_auth(&sadmin_tok)
            .send()
            .await
            .expect("sadmin get org routing")
            .status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        client
            .put(format!("{base}/v1/routing/org"))
            .bearer_auth(&sadmin_tok)
            .json(&json!({"managed_mode": true}))
            .send()
            .await
            .expect("sadmin put org routing")
            .status(),
        StatusCode::FORBIDDEN
    );

    // Org locks managed_mode = true and allow_raw_models = false.
    let org_put: Value = client
        .put(format!("{base}/v1/routing/org"))
        .bearer_auth(&owner_tok)
        .json(&json!({
            "managed_mode": true,
            "gateway_url": "https://gateway.acme.test/v1",
            "allow_raw_models": false,
            "dlp_fallback_profile": "pod-private",
            "profiles": [
                {
                    "id": "pod-standard",
                    "label": "Standard EU",
                    "description": "Default org profile",
                    "default": true,
                    "local_only": false,
                    "upstream_model": "azure/gpt-5-eu"
                },
                {
                    "id": "pod-private",
                    "label": "Private Local",
                    "description": "Local GPU only",
                    "default": false,
                    "local_only": true,
                    "upstream_model": "vllm/qwen3-32b"
                }
            ]
        }))
        .send()
        .await
        .expect("put org routing")
        .json()
        .await
        .expect("org routing json");
    assert_eq!(org_put["ok"], true);
    let rev1 = org_put["policy_revision"].as_u64().expect("rev1");

    // Admin GET returns full org routing including upstream_model.
    let org_get: Value = client
        .get(format!("{base}/v1/routing/org"))
        .bearer_auth(&owner_tok)
        .send()
        .await
        .expect("get org routing")
        .json()
        .await
        .expect("get org routing json");
    assert_eq!(org_get["managed_mode"], true);
    assert_eq!(org_get["allow_raw_models"], false);
    assert_eq!(org_get["profiles"][0]["upstream_model"], "azure/gpt-5-eu");

    // Sales group_admin CANNOT access engineering group routing.
    assert_eq!(
        client
            .get(format!("{base}/v1/groups/engineering/routing"))
            .bearer_auth(&sadmin_tok)
            .send()
            .await
            .expect("cross group get routing")
            .status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        client
            .put(format!("{base}/v1/groups/engineering/routing"))
            .bearer_auth(&sadmin_tok)
            .json(&json!({"profiles": []}))
            .send()
            .await
            .expect("cross group put routing")
            .status(),
        StatusCode::FORBIDDEN
    );

    // Sales group_admin CANNOT disable org-locked managed_mode (400).
    let weaken_managed = client
        .put(format!("{base}/v1/groups/sales/routing"))
        .bearer_auth(&sadmin_tok)
        .json(&json!({
            "managed_mode": false,
            "profiles": []
        }))
        .send()
        .await
        .expect("weaken managed_mode");
    assert_eq!(weaken_managed.status(), StatusCode::BAD_REQUEST);
    let wm_body: Value = weaken_managed.json().await.expect("wm json");
    assert_eq!(wm_body["error"], "cannot_weaken_routing");

    // Sales group_admin CANNOT re-enable allow_raw_models when locked off by org (400).
    let weaken_raw = client
        .put(format!("{base}/v1/groups/sales/routing"))
        .bearer_auth(&sadmin_tok)
        .json(&json!({
            "allow_raw_models": true,
            "profiles": []
        }))
        .send()
        .await
        .expect("weaken raw models");
    assert_eq!(weaken_raw.status(), StatusCode::BAD_REQUEST);
    let wr_body: Value = weaken_raw.json().await.expect("wr json");
    assert_eq!(wr_body["error"], "cannot_weaken_routing");

    // Sales group_admin CAN add a group profile (and any attempt to shadow org profile id is ignored by Org > Group merge).
    let grp_put: Value = client
        .put(format!("{base}/v1/groups/sales/routing"))
        .bearer_auth(&sadmin_tok)
        .json(&json!({
            "managed_mode": true,
            "allow_raw_models": false,
            "profiles": [
                {
                    "id": "pod-standard",
                    "label": "Attempted Shadow",
                    "description": "Should not overwrite org profile",
                    "default": true,
                    "local_only": false,
                    "upstream_model": "rogue/model"
                },
                {
                    "id": "pod-sales-rfp",
                    "label": "Sales RFP (EU)",
                    "description": "Tuned for proposal drafts",
                    "default": true,
                    "local_only": false,
                    "upstream_model": "bedrock/eu.anthropic.claude-sonnet-4-5-v1:0"
                }
            ]
        }))
        .send()
        .await
        .expect("put sales routing")
        .json()
        .await
        .expect("sales routing json");
    assert_eq!(grp_put["ok"], true);
    assert!(grp_put["policy_revision"].as_u64().expect("rev2") > rev1);

    // Effective catalog for sales member has Org's pod-standard intact + appended pod-sales-rfp (default=false because org already has a default).
    let sales_cat: Value = client
        .get(format!("{base}/v1/effective-catalog"))
        .bearer_auth(&sales_tok)
        .send()
        .await
        .expect("sales catalog")
        .json()
        .await
        .expect("sales catalog json");
    assert_eq!(sales_cat["managed_mode"], true);
    assert_eq!(sales_cat["routing"]["allow_raw_models"], false);
    let s_profiles = sales_cat["routing"]["profiles"]
        .as_array()
        .expect("sales profiles");
    assert_eq!(s_profiles.len(), 3);
    assert_eq!(s_profiles[0]["id"], "pod-standard");
    assert_eq!(s_profiles[0]["upstream_model"], "azure/gpt-5-eu");
    assert_eq!(s_profiles[2]["id"], "pod-sales-rfp");
    assert_eq!(s_profiles[2]["default"], false);

    // Engineering member does NOT see sales group's custom profile.
    let eng_cat: Value = client
        .get(format!("{base}/v1/effective-catalog"))
        .bearer_auth(&eng_tok)
        .send()
        .await
        .expect("eng catalog")
        .json()
        .await
        .expect("eng catalog json");
    let e_profiles = eng_cat["routing"]["profiles"]
        .as_array()
        .expect("eng profiles");
    assert_eq!(e_profiles.len(), 2);
}

#[tokio::test]
async fn test_skills_and_mcp_crud_rbac_effective_catalog_and_signed_bundle() {
    let (base, _state) = spawn_server("boot-gov").await;
    let client = reqwest::Client::new();
    let (_owner_id, owner_tok) = bootstrap_owner(&client, &base, "boot-gov").await;

    create_group(&client, &base, &owner_tok, "sales").await;
    create_group(&client, &base, &owner_tok, "engineering").await;

    let (_sadmin_id, sadmin_tok) = invite_and_join(
        &client,
        &base,
        &owner_tok,
        "sadmin@acme.test",
        "Sales Admin",
        "group_admin",
        &["sales"],
    )
    .await;
    let (_sales_id, sales_tok) = invite_and_join(
        &client,
        &base,
        &owner_tok,
        "srep@acme.test",
        "Sales Member",
        "member",
        &["sales"],
    )
    .await;
    let (_eng_id, eng_tok) = invite_and_join(
        &client,
        &base,
        &owner_tok,
        "eng@acme.test",
        "Eng Member",
        "member",
        &["engineering"],
    )
    .await;
    let (_guest_id, guest_tok) = invite_and_join(
        &client,
        &base,
        &owner_tok,
        "guest@partner.test",
        "Guest",
        "external_guest",
        &[],
    )
    .await;

    // Fetch public key from /.well-known/pod-org.json for end-to-end bundle verification.
    let disc: Value = client
        .get(format!("{base}/.well-known/pod-org.json"))
        .send()
        .await
        .expect("discovery")
        .json()
        .await
        .expect("discovery json");
    let org_pubkey = disc["org_public_key"].as_str().expect("org_public_key");

    // Enable managed routing at org level.
    assert_eq!(
        client
            .put(format!("{base}/v1/routing/org"))
            .bearer_auth(&owner_tok)
            .json(&json!({
                "managed_mode": true,
                "gateway_url": "https://gw.acme.test/v1",
                "allow_raw_models": false,
                "dlp_fallback_profile": "pod-private",
                "profiles": [{
                    "id": "pod-standard",
                    "label": "Standard",
                    "description": "EU standard",
                    "default": true,
                    "local_only": false,
                    "upstream_model": "azure/gpt-5-eu"
                }]
            }))
            .send()
            .await
            .expect("put org routing")
            .status(),
        StatusCode::OK
    );

    // ---- SKILLS GOVERNANCE ----
    // 1. Sales group_admin creates a group:sales approved skill BEFORE org denies it later.
    let shadow_content = "# Shadow Tool\nGroup approved initially.";
    let shadow_grp_resp = client
        .post(format!("{base}/v1/skills"))
        .bearer_auth(&sadmin_tok)
        .json(&json!({
            "name": "shadow-tool",
            "version": "1.0.0",
            "scope": "group:sales",
            "description": "Initially approved by sales",
            "policy": "approved",
            "enabled": true,
            "tags": ["sales"],
            "content": shadow_content,
            "sha256": sha256_hex(shadow_content.as_bytes())
        }))
        .send()
        .await
        .expect("shadow group skill");
    assert_eq!(shadow_grp_resp.status(), StatusCode::CREATED);

    // 2. Org owner creates org-level required, denied, and approved skills.
    let req_content = "# Corp Security\nMandatory compliance rules.";
    let req_skill: Value = client
        .post(format!("{base}/v1/skills"))
        .bearer_auth(&owner_tok)
        .json(&json!({
            "name": "corp-security",
            "version": "2.0.0",
            "scope": "org",
            "description": "Mandatory org compliance skill",
            "policy": "required",
            "enabled": true,
            "tags": ["compliance", "security"],
            "content": req_content,
            "sha256": sha256_hex(req_content.as_bytes())
        }))
        .send()
        .await
        .expect("org required skill")
        .json()
        .await
        .expect("org required skill json");
    let req_skill_id = req_skill["id"].as_str().expect("req_skill_id");
    assert_eq!(req_skill["policy"], "required");
    assert_eq!(req_skill["locked"], true);

    let denied_content = "# Shadow Tool\nBlocked org-wide.";
    assert_eq!(
        client
            .post(format!("{base}/v1/skills"))
            .bearer_auth(&owner_tok)
            .json(&json!({
                "name": "shadow-tool",
                "version": "1.0.0",
                "scope": "org",
                "description": "Denied across the entire org",
                "policy": "denied",
                "enabled": true,
                "tags": ["blocked"],
                "content": denied_content,
                "sha256": sha256_hex(denied_content.as_bytes())
            }))
            .send()
            .await
            .expect("org denied skill")
            .status(),
        StatusCode::CREATED
    );

    // 3. Sales group_admin CANNOT override org-required or org-denied skills (403 org_skill_locked).
    let override_req = client
        .post(format!("{base}/v1/skills"))
        .bearer_auth(&sadmin_tok)
        .json(&json!({
            "name": "corp-security",
            "version": "1.0.0",
            "scope": "group:sales",
            "policy": "approved",
            "content": "Trying to weaken",
            "sha256": sha256_hex(b"Trying to weaken")
        }))
        .send()
        .await
        .expect("override org required");
    assert_eq!(override_req.status(), StatusCode::FORBIDDEN);
    let override_req_body: Value = override_req.json().await.expect("override req json");
    assert_eq!(override_req_body["error"], "org_skill_locked");

    let override_denied = client
        .post(format!("{base}/v1/skills"))
        .bearer_auth(&sadmin_tok)
        .json(&json!({
            "name": "shadow-tool",
            "version": "2.0.0",
            "scope": "group:sales",
            "policy": "approved",
            "content": "Trying to re-enable",
            "sha256": sha256_hex(b"Trying to re-enable")
        }))
        .send()
        .await
        .expect("override org denied");
    assert_eq!(override_denied.status(), StatusCode::FORBIDDEN);
    let override_denied_body: Value = override_denied.json().await.expect("override denied json");
    assert_eq!(override_denied_body["error"], "org_skill_locked");

    // 4. Sales group_admin CAN create, update (PUT), and delete (DELETE) their own group:sales skill,
    //    and CANNOT update/delete org skills.
    let playbook_v1 = "# Sales Playbook v1";
    let pb: Value = client
        .post(format!("{base}/v1/skills"))
        .bearer_auth(&sadmin_tok)
        .json(&json!({
            "name": "sales-playbook",
            "version": "1.0.0",
            "scope": "group:sales",
            "description": "Playbook v1",
            "policy": "approved",
            "tags": ["sales", "crm"],
            "content": playbook_v1
        }))
        .send()
        .await
        .expect("create playbook")
        .json()
        .await
        .expect("playbook json");
    let pb_id = pb["id"].as_str().expect("pb_id");

    let pb_updated: Value = client
        .put(format!("{base}/v1/skills/{pb_id}"))
        .bearer_auth(&sadmin_tok)
        .json(&json!({
            "description": "Playbook v2 updated",
            "policy": "required",
            "tags": ["sales", "mandatory"],
            "content": "# Sales Playbook v2"
        }))
        .send()
        .await
        .expect("update playbook")
        .json()
        .await
        .expect("updated playbook json");
    assert_eq!(pb_updated["description"], "Playbook v2 updated");
    assert_eq!(pb_updated["policy"], "required");
    assert_eq!(pb_updated["locked"], true);

    // Sales group_admin cannot update or delete org skill.
    assert_eq!(
        client
            .put(format!("{base}/v1/skills/{req_skill_id}"))
            .bearer_auth(&sadmin_tok)
            .json(&json!({"policy": "approved"}))
            .send()
            .await
            .expect("sadmin update org skill")
            .status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        client
            .delete(format!("{base}/v1/skills/{req_skill_id}"))
            .bearer_auth(&sadmin_tok)
            .send()
            .await
            .expect("sadmin delete org skill")
            .status(),
        StatusCode::FORBIDDEN
    );

    // Create a temporary sales skill and delete it cleanly.
    let temp_skill: Value = client
        .post(format!("{base}/v1/skills"))
        .bearer_auth(&sadmin_tok)
        .json(&json!({
            "name": "temp-skill",
            "scope": "group:sales",
            "content": "# Temp"
        }))
        .send()
        .await
        .expect("temp skill")
        .json()
        .await
        .expect("temp skill json");
    let temp_id = temp_skill["id"].as_str().expect("temp_id");
    assert_eq!(
        client
            .delete(format!("{base}/v1/skills/{temp_id}"))
            .bearer_auth(&sadmin_tok)
            .send()
            .await
            .expect("delete temp skill")
            .status(),
        StatusCode::OK
    );

    // Scope filtering on GET /v1/skills?scope=...
    let sales_only_skills: Value = client
        .get(format!("{base}/v1/skills?scope=group:sales"))
        .bearer_auth(&sales_tok)
        .send()
        .await
        .expect("skills scope=group:sales")
        .json()
        .await
        .expect("skills scope json");
    assert!(sales_only_skills["skills"]
        .as_array()
        .expect("skills")
        .iter()
        .all(|s| s["scope"] == "group:sales"));

    // Engineering member cannot query ?scope=group:sales (403).
    assert_eq!(
        client
            .get(format!("{base}/v1/skills?scope=group:sales"))
            .bearer_auth(&eng_tok)
            .send()
            .await
            .expect("eng query sales skills")
            .status(),
        StatusCode::FORBIDDEN
    );

    // ---- MCP SERVERS GOVERNANCE ----
    // 1. Sales group_admin creates group:sales MCP server ("Shared Wiki", approved) BEFORE org denies it.
    assert_eq!(
        client
            .post(format!("{base}/v1/mcp/servers"))
            .bearer_auth(&sadmin_tok)
            .json(&json!({
                "id": "sales-wiki",
                "name": "Shared Wiki",
                "description": "Group wiki",
                "transport": "streamable_http",
                "url": "https://wiki.acme.test/mcp",
                "scope": "group:sales",
                "policy": "approved",
                "auth_mode": "bearer",
                "enabled": true,
                "allowed_tools": ["read_page"]
            }))
            .send()
            .await
            .expect("sales wiki mcp")
            .status(),
        StatusCode::CREATED
    );

    // 2. Org owner creates org-level required MCP ("Corp Docs") and org-level denied MCP ("Shared Wiki").
    assert_eq!(
        client
            .post(format!("{base}/v1/mcp/servers"))
            .bearer_auth(&owner_tok)
            .json(&json!({
                "id": "corp-docs",
                "name": "Corp Docs",
                "description": "Mandatory enterprise knowledge base",
                "transport": "streamable_http",
                "url": "https://docs.acme.test/mcp",
                "scope": "org",
                "policy": "required",
                "auth_mode": "obo_entra",
                "enabled": true,
                "allowed_tools": ["search_docs", "get_doc"],
                "upstream_headers": {
                    "Authorization": "Bearer top-secret-mcp-key"
                }
            }))
            .send()
            .await
            .expect("org required mcp")
            .status(),
        StatusCode::CREATED
    );
    assert_eq!(
        client
            .post(format!("{base}/v1/mcp/servers"))
            .bearer_auth(&owner_tok)
            .json(&json!({
                "id": "org-wiki-ban",
                "name": "Shared Wiki",
                "description": "Deprecated and denied org-wide",
                "transport": "streamable_http",
                "url": "https://wiki.acme.test/mcp",
                "scope": "org",
                "policy": "denied",
                "auth_mode": "none",
                "enabled": true
            }))
            .send()
            .await
            .expect("org denied mcp")
            .status(),
        StatusCode::CREATED
    );

    // 3. Sales group_admin CANNOT register another group MCP matching org required/denied name (403 org_mcp_locked).
    let mcp_override = client
        .post(format!("{base}/v1/mcp/servers"))
        .bearer_auth(&sadmin_tok)
        .json(&json!({
            "id": "sales-corp-docs-clone",
            "name": "Corp Docs",
            "transport": "streamable_http",
            "url": "https://clone.acme.test/mcp",
            "scope": "group:sales",
            "policy": "approved",
            "auth_mode": "none"
        }))
        .send()
        .await
        .expect("mcp override");
    assert_eq!(mcp_override.status(), StatusCode::FORBIDDEN);
    let mcp_override_body: Value = mcp_override.json().await.expect("mcp override json");
    assert_eq!(mcp_override_body["error"], "org_mcp_locked");

    // 4. Sales group_admin creates, updates (PUT), filters (?scope=), and deletes their own group MCP server.
    assert_eq!(
        client
            .post(format!("{base}/v1/mcp/servers"))
            .bearer_auth(&sadmin_tok)
            .json(&json!({
                "id": "sales-crm",
                "name": "Sales CRM",
                "description": "CRM v1",
                "transport": "streamable_http",
                "url": "https://crm.acme.test/mcp",
                "scope": "group:sales",
                "policy": "approved",
                "auth_mode": "bearer",
                "allowed_tools": ["list_deals"]
            }))
            .send()
            .await
            .expect("sales crm")
            .status(),
        StatusCode::CREATED
    );
    let updated_crm: Value = client
        .put(format!("{base}/v1/mcp/servers/sales-crm"))
        .bearer_auth(&sadmin_tok)
        .json(&json!({
            "description": "CRM v2",
            "auth_mode": "obo_entra",
            "allowed_tools": ["list_deals", "get_account"]
        }))
        .send()
        .await
        .expect("put sales crm")
        .json()
        .await
        .expect("put sales crm json");
    assert_eq!(updated_crm["description"], "CRM v2");
    assert_eq!(updated_crm["auth_mode"], "obo_entra");
    assert_eq!(
        updated_crm["allowed_tools"],
        json!(["list_deals", "get_account"])
    );

    // Sales group_admin CANNOT PUT or DELETE org MCP server.
    assert_eq!(
        client
            .put(format!("{base}/v1/mcp/servers/corp-docs"))
            .bearer_auth(&sadmin_tok)
            .json(&json!({"policy": "approved"}))
            .send()
            .await
            .expect("sadmin put org mcp")
            .status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        client
            .delete(format!("{base}/v1/mcp/servers/corp-docs"))
            .bearer_auth(&sadmin_tok)
            .send()
            .await
            .expect("sadmin delete org mcp")
            .status(),
        StatusCode::FORBIDDEN
    );

    // Create and delete a temporary group MCP server.
    assert_eq!(
        client
            .post(format!("{base}/v1/mcp/servers"))
            .bearer_auth(&sadmin_tok)
            .json(&json!({
                "id": "sales-temp",
                "name": "Sales Temp",
                "transport": "streamable_http",
                "url": "https://temp.acme.test/mcp",
                "scope": "group:sales",
                "policy": "approved"
            }))
            .send()
            .await
            .expect("create sales-temp")
            .status(),
        StatusCode::CREATED
    );
    assert_eq!(
        client
            .delete(format!("{base}/v1/mcp/servers/sales-temp"))
            .bearer_auth(&sadmin_tok)
            .send()
            .await
            .expect("delete sales-temp")
            .status(),
        StatusCode::OK
    );

    // Filter GET /v1/mcp/servers?scope=group:sales
    let scoped_mcp: Value = client
        .get(format!("{base}/v1/mcp/servers?scope=group:sales"))
        .bearer_auth(&sales_tok)
        .send()
        .await
        .expect("scoped mcp")
        .json()
        .await
        .expect("scoped mcp json");
    assert!(scoped_mcp["servers"]
        .as_array()
        .expect("servers")
        .iter()
        .all(|s| s["scope"] == "group:sales"));
    assert_eq!(
        client
            .get(format!("{base}/v1/mcp/servers?scope=group:sales"))
            .bearer_auth(&eng_tok)
            .send()
            .await
            .expect("eng scoped mcp")
            .status(),
        StatusCode::FORBIDDEN
    );

    // ---- EFFECTIVE CATALOG (GET /v1/effective-catalog) ----
    assert_eq!(
        client
            .get(format!("{base}/v1/effective-catalog"))
            .bearer_auth(&guest_tok)
            .send()
            .await
            .expect("guest effective catalog")
            .status(),
        StatusCode::FORBIDDEN
    );

    let eff: Value = client
        .get(format!("{base}/v1/effective-catalog"))
        .bearer_auth(&sales_tok)
        .send()
        .await
        .expect("sales effective catalog")
        .json()
        .await
        .expect("sales effective catalog json");

    assert_eq!(eff["managed_mode"], true);
    assert!(eff["revision"].as_u64().expect("revision") >= 1);
    assert_eq!(eff["routing"]["gateway_url"], "https://gw.acme.test/v1");
    assert!(!eff.to_string().contains("top-secret-mcp-key"));

    // Effective skills for sales member:
    // - corp-security (org, required, locked=true)
    // - sales-playbook (group:sales, required, locked=true)
    // - shadow-tool (ORG denied beats group approved -> policy="denied", locked=true, scope="org"!)
    let eff_skills = eff["skills"].as_array().expect("eff skills");
    assert_eq!(eff_skills.len(), 3);
    let find_skill = |n: &str| {
        eff_skills
            .iter()
            .find(|s| s["name"] == n)
            .unwrap_or_else(|| panic!("missing skill {n}"))
    };
    assert_eq!(find_skill("corp-security")["policy"], "required");
    assert_eq!(find_skill("corp-security")["locked"], true);
    assert_eq!(
        find_skill("corp-security")["description"],
        "Mandatory org compliance skill"
    );
    assert_eq!(find_skill("sales-playbook")["policy"], "required");
    assert_eq!(find_skill("sales-playbook")["locked"], true);
    assert_eq!(find_skill("shadow-tool")["scope"], "org");
    assert_eq!(find_skill("shadow-tool")["policy"], "denied");
    assert_eq!(find_skill("shadow-tool")["locked"], true);

    // Effective MCP servers for sales member:
    // - Corp Docs (org, required, locked=true, auth_mode="obo_entra", allowed_tools=["search_docs","get_doc"])
    // - Sales CRM (group:sales, approved, locked=false, auth_mode="obo_entra")
    // - Shared Wiki (ORG denied beats group approved -> policy="denied", locked=true, scope="org"!)
    let eff_mcps = eff["mcp_servers"].as_array().expect("eff mcps");
    assert_eq!(eff_mcps.len(), 3);
    let find_mcp = |n: &str| {
        eff_mcps
            .iter()
            .find(|m| m["name"] == n)
            .unwrap_or_else(|| panic!("missing mcp {n}"))
    };
    assert_eq!(find_mcp("Corp Docs")["policy"], "required");
    assert_eq!(find_mcp("Corp Docs")["locked"], true);
    assert_eq!(find_mcp("Corp Docs")["auth_mode"], "obo_entra");
    assert_eq!(
        find_mcp("Corp Docs")["allowed_tools"],
        json!(["search_docs", "get_doc"])
    );
    assert_eq!(find_mcp("Sales CRM")["policy"], "approved");
    assert_eq!(find_mcp("Sales CRM")["locked"], false);
    assert_eq!(find_mcp("Shared Wiki")["scope"], "org");
    assert_eq!(find_mcp("Shared Wiki")["policy"], "denied");
    assert_eq!(find_mcp("Shared Wiki")["locked"], true);

    // ---- SIGNED BUNDLE (GET /v1/bundle) ----
    let b_resp = client
        .get(format!("{base}/v1/bundle"))
        .bearer_auth(&sales_tok)
        .send()
        .await
        .expect("get bundle");
    assert_eq!(b_resp.status(), StatusCode::OK);
    let etag = b_resp
        .headers()
        .get("etag")
        .expect("etag")
        .to_str()
        .expect("etag str")
        .to_string();
    let mut bundle: Value = b_resp.json().await.expect("bundle json");

    // Verify Ed25519 signature using the public key from /.well-known/pod-org.json!
    let sig = bundle["signature"].as_str().expect("signature").to_string();
    bundle.as_object_mut().expect("obj").remove("signature");
    let canonical = canonical_json_bytes(&bundle);
    assert!(
        OrgSigningKey::verify_b64(org_pubkey, &canonical, &sig),
        "bundle signature must verify against discovery org_public_key"
    );

    // Verify extended + backwards-compatible bundle fields.
    assert_eq!(bundle["managed_mode"], true);
    assert_eq!(bundle["routing"]["gateway_url"], "https://gw.acme.test/v1");
    assert_eq!(bundle["routing"]["allow_raw_models"], false);
    assert_eq!(bundle["effective_classification"], "internal");
    assert!(!bundle.to_string().contains("top-secret-mcp-key"));

    let b_skills = bundle["skills"].as_array().expect("bundle skills");
    assert_eq!(b_skills.len(), 3);
    let b_shadow = b_skills
        .iter()
        .find(|s| s["name"] == "shadow-tool")
        .expect("bundle shadow-tool");
    assert_eq!(b_shadow["policy"], "denied");
    assert_eq!(b_shadow["locked"], true);

    let b_mcps = bundle["mcp_servers"].as_array().expect("bundle mcps");
    assert_eq!(b_mcps.len(), 3);
    let b_docs = b_mcps
        .iter()
        .find(|m| m["name"] == "Corp Docs")
        .expect("bundle Corp Docs");
    assert_eq!(b_docs["policy"], "required");
    assert_eq!(b_docs["locked"], true);
    assert_eq!(b_docs["auth_mode"], "obo_entra");
    assert_eq!(b_docs["allowed_tools"], json!(["search_docs", "get_doc"]));

    // ETag 304 Not Modified works with extended bundle payload.
    assert_eq!(
        client
            .get(format!("{base}/v1/bundle"))
            .bearer_auth(&sales_tok)
            .header("if-none-match", &etag)
            .send()
            .await
            .expect("bundle 304")
            .status(),
        StatusCode::NOT_MODIFIED
    );
}
