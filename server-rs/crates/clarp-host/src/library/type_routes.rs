//! SOLID port trait and HTTP router for Custom User-Defined Artifact Types (`/artifact-types`).

use axum::body::Bytes;
use axum::extract::{Path as AxumPath, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use clarp_artifacts::custom_types::{
    ArtifactTypeSpec, MAX_SPEC_BYTES, is_valid_slug, project_create_form, starter_templates,
    validate_type_spec,
};
use futures_util::future::BoxFuture;
use serde_json::{Value, json};

use super::type_store::{self, StoredArtifactType};
use crate::edge::{ApiError, App};

/// Narrow SOLID port backing `/artifact-types` and `/artifact-types/{type_id}` CRUD.
///
/// Decouples HTTP contract handling, schema validation, and form projection from concrete
/// disk storage so routes can be contract-tested in memory with zero disk I/O.
pub trait ArtifactTypesPort: Clone + Send + Sync + 'static {
    fn list_artifact_types(&self) -> BoxFuture<'_, Result<Vec<StoredArtifactType>, ApiError>>;

    fn upsert_artifact_type(
        &self,
        spec: ArtifactTypeSpec,
    ) -> BoxFuture<'_, Result<(StoredArtifactType, bool), ApiError>>;

    fn get_artifact_type(
        &self,
        type_id: String,
    ) -> BoxFuture<'_, Result<Option<StoredArtifactType>, ApiError>>;

    fn delete_artifact_type(&self, type_id: String) -> BoxFuture<'_, Result<bool, ApiError>>;
}

impl ArtifactTypesPort for App {
    fn list_artifact_types(&self) -> BoxFuture<'_, Result<Vec<StoredArtifactType>, ApiError>> {
        let root = type_store::artifact_types_root(&self.config.data_dir);
        Box::pin(async move {
            tokio::task::spawn_blocking(move || type_store::list(&root))
                .await
                .map_err(|err| ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, err.to_string()))?
                .map_err(|err| ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, err))
        })
    }

    fn upsert_artifact_type(
        &self,
        spec: ArtifactTypeSpec,
    ) -> BoxFuture<'_, Result<(StoredArtifactType, bool), ApiError>> {
        let root = type_store::artifact_types_root(&self.config.data_dir);
        let now_ms = self.clock.now_ms();
        Box::pin(async move {
            tokio::task::spawn_blocking(move || type_store::upsert(&root, &spec, now_ms))
                .await
                .map_err(|err| ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, err.to_string()))?
                .map_err(|err| ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, err))
        })
    }

    fn get_artifact_type(
        &self,
        type_id: String,
    ) -> BoxFuture<'_, Result<Option<StoredArtifactType>, ApiError>> {
        let root = type_store::artifact_types_root(&self.config.data_dir);
        Box::pin(async move {
            tokio::task::spawn_blocking(move || type_store::get(&root, &type_id))
                .await
                .map_err(|err| ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, err.to_string()))?
                .map_err(|err| ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, err))
        })
    }

    fn delete_artifact_type(&self, type_id: String) -> BoxFuture<'_, Result<bool, ApiError>> {
        let root = type_store::artifact_types_root(&self.config.data_dir);
        Box::pin(async move {
            tokio::task::spawn_blocking(move || type_store::delete(&root, &type_id))
                .await
                .map_err(|err| ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, err.to_string()))?
                .map_err(|err| ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, err))
        })
    }
}

/// Generic SOLID router for `/artifact-types` and `/artifact-types/{type_id}`.
pub fn routes_for<P: ArtifactTypesPort>() -> Router<P> {
    Router::new()
        .route("/artifact-types", get(h_list::<P>).post(h_upsert::<P>))
        .route(
            "/artifact-types/{type_id}",
            get(h_get::<P>).delete(h_delete::<P>),
        )
}

fn wire_stored_type(stored: &StoredArtifactType) -> Value {
    json!({
        "type_id": stored.spec.type_id,
        "spec": stored.spec,
        "create_form": project_create_form(&stored.spec),
        "updated_at": stored.updated_at,
        "source": "custom",
    })
}

fn wire_starter_template(spec: &ArtifactTypeSpec) -> Value {
    json!({
        "type_id": spec.type_id,
        "spec": spec,
        "create_form": project_create_form(spec),
        "source": "starter",
    })
}

/// `GET /artifact-types` — list persisted custom artifact types and built-in starter templates.
async fn h_list<P: ArtifactTypesPort>(State(port): State<P>) -> Result<Json<Value>, ApiError> {
    let stored = port.list_artifact_types().await?;
    let artifact_types: Vec<Value> = stored.iter().map(wire_stored_type).collect();
    let starters: Vec<Value> = starter_templates()
        .iter()
        .map(wire_starter_template)
        .collect();
    Ok(Json(json!({
        "artifact_types": artifact_types,
        "starter_templates": starters,
        "count": stored.len(),
    })))
}

/// `POST /artifact-types` — validate and create or update a custom [`ArtifactTypeSpec`].
async fn h_upsert<P: ArtifactTypesPort>(
    State(port): State<P>,
    body: Bytes,
) -> Result<Response, ApiError> {
    if body.len() > MAX_SPEC_BYTES {
        return Err(ApiError::new(
            StatusCode::PAYLOAD_TOO_LARGE,
            "artifact type spec exceeds maximum size",
        ));
    }
    let spec: ArtifactTypeSpec = serde_json::from_slice(&body)
        .map_err(|err| ApiError::new(StatusCode::BAD_REQUEST, format!("invalid JSON: {err}")))?;

    if let Err(validation) = validate_type_spec(&spec) {
        return Ok((
            StatusCode::BAD_REQUEST,
            Json(json!({
                "error": "invalid artifact type spec",
                "violations": validation.violations,
            })),
        )
            .into_response());
    }

    let (stored, created) = port.upsert_artifact_type(spec).await?;
    let status = if created {
        StatusCode::CREATED
    } else {
        StatusCode::OK
    };
    let mut payload = wire_stored_type(&stored);
    if let Some(obj) = payload.as_object_mut() {
        obj.insert("created".into(), Value::Bool(created));
    }
    Ok((status, Json(payload)).into_response())
}

/// `GET /artifact-types/{type_id}` — fetch one persisted custom artifact type.
async fn h_get<P: ArtifactTypesPort>(
    State(port): State<P>,
    AxumPath(type_id): AxumPath<String>,
) -> Result<Json<Value>, ApiError> {
    if !is_valid_slug(&type_id) {
        return Err(ApiError::new(
            StatusCode::BAD_REQUEST,
            "invalid artifact type id",
        ));
    }
    let Some(stored) = port.get_artifact_type(type_id).await? else {
        return Err(ApiError::new(
            StatusCode::NOT_FOUND,
            "artifact type not found",
        ));
    };
    Ok(Json(wire_stored_type(&stored)))
}

/// `DELETE /artifact-types/{type_id}` — delete one persisted custom artifact type.
async fn h_delete<P: ArtifactTypesPort>(
    State(port): State<P>,
    AxumPath(type_id): AxumPath<String>,
) -> Result<Json<Value>, ApiError> {
    if !is_valid_slug(&type_id) {
        return Err(ApiError::new(
            StatusCode::BAD_REQUEST,
            "invalid artifact type id",
        ));
    }
    let removed = port.delete_artifact_type(type_id.clone()).await?;
    if !removed {
        return Err(ApiError::new(
            StatusCode::NOT_FOUND,
            "artifact type not found",
        ));
    }
    Ok(Json(json!({ "ok": true, "type_id": type_id })))
}
