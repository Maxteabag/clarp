//! Edit a provider through the same read and save path as the native clients.
use super::{bootstrap_owner, spawn_server_with_test_loopback};
use org_core::{get_meta_conn, AppState};
use serde_json::{json, Value};

struct Settings {
    url: String,
    client: reqwest::Client,
    state: AppState,
    owner: String,
}

impl Settings {
    async fn new() -> Self {
        let (base, state) = spawn_server_with_test_loopback("settings").await;
        let client = reqwest::Client::new();
        let account = bootstrap_owner(&client, &base, "settings").await;
        let settings = Self {
            url: format!("{base}/v1/auth/oidc/config"),
            client,
            state,
            owner: account["access_token"].as_str().unwrap().to_owned(),
        };
        settings
            .save(&json!({
                "enabled": true,
                "client_id": "demo",
                "client_secret": "one",
                "issuer_url": base,
                "authorization_endpoint": format!("{base}/authorize"),
                "token_endpoint": format!("{base}/tokens"),
                "jwks_uri": format!("{base}/keys"),
            }))
            .await;
        settings
    }

    async fn read(&self) -> Value {
        self.client
            .get(&self.url)
            .bearer_auth(&self.owner)
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json()
            .await
            .unwrap()
    }

    async fn save(&self, cfg: &Value) {
        self.client
            .put(&self.url)
            .bearer_auth(&self.owner)
            .json(cfg)
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap();
    }

    fn has_secret(&self, expected: Option<&str>) -> bool {
        self.state
            .db
            .with_conn(|conn| {
                let saved = get_meta_conn(conn, "oidc_config")?.unwrap();
                let saved: Value = serde_json::from_str(&saved)?;
                Ok(saved["client_secret"].as_str() == expected)
            })
            .unwrap()
    }
}

#[tokio::test]
async fn editing_roles_without_a_secret_preserves_the_existing_client() {
    let settings = Settings::new().await;
    let mut form = settings.read().await;
    assert!(form["client_secret"] == "[REDACTED]");
    form.as_object_mut().unwrap().remove("client_secret");
    form["group_role_map"] = json!({"Design": "member"});
    settings.save(&form).await;
    assert!(settings.has_secret(Some("one")));
    let readback = settings.read().await;
    assert!(readback["client_secret"] == "[REDACTED]");
    assert_eq!(readback["group_role_map"], form["group_role_map"]);
}

#[tokio::test]
async fn saving_a_redacted_form_never_persists_the_placeholder() {
    let settings = Settings::new().await;
    let mut form = settings.read().await;
    form["enabled"] = json!(false);
    settings.save(&form).await;
    assert!(settings.has_secret(Some("one")));
}

#[tokio::test]
async fn an_owner_can_replace_or_clear_the_value_deliberately() {
    let settings = Settings::new().await;
    for clear in [Value::Null, json!("")] {
        let mut form = settings.read().await;
        form["client_secret"] = json!("two");
        settings.save(&form).await;
        assert!(settings.has_secret(Some("two")));
        assert!(settings.read().await["client_secret"] == "[REDACTED]");
        form["client_secret"] = clear;
        settings.save(&form).await;
        assert!(settings.has_secret(None));
        assert!(settings.read().await.get("client_secret").is_none());
    }
}

#[tokio::test]
async fn a_different_provider_or_application_never_inherits_a_secret() {
    for key in ["issuer_url", "client_id", "token_endpoint"] {
        let settings = Settings::new().await;
        let mut form = settings.read().await;
        form[key] = json!(format!("{}/changed", form[key].as_str().unwrap()));
        settings.save(&form).await;
        assert!(settings.has_secret(None), "changed {key}");
    }
}

#[tokio::test]
async fn a_failed_audit_write_leaves_the_working_config_unchanged() {
    let settings = Settings::new().await;
    let baseline = settings.read().await;
    settings
        .state
        .db
        .with_conn(|conn| {
            conn.execute_batch(
                "CREATE TEMP TRIGGER fail_audit BEFORE INSERT ON audit_log
             BEGIN SELECT RAISE(ABORT, 'test storage failure'); END;",
            )?;
            Ok(())
        })
        .unwrap();
    let mut form = baseline.clone();
    form["enabled"] = json!(false);
    let result = settings
        .client
        .put(&settings.url)
        .bearer_auth(&settings.owner)
        .json(&form)
        .send()
        .await
        .unwrap();
    assert!(result.status().is_server_error());
    assert!(settings.read().await == baseline);
    assert!(settings.has_secret(Some("one")));
}
