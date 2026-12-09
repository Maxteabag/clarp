//! The files agents publish, as the Host serves them.
//!
//! The rules are in [`clarp_kernel::media`]. An agent's tool sends a file's bytes as they
//! are, with what the file is called in the headers. The Host reads what it is, keeps the
//! bytes under a name made of what they are, and writes the record into the log of the
//! agent it was published for, in that order: a record never names bytes that are not
//! there. The routes answer as the Python Host's do (`server/lib/routes/media.py` and
//! `_handle_media_content` in `server.py`): the same statuses, the same words, the same
//! headers on a file that is fetched.
//!
//! Publishing has two doors with one handler behind them: `/media`, which the
//! administrator's token opens, and `/tools/media`, which the token a turn was given for
//! its agent's tools opens too.
//!
//! A file that moves here with its agent keeps the id it had on the Host it came from
//! (`X-Asset-Id`, with `X-Created-At`): the agent's conversation names it by that id. Only
//! the administrator says so, and the same file under the same id is taken once, however
//! often it comes.

use std::sync::Arc;
use std::time::Duration;

use axum::body::Bytes;
use axum::extract::{Extension, Query, Request, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::routing::{get, post};
use axum::{Json, Router};
use clarp_kernel::gallery::Image;
use clarp_kernel::media::{self, Asset};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::edge::{ApiError, App, Principal};
use crate::fleet::Member;
use crate::ids;
use crate::media_manage::{self, Denied};

/// How much of a file is read and sent at a time: what a response holds in memory, however
/// large the file is.
const CHUNK: usize = 512 * 1024;
/// Bounded read-ahead depth for single-fd media streaming (3 x 512 KB = 1.5 MiB max per stream).
const STREAM_CHANNEL_CAP: usize = 3;
/// Maximum number of immutable asset metadata entries kept in RAM.
const META_CACHE_MAX_ENTRIES: usize = 256;
/// Maximum number of blob head/tail slab entries kept in RAM.
const SLAB_CACHE_MAX_ENTRIES: usize = 512;
/// Hard byte cap for the hot head/tail media slab cache (16 MiB).
const SLAB_CACHE_MAX_BYTES: usize = 8 * 1024 * 1024;
/// Prefix bytes cached per hot blob (covers whole thumbnails/images and faststart MP4 headers).
const HEAD_SLAB_BYTES: usize = 256 * 1024;
/// Suffix bytes cached per hot large blob (covers trailing MP4/MOV `moov` atoms).
const TAIL_SLAB_BYTES: usize = 128 * 1024;
/// Published media assets are content-addressed and immutable (a deletion returns 410).
const IMMUTABLE_CACHE: &str = "private, max-age=31536000, immutable";
/// Bound `ffprobe` execution so corrupt media never stalls artifact creation.
const PROBE_TIMEOUT: Duration = Duration::from_secs(5);
/// Maximum boxes walked per ISO-BMFF level to bound work on corrupt inputs.
const ISO_MAX_BOXES: usize = 64;
/// Initial bytes read from the start of a `moov` box when searching for `mvhd`.
const MOOV_HEAD_READ: usize = 64 * 1024;


mod cache;
mod probe;
mod serve;
#[cfg(test)]
mod tests;

pub(crate) use cache::on_media_deleted;
use cache::{hex_lower, warm_published_slabs};
pub(crate) use probe::{probe_duration_ms, probe_local_video_duration_ms};
pub(crate) use serve::{if_none_match, send_kept_async};
use serve::{content, no_id};

pub fn routes() -> Router<App> {
    Router::new()
        .route("/media", get(list).post(publish))
        .route("/tools/media", post(publish))
        .route("/media/", get(no_id))
        .route("/media/deleted", get(media_manage::deleted))
        .route("/media/delete", post(media_manage::delete_batch))
        .route(
            "/media/{*asset_id}",
            get(content)
                .delete(media_manage::delete)
                .post(media_manage::favorite),
        )
}

/// A header's value as text, without the space around it. Bytes that are no plain signs
/// are read one for one, as the Python Host reads a header.
pub(crate) fn header_text(headers: &HeaderMap, name: &str) -> String {
    let value = headers.get(name).map(HeaderValue::as_bytes).unwrap_or(b"");
    let text: String = value.iter().map(|byte| char::from(*byte)).collect();
    text.trim().to_string()
}

fn bad(why: &str) -> ApiError {
    ApiError::new(StatusCode::BAD_REQUEST, why)
}

/// `POST /media`: an agent publishes a file. The body is the file; `X-Session` says whose
/// it is, `X-File-Name` and `X-Caption` what it is called (written with `%XX`),
/// `Content-Type` what it is declared as.
async fn publish(
    State(app): State<App>,
    Extension(principal): Extension<Principal>,
    request: Request,
) -> Result<Json<Value>, Denied> {
    let (parts, body) = request.into_parts();
    let headers = &parts.headers;
    // A file that comes with an agent that moves here says which id it had, and whether it
    // only comes along because the agent names it: a file the Host it was on does not say
    // is the agent's own.
    let (moved_id, moved_at) = (
        header_text(headers, "x-asset-id"),
        header_text(headers, "x-created-at"),
    );
    let named_only = !moved_id.is_empty() && header_text(headers, "x-named-only") == "1";
    if !moved_id.is_empty() {
        if principal != Principal::Administrator {
            return Err(ApiError::new(
                StatusCode::FORBIDDEN,
                "only the administrator says which id a file has",
            )
            .into());
        }
        let plain = |byte: u8| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-';
        if moved_id.len() > 180 || !moved_id.bytes().all(plain) {
            return Err(bad("bad asset id").into());
        }
    }
    // How long the file is has to be said before it is read, and within what is taken.
    let length = header_text(headers, "content-length")
        .parse::<usize>()
        .ok()
        .filter(|length| (1..=media::MAX_BYTES).contains(length))
        .ok_or_else(|| bad("bad size"))?;
    let blob = axum::body::to_bytes(body, length)
        .await
        .ok()
        .filter(|blob| blob.len() == length)
        .ok_or_else(|| bad("incomplete body"))?;

    let session = header_text(headers, "x-session");
    if session.is_empty() {
        return Err(bad("session required").into());
    }
    let name = media::unquoted(&header_text(headers, "x-file-name"));
    let caption = media::unquoted(&header_text(headers, "x-caption"));
    let created_by = header_text(headers, "x-created-by");
    let member = app
        .member(&session)
        .ok_or_else(|| ApiError::new(StatusCode::NOT_FOUND, "unknown session"))?;
    let row = store_asset(
        &app,
        &member,
        blob,
        &name,
        &header_text(headers, "content-type"),
        &caption,
        &created_by,
        &moved_id,
        &moved_at,
        named_only,
    )
    .await?;
    Ok(Json(answered(
        row.row(media_manage::used_as(&app.fleet.directory(), &row)),
    )))
}

/// Stores raw media bytes for `member` through the Host's gallery store and agent media journal.
pub(crate) async fn store_bytes(
    app: &App,
    member: &Member,
    blob: Bytes,
    name: &str,
    content_type: &str,
    caption: &str,
    created_by: &str,
) -> Result<Image, Denied> {
    store_asset(
        app,
        member,
        blob,
        name,
        content_type,
        caption,
        created_by,
        "",
        "",
        false,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn store_asset(
    app: &App,
    member: &Member,
    blob: Bytes,
    name: &str,
    content_type: &str,
    caption: &str,
    created_by: &str,
    moved_id: &str,
    moved_at: &str,
    named_only: bool,
) -> Result<Image, Denied> {
    let reading = media::read(&blob, name, content_type).map_err(|refused| bad(refused.words()))?;

    let (sha256, blob) = tokio::task::spawn_blocking(move || {
        let digest = hex_lower(&Sha256::digest(&blob));
        (digest, blob)
    })
    .await
    .map_err(|_| {
        ApiError::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            "the file could not be kept",
        )
    })?;
    // Imported files still use the agent's historical idempotency rule.
    let existing = member.agent.view();
    let known = (!moved_id.is_empty())
        .then(|| existing.books.media.get(moved_id))
        .flatten()
        .filter(|asset| named_only || !asset.named_only)
        .cloned();
    let asset = Asset {
        asset_id: if moved_id.is_empty() {
            format!("asset_{}", ids::secret(18).replace('-', "_"))
        } else {
            moved_id.to_owned()
        },
        session: member.record.session.clone(),
        source_name: reading.name,
        sha256,
        extension: reading.extension,
        mime_type: reading.mime,
        bytes: blob.len() as u64,
        width: reading.width,
        height: reading.height,
        caption: media::kept_caption(caption),
        created_by: media::kept_publisher(created_by),
        created_at: moved_at
            .parse::<i64>()
            .ok()
            .filter(|at| *at > 0)
            .unwrap_or_else(|| app.clock.now_ms()),
        named_only,
    };
    if known
        .as_ref()
        .is_some_and(|known| known.sha256 != asset.sha256)
    {
        return Err(media_manage::error(
            &asset.asset_id,
            crate::gallery::Failure::Taken,
        ));
    }
    let asset = known.unwrap_or(asset);
    let image = Image::new(asset.clone(), member.record.agent_id.clone());
    let blob_for_cache = blob.clone();
    let kept = media_manage::publish(app, image, blob)
        .await
        .map_err(|why| media_manage::error(&asset.asset_id, why))?;
    warm_published_slabs(&app.hub, kept.asset.blob(), &blob_for_cache);
    drop(blob_for_cache);
    media_manage::journal(app, member, asset.clone())
        .await
        .map_err(ApiError::from)?;
    Ok(Image { asset, ..kept })
}

/// What publishing is answered with: the row twice, as the Python Host answers, under
/// `asset` and field for field beside it.
fn answered(row: Value) -> Value {
    let mut answer = json!({ "ok": true, "asset": row });
    if let (Some(answer), Some(fields)) = (answer.as_object_mut(), row.as_object()) {
        answer.extend(fields.clone());
    }
    answer
}

#[derive(Debug, Deserialize)]
struct ListQuery {
    session: Option<String>,
    limit: Option<String>,
    #[serde(default)]
    before: String,
    #[serde(default)]
    favorites: String,
}

async fn list(
    State(app): State<App>,
    Query(query): Query<ListQuery>,
) -> Result<Json<Value>, Denied> {
    let session = query.session.unwrap_or_default().trim().to_owned();
    let limit = media::page_size(query.limit.as_deref());
    let favorites = matches!(query.favorites.trim(), "1" | "true");
    let directory = app.fleet.directory();
    app.gallery
        .ask(move |store| {
            let page = store
                .index
                .page(&session, favorites, &query.before, limit)?;
            let assets: Vec<_> = page
                .rows
                .into_iter()
                .map(|image| image.row(media_manage::used_as(&directory, image)))
                .collect();
            Ok(json!({
                "session": session, "assets": assets, "next_before": page.next_before,
                "total": page.total, "favorites_total": page.favorites_total
            }))
        })
        .await
        .map(Json)
        .map_err(|why| media_manage::error("", why))
}

/// The published file with this id, whichever agent published it.
/// What the agents of this Host have under an id: the agent that published the file, and
/// each agent that brought it along because it names it.
pub(crate) fn kept_under(app: &App, asset_id: &str) -> Vec<Asset> {
    let directory = app.fleet.directory();
    let of = |member: &Arc<Member>| member.agent.view().books.media.get(asset_id).cloned();
    directory.members.iter().filter_map(of).collect()
}

