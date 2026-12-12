use axum::body::{to_bytes, Body};
use http::Request;
use org_core::{canonical_json_bytes, create_test_user_and_token, AppState, OrgSigningKey, Role};
use serde_json::{json, Value};
use tower::ServiceExt;

#[tokio::test]
async fn explicit_discovery_flags_keep_legacy_signed_bytes() {
    let state = AppState::new_in_memory("profiles").unwrap();
    let (_, token) = create_test_user_and_token(
        &state,
        "owner@example.invalid",
        "Owner",
        Role::OrgOwner,
        &[],
        &[],
    )
    .unwrap();
    let app = org_server::build_app(state.clone());
    let old = json!({
        "id":"local", "label":"Local", "description":"", "default":false, "local_only":true
    });
    let mut off = old.clone();
    off["id"] = json!("legacy");
    off["supports_effort"] = json!(false);
    let on = json!({
        "id":"europe","label":"Europe","default":true,
        "supports_effort":true,"upstream_model":"private-model"
    });
    let policy = json!({"managed_mode":true,"allow_raw_models":false,"profiles":[old,off,on]});
    let request = Request::put("/v1/routing/org")
        .header("authorization", format!("Bearer {token}"))
        .header("content-type", "application/json")
        .body(Body::from(policy.to_string()))
        .unwrap();
    assert_eq!(app.clone().oneshot(request).await.unwrap().status(), 200);
    for (url, public) in [("/v1/bundle", false), ("/.well-known/pod-org.json", true)] {
        let mut request = Request::get(url);
        if !public {
            request = request.header("authorization", format!("Bearer {token}"));
        }
        let response = app
            .clone()
            .oneshot(request.body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(response.status(), 200);
        let bytes = to_bytes(response.into_body(), 64 * 1024).await.unwrap();
        let mut body: Value = serde_json::from_slice(&bytes).unwrap();
        let profiles = if public {
            assert!(!body.to_string().contains("private-model"));
            &body["routing_profiles"]
        } else {
            let signature = body.as_object_mut().unwrap().remove("signature").unwrap();
            assert!(OrgSigningKey::verify_b64(
                &state.signing_key.public_key_b64(),
                &canonical_json_bytes(&body),
                signature.as_str().unwrap()
            ));
            &body["routing"]["profiles"]
        };
        if public {
            let mut explicit = old.clone();
            explicit["supports_effort"] = json!(false);
            assert_eq!(profiles[0], explicit);
            assert_eq!(profiles[1], off);
        } else {
            assert_eq!(profiles[0], old);
            assert_eq!(profiles[1]["id"], "legacy");
            assert!(profiles[1].get("supports_effort").is_none());
        }
        assert_eq!(profiles[2]["supports_effort"], true);
    }
}
