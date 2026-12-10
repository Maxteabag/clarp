//! The `/dashboards*` routes, and the running of a dashboard's commands.

use std::path::{Path, PathBuf};
use std::time::Duration;

use axum::body::Bytes;
use axum::extract::{Extension, Path as AxumPath, State};
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use clarp_dashboards::payload::{self, Ran};
use clarp_dashboards::{ActionRequest, INVALID_ID, UpsertRequest, discover, requested_id, store};
use futures_util::future::BoxFuture;
use serde_json::{Value, json};

use crate::edge::{ApiError, App, Presented};

/// The refusal of a bad id on the routes that change or read beside a dashboard.
const INVALID_ID_SHORT: &str = "invalid dashboard id";

/// Narrow SOLID port inverting the `/dashboards*` HTTP router from concrete Host storage
/// and shell execution so routes can be tested in-memory with zero disk I/O.
pub(crate) trait DashboardsPort: Clone + Send + Sync + 'static {
    fn list_dashboards(&self) -> BoxFuture<'_, Result<Value, ApiError>>;
    fn get_dashboard(&self, id: String) -> BoxFuture<'_, Result<Value, ApiError>>;
    fn put_dashboard(
        &self,
        id: String,
        req: UpsertRequest,
    ) -> BoxFuture<'_, Result<Value, ApiError>>;
    fn delete_dashboard(&self, id: String) -> BoxFuture<'_, Result<(), ApiError>>;
    fn run_action(&self, id: String, req: ActionRequest) -> BoxFuture<'_, Result<Value, ApiError>>;
    fn read_asset(
        &self,
        id: String,
        rel_path: String,
    ) -> BoxFuture<'_, Result<(Vec<u8>, &'static str), ApiError>>;
}

pub(crate) fn routes_for<P: DashboardsPort>() -> Router<P> {
    Router::new()
        .route("/dashboards", get(list_dashboards::<P>))
        .route(
            "/dashboards/{id}",
            get(get_dashboard::<P>)
                .put(put_dashboard::<P>)
                .delete(delete_dashboard::<P>),
        )
        .route("/dashboards/{id}/action", post(run_action::<P>))
        .route("/dashboards/{id}/assets/{*path}", get(get_asset::<P>))
}

pub(super) fn routes() -> Router<App> {
    routes_for::<App>()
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

async fn load_dashboard_host(app: &App, id: String) -> Result<Value, ApiError> {
    let root = dashboards_root(app);
    let Some(found) = clarp_dashboards::find_one(&root, &id) else {
        return Err(ApiError::new(StatusCode::NOT_FOUND, "dashboard not found"));
    };
    let ran = match found.manifest.command() {
        Some(cmd) => {
            let envs = [
                ("CLARP_DASHBOARD_ID", id),
                (
                    "CLARP_DATA_DIR",
                    app.config.data_dir.to_string_lossy().to_string(),
                ),
            ];
            Some(run_shell(cmd, &found.working_dir(&root), &envs).await)
        }
        None => None,
    };
    Ok(payload::dashboard(&root, found, ran))
}

impl DashboardsPort for App {
    fn list_dashboards(&self) -> BoxFuture<'_, Result<Value, ApiError>> {
        Box::pin(async move {
            let root = dashboards_root(self);
            Ok(payload::list(&root, &clarp_dashboards::discover_all(&root)))
        })
    }

    fn get_dashboard(&self, id: String) -> BoxFuture<'_, Result<Value, ApiError>> {
        Box::pin(load_dashboard_host(self, id))
    }

    fn put_dashboard(
        &self,
        id: String,
        req: UpsertRequest,
    ) -> BoxFuture<'_, Result<Value, ApiError>> {
        Box::pin(async move {
            store::upsert(&dashboards_root(self), &id, req)?;
            load_dashboard_host(self, id).await
        })
    }

    fn delete_dashboard(&self, id: String) -> BoxFuture<'_, Result<(), ApiError>> {
        Box::pin(async move {
            store::delete(&dashboards_root(self), &id)?;
            Ok(())
        })
    }

    fn run_action(&self, id: String, req: ActionRequest) -> BoxFuture<'_, Result<Value, ApiError>> {
        Box::pin(async move {
            let root = dashboards_root(self);
            let Some(found) = clarp_dashboards::find_one(&root, &id) else {
                return Err(ApiError::new(StatusCode::NOT_FOUND, "dashboard not found"));
            };
            let Some(cmd) = found.manifest.action_command() else {
                return Ok(payload::acknowledged(&req));
            };
            let payload_str =
                serde_json::to_string(&req.payload).unwrap_or_else(|_| "{}".to_string());
            let envs = [
                ("CLARP_DASHBOARD_ID", id),
                ("CLARP_ACTION", req.action.clone()),
                ("CLARP_PAYLOAD", payload_str),
                (
                    "CLARP_DATA_DIR",
                    self.config.data_dir.to_string_lossy().to_string(),
                ),
            ];
            match run_shell(cmd, &found.working_dir(&root), &envs).await {
                Ok(ran) => Ok(payload::action(&req, ran)),
                Err(why) => Err(ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, why)),
            }
        })
    }

    fn read_asset(
        &self,
        id: String,
        rel_path: String,
    ) -> BoxFuture<'_, Result<(Vec<u8>, &'static str), ApiError>> {
        Box::pin(async move {
            let file = store::asset(&dashboards_root(self), &id, &rel_path)?;
            let bytes = std::fs::read(&file).map_err(|_| {
                ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, "failed reading asset")
            })?;
            Ok((bytes, discover::content_type_for(&file)))
        })
    }
}

/// `GET /dashboards` — list all custom dashboards served by this Host.
async fn list_dashboards<P: DashboardsPort>(State(port): State<P>) -> Result<Json<Value>, ApiError> {
    port.list_dashboards().await.map(Json)
}

/// `GET /dashboards/{id}` — load a custom dashboard's live payload (`spec` or `html`).
async fn get_dashboard<P: DashboardsPort>(
    State(port): State<P>,
    AxumPath(id): AxumPath<String>,
) -> Result<Json<Value>, ApiError> {
    let id = requested_id(&id, INVALID_ID)?;
    port.get_dashboard(id).await.map(Json)
}

/// `PUT /dashboards/{id}` — create or update a dashboard under `<data_dir>/dashboards/<id>/`.
async fn put_dashboard<P: DashboardsPort>(
    State(port): State<P>,
    AxumPath(id): AxumPath<String>,
    body: Bytes,
) -> Result<Json<Value>, ApiError> {
    let id = requested_id(&id, INVALID_ID)?;
    let req = store::parse_upsert(&body)?;
    port.put_dashboard(id, req).await.map(Json)
}

/// `DELETE /dashboards/{id}` — delete a custom dashboard.
async fn delete_dashboard<P: DashboardsPort>(
    State(port): State<P>,
    AxumPath(id): AxumPath<String>,
) -> Result<Json<Value>, ApiError> {
    let id = requested_id(&id, INVALID_ID_SHORT)?;
    port.delete_dashboard(id.clone()).await?;
    Ok(Json(json!({ "ok": true, "id": id })))
}

/// `POST /dashboards/{id}/action` — invoke a dashboard's `action_command`.
async fn run_action<P: DashboardsPort>(
    State(port): State<P>,
    AxumPath(id): AxumPath<String>,
    body: Bytes,
) -> Result<Json<Value>, ApiError> {
    let id = requested_id(&id, INVALID_ID_SHORT)?;
    let req: ActionRequest = serde_json::from_slice(&body)
        .map_err(|e| ApiError::new(StatusCode::BAD_REQUEST, format!("invalid JSON: {e}")))?;
    port.run_action(id, req).await.map(Json)
}

/// `GET /dashboards/{id}/assets/{*path}` — serve static files inside a directory dashboard
/// with strict sandboxing headers so uploaded HTML/SVG/JS never executes with Host origin
/// privileges.
async fn get_asset<P: DashboardsPort>(
    State(port): State<P>,
    AxumPath((id, rel_path)): AxumPath<(String, String)>,
    presented: Option<Extension<Presented>>,
) -> Result<Response, ApiError> {
    if matches!(presented, Some(Extension(Presented::Address))) {
        return Err(ApiError::new(
            StatusCode::FORBIDDEN,
            "send the credential in a header or cookie, not the URL",
        ));
    }
    let id = requested_id(&id, INVALID_ID_SHORT)?;
    let (bytes, content_type) = port.read_asset(id, rel_path).await?;
    let mut response = (StatusCode::OK, bytes).into_response();
    let headers = response.headers_mut();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static(content_type),
    );
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    headers.insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("no-referrer"),
    );
    headers.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static("sandbox; default-src 'none'"),
    );
    Ok(response)
}
