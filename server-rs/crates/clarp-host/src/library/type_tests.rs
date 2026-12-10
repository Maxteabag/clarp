//! Zero-disk `tower::ServiceExt::oneshot` HTTP contract tests for `ArtifactTypesPort`
//! and atomic filesystem persistence tests for `type_store`.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use axum::Router;
use axum::body::Body;
use axum::http::{Method, Request, StatusCode};
use clarp_artifacts::custom_types::{
    ArtifactBlockSpec, ArtifactTypeSpec, MAX_SPEC_BYTES, STARTER_TEMPLATE_IDS, starter_template,
};
use futures_util::future::BoxFuture;
use serde_json::{Value, json};
use tower::ServiceExt as _;

use super::type_routes::{ArtifactTypesPort, routes_for};
use super::type_store::{self, StoredArtifactType};
use crate::edge::ApiError;

#[derive(Clone, Default)]
struct MockArtifactTypesPort {
    items: Arc<Mutex<BTreeMap<String, StoredArtifactType>>>,
    fail: bool,
    now_ms: i64,
}

impl ArtifactTypesPort for MockArtifactTypesPort {
    fn list_artifact_types(&self) -> BoxFuture<'_, Result<Vec<StoredArtifactType>, ApiError>> {
        let fail = self.fail;
        let items = self.items.clone();
        Box::pin(async move {
            if fail {
                return Err(ApiError::new(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "mock store offline",
                ));
            }
            let guard = items.lock().unwrap();
            Ok(guard.values().cloned().collect())
        })
    }

    fn upsert_artifact_type(
        &self,
        spec: ArtifactTypeSpec,
    ) -> BoxFuture<'_, Result<(StoredArtifactType, bool), ApiError>> {
        let fail = self.fail;
        let items = self.items.clone();
        let now_ms = self.now_ms;
        Box::pin(async move {
            if fail {
                return Err(ApiError::new(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "mock store write failure",
                ));
            }
            let mut guard = items.lock().unwrap();
            let created = !guard.contains_key(&spec.type_id);
            let stored = StoredArtifactType {
                spec: spec.clone(),
                updated_at: now_ms,
            };
            guard.insert(spec.type_id, stored.clone());
            Ok((stored, created))
        })
    }

    fn get_artifact_type(
        &self,
        type_id: String,
    ) -> BoxFuture<'_, Result<Option<StoredArtifactType>, ApiError>> {
        let fail = self.fail;
        let items = self.items.clone();
        Box::pin(async move {
            if fail {
                return Err(ApiError::new(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "mock store read failure",
                ));
            }
            let guard = items.lock().unwrap();
            Ok(guard.get(&type_id).cloned())
        })
    }

    fn delete_artifact_type(&self, type_id: String) -> BoxFuture<'_, Result<bool, ApiError>> {
        let fail = self.fail;
        let items = self.items.clone();
        Box::pin(async move {
            if fail {
                return Err(ApiError::new(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "mock store delete failure",
                ));
            }
            let mut guard = items.lock().unwrap();
            Ok(guard.remove(&type_id).is_some())
        })
    }
}

async fn send(router: &Router, method: Method, uri: &str, body: Option<String>) -> (StatusCode, Value) {
    let req_body = body.map_or_else(Body::empty, Body::from);
    let request = Request::builder()
        .method(method)
        .uri(uri)
        .body(req_body)
        .unwrap();
    let response = router.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let json_body = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    (status, json_body)
}

#[tokio::test]
async fn artifact_types_router_full_crud_and_form_projection_contract() {
    let mock = MockArtifactTypesPort {
        now_ms: 1_765_000_000_000,
        ..MockArtifactTypesPort::default()
    };
    let router = routes_for::<MockArtifactTypesPort>().with_state(mock);

    // 1. Empty store lists 0 custom types + 4 starter templates.
    let (status, listed) = send(&router, Method::GET, "/artifact-types", None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(listed["count"], 0);
    assert_eq!(listed["artifact_types"].as_array().unwrap().len(), 0);
    assert_eq!(
        listed["starter_templates"].as_array().unwrap().len(),
        STARTER_TEMPLATE_IDS.len()
    );

    // 2. POST creates a custom artifact type (201 Created) with create_form projection.
    let mut invoice = starter_template("invoice").unwrap();
    let body = serde_json::to_string(&invoice).unwrap();
    let (status, created) = send(&router, Method::POST, "/artifact-types", Some(body)).await;
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(created["type_id"], "invoice");
    assert_eq!(created["created"], true);
    assert_eq!(created["source"], "custom");
    assert_eq!(created["updated_at"], 1_765_000_000_000_i64);
    assert_eq!(created["create_form"]["title"], "New Invoice");

    // 3. GET /artifact-types/{type_id} returns the stored definition and form.
    let (status, fetched) = send(&router, Method::GET, "/artifact-types/invoice", None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(fetched["spec"]["name"], "Invoice");
    assert_eq!(fetched["create_form"]["type_id"], "invoice");

    // 4. POST with same type_id updates in place (200 OK, created = false).
    invoice.version = 2;
    invoice.name = "Client Invoice".into();
    let body = serde_json::to_string(&invoice).unwrap();
    let (status, updated) = send(&router, Method::POST, "/artifact-types", Some(body)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(updated["created"], false);
    assert_eq!(updated["spec"]["version"], 2);
    assert_eq!(updated["create_form"]["title"], "New Client Invoice");

    // 5. GET /artifact-types reflects updated custom type.
    let (status, listed) = send(&router, Method::GET, "/artifact-types", None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(listed["count"], 1);
    assert_eq!(listed["artifact_types"][0]["spec"]["version"], 2);

    // 6. DELETE removes the custom type and subsequent GET/DELETE return 404.
    let (status, deleted) = send(&router, Method::DELETE, "/artifact-types/invoice", None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(deleted, json!({ "ok": true, "type_id": "invoice" }));

    let (status, _) = send(&router, Method::GET, "/artifact-types/invoice", None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    let (status, _) = send(&router, Method::DELETE, "/artifact-types/invoice", None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn artifact_types_router_validates_specs_slugs_limits_and_propagates_errors() {
    let router = routes_for::<MockArtifactTypesPort>().with_state(MockArtifactTypesPort::default());

    // Malformed JSON -> 400.
    let (status, _) = send(
        &router,
        Method::POST,
        "/artifact-types",
        Some("not-json".into()),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    // Oversized body -> 413.
    let huge = " ".repeat(MAX_SPEC_BYTES + 1);
    let (status, _) = send(&router, Method::POST, "/artifact-types", Some(huge)).await;
    assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);

    // Semantically invalid spec (reserved type_id + unknown {{token}}) -> 400 with violations.
    let mut bad = starter_template("workout_log").unwrap();
    bad.type_id = "decision".into();
    bad.card_layout.push(ArtifactBlockSpec::TemplateText {
        template: "{{nonexistent_metric}}".into(),
        tone: None,
    });
    let (status, err_body) = send(
        &router,
        Method::POST,
        "/artifact-types",
        Some(serde_json::to_string(&bad).unwrap()),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(err_body["error"], "invalid artifact type spec");
    let codes: Vec<&str> = err_body["violations"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|v| v["code"].as_str())
        .collect();
    assert!(codes.contains(&"reserved_type_id"));
    assert!(codes.contains(&"unknown_template_token"));

    // Invalid slugs on GET/DELETE -> 400.
    let (status, _) = send(&router, Method::GET, "/artifact-types/BAD!ID", None).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let (status, _) = send(&router, Method::DELETE, "/artifact-types/BAD!ID", None).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    // Port backend errors propagate as 500 without panicking.
    let failing = routes_for::<MockArtifactTypesPort>().with_state(MockArtifactTypesPort {
        fail: true,
        ..MockArtifactTypesPort::default()
    });
    let (status, _) = send(&failing, Method::GET, "/artifact-types", None).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    let (status, _) = send(&failing, Method::GET, "/artifact-types/invoice", None).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    let (status, _) = send(&failing, Method::DELETE, "/artifact-types/invoice", None).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
}

#[test]
fn type_store_persists_lists_overwrites_and_deletes_atomically() {
    let root = std::env::temp_dir().join(format!(
        "clarp-artifact-type-store-test-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&root);

    assert!(type_store::list(&root).unwrap().is_empty());
    assert!(type_store::get(&root, "invoice").unwrap().is_none());

    let mut inv = starter_template("invoice").unwrap();
    let pr = starter_template("pr_review").unwrap();

    let (stored_pr, created_pr) = type_store::upsert(&root, &pr, 1000).unwrap();
    assert!(created_pr);
    assert_eq!(stored_pr.spec.type_id, "pr_review");

    let (_, created_inv) = type_store::upsert(&root, &inv, 2000).unwrap();
    assert!(created_inv);

    // Deterministic sorted order: invoice before pr_review.
    let listed = type_store::list(&root).unwrap();
    let ids: Vec<&str> = listed.iter().map(|s| s.spec.type_id.as_str()).collect();
    assert_eq!(ids, vec!["invoice", "pr_review"]);

    // Overwrite updates in place.
    inv.version = 3;
    let (_, created_again) = type_store::upsert(&root, &inv, 3000).unwrap();
    assert!(!created_again);
    assert_eq!(type_store::get(&root, "invoice").unwrap().unwrap().spec.version, 3);

    // Delete removes cleanly.
    assert!(type_store::delete(&root, "invoice").unwrap());
    assert!(!type_store::delete(&root, "invoice").unwrap());
    assert!(type_store::get(&root, "invoice").unwrap().is_none());

    let _ = std::fs::remove_dir_all(&root);
}
