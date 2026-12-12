use super::{hooks::Hooks, *};
use axum::{
    routing::{get, post},
    Json, Router,
};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD as B64, Engine};
use ring::{
    rand::SystemRandom,
    signature::{EcdsaKeyPair, KeyPair, ECDSA_P256_SHA256_FIXED_SIGNING},
};
use sha2::{Digest, Sha256};
use std::sync::Arc;
use tokio::sync::Notify;

struct Idp {
    url: String,
    exchange: Arc<Notify>,
    proceed: Arc<Notify>,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for Idp {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl Idp {
    async fn new() -> Self {
        let rng = SystemRandom::new();
        let alg = &ECDSA_P256_SHA256_FIXED_SIGNING;
        let pk = EcdsaKeyPair::generate_pkcs8(alg, &rng).unwrap();
        let key = EcdsaKeyPair::from_pkcs8(alg, pk.as_ref(), &rng).unwrap();
        let public = key.public_key().as_ref();
        let keys = json!({"keys":[{"kty":"EC","crv":"P-256",
            "x":B64.encode(&public[1..33]),"y":B64.encode(&public[33..])}]});
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let claims = json!({"iss":url,"aud":"org-client","sub":"subject",
            "email":"person@example.test","email_verified":true,"groups":["team"],
            "exp":org_core::now_ms()/1000+3600});
        let header = B64.encode(br#"{"alg":"ES256"}"#);
        let data = format!("{header}.{}", B64.encode(claims.to_string()));
        let signature = key.sign(&rng, data.as_bytes()).unwrap();
        let token = format!("{data}.{}", B64.encode(signature.as_ref()));
        let exchange = Arc::new(Notify::new());
        let proceed = Arc::new(Notify::new());
        let ready = exchange.clone();
        let go = proceed.clone();
        let router = Router::new()
            .route("/keys", get(move || async move { Json(keys) }))
            .route(
                "/token",
                post(move || async move {
                    ready.notify_one();
                    go.notified().await;
                    Json(json!({"id_token":token}))
                }),
            );
        let task = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        Self {
            url,
            exchange,
            proceed,
            task,
        }
    }

    async fn configure(&self, s: &Server, owner: &str) {
        s.call(Method::PUT,"/v1/auth/oidc/config",owner,json!({
            "enabled":true,"issuer_url":self.url,"client_id":"org-client",
            "jwks_uri":format!("{}/keys",self.url),"authorization_endpoint":format!("{}/auth",self.url),
            "token_endpoint":format!("{}/token",self.url)
        }),200).await;
    }

    async fn callback(&self, s: &Server, status: u16) -> Value {
        let challenge = B64.encode(Sha256::digest(b"test-verifier"));
        let start = s
            .call(
                Method::POST,
                "/v1/auth/oidc/start",
                "",
                json!({
                    "code_challenge":challenge,"redirect_uri":format!("{}/callback",s.url)
                }),
                200,
            )
            .await;
        s.call(
            Method::POST,
            "/v1/auth/oidc/callback",
            "",
            json!({
                "state":start["state"],"code_verifier":"test-verifier","code":"test"
            }),
            status,
        )
        .await
    }

    async fn exchange(&self) {
        tokio::time::timeout(std::time::Duration::from_secs(10), self.exchange.notified())
            .await
            .unwrap();
    }

    async fn login(&self, s: &Server, status: u16) -> Value {
        let (outcome, ()) = tokio::join!(self.callback(s, status), async {
            self.exchange().await;
            self.proceed.notify_one();
        });
        outcome
    }
}

async fn scim(s: &Server, owner: &str) -> String {
    let issued = s
        .call(Method::POST, "/v1/auth/scim/token", owner, Value::Null, 201)
        .await;
    string(&issued, "token").to_owned()
}

#[tokio::test]
async fn scim_deactivation_during_verified_sign_in_blocks_late_callback_after_reenable() {
    let hooks = Hooks::new().await;
    let s = hooks.serve().await;
    let (_, owner) = s.account("owner", Role::OrgOwner);
    let scim = scim(&s, &owner).await;
    let created = s
        .call(
            Method::POST,
            "/scim/v2/Users",
            &scim,
            json!({
                "userName":"PERSON@example.test","externalId":"subject"
            }),
            201,
        )
        .await;
    let uid = string(&created, "id");
    let idp = Idp::new().await;
    idp.configure(&s, &owner).await;
    let member = idp.login(&s, 200).await;
    assert_eq!(member["user"]["id"], uid);
    s.enable_managed_routing(&owner).await;
    s.grant(&owner, &[uid]).await;
    let fresh = idp.login(&s, 200).await;
    assert_eq!(s.count("SELECT count(*) FROM raw_model_grants"), 1);
    s.provision(string(&fresh, "access_token"), 200).await;
    assert_eq!(hooks.calls()[0]["developer"], true);
    let stale = s.invite(&owner, "person", &[]).await;
    let path = format!("/scim/v2/Users/{uid}");
    let (denied, ()) = tokio::join!(idp.callback(&s, 401), async {
        idp.exchange().await;
        for active in [false, true] {
            let response = s
                .call(
                    Method::PATCH,
                    &path,
                    &scim,
                    json!({"Operations":[
                        {"op":"replace","path":"active","value":active}
                    ]}),
                    200,
                )
                .await;
            assert_eq!(response["active"], active);
        }
        idp.proceed.notify_one();
    });
    assert_eq!(denied["error"], "stale_login");
    assert_eq!(s.count("SELECT count(*) FROM devices WHERE revoked=0"), 1);
    assert_eq!(s.count("SELECT count(*) FROM raw_model_grants"), 0);
    assert_eq!(s.count("SELECT count(*) FROM audit_log WHERE actor_user_id='scim' AND action='user_offboarded'"),1);
    s.join(&stale, 410).await;
    s.bundle(string(&fresh, "access_token"), 401).await;
    s.bundle(string(&hooks.calls()[0], "org_token"), 401).await;
    assert_eq!(hooks.stops().len(), 1);
    let login = idp.login(&s, 200).await;
    assert_eq!(login["user"]["id"], uid);
    s.provision(string(&login, "access_token"), 200).await;
    assert_eq!(hooks.calls()[1]["developer"], false);
    let other = Idp::new().await;
    other.configure(&s, &owner).await;
    assert_eq!(other.login(&s, 401).await["error"], "stale_login");
    s.audit();
}

#[tokio::test]
async fn offboarded_issuer_cannot_reuse_scim_or_pending_invitation() {
    let hooks = Hooks::new().await;
    let s = hooks.serve().await;
    let (issuer, first) = s.account("first", Role::OrgOwner);
    let (_, second) = s.account("second", Role::OrgOwner);
    let scim = scim(&s, &first).await;
    let invite = s.invite(&first, "target", &[]).await;
    let disabled = s.offboard(&second, &issuer, 200).await;
    assert_eq!(disabled["counts"]["scim_tokens"], 1);
    assert_eq!(disabled["counts"]["invites"], 1);
    s.call(
        Method::PATCH,
        &format!("/v1/users/{issuer}"),
        &second,
        json!({"active":true}),
        200,
    )
    .await;
    s.call(Method::GET, "/scim/v2/Users", &scim, Value::Null, 401)
        .await;
    s.join(&invite, 410).await;
    s.audit();
}

#[tokio::test]
async fn shared_assignments_survive_patch_disable_and_are_never_stopped() {
    let hooks = Hooks::new().await;
    let s = hooks.serve().await;
    let (_, owner) = s.account("owner", Role::OrgOwner);
    let one = s.join(&s.invite(&owner, "one", &["team"]).await, 200).await;
    let two = s.join(&s.invite(&owner, "two", &["team"]).await, 200).await;
    let uid = string(&one["user"], "id");
    for (id, group, user) in [
        ("default", None, None),
        ("group", Some("team"), None),
        ("alias", None, Some(uid)),
    ] {
        s.call(
            Method::POST,
            "/v1/managed-hosts",
            &owner,
            json!({
                "id":id,"group_slug":group,"user_id":user,"host_name":id,
                "host_url":"https://shared.example.test"
            }),
            201,
        )
        .await;
    }
    let a = s.provision(string(&one, "access_token"), 200).await;
    let b = s.provision(string(&two, "access_token"), 200).await;
    let default = s.provision(&owner, 200).await;
    assert_eq!(a["host_id"], "alias");
    assert_eq!(b["host_id"], "group");
    assert_eq!(default["host_id"], "default");
    let changed = s
        .call(
            Method::PATCH,
            &format!("/v1/users/{uid}"),
            &owner,
            json!({"active":false}),
            200,
        )
        .await;
    assert!(changed["user"]["managed_host_id"].is_null());
    assert_eq!(
        s.count("SELECT count(*) FROM managed_hosts WHERE disabled=0"),
        2
    );
    assert_eq!(
        s.count("SELECT count(*) FROM audit_log WHERE action='user_offboarded'"),
        1
    );
    s.bundle(string(&a, "session_token"), 403).await;
    s.bundle(string(&b, "session_token"), 200).await;
    s.bundle(string(&default, "session_token"), 200).await;
    assert!(hooks.calls().is_empty() && hooks.stops().is_empty());
    s.audit();
}
