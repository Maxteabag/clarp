use axum::extract::State as AxumState;
use axum::routing::{get, post};
use axum::{Form, Json, Router};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
use org_core::{canonical_json_bytes, now_ms, sha256_hex, AppState, OrgSigningKey};
use org_server::build_app;
use reqwest::StatusCode;
use ring::rand::SystemRandom;
use ring::signature::{EcdsaKeyPair, KeyPair, ECDSA_P256_SHA256_FIXED_SIGNING};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::Arc;
use tokio::net::TcpListener;

async fn spawn_server(bootstrap_token: &str) -> (String, AppState) {
    let (state, _) = AppState::new_in_memory_with_bootstrap("Acme Org", bootstrap_token)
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

async fn spawn_server_with_test_loopback(bootstrap_token: &str) -> (String, AppState) {
    let (state, _) = AppState::new_in_memory_with_bootstrap("Acme Org", bootstrap_token)
        .expect("init app state");
    let state = state.with_test_loopback_outbound();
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

async fn bootstrap_owner(client: &reqwest::Client, base: &str, token: &str) -> Value {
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
        .expect("bootstrap request");
    assert_eq!(resp.status(), StatusCode::OK);
    resp.json::<Value>().await.expect("bootstrap json")
}

#[tokio::test]
async fn test_section1_healthz_and_persistent_key_permissions() {
    let tmp = std::env::temp_dir().join(format!("pod-org-test-{}", uuid::Uuid::new_v4().simple()));
    let (state1, boot1) =
        AppState::open(&tmp, Some("Disk Org"), Some("disk-boot-123")).expect("open disk state");
    assert_eq!(boot1.as_deref(), Some("disk-boot-123"));
    assert!(tmp.join("org.db").exists());
    assert!(tmp.join("org.key").exists());

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(tmp.join("org.key"))
            .expect("key metadata")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600);
    }

    // Re-opening persists org_id and public key.
    let (state2, _) = AppState::open(&tmp, None, None).expect("reopen disk state");
    assert_eq!(state1.org_id, state2.org_id);
    assert_eq!(
        state1.signing_key.public_key_b64(),
        state2.signing_key.public_key_b64()
    );

    let app = build_app(state2);
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let client = reqwest::Client::new();
    let health: Value = client
        .get(format!("http://{addr}/healthz"))
        .send()
        .await
        .expect("healthz")
        .json()
        .await
        .expect("healthz json");
    assert_eq!(health["ok"], true);
    assert_eq!(health["org_name"], "Disk Org");
    assert_eq!(health["version"], "1");
    assert_eq!(health["public_key"], state1.signing_key.public_key_b64());

    let _ = std::fs::remove_dir_all(&tmp);
}

#[tokio::test]
async fn test_section2_tier1_auth_lifecycle() {
    let (base, _state) = spawn_server("secret-boot").await;
    let client = reqwest::Client::new();

    // Bad bootstrap token -> 401.
    let bad = client
        .post(format!("{base}/v1/auth/bootstrap"))
        .json(&json!({
            "bootstrap_token": "wrong",
            "display_name": "Bad",
            "email": "bad@acme.test",
            "device_name": "bad-dev",
        }))
        .send()
        .await
        .expect("bad bootstrap");
    assert_eq!(bad.status(), StatusCode::UNAUTHORIZED);

    // Valid bootstrap -> 200.
    let owner = bootstrap_owner(&client, &base, "secret-boot").await;
    let owner_token = owner["access_token"].as_str().expect("owner access token");

    // Second bootstrap -> 409 already_bootstrapped.
    let replay = client
        .post(format!("{base}/v1/auth/bootstrap"))
        .json(&json!({
            "bootstrap_token": "secret-boot",
            "display_name": "Second",
            "email": "second@acme.test",
            "device_name": "dev2",
        }))
        .send()
        .await
        .expect("replay bootstrap");
    assert_eq!(replay.status(), StatusCode::CONFLICT);
    let replay_body: Value = replay.json().await.expect("replay json");
    assert_eq!(replay_body["error"], "already_bootstrapped");

    // Create sales group, invite Bob -> 201, pod://org-join URL.
    let grp_resp = client
        .post(format!("{base}/v1/groups"))
        .bearer_auth(owner_token)
        .json(&json!({"slug": "sales", "name": "Sales", "data_classification": "internal"}))
        .send()
        .await
        .expect("create group");
    assert_eq!(grp_resp.status(), StatusCode::CREATED);

    let inv_resp = client
        .post(format!("{base}/v1/invites"))
        .bearer_auth(owner_token)
        .json(&json!({
            "email": "bob@acme.test",
            "display_name": "Bob Sales",
            "role": "member",
            "groups": ["sales"],
            "ttl_seconds": 3600
        }))
        .send()
        .await
        .expect("create invite");
    assert_eq!(inv_resp.status(), StatusCode::CREATED);
    let inv: Value = inv_resp.json().await.expect("invite json");
    assert!(inv["join_url"]
        .as_str()
        .expect("join_url")
        .starts_with("pod://org-join?"));
    let code = inv["code"].as_str().expect("invite code");

    // Redeem invite -> 200.
    let join_resp = client
        .post(format!("{base}/v1/auth/join"))
        .json(&json!({"code": code, "device_name": "bob-phone"}))
        .send()
        .await
        .expect("join");
    assert_eq!(join_resp.status(), StatusCode::OK);
    let bob: Value = join_resp.json().await.expect("bob json");
    let bob_device = bob["device_id"].as_str().expect("bob device");
    let bob_rt1 = bob["refresh_token"].as_str().expect("bob rt1");

    // Replay same invite -> 409.
    let join_replay = client
        .post(format!("{base}/v1/auth/join"))
        .json(&json!({"code": code, "device_name": "bob-phone-2"}))
        .send()
        .await
        .expect("join replay");
    assert_eq!(join_replay.status(), StatusCode::CONFLICT);

    // Expired invite -> 410.
    let exp_inv: Value = client
        .post(format!("{base}/v1/invites"))
        .bearer_auth(owner_token)
        .json(&json!({
            "email": "exp@acme.test",
            "display_name": "Expired User",
            "role": "member",
            "ttl_seconds": -10
        }))
        .send()
        .await
        .expect("expired invite")
        .json()
        .await
        .expect("expired invite json");
    let exp_join = client
        .post(format!("{base}/v1/auth/join"))
        .json(&json!({"code": exp_inv["code"], "device_name": "dev"}))
        .send()
        .await
        .expect("join expired");
    assert_eq!(exp_join.status(), StatusCode::GONE);

    // Refresh token rotation -> 200; reuse old refresh token -> 401!
    let ref_resp = client
        .post(format!("{base}/v1/auth/refresh"))
        .json(&json!({"refresh_token": bob_rt1}))
        .send()
        .await
        .expect("refresh");
    assert_eq!(ref_resp.status(), StatusCode::OK);
    let refreshed: Value = ref_resp.json().await.expect("refreshed json");
    let bob_at2 = refreshed["access_token"].as_str().expect("bob at2");

    // Verify new access token works.
    let me_ok = client
        .get(format!("{base}/v1/me"))
        .bearer_auth(bob_at2)
        .send()
        .await
        .expect("me ok");
    assert_eq!(me_ok.status(), StatusCode::OK);

    // Reusing old refresh token -> 401!
    let reuse = client
        .post(format!("{base}/v1/auth/refresh"))
        .json(&json!({"refresh_token": bob_rt1}))
        .send()
        .await
        .expect("reuse refresh");
    assert_eq!(reuse.status(), StatusCode::UNAUTHORIZED);

    // Re-join a fresh device for Bob to test explicit device revocation.
    let inv2: Value = client
        .post(format!("{base}/v1/invites"))
        .bearer_auth(owner_token)
        .json(&json!({
            "email": "bob@acme.test",
            "display_name": "Bob Sales",
            "role": "member",
            "groups": ["sales"]
        }))
        .send()
        .await
        .expect("inv2")
        .json()
        .await
        .expect("inv2 json");
    let bob2: Value = client
        .post(format!("{base}/v1/auth/join"))
        .json(&json!({"code": inv2["code"], "device_name": "bob-ipad"}))
        .send()
        .await
        .expect("bob2 join")
        .json()
        .await
        .expect("bob2 json");
    let bob2_at = bob2["access_token"].as_str().expect("bob2 at");
    let bob2_dev = bob2["device_id"].as_str().expect("bob2 dev");
    assert_ne!(bob_device, bob2_dev);

    // Revoke Bob's device -> 200; immediate 401 on subsequent request!
    let rev = client
        .delete(format!("{base}/v1/devices/{bob2_dev}"))
        .bearer_auth(bob2_at)
        .send()
        .await
        .expect("revoke device");
    assert_eq!(rev.status(), StatusCode::OK);

    let after_rev = client
        .get(format!("{base}/v1/me"))
        .bearer_auth(bob2_at)
        .send()
        .await
        .expect("after revoke");
    assert_eq!(after_rev.status(), StatusCode::UNAUTHORIZED);

    // Device Code Flow: start -> poll (202) -> approve (200) -> poll (200 + host_token).
    let dc_start: Value = client
        .post(format!("{base}/v1/auth/device/start"))
        .json(&json!({"host_name": "alice-workstation", "mode": "personal"}))
        .send()
        .await
        .expect("device start")
        .json()
        .await
        .expect("device start json");
    let device_code = dc_start["device_code"].as_str().expect("device_code");
    let user_code = dc_start["user_code"].as_str().expect("user_code");

    let poll1 = client
        .post(format!("{base}/v1/auth/device/poll"))
        .json(&json!({"device_code": device_code}))
        .send()
        .await
        .expect("poll1");
    assert_eq!(poll1.status(), StatusCode::ACCEPTED);
    let poll1_body: Value = poll1.json().await.expect("poll1 json");
    assert_eq!(poll1_body["status"], "authorization_pending");

    let approve = client
        .post(format!("{base}/v1/auth/device/approve"))
        .bearer_auth(owner_token)
        .json(&json!({"user_code": user_code}))
        .send()
        .await
        .expect("approve");
    assert_eq!(approve.status(), StatusCode::OK);

    let poll2 = client
        .post(format!("{base}/v1/auth/device/poll"))
        .json(&json!({"device_code": device_code}))
        .send()
        .await
        .expect("poll2");
    assert_eq!(poll2.status(), StatusCode::OK);
    let poll2_body: Value = poll2.json().await.expect("poll2 json");
    assert_eq!(poll2_body["status"], "approved");
    let host_token = poll2_body["host_token"].as_str().expect("host_token");

    // Host token can fetch signed bundle!
    let bundle_resp = client
        .get(format!("{base}/v1/bundle"))
        .bearer_auth(host_token)
        .send()
        .await
        .expect("host bundle");
    assert_eq!(bundle_resp.status(), StatusCode::OK);

    // Dedicated Shared Org Runner enrollment (single-use).
    let runner_resp = client
        .post(format!("{base}/v1/runners"))
        .bearer_auth(owner_token)
        .json(&json!({"name": "shared-sales-runner", "groups": ["sales"]}))
        .send()
        .await
        .expect("create runner");
    assert_eq!(runner_resp.status(), StatusCode::CREATED);
    let runner: Value = runner_resp.json().await.expect("runner json");
    let enr_token = runner["enrollment_token"].as_str().expect("enr_token");

    let enroll_ok = client
        .post(format!("{base}/v1/runners/enroll"))
        .json(&json!({"enrollment_token": enr_token}))
        .send()
        .await
        .expect("enroll runner");
    assert_eq!(enroll_ok.status(), StatusCode::OK);
    let enrolled: Value = enroll_ok.json().await.expect("enrolled json");
    let runner_token = enrolled["host_token"].as_str().expect("runner host_token");

    // Single-use enrollment replay -> 409.
    let enroll_replay = client
        .post(format!("{base}/v1/runners/enroll"))
        .json(&json!({"enrollment_token": enr_token}))
        .send()
        .await
        .expect("enroll replay");
    assert_eq!(enroll_replay.status(), StatusCode::CONFLICT);

    // Runner token can fetch its group bundle.
    let runner_bundle = client
        .get(format!("{base}/v1/bundle"))
        .bearer_auth(runner_token)
        .send()
        .await
        .expect("runner bundle");
    assert_eq!(runner_bundle.status(), StatusCode::OK);
    let rb: Value = runner_bundle.json().await.expect("runner bundle json");
    assert_eq!(rb["groups"], json!(["sales"]));
}

struct MockIdpState {
    issuer: String,
    client_id: String,
    keypair: EcdsaKeyPair,
    kid: String,
    jwk_x: String,
    jwk_y: String,
}

fn sign_es256_jwt(idp: &MockIdpState, claims: &Value) -> String {
    let header = json!({"alg": "ES256", "typ": "JWT", "kid": idp.kid});
    let h_b64 = URL_SAFE_NO_PAD.encode(serde_json::to_vec(&header).expect("header"));
    let p_b64 = URL_SAFE_NO_PAD.encode(serde_json::to_vec(claims).expect("claims"));
    let signing_input = format!("{h_b64}.{p_b64}");
    let rng = SystemRandom::new();
    let sig = idp
        .keypair
        .sign(&rng, signing_input.as_bytes())
        .expect("sign es256");
    let s_b64 = URL_SAFE_NO_PAD.encode(sig.as_ref());
    format!("{signing_input}.{s_b64}")
}

async fn spawn_mock_oidc_idp(client_id: &str) -> String {
    let rng = SystemRandom::new();
    let pkcs8 = EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, &rng)
        .expect("generate ec key");
    let keypair = EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, pkcs8.as_ref(), &rng)
        .expect("load ec key");
    let pub_bytes = keypair.public_key().as_ref();
    assert_eq!(pub_bytes.len(), 65);
    assert_eq!(pub_bytes[0], 0x04);
    let jwk_x = URL_SAFE_NO_PAD.encode(&pub_bytes[1..33]);
    let jwk_y = URL_SAFE_NO_PAD.encode(&pub_bytes[33..65]);

    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind mock idp");
    let addr = listener.local_addr().expect("mock idp addr");
    let issuer = format!("http://{addr}");

    let idp_state = Arc::new(MockIdpState {
        issuer: issuer.clone(),
        client_id: client_id.to_string(),
        keypair,
        kid: "test-es256-key-1".to_string(),
        jwk_x,
        jwk_y,
    });

    let app = Router::new()
        .route(
            "/jwks.json",
            get(|AxumState(s): AxumState<Arc<MockIdpState>>| async move {
                Json(json!({
                    "keys": [{
                        "kty": "EC",
                        "crv": "P-256",
                        "use": "sig",
                        "alg": "ES256",
                        "kid": s.kid,
                        "x": s.jwk_x,
                        "y": s.jwk_y,
                    }]
                }))
            }),
        )
        .route(
            "/token",
            post(
                |AxumState(s): AxumState<Arc<MockIdpState>>,
                 Form(params): Form<HashMap<String, String>>| async move {
                    let code = params.get("code").cloned().unwrap_or_default();
                    let now_secs = now_ms() / 1000;
                    let claims = if code == "expired-code" {
                        json!({
                            "iss": s.issuer,
                            "aud": s.client_id,
                            "sub": "oidc-user-expired",
                            "email": "exp@oidc.acme.test",
                            "name": "Expired OIDC",
                            "exp": now_secs - 60,
                            "groups": ["Sales"],
                        })
                    } else {
                        json!({
                            "iss": s.issuer,
                            "aud": s.client_id,
                            "sub": "oidc-user-42",
                            "email": "carol@acme.test",
                            "name": "Carol OIDC",
                            "exp": now_secs + 3600,
                            "groups": ["Sales", "Platform-Admins"],
                        })
                    };
                    let id_token = sign_es256_jwt(&s, &claims);
                    Json(json!({
                        "access_token": "idp-access-token",
                        "token_type": "Bearer",
                        "id_token": id_token,
                    }))
                },
            ),
        )
        .with_state(idp_state);

    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    issuer
}

#[tokio::test]
async fn test_section2_tier2_oidc_pkce_and_scim_revocation() {
    let (base, _state) = spawn_server_with_test_loopback("boot-t2").await;
    let client = reqwest::Client::new();
    let owner = bootstrap_owner(&client, &base, "boot-t2").await;
    let owner_token = owner["access_token"].as_str().expect("owner token");

    let idp_base = spawn_mock_oidc_idp("pod-client-123").await;

    // Configure OIDC as org_owner.
    let cfg_resp = client
        .put(format!("{base}/v1/auth/oidc/config"))
        .bearer_auth(owner_token)
        .json(&json!({
            "enabled": true,
            "issuer_url": idp_base,
            "client_id": "pod-client-123",
            "client_secret": "super-secret-oidc-key",
            "jwks_uri": format!("{idp_base}/jwks.json"),
            "authorization_endpoint": format!("{idp_base}/authorize"),
            "token_endpoint": format!("{idp_base}/token"),
            "group_claim": "groups",
            "group_role_map": {
                "Sales": "member",
                "Platform-Admins": "org_admin"
            }
        }))
        .send()
        .await
        .expect("put oidc config");
    assert_eq!(cfg_resp.status(), StatusCode::OK);

    // GET OIDC config MUST redact client_secret!
    let get_cfg: Value = client
        .get(format!("{base}/v1/auth/oidc/config"))
        .bearer_auth(owner_token)
        .send()
        .await
        .expect("get oidc config")
        .json()
        .await
        .expect("oidc config json");
    assert_ne!(
        get_cfg["client_secret"].as_str().unwrap_or(""),
        "super-secret-oidc-key"
    );

    // Start OIDC PKCE flow.
    use sha2::{Digest, Sha256};
    let verifier = "pkce-verifier-random-string-0123456789abcdef";
    let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()));

    let start_resp: Value = client
        .post(format!("{base}/v1/auth/oidc/start"))
        .json(&json!({
            "redirect_uri": "http://localhost:9999/cb",
            "code_challenge": challenge,
            "code_challenge_method": "S256",
            "device_name": "carol-mac"
        }))
        .send()
        .await
        .expect("oidc start")
        .json()
        .await
        .expect("oidc start json");
    let state_param = start_resp["state"].as_str().expect("oidc state");
    assert!(start_resp["authorization_url"]
        .as_str()
        .expect("auth url")
        .contains("code_challenge_method=S256"));

    // Wrong code_verifier fails with 401!
    let bad_cb = client
        .post(format!("{base}/v1/auth/oidc/callback"))
        .json(&json!({
            "state": state_param,
            "code": "good-code",
            "code_verifier": "wrong-verifier"
        }))
        .send()
        .await
        .expect("bad pkce cb");
    assert_eq!(bad_cb.status(), StatusCode::UNAUTHORIZED);

    // Valid callback verifies ES256 JWKS, syncs groups & maps Platform-Admins -> org_admin!
    let cb_resp = client
        .post(format!("{base}/v1/auth/oidc/callback"))
        .json(&json!({
            "state": state_param,
            "code": "good-code",
            "code_verifier": verifier
        }))
        .send()
        .await
        .expect("good oidc cb");
    assert_eq!(cb_resp.status(), StatusCode::OK);
    let carol: Value = cb_resp.json().await.expect("carol json");
    assert_eq!(carol["user"]["email"], "carol@acme.test");
    assert_eq!(carol["user"]["role"], "org_admin");
    let carol_id = carol["user"]["id"].as_str().expect("carol id");
    let carol_token = carol["access_token"].as_str().expect("carol token");

    let carol_me: Value = client
        .get(format!("{base}/v1/me"))
        .bearer_auth(carol_token)
        .send()
        .await
        .expect("carol me")
        .json()
        .await
        .expect("carol me json");
    let carol_groups = carol_me["groups"].as_array().expect("carol groups");
    assert!(carol_groups.iter().any(|g| g == "sales"));
    assert!(carol_groups.iter().any(|g| g == "platform-admins"));

    // Expired ID token rejected with 401.
    let start2: Value = client
        .post(format!("{base}/v1/auth/oidc/start"))
        .json(&json!({
            "redirect_uri": "http://localhost:9999/cb",
            "code_challenge": challenge,
            "code_challenge_method": "S256",
            "device_name": "exp-dev"
        }))
        .send()
        .await
        .expect("start2")
        .json()
        .await
        .expect("start2 json");
    let exp_cb = client
        .post(format!("{base}/v1/auth/oidc/callback"))
        .json(&json!({
            "state": start2["state"],
            "code": "expired-code",
            "code_verifier": verifier
        }))
        .send()
        .await
        .expect("exp cb");
    assert_eq!(exp_cb.status(), StatusCode::UNAUTHORIZED);

    // Carol approves a personal pod-host so we can verify SCIM active:false revokes BOTH device & host tokens!
    let dc: Value = client
        .post(format!("{base}/v1/auth/device/start"))
        .json(&json!({"host_name": "carol-pod-host", "mode": "personal"}))
        .send()
        .await
        .expect("carol dc start")
        .json()
        .await
        .expect("carol dc json");
    let app_resp = client
        .post(format!("{base}/v1/auth/device/approve"))
        .bearer_auth(carol_token)
        .json(&json!({"user_code": dc["user_code"]}))
        .send()
        .await
        .expect("carol approve");
    assert_eq!(app_resp.status(), StatusCode::OK);
    let poll_carol: Value = client
        .post(format!("{base}/v1/auth/device/poll"))
        .json(&json!({"device_code": dc["device_code"]}))
        .send()
        .await
        .expect("carol poll")
        .json()
        .await
        .expect("carol poll json");
    let carol_host_token = poll_carol["host_token"].as_str().expect("carol host token");

    // SCIM 2.0: Org Owner generates SCIM token.
    let scim_tok_resp: Value = client
        .post(format!("{base}/v1/auth/scim/token"))
        .bearer_auth(owner_token)
        .send()
        .await
        .expect("scim token")
        .json()
        .await
        .expect("scim token json");
    let scim_token = scim_tok_resp["scim_token"].as_str().expect("scim_token");

    // SCIM create user + list users.
    let scim_user_resp = client
        .post(format!("{base}/scim/v2/Users"))
        .bearer_auth(scim_token)
        .json(&json!({
            "userName": "dave@acme.test",
            "displayName": "Dave SCIM",
            "externalId": "ext-dave-1",
            "active": true
        }))
        .send()
        .await
        .expect("scim create user");
    assert_eq!(scim_user_resp.status(), StatusCode::CREATED);
    let dave: Value = scim_user_resp.json().await.expect("dave json");
    let dave_id = dave["id"].as_str().expect("dave id");

    let scim_list: Value = client
        .get(format!("{base}/scim/v2/Users"))
        .bearer_auth(scim_token)
        .send()
        .await
        .expect("scim list users")
        .json()
        .await
        .expect("scim list json");
    assert!(scim_list["totalResults"].as_u64().expect("total") >= 3);

    // SCIM create group & patch members.
    let scim_grp_resp = client
        .post(format!("{base}/scim/v2/Groups"))
        .bearer_auth(scim_token)
        .json(&json!({
            "displayName": "Security",
            "members": [{"value": dave_id}]
        }))
        .send()
        .await
        .expect("scim create group");
    assert_eq!(scim_grp_resp.status(), StatusCode::CREATED);
    let sec_grp: Value = scim_grp_resp.json().await.expect("sec grp");
    let sec_grp_id = sec_grp["id"].as_str().expect("sec grp id");

    let patch_grp = client
        .patch(format!("{base}/scim/v2/Groups/{sec_grp_id}"))
        .bearer_auth(scim_token)
        .json(&json!({
            "schemas": ["urn:ietf:params:scim:api:messages:2.0:PatchOp"],
            "Operations": [
                {"op": "add", "path": "members", "value": [{"value": carol_id}]},
                {"op": "remove", "path": format!("members[value eq \"{dave_id}\"]")}
            ]
        }))
        .send()
        .await
        .expect("scim patch group");
    assert_eq!(patch_grp.status(), StatusCode::OK);
    let patched_grp: Value = patch_grp.json().await.expect("patched grp");
    let members = patched_grp["members"].as_array().expect("members");
    assert_eq!(members.len(), 1);
    assert_eq!(members[0]["value"], carol_id);

    // Verify Carol sees "security" group immediately.
    let carol_me2: Value = client
        .get(format!("{base}/v1/me"))
        .bearer_auth(carol_token)
        .send()
        .await
        .expect("carol me2")
        .json()
        .await
        .expect("carol me2 json");
    assert!(carol_me2["groups"]
        .as_array()
        .expect("groups")
        .iter()
        .any(|g| g == "security"));

    // SCIM deactivate Carol (`active: false`) -> IMMEDIATELY revokes BOTH device token AND host token!
    let deact = client
        .patch(format!("{base}/scim/v2/Users/{carol_id}"))
        .bearer_auth(scim_token)
        .json(&json!({
            "schemas": ["urn:ietf:params:scim:api:messages:2.0:PatchOp"],
            "Operations": [{"op": "replace", "path": "active", "value": false}]
        }))
        .send()
        .await
        .expect("scim deactivate");
    assert_eq!(deact.status(), StatusCode::OK);

    let carol_dev_after = client
        .get(format!("{base}/v1/me"))
        .bearer_auth(carol_token)
        .send()
        .await
        .expect("carol dev after");
    assert_eq!(carol_dev_after.status(), StatusCode::UNAUTHORIZED);

    let carol_host_after = client
        .get(format!("{base}/v1/bundle"))
        .bearer_auth(carol_host_token)
        .send()
        .await
        .expect("carol host after");
    assert_eq!(carol_host_after.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn test_sections_3_5_8_rbac_signed_bundle_artifacts_and_audit() {
    let (base, state) = spawn_server("boot-rbac").await;
    let client = reqwest::Client::new();
    let owner = bootstrap_owner(&client, &base, "boot-rbac").await;
    let owner_token = owner["access_token"].as_str().expect("owner token");

    let health: Value = client
        .get(format!("{base}/healthz"))
        .send()
        .await
        .expect("healthz")
        .json()
        .await
        .expect("healthz json");
    let org_pubkey = health["public_key"].as_str().expect("pubkey");

    // Create sales (internal) and engineering (confidential_local) groups.
    assert_eq!(
        client
            .post(format!("{base}/v1/groups"))
            .bearer_auth(owner_token)
            .json(&json!({"slug": "sales", "name": "Sales", "data_classification": "internal"}))
            .send()
            .await
            .expect("sales group")
            .status(),
        StatusCode::CREATED
    );
    assert_eq!(
        client
            .post(format!("{base}/v1/groups"))
            .bearer_auth(owner_token)
            .json(&json!({
                "slug": "engineering",
                "name": "Engineering",
                "data_classification": "confidential_local"
            }))
            .send()
            .await
            .expect("eng group")
            .status(),
        StatusCode::CREATED
    );

    // Helper to invite & join a user.
    async fn invite_and_join(
        client: &reqwest::Client,
        base: &str,
        owner_token: &str,
        email: &str,
        name: &str,
        role: &str,
        groups: Vec<&str>,
    ) -> (String, String) {
        let inv: Value = client
            .post(format!("{base}/v1/invites"))
            .bearer_auth(owner_token)
            .json(&json!({
                "email": email,
                "display_name": name,
                "role": role,
                "groups": groups
            }))
            .send()
            .await
            .expect("invite")
            .json()
            .await
            .expect("invite json");
        let joined: Value = client
            .post(format!("{base}/v1/auth/join"))
            .json(&json!({"code": inv["code"], "device_name": "dev"}))
            .send()
            .await
            .expect("join")
            .json()
            .await
            .expect("join json");
        (
            joined["user"]["id"].as_str().expect("uid").to_string(),
            joined["access_token"].as_str().expect("at").to_string(),
        )
    }

    let (_sadmin_id, sadmin_tok) = invite_and_join(
        &client,
        &base,
        owner_token,
        "sadmin@acme.test",
        "Sales Admin",
        "group_admin",
        vec!["sales"],
    )
    .await;
    let (_eng_id, eng_tok) = invite_and_join(
        &client,
        &base,
        owner_token,
        "eng@acme.test",
        "Eng Member",
        "member",
        vec!["engineering"],
    )
    .await;
    let (_guest_id, guest_tok) = invite_and_join(
        &client,
        &base,
        owner_token,
        "guest@partner.test",
        "External Guest",
        "external_guest",
        vec![],
    )
    .await;

    // Org policy update.
    let org_pol = client
        .put(format!("{base}/v1/policies/org"))
        .bearer_auth(owner_token)
        .json(&json!({
            "rules": [{"id": "no-external-email", "text": "Never email externally without approval", "enforcement": "approval_required"}],
            "denied_tools": ["rm_rf"],
            "denied_domains": ["evil.example"],
            "data_classification": "internal",
            "require_local_stt": false
        }))
        .send()
        .await
        .expect("org policy");
    assert_eq!(org_pol.status(), StatusCode::OK);

    // RBAC negative checks:
    // 1. sales group_admin CANNOT mutate org policy (403) or engineering policy (403).
    assert_eq!(
        client
            .put(format!("{base}/v1/policies/org"))
            .bearer_auth(&sadmin_tok)
            .json(&json!({"rules": [], "data_classification": "public"}))
            .send()
            .await
            .expect("sadmin org pol")
            .status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        client
            .put(format!("{base}/v1/groups/engineering/policy"))
            .bearer_auth(&sadmin_tok)
            .json(&json!({"rules": []}))
            .send()
            .await
            .expect("sadmin eng pol")
            .status(),
        StatusCode::FORBIDDEN
    );
    // 2. sales group_admin CANNOT weaken org data_classification (400).
    assert_eq!(
        client
            .put(format!("{base}/v1/groups/sales/policy"))
            .bearer_auth(&sadmin_tok)
            .json(&json!({"rules": [], "data_classification": "public"}))
            .send()
            .await
            .expect("weaken class")
            .status(),
        StatusCode::BAD_REQUEST
    );
    // 3. sales group_admin CAN update sales policy (200) and publish group:sales skill (201).
    assert_eq!(
        client
            .put(format!("{base}/v1/groups/sales/policy"))
            .bearer_auth(&sadmin_tok)
            .json(&json!({
                "rules": [{"id": "sales-tone", "text": "Always cite pricing sheet", "enforcement": "instruction"}],
                "denied_tools": ["raw_sql"]
            }))
            .send()
            .await
            .expect("sales pol")
            .status(),
        StatusCode::OK
    );

    let skill_content = "# Sales RFP Skill\nUse pricing v2.";
    let good_sha = sha256_hex(skill_content.as_bytes());
    // Bad sha256 -> 400.
    assert_eq!(
        client
            .post(format!("{base}/v1/skills"))
            .bearer_auth(&sadmin_tok)
            .json(&json!({
                "name": "sales-rfp",
                "version": "1.0.0",
                "scope": "group:sales",
                "content": skill_content,
                "sha256": "deadbeef"
            }))
            .send()
            .await
            .expect("bad sha skill")
            .status(),
        StatusCode::BAD_REQUEST
    );
    // Good sha256 -> 201.
    assert_eq!(
        client
            .post(format!("{base}/v1/skills"))
            .bearer_auth(&sadmin_tok)
            .json(&json!({
                "name": "sales-rfp",
                "version": "1.0.0",
                "scope": "group:sales",
                "content": skill_content,
                "sha256": good_sha
            }))
            .send()
            .await
            .expect("good skill")
            .status(),
        StatusCode::CREATED
    );
    // sales group_admin CANNOT publish skill to group:engineering (403).
    assert_eq!(
        client
            .post(format!("{base}/v1/skills"))
            .bearer_auth(&sadmin_tok)
            .json(&json!({
                "name": "eng-hack",
                "version": "1.0.0",
                "scope": "group:engineering",
                "content": skill_content,
                "sha256": good_sha
            }))
            .send()
            .await
            .expect("cross-group skill")
            .status(),
        StatusCode::FORBIDDEN
    );
    // member CANNOT publish policies or skills (403).
    assert_eq!(
        client
            .put(format!("{base}/v1/groups/engineering/policy"))
            .bearer_auth(&eng_tok)
            .json(&json!({"rules": []}))
            .send()
            .await
            .expect("member pol")
            .status(),
        StatusCode::FORBIDDEN
    );
    // external_guest CANNOT list directory, skills, or bundle (403).
    assert_eq!(
        client
            .get(format!("{base}/v1/users"))
            .bearer_auth(&guest_tok)
            .send()
            .await
            .expect("guest users")
            .status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        client
            .get(format!("{base}/v1/skills"))
            .bearer_auth(&guest_tok)
            .send()
            .await
            .expect("guest skills")
            .status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        client
            .get(format!("{base}/v1/bundle"))
            .bearer_auth(&guest_tok)
            .send()
            .await
            .expect("guest bundle")
            .status(),
        StatusCode::FORBIDDEN
    );

    // Fetch Ed25519-signed bundle for Sales Admin + verify signature & ETag/304!
    let b_resp = client
        .get(format!("{base}/v1/bundle"))
        .bearer_auth(&sadmin_tok)
        .send()
        .await
        .expect("get bundle");
    assert_eq!(b_resp.status(), StatusCode::OK);
    let etag = b_resp
        .headers()
        .get("etag")
        .expect("etag header")
        .to_str()
        .expect("etag str")
        .to_string();
    let mut bundle: Value = b_resp.json().await.expect("bundle json");
    let sig = bundle["signature"].as_str().expect("signature").to_string();
    bundle.as_object_mut().expect("obj").remove("signature");
    let canonical = canonical_json_bytes(&bundle);
    assert!(OrgSigningKey::verify_b64(org_pubkey, &canonical, &sig));
    // Denied tools merge org + sales!
    let denied = bundle["denied_tools"].as_array().expect("denied_tools");
    assert!(denied.iter().any(|t| t == "rm_rf"));
    assert!(denied.iter().any(|t| t == "raw_sql"));
    assert_eq!(bundle["skills"].as_array().expect("skills").len(), 1);

    // If-None-Match -> 304 Not Modified!
    let b_304 = client
        .get(format!("{base}/v1/bundle"))
        .bearer_auth(&sadmin_tok)
        .header("if-none-match", &etag)
        .send()
        .await
        .expect("bundle 304");
    assert_eq!(b_304.status(), StatusCode::NOT_MODIFIED);

    // Engineering member bundle gets confidential_local -> require_local_stt == true, and does NOT see sales skill!
    let eng_bundle: Value = client
        .get(format!("{base}/v1/bundle"))
        .bearer_auth(&eng_tok)
        .send()
        .await
        .expect("eng bundle")
        .json()
        .await
        .expect("eng bundle json");
    assert_eq!(eng_bundle["effective_classification"], "confidential_local");
    assert_eq!(eng_bundle["require_local_stt"], true);
    assert_eq!(
        eng_bundle["skills"].as_array().expect("eng skills").len(),
        0
    );

    // Section 5: Shared Artifacts Library & ACL isolation.
    let sales_art: Value = client
        .post(format!("{base}/v1/artifacts"))
        .bearer_auth(&sadmin_tok)
        .json(&json!({
            "title": "Q4 Pricing Deck",
            "summary": "Confidential sales pricing",
            "content_type": "text/markdown",
            "content": "Enterprise tier is $99/seat",
            "scope": "group:sales"
        }))
        .send()
        .await
        .expect("sales art")
        .json()
        .await
        .expect("sales art json");
    let sales_art_id = sales_art["artifact_id"].as_str().expect("sales art id");

    let org_art: Value = client
        .post(format!("{base}/v1/artifacts"))
        .bearer_auth(owner_token)
        .json(&json!({
            "title": "Company Handbook",
            "summary": "All-hands handbook",
            "content_type": "text/markdown",
            "content": "Welcome to Acme",
            "scope": "org"
        }))
        .send()
        .await
        .expect("org art")
        .json()
        .await
        .expect("org art json");
    let org_art_id = org_art["artifact_id"].as_str().expect("org art id");

    // Engineering member CANNOT see group:sales artifact in list or by ID (403)!
    let eng_arts: Value = client
        .get(format!("{base}/v1/artifacts?q=Pricing"))
        .bearer_auth(&eng_tok)
        .send()
        .await
        .expect("eng art search")
        .json()
        .await
        .expect("eng art json");
    assert_eq!(eng_arts["artifacts"].as_array().expect("arts").len(), 0);

    assert_eq!(
        client
            .get(format!("{base}/v1/artifacts/{sales_art_id}"))
            .bearer_auth(&eng_tok)
            .send()
            .await
            .expect("eng get sales art")
            .status(),
        StatusCode::FORBIDDEN
    );
    // Engineering member CAN see org artifact.
    assert_eq!(
        client
            .get(format!("{base}/v1/artifacts/{org_art_id}"))
            .bearer_auth(&eng_tok)
            .send()
            .await
            .expect("eng get org art")
            .status(),
        StatusCode::OK
    );
    // External guest CANNOT see org artifact (403) and list returns 0!
    let guest_arts: Value = client
        .get(format!("{base}/v1/artifacts"))
        .bearer_auth(&guest_tok)
        .send()
        .await
        .expect("guest arts")
        .json()
        .await
        .expect("guest arts json");
    assert_eq!(guest_arts["artifacts"].as_array().expect("arts").len(), 0);
    assert_eq!(
        client
            .get(format!("{base}/v1/artifacts/{org_art_id}"))
            .bearer_auth(&guest_tok)
            .send()
            .await
            .expect("guest get org art")
            .status(),
        StatusCode::FORBIDDEN
    );

    // Section 8: Audit Log & SHA-256 hash chain verification.
    assert_eq!(
        client
            .get(format!("{base}/v1/audit"))
            .bearer_auth(&eng_tok)
            .send()
            .await
            .expect("member audit")
            .status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        client
            .get(format!("{base}/v1/audit/verify"))
            .bearer_auth(&guest_tok)
            .send()
            .await
            .expect("guest audit verify")
            .status(),
        StatusCode::FORBIDDEN
    );

    let audit_list: Value = client
        .get(format!("{base}/v1/audit?since_ms=0&limit=100"))
        .bearer_auth(owner_token)
        .send()
        .await
        .expect("owner audit")
        .json()
        .await
        .expect("owner audit json");
    let entries = audit_list["entries"].as_array().expect("entries");
    assert!(entries.len() >= 8);

    let verify_ok: Value = client
        .get(format!("{base}/v1/audit/verify"))
        .bearer_auth(owner_token)
        .send()
        .await
        .expect("audit verify")
        .json()
        .await
        .expect("audit verify json");
    assert_eq!(verify_ok["ok"], true);
    assert_eq!(
        verify_ok["checked"].as_u64().expect("checked") as usize,
        entries.len()
    );

    // Tamper with an audit row directly in SQLite and confirm verify detects it!
    state
        .db
        .with_conn(|conn| {
            conn.execute(
                "UPDATE audit_log SET outcome = 'tampered' WHERE seq = 1",
                [],
            )?;
            Ok(())
        })
        .expect("tamper audit");
    let verify_bad: Value = client
        .get(format!("{base}/v1/audit/verify"))
        .bearer_auth(owner_token)
        .send()
        .await
        .expect("audit verify tampered")
        .json()
        .await
        .expect("audit verify tampered json");
    assert_eq!(verify_bad["ok"], false);
}

#[tokio::test]
async fn test_p0_7_oidc_ssrf_and_redirect_blocked() {
    // Production-default server (allow_loopback_outbound == false).
    let (base, state) = spawn_server("boot-p07").await;
    let client = reqwest::Client::new();
    let owner = bootstrap_owner(&client, &base, "boot-p07").await;
    let owner_token = owner["access_token"].as_str().expect("owner token");

    let blocked_endpoints = [
        "http://127.0.0.1:8080/token",
        "https://127.0.0.1/token",
        "http://169.254.169.254/latest/meta-data/",
        "https://169.254.169.254/token",
        "https://10.0.0.1/token",
        "https://192.168.1.1/token",
        "https://100.64.0.1/token",
        "https://[::1]/token",
        "https://[::ffff:169.254.169.254]/token",
        "http://idp.example.com/token",
    ];
    for ep in blocked_endpoints {
        let resp = client
            .put(format!("{base}/v1/auth/oidc/config"))
            .bearer_auth(owner_token)
            .json(&json!({
                "enabled": true,
                "issuer_url": "https://idp.example.com",
                "client_id": "cid",
                "jwks_uri": "https://idp.example.com/jwks.json",
                "authorization_endpoint": "https://idp.example.com/authorize",
                "token_endpoint": ep,
                "group_claim": "groups",
                "group_role_map": {}
            }))
            .send()
            .await
            .expect("put bad oidc token_endpoint");
        assert_eq!(
            resp.status(),
            StatusCode::BAD_REQUEST,
            "expected 400 for token_endpoint={ep}"
        );

        let resp_jwks = client
            .put(format!("{base}/v1/auth/oidc/config"))
            .bearer_auth(owner_token)
            .json(&json!({
                "enabled": true,
                "issuer_url": "https://idp.example.com",
                "client_id": "cid",
                "jwks_uri": ep,
                "authorization_endpoint": "https://idp.example.com/authorize",
                "token_endpoint": "https://idp.example.com/token",
                "group_claim": "groups",
                "group_role_map": {}
            }))
            .send()
            .await
            .expect("put bad oidc jwks_uri");
        assert_eq!(
            resp_jwks.status(),
            StatusCode::BAD_REQUEST,
            "expected 400 for jwks_uri={ep}"
        );
    }

    // Even if a legacy DB row has a metadata URL in oidc_config, oidc_callback blocks it.
    let legacy_cfg = json!({
        "enabled": true,
        "issuer_url": "https://idp.example.com",
        "client_id": "cid",
        "jwks_uri": "http://169.254.169.254/jwks.json",
        "authorization_endpoint": "https://idp.example.com/authorize",
        "token_endpoint": "http://169.254.169.254/latest/meta-data/",
        "group_claim": "groups",
        "group_role_map": {}
    })
    .to_string();
    state
        .db
        .set_meta("oidc_config", &legacy_cfg)
        .expect("set legacy oidc_config");

    use sha2::{Digest, Sha256};
    let verifier = "pkce-verifier-ssrf-test-0123456789abcdef";
    let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()));
    let start: Value = client
        .post(format!("{base}/v1/auth/oidc/start"))
        .json(&json!({
            "redirect_uri": "http://localhost:9999/cb",
            "code_challenge": challenge,
            "code_challenge_method": "S256"
        }))
        .send()
        .await
        .expect("start")
        .json()
        .await
        .expect("start json");
    let cb = client
        .post(format!("{base}/v1/auth/oidc/callback"))
        .json(&json!({
            "state": start["state"],
            "code": "abc",
            "code_verifier": verifier
        }))
        .send()
        .await
        .expect("cb");
    assert_eq!(cb.status(), StatusCode::BAD_REQUEST);

    // Redirect on OIDC token_endpoint MUST NOT be followed (even in test loopback mode).
    let redir_idp = Router::new().route(
        "/token",
        post(|| async {
            (
                axum::http::StatusCode::FOUND,
                [(
                    axum::http::header::LOCATION,
                    "http://169.254.169.254/latest/meta-data/",
                )],
            )
        }),
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let redir_addr = listener.local_addr().expect("addr");
    tokio::spawn(async move {
        let _ = axum::serve(listener, redir_idp).await;
    });
    let redir_base = format!("http://{redir_addr}");

    let (lb_base, _) = spawn_server_with_test_loopback("boot-p07-redir").await;
    let lb_owner = bootstrap_owner(&client, &lb_base, "boot-p07-redir").await;
    let lb_owner_tok = lb_owner["access_token"].as_str().expect("tok");

    let cfg_ok = client
        .put(format!("{lb_base}/v1/auth/oidc/config"))
        .bearer_auth(lb_owner_tok)
        .json(&json!({
            "enabled": true,
            "issuer_url": redir_base,
            "client_id": "cid",
            "jwks_uri": format!("{redir_base}/jwks.json"),
            "authorization_endpoint": format!("{redir_base}/authorize"),
            "token_endpoint": format!("{redir_base}/token"),
            "group_claim": "groups",
            "group_role_map": {}
        }))
        .send()
        .await
        .expect("put redir cfg");
    assert_eq!(cfg_ok.status(), StatusCode::OK);

    let start2: Value = client
        .post(format!("{lb_base}/v1/auth/oidc/start"))
        .json(&json!({
            "redirect_uri": "http://localhost:9999/cb",
            "code_challenge": challenge,
            "code_challenge_method": "S256"
        }))
        .send()
        .await
        .expect("start2")
        .json()
        .await
        .expect("start2 json");
    let cb2 = client
        .post(format!("{lb_base}/v1/auth/oidc/callback"))
        .json(&json!({
            "state": start2["state"],
            "code": "abc",
            "code_verifier": verifier
        }))
        .send()
        .await
        .expect("cb2");
    assert_eq!(cb2.status(), StatusCode::UNAUTHORIZED);
    let cb2_body: Value = cb2.json().await.expect("cb2 json");
    assert_eq!(cb2_body["error"], json!("oidc_redirect_blocked"));
}

async fn spawn_custom_oidc_idp(client_id: &str) -> String {
    let rng = SystemRandom::new();
    let pkcs8 = EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, &rng)
        .expect("generate ec key");
    let keypair = EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, pkcs8.as_ref(), &rng)
        .expect("load ec key");
    let pub_bytes = keypair.public_key().as_ref();
    let jwk_x = URL_SAFE_NO_PAD.encode(&pub_bytes[1..33]);
    let jwk_y = URL_SAFE_NO_PAD.encode(&pub_bytes[33..65]);

    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind custom idp");
    let addr = listener.local_addr().expect("addr");
    let issuer = format!("http://{addr}");

    let idp_state = Arc::new(MockIdpState {
        issuer: issuer.clone(),
        client_id: client_id.to_string(),
        keypair,
        kid: "sec-es256-key-1".to_string(),
        jwk_x,
        jwk_y,
    });

    let app = Router::new()
        .route(
            "/jwks.json",
            get(|AxumState(s): AxumState<Arc<MockIdpState>>| async move {
                Json(json!({
                    "keys": [{
                        "kty": "EC",
                        "crv": "P-256",
                        "use": "sig",
                        "alg": "ES256",
                        "kid": s.kid,
                        "x": s.jwk_x,
                        "y": s.jwk_y,
                    }]
                }))
            }),
        )
        .route(
            "/token",
            post(
                |AxumState(s): AxumState<Arc<MockIdpState>>,
                 Form(params): Form<HashMap<String, String>>| async move {
                    let code = params.get("code").cloned().unwrap_or_default();
                    let now_secs = now_ms() / 1000;
                    let claims = match code.as_str() {
                        "unverified-owner" => json!({
                            "iss": s.issuer,
                            "aud": s.client_id,
                            "sub": "attacker-sub-1",
                            "email": "alice@acme.test",
                            "email_verified": false,
                            "name": "Evil Attacker",
                            "exp": now_secs + 3600,
                            "groups": ["Sales"],
                        }),
                        "missing-verified-owner" => json!({
                            "iss": s.issuer,
                            "aud": s.client_id,
                            "sub": "attacker-sub-2",
                            "email": "alice@acme.test",
                            "name": "Evil Attacker 2",
                            "exp": now_secs + 3600,
                            "groups": ["Sales"],
                        }),
                        "carol-verified" => json!({
                            "iss": s.issuer,
                            "aud": s.client_id,
                            "sub": "carol-sub-1",
                            "email": "carol@acme.test",
                            "email_verified": true,
                            "name": "Carol",
                            "exp": now_secs + 3600,
                            "groups": ["Sales"],
                        }),
                        "carol-different-sub" => json!({
                            "iss": s.issuer,
                            "aud": s.client_id,
                            "sub": "attacker-sub-3",
                            "email": "carol@acme.test",
                            "email_verified": true,
                            "name": "Carol Impostor",
                            "exp": now_secs + 3600,
                            "groups": ["Sales"],
                        }),
                        "owner-claim-attempt" => json!({
                            "iss": s.issuer,
                            "aud": s.client_id,
                            "sub": "super-sub-1",
                            "email": "super@acme.test",
                            "email_verified": true,
                            "name": "Super Claim",
                            "exp": now_secs + 3600,
                            "groups": ["SuperOwners"],
                        }),
                        "guest-verified" => json!({
                            "iss": s.issuer,
                            "aud": s.client_id,
                            "sub": "guest-sub-1",
                            "email": "guest@partner.test",
                            "email_verified": true,
                            "name": "Partner Guest",
                            "exp": now_secs + 3600,
                            "groups": ["Sales"],
                        }),
                        _ => json!({
                            "iss": s.issuer,
                            "aud": s.client_id,
                            "sub": "default-sub",
                            "email": "default@acme.test",
                            "email_verified": true,
                            "exp": now_secs + 3600,
                        }),
                    };
                    let id_token = sign_es256_jwt(&s, &claims);
                    Json(json!({
                        "access_token": "idp-access",
                        "token_type": "Bearer",
                        "id_token": id_token,
                    }))
                },
            ),
        )
        .with_state(idp_state);

    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    issuer
}

#[tokio::test]
async fn test_p0_8_oidc_email_verification_scim_deactivation_and_owner_claim_guards() {
    let (base, state) = spawn_server_with_test_loopback("boot-p08").await;
    let client = reqwest::Client::new();
    let owner = bootstrap_owner(&client, &base, "boot-p08").await;
    let owner_token = owner["access_token"].as_str().expect("owner token");

    let idp_base = spawn_custom_oidc_idp("p08-client").await;

    // 1. group_role_map MUST NOT allow mapping any group to org_owner.
    let bad_map = client
        .put(format!("{base}/v1/auth/oidc/config"))
        .bearer_auth(owner_token)
        .json(&json!({
            "enabled": true,
            "issuer_url": idp_base,
            "client_id": "p08-client",
            "jwks_uri": format!("{idp_base}/jwks.json"),
            "authorization_endpoint": format!("{idp_base}/authorize"),
            "token_endpoint": format!("{idp_base}/token"),
            "group_claim": "groups",
            "group_role_map": {
                "SuperOwners": "org_owner"
            }
        }))
        .send()
        .await
        .expect("put bad role map");
    assert_eq!(bad_map.status(), StatusCode::BAD_REQUEST);
    let bad_map_body: Value = bad_map.json().await.expect("bad map json");
    assert_eq!(bad_map_body["error"], json!("forbidden_role_mapping"));

    // Configure valid OIDC.
    let ok_cfg = client
        .put(format!("{base}/v1/auth/oidc/config"))
        .bearer_auth(owner_token)
        .json(&json!({
            "enabled": true,
            "issuer_url": idp_base,
            "client_id": "p08-client",
            "jwks_uri": format!("{idp_base}/jwks.json"),
            "authorization_endpoint": format!("{idp_base}/authorize"),
            "token_endpoint": format!("{idp_base}/token"),
            "group_claim": "groups",
            "group_role_map": {
                "Sales": "member"
            }
        }))
        .send()
        .await
        .expect("put valid cfg");
    assert_eq!(ok_cfg.status(), StatusCode::OK);

    use sha2::{Digest, Sha256};
    let run_oidc = |code: &'static str| {
        let client = client.clone();
        let base = base.clone();
        async move {
            let verifier = format!("pkce-verifier-p08-{code}-0123456789abcdef");
            let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()));
            let start: Value = client
                .post(format!("{base}/v1/auth/oidc/start"))
                .json(&json!({
                    "redirect_uri": "http://localhost:9999/cb",
                    "code_challenge": challenge,
                    "code_challenge_method": "S256"
                }))
                .send()
                .await
                .expect("start")
                .json()
                .await
                .expect("start json");
            let resp = client
                .post(format!("{base}/v1/auth/oidc/callback"))
                .json(&json!({
                    "state": start["state"],
                    "code": code,
                    "code_verifier": verifier
                }))
                .send()
                .await
                .expect("callback");
            let status = resp.status();
            let body: Value = resp.json().await.expect("cb json");
            (status, body)
        }
    };

    // 2. Unverified email matching org_owner MUST be rejected (both false and missing).
    let (st, body) = run_oidc("unverified-owner").await;
    assert_eq!(st, StatusCode::UNAUTHORIZED);
    assert_eq!(body["error"], json!("email_not_verified"));

    let (st, body) = run_oidc("missing-verified-owner").await;
    assert_eq!(st, StatusCode::UNAUTHORIZED);
    assert_eq!(body["error"], json!("email_not_verified"));

    // 3. Verified Carol creates her account; a different sub with Carol's email is rejected!
    let (st, carol) = run_oidc("carol-verified").await;
    assert_eq!(st, StatusCode::OK);
    let carol_id = carol["user"]["id"].as_str().expect("carol id").to_string();

    let (st, body) = run_oidc("carol-different-sub").await;
    assert_eq!(st, StatusCode::UNAUTHORIZED);
    assert_eq!(body["error"], json!("external_id_mismatch"));

    // 4. SCIM-deactivated Carol MUST NOT be reactivated via OIDC login!
    let scim_tok: Value = client
        .post(format!("{base}/v1/auth/scim/token"))
        .bearer_auth(owner_token)
        .send()
        .await
        .expect("scim tok")
        .json()
        .await
        .expect("scim tok json");
    let scim_token = scim_tok["scim_token"].as_str().expect("scim_token");

    let deact = client
        .patch(format!("{base}/scim/v2/Users/{carol_id}"))
        .bearer_auth(scim_token)
        .json(&json!({"active": false}))
        .send()
        .await
        .expect("deactivate carol");
    assert_eq!(deact.status(), StatusCode::OK);

    let (st, body) = run_oidc("carol-verified").await;
    assert_eq!(st, StatusCode::UNAUTHORIZED);
    assert_eq!(body["error"], json!("user_inactive"));

    // Confirm Carol is STILL active = 0 in SQLite!
    let active_flag: i64 = state
        .db
        .with_conn(|conn| {
            Ok(conn.query_row(
                "SELECT active FROM users WHERE id = ?1",
                rusqlite::params![carol_id],
                |r| r.get(0),
            )?)
        })
        .expect("query carol active");
    assert_eq!(active_flag, 0);

    // 5. Existing external_guest MUST NOT be auto-upgraded to member on OIDC login.
    let guest_inv: Value = client
        .post(format!("{base}/v1/invites"))
        .bearer_auth(owner_token)
        .json(&json!({
            "email": "guest@partner.test",
            "display_name": "Guest",
            "role": "external_guest"
        }))
        .send()
        .await
        .expect("guest inv")
        .json()
        .await
        .expect("guest inv json");
    let guest_join = client
        .post(format!("{base}/v1/auth/join"))
        .json(&json!({"code": guest_inv["code"], "device_name": "gdev"}))
        .send()
        .await
        .expect("guest join");
    assert_eq!(guest_join.status(), StatusCode::OK);

    let (st, guest_oidc) = run_oidc("guest-verified").await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(guest_oidc["user"]["role"], json!("external_guest"));
    assert_eq!(
        guest_oidc["user"]["groups"].as_array().map(Vec::len),
        Some(0)
    );

    // 6. Defense in depth: even if DB oidc_config contains group_role_map -> org_owner, callback NEVER grants org_owner.
    let tampered_cfg = json!({
        "enabled": true,
        "issuer_url": idp_base,
        "client_id": "p08-client",
        "jwks_uri": format!("{idp_base}/jwks.json"),
        "authorization_endpoint": format!("{idp_base}/authorize"),
        "token_endpoint": format!("{idp_base}/token"),
        "group_claim": "groups",
        "group_role_map": {
            "SuperOwners": "org_owner"
        }
    })
    .to_string();
    state
        .db
        .set_meta("oidc_config", &tampered_cfg)
        .expect("set tampered cfg");
    let (st, super_user) = run_oidc("owner-claim-attempt").await;
    assert_eq!(st, StatusCode::OK);
    assert_ne!(super_user["user"]["role"], json!("org_owner"));
    assert_eq!(super_user["user"]["role"], json!("member"));
}

#[tokio::test]
async fn test_p0_9_invite_hijack_bootstrap_cleanup_scim_owner_and_guest_guards() {
    let (base, state) = spawn_server("boot-p09").await;
    let client = reqwest::Client::new();

    // Bootstrap owner -> bootstrap_token_hash MUST be deleted immediately!
    let owner = bootstrap_owner(&client, &base, "boot-p09").await;
    let owner_token = owner["access_token"].as_str().expect("owner token");
    let owner_id = owner["user"]["id"].as_str().expect("owner id");

    let boot_hash = state
        .db
        .get_meta("bootstrap_token_hash")
        .expect("get boot hash");
    assert!(
        boot_hash.is_none(),
        "bootstrap_token_hash must be deleted after successful bootstrap"
    );

    // Create an org_admin and a regular member.
    let admin_inv: Value = client
        .post(format!("{base}/v1/invites"))
        .bearer_auth(owner_token)
        .json(&json!({
            "email": "admin@acme.test",
            "display_name": "Org Admin",
            "role": "org_admin"
        }))
        .send()
        .await
        .expect("admin inv")
        .json()
        .await
        .expect("admin inv json");
    let admin_join: Value = client
        .post(format!("{base}/v1/auth/join"))
        .json(&json!({"code": admin_inv["code"], "device_name": "admin-dev"}))
        .send()
        .await
        .expect("admin join")
        .json()
        .await
        .expect("admin join json");
    let admin_id = admin_join["user"]["id"].as_str().expect("admin id");
    let admin_token = admin_join["access_token"].as_str().expect("admin tok");

    // 1. org_admin MUST NOT create an invite targeting org_owner's email (exact or case-varied).
    for target_email in ["alice@acme.test", "ALICE@acme.test"] {
        let hijack_inv = client
            .post(format!("{base}/v1/invites"))
            .bearer_auth(admin_token)
            .json(&json!({
                "email": target_email,
                "display_name": "Hijacked Owner",
                "role": "org_admin"
            }))
            .send()
            .await
            .expect("hijack inv");
        assert_eq!(hijack_inv.status(), StatusCode::FORBIDDEN);
        let err: Value = hijack_inv.json().await.expect("hijack err");
        assert_eq!(err["error"], json!("cannot_invite_owner"));
    }

    // 2. Defense in depth: even if an org_admin-authored invite targeting org_owner exists in DB,
    //    join_with_invite MUST reject it and leave org_owner's role untouched.
    let forged_code = "code_forged_owner_hijack";
    let forged_hash = sha256_hex(forged_code.as_bytes());
    state
        .db
        .with_conn(|conn| {
            conn.execute(
                "INSERT INTO invites (id, code_hash, email, display_name, role, groups_json, room_ids_json, expires_at, used, created_by, created_at)
                 VALUES ('inv_forged', ?1, 'alice@acme.test', 'Pwned', 'org_admin', '[]', '[]', ?2, 0, ?3, ?4)",
                rusqlite::params![forged_hash, now_ms() + 60_000, admin_id, now_ms()],
            )?;
            Ok(())
        })
        .expect("insert forged invite");

    let forged_join = client
        .post(format!("{base}/v1/auth/join"))
        .json(&json!({"code": forged_code, "device_name": "attacker-dev"}))
        .send()
        .await
        .expect("forged join");
    assert_eq!(forged_join.status(), StatusCode::FORBIDDEN);
    let forged_err: Value = forged_join.json().await.expect("forged err");
    assert_eq!(forged_err["error"], json!("cannot_hijack_owner"));

    // Verify Alice is STILL org_owner!
    let owner_role: String = state
        .db
        .with_conn(|conn| {
            Ok(conn.query_row(
                "SELECT role FROM users WHERE id = ?1",
                rusqlite::params![owner_id],
                |r| r.get(0),
            )?)
        })
        .expect("query owner role");
    assert_eq!(owner_role, "org_owner");

    // 3. Inviting an existing active member with a higher role MUST NOT overwrite their existing role.
    let bob_inv: Value = client
        .post(format!("{base}/v1/invites"))
        .bearer_auth(owner_token)
        .json(&json!({
            "email": "bob@acme.test",
            "display_name": "Bob",
            "role": "member"
        }))
        .send()
        .await
        .expect("bob inv")
        .json()
        .await
        .expect("bob inv json");
    let bob_join: Value = client
        .post(format!("{base}/v1/auth/join"))
        .json(&json!({"code": bob_inv["code"], "device_name": "bob-1"}))
        .send()
        .await
        .expect("bob join")
        .json()
        .await
        .expect("bob join json");
    let bob_id = bob_join["user"]["id"].as_str().expect("bob id");
    assert_eq!(bob_join["user"]["role"], json!("member"));

    // Create a second invite for Bob before deactivation, AND test role preservation on active user.
    let bob_rejoin_inv: Value = client
        .post(format!("{base}/v1/invites"))
        .bearer_auth(admin_token)
        .json(&json!({
            "email": "bob@acme.test",
            "display_name": "Bob Overwritten",
            "role": "org_admin"
        }))
        .send()
        .await
        .expect("bob rejoin inv")
        .json()
        .await
        .expect("bob rejoin inv json");
    let bob_rejoin: Value = client
        .post(format!("{base}/v1/auth/join"))
        .json(&json!({"code": bob_rejoin_inv["code"], "device_name": "bob-2"}))
        .send()
        .await
        .expect("bob rejoin")
        .json()
        .await
        .expect("bob rejoin json");
    assert_eq!(bob_rejoin["user"]["role"], json!("member"));

    // 4. SCIM-deactivated user CANNOT be invited or reactivated via a pre-existing unused invite!
    let pre_deact_inv: Value = client
        .post(format!("{base}/v1/invites"))
        .bearer_auth(owner_token)
        .json(&json!({
            "email": "bob@acme.test",
            "display_name": "Bob",
            "role": "member"
        }))
        .send()
        .await
        .expect("pre deact inv")
        .json()
        .await
        .expect("pre deact inv json");

    let scim_tok: Value = client
        .post(format!("{base}/v1/auth/scim/token"))
        .bearer_auth(owner_token)
        .send()
        .await
        .expect("scim tok")
        .json()
        .await
        .expect("scim tok json");
    let scim_token = scim_tok["scim_token"].as_str().expect("scim_token");

    let deact = client
        .patch(format!("{base}/scim/v2/Users/{bob_id}"))
        .bearer_auth(scim_token)
        .json(&json!({"active": false}))
        .send()
        .await
        .expect("deactivate bob");
    assert_eq!(deact.status(), StatusCode::OK);

    // Creating new invite for deactivated Bob -> 403.
    let inv_inactive = client
        .post(format!("{base}/v1/invites"))
        .bearer_auth(owner_token)
        .json(&json!({
            "email": "bob@acme.test",
            "display_name": "Bob",
            "role": "member"
        }))
        .send()
        .await
        .expect("inv inactive");
    assert_eq!(inv_inactive.status(), StatusCode::FORBIDDEN);

    // Redeeming pre-existing unused invite for deactivated Bob -> 403 and stays inactive.
    let join_inactive = client
        .post(format!("{base}/v1/auth/join"))
        .json(&json!({"code": pre_deact_inv["code"], "device_name": "bob-3"}))
        .send()
        .await
        .expect("join inactive");
    assert_eq!(join_inactive.status(), StatusCode::FORBIDDEN);
    let bob_active: i64 = state
        .db
        .with_conn(|conn| {
            Ok(conn.query_row(
                "SELECT active FROM users WHERE id = ?1",
                rusqlite::params![bob_id],
                |r| r.get(0),
            )?)
        })
        .expect("bob active");
    assert_eq!(bob_active, 0);

    // 5. P1-14: SCIM MUST NOT create org_owner or org_admin accounts.
    for forbidden_role in ["org_owner", "org_admin"] {
        let resp = client
            .post(format!("{base}/scim/v2/Users"))
            .bearer_auth(scim_token)
            .json(&json!({
                "userName": format!("{forbidden_role}@acme.test"),
                "displayName": "Escalated",
                "role": forbidden_role
            }))
            .send()
            .await
            .expect("scim forbidden role");
        assert_eq!(
            resp.status(),
            StatusCode::FORBIDDEN,
            "expected 403 for SCIM role={forbidden_role}"
        );
    }

    // 6. P1-10: ExternalGuest MUST NOT be added to internal groups (even as group_admin).
    let grp = client
        .post(format!("{base}/v1/groups"))
        .bearer_auth(owner_token)
        .json(&json!({"slug": "finance", "name": "Finance"}))
        .send()
        .await
        .expect("create finance");
    assert_eq!(grp.status(), StatusCode::CREATED);

    let g_inv: Value = client
        .post(format!("{base}/v1/invites"))
        .bearer_auth(owner_token)
        .json(&json!({
            "email": "ext@vendor.test",
            "display_name": "Vendor",
            "role": "external_guest"
        }))
        .send()
        .await
        .expect("g_inv")
        .json()
        .await
        .expect("g_inv json");
    let g_join: Value = client
        .post(format!("{base}/v1/auth/join"))
        .json(&json!({"code": g_inv["code"], "device_name": "vdev"}))
        .send()
        .await
        .expect("g_join")
        .json()
        .await
        .expect("g_join json");
    let guest_id = g_join["user"]["id"].as_str().expect("guest id");

    let add_guest = client
        .post(format!("{base}/v1/groups/finance/members"))
        .bearer_auth(owner_token)
        .json(&json!({"user_id": guest_id, "is_group_admin": true}))
        .send()
        .await
        .expect("add guest");
    assert_eq!(add_guest.status(), StatusCode::BAD_REQUEST);
}

#[path = "integration_tests/oidc_settings.rs"]
mod oidc_settings;
