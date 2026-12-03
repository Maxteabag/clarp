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

use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use axum::body::{Body, Bytes};
use axum::extract::{Extension, Path, Query, Request, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use clarp_kernel::gallery::{Image, Refusal};
use clarp_kernel::media::{self, Asset, Part};
use clarp_ports::blobs::Blobs;
use futures_util::stream;
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::edge::{ApiError, App, Principal};
use crate::fleet::Member;
use crate::ids;
use crate::media_manage::{self, Denied};

/// How much of a file is read and sent at a time: what a response holds in memory, however
/// large the file is.
const CHUNK: usize = 256 * 1024;
/// Published media assets are content-addressed and immutable (a deletion returns 410).
const IMMUTABLE_CACHE: &str = "private, max-age=31536000, immutable";
/// Bound `ffprobe` execution so corrupt media never stalls artifact creation.
const PROBE_TIMEOUT: Duration = Duration::from_secs(5);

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
        let digest = Sha256::digest(&blob)
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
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
    let kept = media_manage::publish(app, image, blob)
        .await
        .map_err(|why| media_manage::error(&asset.asset_id, why))?;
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

fn not_found() -> Response {
    ApiError::plain(StatusCode::NOT_FOUND, "not found").into_response()
}

async fn no_id() -> Response {
    ApiError::plain(StatusCode::BAD_REQUEST, "bad asset id").into_response()
}

/// What a browser may do with a file an agent made: show it as what the Host says it is,
/// and run nothing in it.
fn guarded(mut response: Response) -> Response {
    let headers = response.headers_mut();
    headers.insert(header::ACCEPT_RANGES, HeaderValue::from_static("bytes"));
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    headers.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static("sandbox; default-src 'none'"),
    );
    response
}

/// Whether an `If-None-Match` header matches this asset's ETag (strong or weak, or `*`).
pub(crate) fn if_none_match(headers: &HeaderMap, sha256: &str) -> bool {
    if sha256.is_empty() {
        return false;
    }
    headers
        .get_all(header::IF_NONE_MATCH)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|text| text.split(','))
        .map(str::trim)
        .any(|candidate| {
            let candidate = candidate.strip_prefix("W/").unwrap_or(candidate);
            candidate == "*" || candidate.trim_matches('"') == sha256
        })
}

/// `GET /media/<id>`: the file's bytes, or the part of them a `Range` header asks for. A
/// player asks for a recording in parts.
async fn content(
    State(app): State<App>,
    Path(asset_id): Path<String>,
    headers: HeaderMap,
) -> Response {
    let asset_id = asset_id.trim_matches('/');
    if asset_id.is_empty() || asset_id.contains('/') {
        return no_id().await;
    }
    let id = asset_id.to_owned();
    let key = id.clone();
    let target = match app
        .gallery
        .ask(move |store| store.stream_target(&key))
        .await
    {
        Ok(found) => found,
        Err(crate::gallery::Failure::Refused(Refusal::Unknown)) => return not_found(),
        Err(why) => return media_manage::error(&id, why).into_response(),
    };
    let sha256 = target.image.asset.sha256.clone();
    let etag = (!sha256.is_empty()).then(|| format!("\"{sha256}\""));
    if if_none_match(&headers, &sha256) {
        let mut response = StatusCode::NOT_MODIFIED.into_response();
        if let Some(tag) = etag.as_deref().and_then(|v| HeaderValue::from_str(v).ok()) {
            response.headers_mut().insert(header::ETAG, tag);
        }
        response.headers_mut().insert(
            header::CACHE_CONTROL,
            HeaderValue::from_static(IMMUTABLE_CACHE),
        );
        return guarded(response);
    }
    let total = target.total;
    let (status, first, last) = match media::byte_range(&header_text(&headers, "range"), total) {
        Part::Missing => {
            let range = format!("bytes */{total}");
            let said = [
                (header::CONTENT_TYPE, "text/plain".to_string()),
                (header::CONTENT_RANGE, range),
            ];
            return guarded((StatusCode::RANGE_NOT_SATISFIABLE, said).into_response());
        }
        Part::Whole => (StatusCode::OK, 0, total.saturating_sub(1)),
        Part::Bytes { first, last } => (StatusCode::PARTIAL_CONTENT, first, last),
    };
    let length = if total == 0 { 0 } else { last - first + 1 };
    let mut said = vec![
        (header::CONTENT_TYPE, target.image.asset.mime_type.clone()),
        (header::CONTENT_LENGTH, length.to_string()),
        (header::CACHE_CONTROL, IMMUTABLE_CACHE.to_string()),
    ];
    if let Some(tag) = etag {
        said.push((header::ETAG, tag));
    }
    if status == StatusCode::PARTIAL_CONTENT {
        let range = format!("bytes {first}-{last}/{total}");
        said.push((header::CONTENT_RANGE, range));
    }
    let mut response = Response::new(stream_parts(target, id, first, length));
    *response.status_mut() = status;
    for (name, value) in said {
        if let Ok(value) = HeaderValue::from_str(&value) {
            response.headers_mut().insert(name, value);
        }
    }
    guarded(response)
}

/// Stream media bytes directly from `blobs` on the blocking pool so concurrent video/audio
/// streams and poster fetches never serialize on the single gallery writer thread.
fn stream_parts(target: crate::gallery::StreamTarget, id: String, first: u64, length: u64) -> Body {
    let crate::gallery::StreamTarget {
        blob,
        blobs,
        tombstones,
        generation,
        ..
    } = target;
    let parts = stream::unfold((first, length), move |(offset, remaining)| {
        let blobs = blobs.clone();
        let blob = blob.clone();
        let tombstones = tombstones.clone();
        let id = id.clone();
        async move {
            if remaining == 0 {
                return None;
            }
            if tombstones.is_removed(&id, generation) {
                return Some((
                    Err(std::io::Error::other(Refusal::Removed(0).words())),
                    (offset, 0),
                ));
            }
            let most = usize::try_from(remaining).map_or(CHUNK, |left| left.min(CHUNK));
            let read = tokio::task::spawn_blocking(move || blobs.read(&blob, offset, most)).await;
            match read {
                Ok(Ok(bytes)) if !bytes.is_empty() => {
                    let sent = bytes.len() as u64;
                    Some((Ok(Bytes::from(bytes)), (offset + sent, remaining - sent)))
                }
                Ok(Ok(_)) => Some((Err(std::io::Error::other("incomplete media")), (offset, 0))),
                Ok(Err(why)) => Some((Err(std::io::Error::other(why.to_string())), (offset, 0))),
                Err(_) => Some((
                    Err(std::io::Error::other("media read cancelled")),
                    (offset, 0),
                )),
            }
        }
    });
    Body::from_stream(parts)
}

/// Best-effort server-side duration probe for audio/video artifacts.
/// Prefers lightweight `ffprobe` on the on-disk blob file when installed, with a small
/// pure-Rust WAV header fallback. Never fails artifact creation.
pub(crate) async fn probe_duration_ms(app: &App, asset: &Asset) -> Option<i64> {
    let blob = asset.blob();
    let disk_path = (blob.len() >= 2)
        .then(|| {
            app.config
                .data_dir
                .join("media")
                .join(&blob[..2])
                .join(&blob)
        })
        .filter(|path| path.is_file());
    if let Some(path) = disk_path
        && let Some(ms) = probe_with_ffprobe(&path).await
    {
        return Some(ms);
    }
    let blobs = app.blobs.clone();
    tokio::task::spawn_blocking(move || {
        let total = blobs.len(&blob).ok()??;
        let head = blobs.read(&blob, 0, 64 * 1024).ok()?;
        wav_duration_ms(&head, total)
    })
    .await
    .ok()
    .flatten()
}

async fn probe_with_ffprobe(path: &std::path::Path) -> Option<i64> {
    let mut cmd = tokio::process::Command::new("ffprobe");
    cmd.args([
        "-v",
        "error",
        "-show_entries",
        "format=duration",
        "-of",
        "default=noprint_wrappers=1:nokey=1",
        "--",
    ])
    .arg(path)
    .stdin(Stdio::null())
    .stdout(Stdio::piped())
    .stderr(Stdio::null())
    .kill_on_drop(true);
    let output = tokio::time::timeout(PROBE_TIMEOUT, cmd.output())
        .await
        .ok()?
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let text = std::str::from_utf8(&output.stdout).ok()?;
    parse_ffprobe_duration_ms(text)
}

fn parse_ffprobe_duration_ms(output: &str) -> Option<i64> {
    let line = output.lines().map(str::trim).find(|l| !l.is_empty())?;
    let seconds: f64 = line.parse().ok()?;
    if !seconds.is_finite() || seconds <= 0.0 {
        return None;
    }
    let ms = (seconds * 1000.0).round();
    if !ms.is_finite() || ms < 1.0 || ms > (i64::MAX as f64) {
        return None;
    }
    Some(ms as i64)
}

/// Minimal RIFF/WAVE duration reader (`fmt ` byte_rate + `data` chunk length).
fn wav_duration_ms(head: &[u8], total_len: u64) -> Option<i64> {
    if head.len() < 12 || &head[0..4] != b"RIFF" || &head[8..12] != b"WAVE" {
        return None;
    }
    let mut offset = 12usize;
    let mut byte_rate: Option<u32> = None;
    let mut data_bytes: Option<u64> = None;
    while offset + 8 <= head.len() {
        let id = &head[offset..offset + 4];
        let size = u32::from_le_bytes(head[offset + 4..offset + 8].try_into().ok()?);
        let chunk_start = offset + 8;
        if id == b"fmt " && size >= 16 && chunk_start + 12 <= head.len() {
            let rate = u32::from_le_bytes(head[chunk_start + 8..chunk_start + 12].try_into().ok()?);
            if rate > 0 {
                byte_rate = Some(rate);
            }
        } else if id == b"data" {
            let remaining = total_len.saturating_sub(chunk_start as u64);
            let declared = u64::from(size);
            data_bytes = Some(if declared > 0 && declared <= remaining {
                declared
            } else {
                remaining
            });
            break;
        }
        let step = (size as usize).checked_add(size as usize & 1)?;
        offset = chunk_start.checked_add(step)?;
    }
    let (rate, bytes) = (u64::from(byte_rate?), data_bytes?);
    if bytes == 0 {
        return None;
    }
    let ms = bytes.saturating_mul(1000).saturating_add(rate / 2) / rate;
    i64::try_from(ms.max(1)).ok()
}

enum KeptRead {
    Missing,
    NotModified,
    RangeInvalid(u64),
    Inline {
        status: StatusCode,
        kind: String,
        total: u64,
        first: u64,
        bytes: Bytes,
    },
    Stream {
        status: StatusCode,
        kind: String,
        total: u64,
        first: u64,
        length: u64,
    },
}

fn set_kept_headers(
    response: &mut Response,
    kind: &str,
    length: u64,
    status: StatusCode,
    first: u64,
    total: u64,
) {
    let mut said = vec![
        (header::CONTENT_TYPE, kind.to_string()),
        (header::CONTENT_LENGTH, length.to_string()),
        (header::CACHE_CONTROL, "no-store".to_string()),
        (header::ACCEPT_RANGES, "bytes".to_string()),
    ];
    if status == StatusCode::PARTIAL_CONTENT {
        let last = first + length - 1;
        said.push((
            header::CONTENT_RANGE,
            format!("bytes {first}-{last}/{total}"),
        ));
    }
    for (name, value) in said {
        if let Ok(value) = HeaderValue::from_str(&value) {
            response.headers_mut().insert(name, value);
        }
    }
}

/// Sends a kept blob without blocking async worker threads: checks length, sniffs MIME type,
/// returns `304 Not Modified` when `not_modified` is set, and reads small blobs (`<= CHUNK`)
/// inline in a single blocking file open instead of opening the blob multiple times.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn send_kept_async(
    blobs: &Arc<dyn Blobs>,
    name: String,
    kind: Option<&str>,
    sniff: fn(&[u8]) -> &'static str,
    range: &str,
    etag: Option<&str>,
    not_modified: bool,
) -> Response {
    let blobs_for_task = blobs.clone();
    let name_for_task = name.clone();
    let kind_owned = kind.map(str::to_owned);
    let range_owned = range.to_owned();
    let result = tokio::task::spawn_blocking(move || {
        let Ok(Some(total)) = blobs_for_task.len(&name_for_task) else {
            return KeptRead::Missing;
        };
        if not_modified {
            return KeptRead::NotModified;
        }
        let (status, first, last) = match media::byte_range(&range_owned, total) {
            Part::Missing => return KeptRead::RangeInvalid(total),
            Part::Whole => (StatusCode::OK, 0, total.saturating_sub(1)),
            Part::Bytes { first, last } => (StatusCode::PARTIAL_CONTENT, first, last),
        };
        let length = if total == 0 { 0 } else { last - first + 1 };
        if length <= CHUNK as u64 {
            let bytes = if length == 0 {
                Vec::new()
            } else {
                match blobs_for_task.read(&name_for_task, first, length as usize) {
                    Ok(bytes) if bytes.len() as u64 == length => bytes,
                    _ => return KeptRead::Missing,
                }
            };
            let resolved_kind = match kind_owned {
                Some(kind) => kind,
                None if first == 0 => sniff(&bytes[..bytes.len().min(12)]).to_owned(),
                None => {
                    let head = blobs_for_task
                        .read(&name_for_task, 0, 12)
                        .unwrap_or_default();
                    sniff(&head).to_owned()
                }
            };
            KeptRead::Inline {
                status,
                kind: resolved_kind,
                total,
                first,
                bytes: Bytes::from(bytes),
            }
        } else {
            let resolved_kind = match kind_owned {
                Some(kind) => kind,
                None => {
                    let head = blobs_for_task
                        .read(&name_for_task, 0, 12)
                        .unwrap_or_default();
                    sniff(&head).to_owned()
                }
            };
            KeptRead::Stream {
                status,
                kind: resolved_kind,
                total,
                first,
                length,
            }
        }
    })
    .await
    .unwrap_or(KeptRead::Missing);

    let mut response = match result {
        KeptRead::Missing => return not_found(),
        KeptRead::NotModified => {
            let mut response = StatusCode::NOT_MODIFIED.into_response();
            response
                .headers_mut()
                .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
            response
        }
        KeptRead::RangeInvalid(total) => {
            let said = [
                (header::CONTENT_TYPE, "text/plain".to_string()),
                (header::CONTENT_RANGE, format!("bytes */{total}")),
            ];
            return (StatusCode::RANGE_NOT_SATISFIABLE, said).into_response();
        }
        KeptRead::Inline {
            status,
            kind,
            total,
            first,
            bytes,
        } => {
            let length = bytes.len() as u64;
            let mut response = Response::new(Body::from(bytes));
            *response.status_mut() = status;
            set_kept_headers(&mut response, &kind, length, status, first, total);
            response
        }
        KeptRead::Stream {
            status,
            kind,
            total,
            first,
            length,
        } => {
            let mut response = Response::new(parts_of(blobs.clone(), name, first, length));
            *response.status_mut() = status;
            set_kept_headers(&mut response, &kind, length, status, first, total);
            response
        }
    };
    if let Some(tag) = etag
        && let Ok(value) = HeaderValue::from_str(&format!("\"{tag}\""))
    {
        response.headers_mut().insert(header::ETAG, value);
    }
    response
}

/// A file's bytes from `first` on, `length` of them, read and sent a part at a time.
fn parts_of(blobs: Arc<dyn Blobs>, name: String, first: u64, length: u64) -> Body {
    let parts = stream::unfold((first, length), move |(at, left)| {
        let (blobs, name) = (blobs.clone(), name.clone());
        async move {
            if left == 0 {
                return None;
            }
            let most = usize::try_from(left).map_or(CHUNK, |left| left.min(CHUNK));
            let read = tokio::task::spawn_blocking(move || blobs.read(&name, at, most)).await;
            match read {
                Ok(Ok(part)) if !part.is_empty() => {
                    let sent = part.len() as u64;
                    let rest = (at + sent, left.saturating_sub(sent));
                    Some((Ok(Bytes::from(part)), rest))
                }
                // The file is shorter than it was, or cannot be read: the answer ends short
                // of the length it promised, and the connection ends with it.
                _ => {
                    let short = std::io::Error::other("a published file ended early");
                    Some((Err(short), (at, 0)))
                }
            }
        }
    });
    Body::from_stream(parts)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn if_none_match_handles_strong_weak_lists_and_wildcard() {
        let mut headers = HeaderMap::new();
        assert!(!if_none_match(&headers, "abc123"));

        headers.insert(
            header::IF_NONE_MATCH,
            HeaderValue::from_static("\"abc123\""),
        );
        assert!(if_none_match(&headers, "abc123"));
        assert!(!if_none_match(&headers, "other"));

        headers.insert(
            header::IF_NONE_MATCH,
            HeaderValue::from_static("\"one\", W/\"abc123\", \"two\""),
        );
        assert!(if_none_match(&headers, "abc123"));

        headers.insert(header::IF_NONE_MATCH, HeaderValue::from_static("*"));
        assert!(if_none_match(&headers, "anything"));
        assert!(!if_none_match(&headers, ""));
    }

    #[test]
    fn parse_ffprobe_duration_handles_valid_and_invalid_output() {
        assert_eq!(parse_ffprobe_duration_ms("12.3456\n"), Some(12_346));
        assert_eq!(parse_ffprobe_duration_ms("0.0004\n"), None);
        assert_eq!(parse_ffprobe_duration_ms("0.001\n"), Some(1));
        assert_eq!(parse_ffprobe_duration_ms("N/A\n"), None);
        assert_eq!(parse_ffprobe_duration_ms(""), None);
        assert_eq!(parse_ffprobe_duration_ms("-3.5"), None);
    }

    #[test]
    fn wav_duration_fallback_computes_milliseconds_from_pcm_header() {
        // 16 kHz, mono, 16-bit PCM => byte_rate = 32_000 bytes/sec; 48_000 bytes => 1500 ms.
        let data_len: u32 = 48_000;
        let byte_rate: u32 = 32_000;
        let mut wav = Vec::new();
        wav.extend_from_slice(b"RIFF");
        wav.extend_from_slice(&(36 + data_len).to_le_bytes());
        wav.extend_from_slice(b"WAVE");
        wav.extend_from_slice(b"fmt ");
        wav.extend_from_slice(&16u32.to_le_bytes());
        wav.extend_from_slice(&1u16.to_le_bytes()); // PCM
        wav.extend_from_slice(&1u16.to_le_bytes()); // mono
        wav.extend_from_slice(&16_000u32.to_le_bytes()); // sample_rate
        wav.extend_from_slice(&byte_rate.to_le_bytes());
        wav.extend_from_slice(&2u16.to_le_bytes()); // block_align
        wav.extend_from_slice(&16u16.to_le_bytes()); // bits_per_sample
        wav.extend_from_slice(b"data");
        wav.extend_from_slice(&data_len.to_le_bytes());
        assert_eq!(wav_duration_ms(&wav, 44 + u64::from(data_len)), Some(1500));
        assert_eq!(wav_duration_ms(b"not a wav", 9), None);
    }
}
