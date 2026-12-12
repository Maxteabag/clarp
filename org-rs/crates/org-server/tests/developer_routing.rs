//! An explicit owner grant may select an individual developer, never an entire runner.
use org_core::{canonical_json_bytes, create_test_user_and_token, AppState, OrgSigningKey, Role};
use reqwest::{Client, StatusCode};
use serde_json::{json, Value};

struct TestOrg {
    state: AppState,
    url: String,
    http: Client,
}

impl TestOrg {
    async fn new() -> Self {
        let state = AppState::new_in_memory("Development").unwrap();
        let app = org_server::build_app(state.clone());
        let socket = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", socket.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(socket, app).await.unwrap() });
        Self {
            state,
            url,
            http: Client::new(),
        }
    }

    fn person(&self, name: &str, role: Role, groups: &[&str]) -> (String, String) {
        create_test_user_and_token(
            &self.state,
            &format!("{name}@example.test"),
            name,
            role,
            groups,
            &[],
        )
        .unwrap()
    }

    fn endpoint(&self) -> String {
        format!("{}/v1/groups/dev/raw-models", self.url)
    }

    async fn put(&self, who: &str, enabled: bool, ids: &[&str]) -> reqwest::Response {
        self.http
            .put(self.endpoint())
            .bearer_auth(who)
            .json(&json!({"allow_raw_models":enabled,"user_ids":ids}))
            .send()
            .await
            .unwrap()
    }

    async fn locked(&self, owner: &str) {
        let r = self.http.put(format!("{}/v1/routing/org",self.url)).bearer_auth(owner)
            .json(&json!({"managed_mode":true,"allow_raw_models":false,"gateway_url":"https://gw.example.test/v1"}))
            .send().await.unwrap();
        assert_eq!(r.status(), StatusCode::OK);
    }

    async fn verify_bundle(&self, who: &str, allowed: bool) -> String {
        let resp = self
            .http
            .get(format!("{}/v1/bundle", self.url))
            .bearer_auth(who)
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let etag = resp.headers()["etag"].to_str().unwrap().to_owned();
        let mut body: Value = resp.json().await.unwrap();
        let signature = body.as_object_mut().unwrap().remove("signature").unwrap();
        assert!(OrgSigningKey::verify_b64(
            &self.state.signing_key.public_key_b64(),
            &canonical_json_bytes(&body),
            signature.as_str().unwrap()
        ));
        assert_eq!(body["routing"]["allow_raw_models"], allowed);
        assert_eq!(body["routing"]["managed_mode"], true);
        assert_eq!(body["routing"]["gateway_url"], "https://gw.example.test/v1");
        etag
    }
}

#[tokio::test]
async fn grants_are_owner_only_group_and_principal_scoped_and_revocable() {
    let app = TestOrg::new().await;
    let (_, owner) = app.person("owner", Role::OrgOwner, &[]);
    let (_, admin) = app.person("admin", Role::OrgAdmin, &["dev"]);
    let (uid, dev) = app.person("developer", Role::Member, &["dev"]);
    let (_, other) = app.person("peer", Role::Member, &["dev"]);
    let (outsider, _) = app.person("other", Role::Member, &["sales"]);
    let (guest, _) = app.person("guest", Role::ExternalGuest, &["dev"]);
    app.locked(&owner).await;
    let locked = app.verify_bundle(&dev, false).await;
    for actor in [&admin, &dev, &other] {
        assert_eq!(
            app.put(actor, true, &[&uid]).await.status(),
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            app.http
                .get(app.endpoint())
                .bearer_auth(actor)
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::FORBIDDEN
        );
    }
    assert_eq!(
        app.put(&owner, true, &[&uid]).await.status(),
        StatusCode::OK
    );
    let granted = app.verify_bundle(&dev, true).await;
    assert_ne!(locked, granted);
    app.verify_bundle(&other, false).await;
    app.verify_bundle(&admin, false).await;
    for invalid in [
        vec![&*uid, &*outsider],
        vec![&*guest],
        vec![&*uid, &*uid],
        vec![],
    ] {
        assert_eq!(
            app.put(&owner, true, &invalid).await.status(),
            StatusCode::BAD_REQUEST
        );
    }
    assert_eq!(
        app.put(&owner, false, &[&uid]).await.status(),
        StatusCode::BAD_REQUEST
    );
    assert_eq!(granted, app.verify_bundle(&dev, true).await);
    let got: Value = app
        .http
        .get(app.endpoint())
        .bearer_auth(&owner)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(got["user_ids"], json!([uid]));
    assert_eq!(got["group_slug"], "dev");
    assert_eq!(app.put(&owner, false, &[]).await.status(), StatusCode::OK);
    assert_ne!(app.verify_bundle(&dev, false).await, granted);
}

#[tokio::test]
async fn another_group_can_deny_and_lost_membership_discards_the_grant() {
    let app = TestOrg::new().await;
    let (_, owner) = app.person("owner", Role::OrgOwner, &[]);
    let (id, dev) = app.person("dev", Role::Member, &["dev", "restricted"]);
    app.locked(&owner).await;
    assert_eq!(app.put(&owner, true, &[&id]).await.status(), StatusCode::OK);
    app.verify_bundle(&dev, true).await;
    let url = format!("{}/v1/groups/restricted/routing", app.url);
    let r = app
        .http
        .put(url)
        .bearer_auth(&owner)
        .json(&json!({"allow_raw_models":false}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::OK);
    app.verify_bundle(&dev, false).await;
    app.state.db.with_conn(|db|{
        db.execute("DELETE FROM group_members WHERE user_id=?1",[&id])?;
        db.execute("INSERT INTO group_members(group_id,user_id) SELECT id, ?1 FROM groups WHERE slug='dev'",[&id])?;
        Ok(())
    }).unwrap();
    app.verify_bundle(&dev, false).await;
}

#[tokio::test]
async fn disable_revoke_and_audit_failure_do_not_leave_a_hidden_grant() {
    let app = TestOrg::new().await;
    let (_, owner) = app.person("owner", Role::OrgOwner, &[]);
    let (uid, user) = app.person("user", Role::Member, &["dev"]);
    app.locked(&owner).await;
    let previous = app.verify_bundle(&user, false).await;
    app.state
        .db
        .with_conn(|db| {
            db.execute_batch(
                "CREATE TRIGGER fail_audit BEFORE INSERT ON audit_log
             WHEN NEW.action = 'routing.raw_models'
             BEGIN SELECT RAISE(ABORT, 'test audit error'); END;",
            )?;
            Ok(())
        })
        .unwrap();
    assert_eq!(
        app.put(&owner, true, &[&uid]).await.status(),
        StatusCode::INTERNAL_SERVER_ERROR
    );
    assert_eq!(previous, app.verify_bundle(&user, false).await);
    app.state
        .db
        .with_conn(|db| {
            db.execute_batch("DROP TRIGGER fail_audit;")?;
            Ok(())
        })
        .unwrap();
    let first = app
        .put(&owner, true, &[&uid])
        .await
        .json::<Value>()
        .await
        .unwrap();
    let second = app
        .put(&owner, true, &[&uid])
        .await
        .json::<Value>()
        .await
        .unwrap();
    assert_eq!(first, second);
    app.verify_bundle(&user, true).await;
    app.state
        .db
        .with_conn(|db| {
            db.execute("UPDATE users SET active=0 WHERE id=?1", [&uid])?;
            db.execute("UPDATE users SET active=1 WHERE id=?1", [&uid])?;
            let granted: i64 =
                db.query_row("SELECT COUNT(*) FROM raw_model_grants", [], |r| r.get(0))?;
            assert_eq!(granted, 0);
            assert!(org_core::verify_audit_chain(db)?.0);
            Ok(())
        })
        .unwrap();
}

#[tokio::test]
async fn custom_profiles_are_signed_but_only_capabilities_are_public() {
    let app = TestOrg::new().await;
    let (_, owner) = app.person("owner", Role::OrgOwner, &[]);
    let (_, member) = app.person("member", Role::Member, &[]);
    let url = format!("{}/v1/routing/org", app.url);
    let policy = json!({
        "managed_mode": true,
        "dlp_fallback_profile": "quiet",
        "profiles": [
            {"id":"quiet", "label":"Skjermet", "local_only":true, "supports_effort":false},
            {"id":"research", "label":"調査", "default":true, "supports_effort":true,
             "upstream_model":"private/engine"}
        ]
    });
    let put = |value: &Value| app.http.put(&url).bearer_auth(&owner).json(value).send();
    assert_eq!(put(&policy).await.unwrap().status(), StatusCode::OK);
    for field in ["id", "label", "default"] {
        let mut bad = policy.clone();
        bad["profiles"][0][field] = match field {
            "id" => json!("quiet\r\nother"),
            "label" => json!(" "),
            _ => json!(true),
        };
        assert_eq!(put(&bad).await.unwrap().status(), StatusCode::BAD_REQUEST);
    }
    let discovery: Value = app
        .http
        .get(format!("{}/.well-known/pod-org.json", app.url))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let public = &discovery["routing_profiles"];
    assert_eq!(public[0]["supports_effort"], false);
    assert_eq!(public[1]["supports_effort"], true);
    assert_eq!(public[1]["label"], "調査");
    assert!(public[1].get("upstream_model").is_none());

    let mut bundle: Value = app
        .http
        .get(format!("{}/v1/bundle", app.url))
        .bearer_auth(&member)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let signature = bundle.as_object_mut().unwrap().remove("signature").unwrap();
    let verify = |value: &Value| {
        OrgSigningKey::verify_b64(
            &app.state.signing_key.public_key_b64(),
            &canonical_json_bytes(value),
            signature.as_str().unwrap(),
        )
    };
    assert!(verify(&bundle));
    assert_eq!(bundle["routing"]["allow_raw_models"], false);
    assert_eq!(bundle["routing"]["dlp_fallback_profile"], "quiet");
    let profiles = &bundle["routing"]["profiles"];
    assert!(profiles[0].get("supports_effort").is_none());
    assert_eq!(profiles[1]["supports_effort"], true);
    assert_eq!(profiles[1]["upstream_model"], "private/engine");
    bundle["routing"]["profiles"][1]["supports_effort"] = json!(false);
    assert!(!verify(&bundle));
}
