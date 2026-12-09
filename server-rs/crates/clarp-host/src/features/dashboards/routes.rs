//! The `/dashboards*` routes, and the running of a dashboard's commands.

use std::path::{Path, PathBuf};
use std::time::Duration;

use axum::body::Bytes;
use axum::extract::{Path as AxumPath, State};
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use clarp_dashboards::payload::{self, Ran};
use clarp_dashboards::{ActionRequest, INVALID_ID, discover, requested_id, store};
use serde_json::{Value, json};

use crate::edge::{ApiError, App};

/// The refusal of a bad id on the routes that change or read beside a dashboard.
const INVALID_ID_SHORT: &str = "invalid dashboard id";

pub(super) fn routes() -> Router<App> {
    Router::new()
        .route("/dashboards", get(list_dashboards))
        .route(
            "/dashboards/{id}",
            get(get_dashboard)
                .put(put_dashboard)
                .delete(delete_dashboard),
        )
        .route("/dashboards/{id}/action", post(run_action))
        .route("/dashboards/{id}/assets/{*path}", get(get_asset))
}

fn dashboards_root(app: &App) -> PathBuf {
    app.config.data_dir.join("dashboards")
}

/// Runs a dashboard's command under `sh -lc`, at most [`clarp_dashboards::COMMAND_TIMEOUT_SECS`].
async fn run_shell(command: &str, cwd: &Path, envs: &[(&str, String)]) -> Result<Ran, String> {
    let mut cmd = crate::child::asynchronous("sh");
    cmd.arg("-lc").arg(command).current_dir(cwd);
    for (k, v) in envs {
        cmd.env(k, v);
    }
    let within = Duration::from_secs(clarp_dashboards::COMMAND_TIMEOUT_SECS);
    let output = tokio::time::timeout(within, cmd.output())
        .await
        .map_err(|_| "dashboard command timed out after 15s".to_string())?
        .map_err(|e| format!("failed to run dashboard command: {e}"))?;
    let mut stdout = output.stdout;
    stdout.truncate(clarp_dashboards::MAX_OUTPUT_BYTES);
    let mut stderr = output.stderr;
    stderr.truncate(clarp_dashboards::MAX_STDERR_BYTES);
    Ok(Ran {
        stdout: String::from_utf8_lossy(&stdout).to_string(),
        stderr: String::from_utf8_lossy(&stderr).to_string(),
        ok: output.status.success(),
    })
}

/// `GET /dashboards` — list all custom dashboards served by this Host.
async fn list_dashboards(State(app): State<App>) -> Result<Json<Value>, ApiError> {
    let root = dashboards_root(&app);
    Ok(Json(payload::list(&root, &clarp_dashboards::discover_all(&root))))
}

/// `GET /dashboards/{id}` — load a custom dashboard's live payload (`spec` or `html`).
async fn get_dashboard(
    State(app): State<App>,
    AxumPath(id): AxumPath<String>,
) -> Result<Json<Value>, ApiError> {
    let id = requested_id(&id, INVALID_ID)?;
    let root = dashboards_root(&app);
    let Some(found) = clarp_dashboards::find_one(&root, &id) else {
        return Err(ApiError::new(StatusCode::NOT_FOUND, "dashboard not found"));
    };
    let ran = match found.manifest.command() {
        Some(cmd) => {
            let envs = [
                ("CLARP_DASHBOARD_ID", id.clone()),
                (
                    "CLARP_DATA_DIR",
                    app.config.data_dir.to_string_lossy().to_string(),
                ),
            ];
            Some(run_shell(cmd, &found.working_dir(&root), &envs).await)
        }
        None => None,
    };
    Ok(Json(payload::dashboard(&root, found, ran)))
}

/// `PUT /dashboards/{id}` — create or update a dashboard under `<data_dir>/dashboards/<id>/`.
async fn put_dashboard(
    State(app): State<App>,
    AxumPath(id): AxumPath<String>,
    body: Bytes,
) -> Result<Json<Value>, ApiError> {
    let id = requested_id(&id, INVALID_ID)?;
    let req = store::parse_upsert(&body)?;
    store::upsert(&dashboards_root(&app), &id, req)?;
    get_dashboard(State(app), AxumPath(id)).await
}

/// `DELETE /dashboards/{id}` — delete a custom dashboard.
async fn delete_dashboard(
    State(app): State<App>,
    AxumPath(id): AxumPath<String>,
) -> Result<Json<Value>, ApiError> {
    let id = requested_id(&id, INVALID_ID_SHORT)?;
    store::delete(&dashboards_root(&app), &id)?;
    Ok(Json(json!({ "ok": true, "id": id })))
}

/// `POST /dashboards/{id}/action` — invoke a dashboard's `action_command`.
async fn run_action(
    State(app): State<App>,
    AxumPath(id): AxumPath<String>,
    body: Bytes,
) -> Result<Json<Value>, ApiError> {
    let id = requested_id(&id, INVALID_ID_SHORT)?;
    let req: ActionRequest = serde_json::from_slice(&body)
        .map_err(|e| ApiError::new(StatusCode::BAD_REQUEST, format!("invalid JSON: {e}")))?;
    let root = dashboards_root(&app);
    let Some(found) = clarp_dashboards::find_one(&root, &id) else {
        return Err(ApiError::new(StatusCode::NOT_FOUND, "dashboard not found"));
    };
    let Some(cmd) = found.manifest.action_command() else {
        return Ok(Json(payload::acknowledged(&req)));
    };
    let payload_str = serde_json::to_string(&req.payload).unwrap_or_else(|_| "{}".to_string());
    let envs = [
        ("CLARP_DASHBOARD_ID", id),
        ("CLARP_ACTION", req.action.clone()),
        ("CLARP_PAYLOAD", payload_str),
        (
            "CLARP_DATA_DIR",
            app.config.data_dir.to_string_lossy().to_string(),
        ),
    ];
    match run_shell(cmd, &found.working_dir(&root), &envs).await {
        Ok(ran) => Ok(Json(payload::action(&req, ran))),
        Err(why) => Err(ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, why)),
    }
}

/// `GET /dashboards/{id}/assets/{*path}` — serve static files inside a directory dashboard.
async fn get_asset(
    State(app): State<App>,
    AxumPath((id, rel_path)): AxumPath<(String, String)>,
) -> Result<Response, ApiError> {
    let id = requested_id(&id, INVALID_ID_SHORT)?;
    let file = store::asset(&dashboards_root(&app), &id, &rel_path)?;
    let bytes = std::fs::read(&file)
        .map_err(|_| ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, "failed reading asset"))?;
    let mut response = (StatusCode::OK, bytes).into_response();
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static(discover::content_type_for(&file)),
    );
    Ok(response)
}
