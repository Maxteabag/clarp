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

use std::collections::HashMap;
use std::io::{ErrorKind, Read};
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, PoisonError, Weak};
use std::time::Duration;

use axum::body::{Body, Bytes};
use axum::extract::{Extension, Path, Query, Request, State};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, header};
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
use tokio::sync::mpsc;

use crate::edge::{ApiError, App, Principal};
use crate::fleet::Member;
use crate::hub::Hub;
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

/// Monotonic counter incremented on every gallery deletion so cached asset metadata immediately
/// falls back to the gallery writer and returns exact `410 Gone` responses.
static MEDIA_DELETE_EPOCH: AtomicU64 = AtomicU64::new(0);

static MEDIA_READ_CACHE: OnceLock<Mutex<MediaReadCache>> = OnceLock::new();

fn media_cache() -> &'static Mutex<MediaReadCache> {
    MEDIA_READ_CACHE.get_or_init(|| Mutex::new(MediaReadCache::default()))
}

fn app_scope(hub: &Arc<Hub>) -> usize {
    Arc::as_ptr(hub).addr()
}

/// Invalidates cached metadata for a deleted asset and advances the deletion epoch so any
/// subsequent `GET`/`HEAD` returns `410 Gone` immediately.
pub(crate) fn on_media_deleted(asset_id: &str) {
    MEDIA_DELETE_EPOCH.fetch_add(1, Ordering::Release);
    let mut cache = media_cache().lock().unwrap_or_else(PoisonError::into_inner);
    cache.evict_asset_id(asset_id);
}

#[derive(Clone)]
struct CachedAssetMeta {
    hub: Weak<Hub>,
    blob: String,
    mime_type: String,
    sha256: String,
    total: u64,
    blobs: Arc<dyn Blobs>,
    tombstones: crate::gallery::Tombstones,
    generation: u64,
    delete_epoch: u64,
    disk_path: Option<PathBuf>,
    last_used: u64,
}

struct CachedSlabs {
    hub: Weak<Hub>,
    total: u64,
    head: Option<Bytes>,
    tail_offset: u64,
    tail: Option<Bytes>,
    last_used: u64,
}

impl CachedSlabs {
    fn bytes_len(&self) -> usize {
        self.head.as_ref().map_or(0, Bytes::len) + self.tail.as_ref().map_or(0, Bytes::len)
    }

    fn slice(&self, first: u64, length: u64) -> Option<Bytes> {
        if length == 0 {
            return Some(Bytes::new());
        }
        let end = first.checked_add(length)?;
        if let Some(head) = &self.head
            && end <= head.len() as u64
        {
            let start = usize::try_from(first).ok()?;
            let stop = usize::try_from(end).ok()?;
            return Some(head.slice(start..stop));
        }
        if let Some(tail) = &self.tail {
            let tail_end = self.tail_offset.checked_add(tail.len() as u64)?;
            if first >= self.tail_offset && end <= tail_end {
                let start = usize::try_from(first - self.tail_offset).ok()?;
                let stop = usize::try_from(end - self.tail_offset).ok()?;
                return Some(tail.slice(start..stop));
            }
        }
        None
    }
}

#[derive(Default)]
struct MediaReadCache {
    tick: u64,
    meta: HashMap<(usize, String), CachedAssetMeta>,
    slabs: HashMap<(usize, String), CachedSlabs>,
    slab_bytes: usize,
}

struct HeadTailSlabs {
    total: u64,
    head: Option<Bytes>,
    tail_offset: u64,
    tail: Option<Bytes>,
}

impl MediaReadCache {
    fn next_tick(&mut self) -> u64 {
        self.tick = self.tick.wrapping_add(1);
        self.tick
    }

    fn get_meta(&mut self, hub: &Arc<Hub>, asset_id: &str) -> Option<CachedAssetMeta> {
        self.get_meta_at_epoch(hub, asset_id, MEDIA_DELETE_EPOCH.load(Ordering::Acquire))
    }

    fn get_meta_at_epoch(
        &mut self,
        hub: &Arc<Hub>,
        asset_id: &str,
        current_epoch: u64,
    ) -> Option<CachedAssetMeta> {
        let key = (app_scope(hub), asset_id.to_owned());
        let valid = self.meta.get(&key).is_some_and(|entry| {
            entry.hub.strong_count() > 0
                && entry.hub.as_ptr() == Arc::as_ptr(hub)
                && entry.delete_epoch == current_epoch
                && !entry.tombstones.is_removed(asset_id, entry.generation)
        });
        if !valid {
            self.meta.remove(&key);
            return None;
        }
        let tick = self.next_tick();
        let entry = self.meta.get_mut(&key)?;
        entry.last_used = tick;
        Some(entry.clone())
    }

    fn put_meta(&mut self, hub: &Arc<Hub>, asset_id: String, mut entry: CachedAssetMeta) {
        entry.last_used = self.next_tick();
        self.meta.insert((app_scope(hub), asset_id), entry);
        if self.meta.len() > META_CACHE_MAX_ENTRIES {
            self.meta.retain(|_, v| v.hub.strong_count() > 0);
        }
        while self.meta.len() > META_CACHE_MAX_ENTRIES {
            let Some(oldest) = self
                .meta
                .iter()
                .min_by_key(|(_, v)| v.last_used)
                .map(|(k, _)| k.clone())
            else {
                break;
            };
            self.meta.remove(&oldest);
        }
    }

    fn evict_meta(&mut self, hub: &Arc<Hub>, asset_id: &str) {
        self.meta.remove(&(app_scope(hub), asset_id.to_owned()));
    }

    fn evict_asset_id(&mut self, asset_id: &str) {
        self.meta.retain(|(_, id), _| id != asset_id);
    }

    fn get_slice(&mut self, hub: &Arc<Hub>, blob: &str, first: u64, length: u64) -> Option<Bytes> {
        let key = (app_scope(hub), blob.to_owned());
        let alive = self.slabs.get(&key).is_some_and(|entry| {
            entry.hub.strong_count() > 0 && entry.hub.as_ptr() == Arc::as_ptr(hub)
        });
        if !alive {
            if let Some(removed) = self.slabs.remove(&key) {
                self.slab_bytes = self.slab_bytes.saturating_sub(removed.bytes_len());
            }
            return None;
        }
        let tick = self.next_tick();
        let entry = self.slabs.get_mut(&key)?;
        let bytes = entry.slice(first, length)?;
        entry.last_used = tick;
        Some(bytes)
    }

    fn get_head_tail(&self, hub: &Arc<Hub>, blob: &str) -> Option<HeadTailSlabs> {
        let key = (app_scope(hub), blob.to_owned());
        let entry = self.slabs.get(&key)?;
        if entry.hub.strong_count() == 0 || entry.hub.as_ptr() != Arc::as_ptr(hub) {
            return None;
        }
        Some(HeadTailSlabs {
            total: entry.total,
            head: entry.head.clone(),
            tail_offset: entry.tail_offset,
            tail: entry.tail.clone(),
        })
    }

    fn put_slabs(
        &mut self,
        hub: &Arc<Hub>,
        blob: String,
        total: u64,
        head: Option<Bytes>,
        tail: Option<(u64, Bytes)>,
    ) {
        if head.is_none() && tail.is_none() {
            return;
        }
        let key = (app_scope(hub), blob);
        let tick = self.next_tick();
        let mut entry = match self.slabs.remove(&key) {
            Some(prev)
                if prev.hub.strong_count() > 0
                    && prev.hub.as_ptr() == Arc::as_ptr(hub)
                    && prev.total == total =>
            {
                self.slab_bytes = self.slab_bytes.saturating_sub(prev.bytes_len());
                prev
            }
            Some(prev) => {
                self.slab_bytes = self.slab_bytes.saturating_sub(prev.bytes_len());
                CachedSlabs {
                    hub: Arc::downgrade(hub),
                    total,
                    head: None,
                    tail_offset: 0,
                    tail: None,
                    last_used: tick,
                }
            }
            None => CachedSlabs {
                hub: Arc::downgrade(hub),
                total,
                head: None,
                tail_offset: 0,
                tail: None,
                last_used: tick,
            },
        };
        if let Some(head_bytes) = head
            && head_bytes.len() <= HEAD_SLAB_BYTES
        {
            entry.head = Some(head_bytes);
        }
        if let Some((tail_offset, tail_bytes)) = tail
            && tail_bytes.len() <= TAIL_SLAB_BYTES
        {
            entry.tail_offset = tail_offset;
            entry.tail = Some(tail_bytes);
        }
        let added = entry.bytes_len();
        if added == 0 || added > SLAB_CACHE_MAX_BYTES {
            return;
        }
        entry.last_used = tick;
        self.slab_bytes = self.slab_bytes.saturating_add(added);
        self.slabs.insert(key, entry);
        self.evict_slabs_if_needed();
    }

    fn evict_slabs_if_needed(&mut self) {
        if self.slab_bytes <= SLAB_CACHE_MAX_BYTES && self.slabs.len() <= SLAB_CACHE_MAX_ENTRIES {
            return;
        }
        let dead_keys: Vec<_> = self
            .slabs
            .iter()
            .filter(|(_, v)| v.hub.strong_count() == 0)
            .map(|(k, _)| k.clone())
            .collect();
        for key in dead_keys {
            if let Some(removed) = self.slabs.remove(&key) {
                self.slab_bytes = self.slab_bytes.saturating_sub(removed.bytes_len());
            }
        }
        while (self.slab_bytes > SLAB_CACHE_MAX_BYTES || self.slabs.len() > SLAB_CACHE_MAX_ENTRIES)
            && !self.slabs.is_empty()
        {
            let Some(oldest) = self
                .slabs
                .iter()
                .min_by_key(|(_, v)| v.last_used)
                .map(|(k, _)| k.clone())
            else {
                break;
            };
            if let Some(removed) = self.slabs.remove(&oldest) {
                self.slab_bytes = self.slab_bytes.saturating_sub(removed.bytes_len());
            }
        }
    }
}

fn hex_lower(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &byte in bytes {
        out.push(HEX[(byte >> 4) as usize] as char);
        out.push(HEX[(byte & 0x0f) as usize] as char);
    }
    out
}

fn warm_published_slabs(hub: &Arc<Hub>, blob_name: String, blob: &Bytes) {
    let total = blob.len() as u64;
    if total == 0 {
        return;
    }
    // Copy bounded slices for large payloads so `Bytes::slice` never pins a multi-megabyte upload.
    let (head, tail) = if blob.len() <= HEAD_SLAB_BYTES {
        (Some(blob.clone()), None)
    } else {
        let head = Bytes::copy_from_slice(&blob[..HEAD_SLAB_BYTES]);
        let tail_start = blob.len().saturating_sub(TAIL_SLAB_BYTES);
        let tail = Bytes::copy_from_slice(&blob[tail_start..]);
        (Some(head), Some((tail_start as u64, tail)))
    };
    media_cache()
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .put_slabs(hub, blob_name, total, head, tail);
}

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

fn is_head_cacheable(first: u64, length: u64, total: u64) -> bool {
    let head_limit = total.min(HEAD_SLAB_BYTES as u64);
    length > 0
        && first
            .checked_add(length)
            .is_some_and(|end| end <= head_limit)
}

fn is_tail_cacheable(first: u64, length: u64, total: u64) -> bool {
    if length == 0 || total <= HEAD_SLAB_BYTES as u64 {
        return false;
    }
    let tail_start = total.saturating_sub(TAIL_SLAB_BYTES as u64);
    first >= tail_start && first.checked_add(length).is_some_and(|end| end <= total)
}

fn is_streamed_av(mime_type: &str) -> bool {
    mime_type.starts_with("video/") || mime_type.starts_with("audio/")
}

async fn resolve_asset_meta(app: &App, id: &str) -> Result<CachedAssetMeta, Box<Response>> {
    if let Some(cached) = media_cache()
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .get_meta(&app.hub, id)
    {
        return Ok(cached);
    }
    let delete_epoch = MEDIA_DELETE_EPOCH.load(Ordering::Acquire);
    let key = id.to_owned();
    let target = match app
        .gallery
        .ask(move |store| store.stream_target(&key))
        .await
    {
        Ok(found) => found,
        Err(crate::gallery::Failure::Refused(Refusal::Unknown)) => {
            return Err(Box::new(not_found()));
        }
        Err(why) => return Err(Box::new(media_manage::error(id, why).into_response())),
    };
    let disk_path = clarp_store_files::blob_path(&app.config.data_dir.join("media"), &target.blob);
    let meta = CachedAssetMeta {
        hub: Arc::downgrade(&app.hub),
        blob: target.blob,
        mime_type: target.image.asset.mime_type,
        sha256: target.image.asset.sha256,
        total: target.total,
        blobs: target.blobs,
        tombstones: target.tombstones,
        generation: target.generation,
        delete_epoch,
        disk_path,
        last_used: 0,
    };
    if MEDIA_DELETE_EPOCH.load(Ordering::Acquire) == delete_epoch
        && !meta.tombstones.is_removed(id, meta.generation)
    {
        media_cache()
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .put_meta(&app.hub, id.to_owned(), meta.clone());
    }
    Ok(meta)
}

async fn fetch_and_cache_slab(
    hub: &Arc<Hub>,
    meta: &CachedAssetMeta,
    first: u64,
    length: u64,
) -> Option<Bytes> {
    let total = meta.total;
    let want_head = is_head_cacheable(first, length, total);
    let want_tail = is_tail_cacheable(first, length, total)
        || (want_head && total > HEAD_SLAB_BYTES as u64 && is_streamed_av(&meta.mime_type));
    if !want_head && !want_tail {
        return None;
    }
    let blobs = meta.blobs.clone();
    let blob = meta.blob.clone();
    let disk_path = meta.disk_path.clone();
    let (head_slab, tail_slab) = tokio::task::spawn_blocking(move || {
        let mut local_file = disk_path.as_deref().and_then(|path| {
            clarp_store_files::open_verified(path, total, 0)
                .ok()
                .flatten()
        });
        let mut read_exact = |offset: u64, want: usize| -> Option<Bytes> {
            let bytes = if let Some(file) = local_file.as_mut() {
                clarp_store_files::read_range_from_file(file, offset, want).ok()?
            } else {
                blobs.read(&blob, offset, want).ok()?
            };
            (bytes.len() == want).then(|| Bytes::from(bytes))
        };
        let head = if want_head {
            usize::try_from(total.min(HEAD_SLAB_BYTES as u64))
                .ok()
                .and_then(|want| read_exact(0, want))
        } else {
            None
        };
        let tail = if want_tail {
            let tail_offset = total.saturating_sub(TAIL_SLAB_BYTES as u64);
            usize::try_from(total.saturating_sub(tail_offset))
                .ok()
                .and_then(|want| read_exact(tail_offset, want).map(|bytes| (tail_offset, bytes)))
        } else {
            None
        };
        (head, tail)
    })
    .await
    .ok()?;

    let end = first.checked_add(length)?;
    let result = if let Some(head) = &head_slab
        && end <= head.len() as u64
    {
        let start = usize::try_from(first).ok()?;
        let stop = usize::try_from(end).ok()?;
        Some(head.slice(start..stop))
    } else if let Some((tail_offset, tail)) = &tail_slab {
        let tail_end = tail_offset.checked_add(tail.len() as u64)?;
        if first >= *tail_offset && end <= tail_end {
            let start = usize::try_from(first - tail_offset).ok()?;
            let stop = usize::try_from(end - tail_offset).ok()?;
            Some(tail.slice(start..stop))
        } else {
            None
        }
    } else {
        None
    };

    if head_slab.is_some() || tail_slab.is_some() {
        media_cache()
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .put_slabs(hub, meta.blob.clone(), total, head_slab, tail_slab);
    }
    result
}

fn set_media_headers(
    response: &mut Response,
    mime_type: &str,
    etag: Option<&str>,
    status: StatusCode,
    first: u64,
    length: u64,
    total: u64,
) {
    let mut said = vec![
        (header::CONTENT_TYPE, mime_type.to_owned()),
        (header::CONTENT_LENGTH, length.to_string()),
        (header::CACHE_CONTROL, IMMUTABLE_CACHE.to_owned()),
    ];
    if let Some(tag) = etag {
        said.push((header::ETAG, tag.to_owned()));
    }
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

async fn serve_media_meta(
    hub: &Arc<Hub>,
    method: Method,
    id: String,
    meta: CachedAssetMeta,
    headers: &HeaderMap,
) -> Response {
    let etag = (!meta.sha256.is_empty()).then(|| format!("\"{}\"", meta.sha256));
    if if_none_match(headers, &meta.sha256) {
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
    let total = meta.total;
    let (status, first, last) = match media::byte_range(&header_text(headers, "range"), total) {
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
    let mime_type = meta.mime_type.clone();
    let body = if method == Method::HEAD || length == 0 {
        Body::empty()
    } else if let Some(cached) = media_cache()
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .get_slice(hub, &meta.blob, first, length)
    {
        Body::from(cached)
    } else if is_head_cacheable(first, length, total) || is_tail_cacheable(first, length, total) {
        match fetch_and_cache_slab(hub, &meta, first, length).await {
            Some(bytes) => Body::from(bytes),
            None => {
                media_cache()
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .evict_meta(hub, &id);
                stream_parts(meta, id, first, length)
            }
        }
    } else {
        stream_parts(meta, id, first, length)
    };
    let mut response = Response::new(body);
    *response.status_mut() = status;
    set_media_headers(
        &mut response,
        &mime_type,
        etag.as_deref(),
        status,
        first,
        length,
        total,
    );
    guarded(response)
}

/// `GET`/`HEAD /media/<id>`: the file's bytes, or the part of them a `Range` header asks for.
/// Serves `304`, `HEAD`, and cached head/tail byte ranges directly from RAM without blocking
/// worker threads or touching disk, and streams larger ranges over a single open file descriptor.
async fn content(
    State(app): State<App>,
    method: Method,
    Path(asset_id): Path<String>,
    headers: HeaderMap,
) -> Response {
    let asset_id = asset_id.trim_matches('/');
    if asset_id.is_empty() || asset_id.contains('/') {
        return no_id().await;
    }
    let id = asset_id.to_owned();
    let meta = match resolve_asset_meta(&app, &id).await {
        Ok(found) => found,
        Err(response) => return *response,
    };
    serve_media_meta(&app.hub, method, id, meta, &headers).await
}

struct StreamRequest {
    blobs: Arc<dyn Blobs>,
    blob: String,
    disk_path: Option<PathBuf>,
    total: u64,
    first: u64,
    length: u64,
    tombstone: Option<(crate::gallery::Tombstones, String, u64)>,
    short_error: &'static str,
}

fn read_file_chunk(file: &mut std::fs::File, want: usize) -> std::io::Result<Vec<u8>> {
    let mut buf = vec![0u8; want];
    let mut filled = 0;
    while filled < want {
        match file.read(&mut buf[filled..]) {
            Ok(0) => break,
            Ok(n) => filled += n,
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    buf.truncate(filled);
    Ok(buf)
}

/// Streams a byte range from a single open file descriptor (falling back to `Blobs::read` for
/// non-filesystem stores) on one blocking reader task with bounded channel backpressure.
fn stream_blob(req: StreamRequest) -> Body {
    let (tx, rx) = mpsc::channel::<Result<Bytes, std::io::Error>>(STREAM_CHANNEL_CAP);
    tokio::task::spawn_blocking(move || {
        let StreamRequest {
            blobs,
            blob,
            disk_path,
            total,
            first,
            length,
            tombstone,
            short_error,
        } = req;
        let mut local_file = disk_path.as_deref().and_then(|path| {
            clarp_store_files::open_verified(path, total, first)
                .ok()
                .flatten()
        });
        let mut offset = first;
        let mut remaining = length;
        while remaining > 0 {
            if tx.is_closed() {
                return;
            }
            if let Some((tombstones, id, generation)) = tombstone.as_ref()
                && tombstones.is_removed(id, *generation)
            {
                let _ = tx.blocking_send(Err(std::io::Error::other(Refusal::Removed(0).words())));
                return;
            }
            let want = usize::try_from(remaining).map_or(CHUNK, |left| left.min(CHUNK));
            let chunk = if let Some(file) = local_file.as_mut() {
                read_file_chunk(file, want)
            } else {
                blobs
                    .read(&blob, offset, want)
                    .map_err(|why| std::io::Error::other(why.to_string()))
            };
            match chunk {
                Ok(bytes) if !bytes.is_empty() => {
                    let sent = bytes.len() as u64;
                    offset = offset.saturating_add(sent);
                    remaining = remaining.saturating_sub(sent);
                    if tx.blocking_send(Ok(Bytes::from(bytes))).is_err() {
                        return;
                    }
                }
                Ok(_) => {
                    let _ = tx.blocking_send(Err(std::io::Error::other(short_error)));
                    return;
                }
                Err(why) => {
                    let _ = tx.blocking_send(Err(why));
                    return;
                }
            }
        }
    });
    let parts = stream::unfold(rx, |mut rx| async move {
        rx.recv().await.map(|item| (item, rx))
    });
    Body::from_stream(parts)
}

/// Stream media bytes directly from disk (one open fd, sequential 512 KB chunks) or `blobs`
/// without contending on the single gallery writer thread.
fn stream_parts(meta: CachedAssetMeta, id: String, first: u64, length: u64) -> Body {
    stream_blob(StreamRequest {
        blobs: meta.blobs,
        blob: meta.blob,
        disk_path: meta.disk_path,
        total: meta.total,
        first,
        length,
        tombstone: Some((meta.tombstones, id, meta.generation)),
        short_error: "incomplete media",
    })
}

fn slice_from_slabs(
    head: Option<&Bytes>,
    tail_offset: u64,
    tail: Option<&Bytes>,
    offset: u64,
    want: usize,
) -> Option<Vec<u8>> {
    let end = offset.checked_add(want as u64)?;
    if let Some(head) = head
        && end <= head.len() as u64
    {
        let start = usize::try_from(offset).ok()?;
        let stop = usize::try_from(end).ok()?;
        return Some(head[start..stop].to_vec());
    }
    if let Some(tail) = tail {
        let tail_end = tail_offset.checked_add(tail.len() as u64)?;
        if offset >= tail_offset && end <= tail_end {
            let start = usize::try_from(offset - tail_offset).ok()?;
            let stop = usize::try_from(end - tail_offset).ok()?;
            return Some(tail[start..stop].to_vec());
        }
    }
    None
}

/// Best-effort server-side duration probe for audio/video artifacts.
/// Tries pure-Rust WAV and ISO-BMFF (`mvhd`) parsing from cached slabs or a single open file
/// before falling back to `ffprobe`. Never fails artifact creation.
pub(crate) async fn probe_duration_ms(app: &App, asset: &Asset) -> Option<i64> {
    let blob = asset.blob();
    // Fast path: parse directly from already-cached head/tail slabs with zero disk syscalls.
    let cached = media_cache()
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .get_head_tail(&app.hub, &blob);
    if let Some(slabs) = cached {
        if let Some(head_bytes) = slabs.head.as_ref()
            && let Some(ms) = wav_duration_ms(head_bytes, slabs.total)
        {
            return Some(ms);
        }
        if let Some(ms) = mp4_duration_from_reader(slabs.total, |off, want| {
            slice_from_slabs(
                slabs.head.as_ref(),
                slabs.tail_offset,
                slabs.tail.as_ref(),
                off,
                want,
            )
        }) {
            return Some(ms);
        }
    }

    let blobs = app.blobs.clone();
    let media_dir = app.config.data_dir.join("media");
    let probe = tokio::task::spawn_blocking(move || {
        let candidate = clarp_store_files::blob_path(&media_dir, &blob);
        let mut local_file = candidate
            .as_deref()
            .and_then(|path| std::fs::File::open(path).ok())
            .and_then(|file| {
                let meta = file.metadata().ok()?;
                meta.is_file().then_some((file, meta.len()))
            });
        let total = match local_file.as_ref() {
            Some((_, len)) => *len,
            None => match blobs.len(&blob).ok().flatten() {
                Some(len) => len,
                None => return (None, None),
            },
        };
        let head_want = usize::try_from(total.min(64 * 1024)).unwrap_or(64 * 1024);
        let head = if let Some((file, _)) = local_file.as_mut() {
            clarp_store_files::read_range_from_file(file, 0, head_want).ok()
        } else {
            blobs.read(&blob, 0, head_want).ok()
        };
        if let Some(head_bytes) = head.as_deref()
            && let Some(ms) = wav_duration_ms(head_bytes, total)
        {
            return (Some(ms), None);
        }
        let mp4_ms = mp4_duration_from_reader(total, |offset, want| {
            if let Some(head_bytes) = head.as_deref()
                && let Some(end) = offset.checked_add(want as u64)
                && end <= head_bytes.len() as u64
                && let (Ok(start), Ok(stop)) = (usize::try_from(offset), usize::try_from(end))
            {
                return Some(head_bytes[start..stop].to_vec());
            }
            if let Some((file, _)) = local_file.as_mut() {
                clarp_store_files::read_range_from_file(file, offset, want).ok()
            } else {
                blobs.read(&blob, offset, want).ok()
            }
        });
        if mp4_ms.is_some() {
            return (mp4_ms, None);
        }
        let fallback_path = local_file.and(candidate);
        (None, fallback_path)
    })
    .await
    .ok()?;

    if let Some(ms) = probe.0 {
        return Some(ms);
    }
    if let Some(path) = probe.1 {
        return probe_with_ffprobe(&path).await;
    }
    None
}

/// Best-effort duration probe for an in-memory MP4/MOV/M4V buffer via pure-Rust `mvhd` parsing.
pub(crate) fn probe_mp4_bytes_duration_ms(bytes: &[u8]) -> Option<i64> {
    let total = u64::try_from(bytes.len()).ok()?;
    mp4_duration_from_reader(total, |offset, want| {
        let start = usize::try_from(offset).ok()?;
        let end = start.checked_add(want)?.min(bytes.len());
        (start < end).then(|| bytes[start..end].to_vec())
    })
}

/// Best-effort duration probe for a local video file before uploading it to the media store.
/// Uses pure-Rust ISO-BMFF (`mvhd`) parsing on `bytes` first, falling back to `ffprobe`.
pub(crate) async fn probe_local_video_duration_ms(
    path: &std::path::Path,
    bytes: &[u8],
) -> Option<i64> {
    if let Some(ms) = probe_mp4_bytes_duration_ms(bytes) {
        return Some(ms);
    }
    probe_with_ffprobe(path).await
}

#[derive(Debug, Clone, Copy)]
struct IsoBoxHeader {
    box_type: [u8; 4],
    header_len: u64,
    box_size: u64,
}

fn parse_iso_box_header(buf: &[u8], remaining: u64) -> Option<IsoBoxHeader> {
    if buf.len() < 8 {
        return None;
    }
    let size32 = u32::from_be_bytes([buf[0], buf[1], buf[2], buf[3]]);
    let box_type = [buf[4], buf[5], buf[6], buf[7]];
    let (header_len, box_size) = match size32 {
        0 => (8u64, remaining),
        1 => {
            if buf.len() < 16 {
                return None;
            }
            let size64 = u64::from_be_bytes([
                buf[8], buf[9], buf[10], buf[11], buf[12], buf[13], buf[14], buf[15],
            ]);
            if size64 < 16 {
                return None;
            }
            (16u64, size64)
        }
        2..=7 => return None,
        n => (8u64, u64::from(n)),
    };
    if box_size < header_len || box_size > remaining {
        return None;
    }
    Some(IsoBoxHeader {
        box_type,
        header_len,
        box_size,
    })
}

/// Parses an ISO-BMFF `mvhd` FullBox payload (version 0 or 1) into milliseconds.
fn parse_mvhd_payload(payload: &[u8]) -> Option<i64> {
    let version = *payload.first()?;
    let (timescale, duration): (u32, u64) = match version {
        0 => {
            if payload.len() < 20 {
                return None;
            }
            let ts = u32::from_be_bytes([payload[12], payload[13], payload[14], payload[15]]);
            let dur = u32::from_be_bytes([payload[16], payload[17], payload[18], payload[19]]);
            if dur == 0 || dur == u32::MAX {
                return None;
            }
            (ts, u64::from(dur))
        }
        1 => {
            if payload.len() < 32 {
                return None;
            }
            let ts = u32::from_be_bytes([payload[20], payload[21], payload[22], payload[23]]);
            let dur = u64::from_be_bytes([
                payload[24],
                payload[25],
                payload[26],
                payload[27],
                payload[28],
                payload[29],
                payload[30],
                payload[31],
            ]);
            if dur == 0 || dur == u64::MAX {
                return None;
            }
            (ts, dur)
        }
        _ => return None,
    };
    if timescale == 0 {
        return None;
    }
    let ts = u128::from(timescale);
    let dur = u128::from(duration);
    let ms = dur.checked_mul(1000)?.checked_add(ts / 2)? / ts;
    if ms == 0 {
        return None;
    }
    i64::try_from(ms).ok()
}

/// Finds `mvhd` inside an in-memory `moov` box payload slice.
fn mp4_duration_from_moov_slice(moov_payload: &[u8]) -> Option<i64> {
    let mut offset = 0usize;
    for _ in 0..ISO_MAX_BOXES {
        let remaining = moov_payload.len().checked_sub(offset)?;
        if remaining < 8 {
            return None;
        }
        let hdr = parse_iso_box_header(&moov_payload[offset..], remaining as u64)?;
        let payload_start = offset.checked_add(usize::try_from(hdr.header_len).ok()?)?;
        let box_end = offset.checked_add(usize::try_from(hdr.box_size).ok()?)?;
        if hdr.box_type == *b"mvhd" {
            return parse_mvhd_payload(moov_payload.get(payload_start..box_end)?);
        }
        offset = box_end;
    }
    None
}

/// Pure-Rust ISO-BMFF (`mp4`, `mov`, `m4a`) duration parser over random-access ranges.
/// Walks top-level box headers (skipping `mdat` without reading its payload) until `moov` is
/// found, then reads `mvhd` (`timescale` & `duration`).
fn mp4_duration_from_reader<F>(total: u64, mut read_at: F) -> Option<i64>
where
    F: FnMut(u64, usize) -> Option<Vec<u8>>,
{
    if total < 16 {
        return None;
    }
    let mut offset = 0u64;
    let mut saw_iso_box = false;
    for _ in 0..ISO_MAX_BOXES {
        let remaining = total.checked_sub(offset)?;
        if remaining < 8 {
            return None;
        }
        let probe_len = usize::try_from(remaining.min(16)).ok()?;
        let header_bytes = read_at(offset, probe_len)?;
        let hdr = parse_iso_box_header(&header_bytes, remaining)?;
        if matches!(
            &hdr.box_type,
            b"ftyp" | b"moov" | b"mdat" | b"free" | b"skip" | b"wide" | b"pnot" | b"uuid"
        ) {
            saw_iso_box = true;
        } else if !saw_iso_box {
            return None;
        }
        if hdr.box_type == *b"moov" {
            let moov_start = offset.checked_add(hdr.header_len)?;
            let moov_len = hdr.box_size.checked_sub(hdr.header_len)?;
            let moov_end = moov_start.checked_add(moov_len)?;
            let head_want = usize::try_from(moov_len.min(MOOV_HEAD_READ as u64)).ok()?;
            if head_want >= 28
                && let Some(moov_head) = read_at(moov_start, head_want)
                && let Some(ms) = mp4_duration_from_moov_slice(&moov_head)
            {
                return Some(ms);
            }
            let mut child_offset = moov_start;
            for _ in 0..ISO_MAX_BOXES {
                let child_rem = moov_end.checked_sub(child_offset)?;
                if child_rem < 8 {
                    return None;
                }
                let c_probe = usize::try_from(child_rem.min(16)).ok()?;
                let c_hdr_bytes = read_at(child_offset, c_probe)?;
                let c_hdr = parse_iso_box_header(&c_hdr_bytes, child_rem)?;
                if c_hdr.box_type == *b"mvhd" {
                    let p_start = child_offset.checked_add(c_hdr.header_len)?;
                    let p_len = c_hdr.box_size.checked_sub(c_hdr.header_len)?;
                    let want = usize::try_from(p_len.min(32)).ok()?;
                    let payload = read_at(p_start, want)?;
                    return parse_mvhd_payload(&payload);
                }
                child_offset = child_offset.checked_add(c_hdr.box_size)?;
            }
            return None;
        }
        offset = offset.checked_add(hdr.box_size)?;
    }
    None
}

async fn probe_with_ffprobe(path: &std::path::Path) -> Option<i64> {
    let mut cmd = crate::child::asynchronous("ffprobe");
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

/// A file's bytes from `first` on, `length` of them, read and sent a part at a time on a single
/// blocking producer task with bounded read-ahead.
fn parts_of(blobs: Arc<dyn Blobs>, name: String, first: u64, length: u64) -> Body {
    stream_blob(StreamRequest {
        blobs,
        blob: name,
        disk_path: None,
        total: first.saturating_add(length),
        first,
        length,
        tombstone: None,
        short_error: "a published file ended early",
    })
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use std::sync::atomic::AtomicUsize;

    use clarp_ports::blobs::BlobEngine;
    use clarp_ports::kv::StoreError;
    use clarp_store_mem::MemBlobs;

    use super::*;

    struct CountingBlobs {
        inner: Arc<dyn Blobs>,
        reads: Arc<AtomicUsize>,
    }

    impl Blobs for CountingBlobs {
        fn put(&self, name: &str, bytes: &[u8]) -> Result<(), StoreError> {
            self.inner.put(name, bytes)
        }

        fn names_with_prefix(&self, prefix: &str) -> Result<Vec<String>, StoreError> {
            self.inner.names_with_prefix(prefix)
        }

        fn remove(&self, name: &str) -> Result<(), StoreError> {
            self.inner.remove(name)
        }

        fn len(&self, name: &str) -> Result<Option<u64>, StoreError> {
            self.inner.len(name)
        }

        fn read(&self, name: &str, offset: u64, most: usize) -> Result<Vec<u8>, StoreError> {
            self.reads.fetch_add(1, Ordering::SeqCst);
            self.inner.read(name, offset, most)
        }
    }

    fn iso_box(kind: &[u8; 4], payload: &[u8]) -> Vec<u8> {
        let total = u32::try_from(8 + payload.len()).unwrap();
        let mut out = Vec::with_capacity(8 + payload.len());
        out.extend_from_slice(&total.to_be_bytes());
        out.extend_from_slice(kind);
        out.extend_from_slice(payload);
        out
    }

    fn mvhd_v0(timescale: u32, duration: u32) -> Vec<u8> {
        let mut payload = vec![0u8; 100];
        payload[0] = 0; // version 0
        payload[12..16].copy_from_slice(&timescale.to_be_bytes());
        payload[16..20].copy_from_slice(&duration.to_be_bytes());
        iso_box(b"mvhd", &payload)
    }

    fn mvhd_v1(timescale: u32, duration: u64) -> Vec<u8> {
        let mut payload = vec![0u8; 112];
        payload[0] = 1; // version 1
        payload[20..24].copy_from_slice(&timescale.to_be_bytes());
        payload[24..32].copy_from_slice(&duration.to_be_bytes());
        iso_box(b"mvhd", &payload)
    }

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

    #[test]
    fn media_read_cache_serves_head_and_tail_slabs_and_enforces_lru_cap() {
        let hub = Arc::new(Hub::new(0));
        let mut cache = MediaReadCache::default();
        let total = 1024 * 1024u64;
        let head: Vec<u8> = (0..HEAD_SLAB_BYTES).map(|i| (i % 251) as u8).collect();
        let tail: Vec<u8> = (0..TAIL_SLAB_BYTES)
            .map(|i| ((i + 17) % 251) as u8)
            .collect();
        let tail_offset = total - TAIL_SLAB_BYTES as u64;
        cache.put_slabs(
            &hub,
            "video.mp4".to_owned(),
            total,
            Some(Bytes::from(head.clone())),
            Some((tail_offset, Bytes::from(tail.clone()))),
        );

        // Head probe `bytes=0-1` and sub-range hit RAM with exact bytes.
        assert_eq!(
            cache.get_slice(&hub, "video.mp4", 0, 2).unwrap().as_ref(),
            &head[0..2]
        );
        assert_eq!(
            cache
                .get_slice(&hub, "video.mp4", 100, 64)
                .unwrap()
                .as_ref(),
            &head[100..164]
        );
        // Tail `moov` probe hits RAM with exact bytes.
        assert_eq!(
            cache
                .get_slice(&hub, "video.mp4", total - 65_536, 65_536)
                .unwrap()
                .as_ref(),
            &tail[TAIL_SLAB_BYTES - 65_536..]
        );
        // Middle bytes outside head & tail miss cleanly.
        assert!(cache.get_slice(&hub, "video.mp4", 300_000, 1024).is_none());

        // Fill beyond 16 MiB cap: oldest slabs are evicted while keeping total <= 16 MiB.
        for idx in 0..55usize {
            cache.put_slabs(
                &hub,
                format!("clip_{idx}.mp4"),
                total,
                Some(Bytes::from(vec![idx as u8; HEAD_SLAB_BYTES])),
                Some((tail_offset, Bytes::from(vec![idx as u8; TAIL_SLAB_BYTES]))),
            );
        }
        assert!(cache.slab_bytes <= SLAB_CACHE_MAX_BYTES);
        assert!(cache.get_slice(&hub, "video.mp4", 0, 2).is_none());
        assert_eq!(
            cache.get_slice(&hub, "clip_54.mp4", 0, 4).unwrap().as_ref(),
            &[54u8; 4]
        );

        // A dropped Hub can never have its entries reused by another Hub.
        let temp_hub = Arc::new(Hub::new(1));
        cache.put_slabs(
            &temp_hub,
            "ephemeral.png".to_owned(),
            4,
            Some(Bytes::from_static(b"abcd")),
            None,
        );
        assert_eq!(
            cache
                .get_slice(&temp_hub, "ephemeral.png", 0, 4)
                .unwrap()
                .as_ref(),
            b"abcd"
        );
        drop(temp_hub);
        assert!(cache.get_slice(&hub, "ephemeral.png", 0, 4).is_none());
    }

    #[test]
    fn media_read_cache_invalidates_immediately_on_delete_and_tombstone() {
        let hub = Arc::new(Hub::new(0));
        let blobs = MemBlobs::new()
            .open(std::path::Path::new("cache-invalidate"))
            .unwrap();
        let tombstones = crate::gallery::Tombstones::default();
        let gen0 = tombstones.generation();
        let epoch = 42u64;
        let make_meta = |blob: &str| CachedAssetMeta {
            hub: Arc::downgrade(&hub),
            blob: blob.to_owned(),
            mime_type: "video/mp4".to_owned(),
            sha256: "aa".repeat(32),
            total: 1024,
            blobs: blobs.clone(),
            tombstones: tombstones.clone(),
            generation: gen0,
            delete_epoch: epoch,
            disk_path: None,
            last_used: 0,
        };

        let mut cache = MediaReadCache::default();
        cache.put_meta(&hub, "asset_live".to_owned(), make_meta("live.mp4"));
        cache.put_meta(&hub, "asset_doomed".to_owned(), make_meta("doomed.mp4"));
        assert!(cache.get_meta_at_epoch(&hub, "asset_live", epoch).is_some());
        assert!(
            cache
                .get_meta_at_epoch(&hub, "asset_doomed", epoch)
                .is_some()
        );

        // Tombstone invalidates only the deleted asset immediately.
        tombstones.mark("asset_doomed");
        assert!(
            cache
                .get_meta_at_epoch(&hub, "asset_doomed", epoch)
                .is_none()
        );
        assert!(cache.get_meta_at_epoch(&hub, "asset_live", epoch).is_some());

        // Advancing deletion epoch invalidates stale cached metadata so 410 is never bypassed.
        assert!(
            cache
                .get_meta_at_epoch(&hub, "asset_live", epoch + 1)
                .is_none()
        );

        // Global `on_media_deleted` advances `MEDIA_DELETE_EPOCH` and evicts the deleted ID.
        let before = MEDIA_DELETE_EPOCH.load(Ordering::Acquire);
        media_cache()
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .put_meta(&hub, "asset_global_del".to_owned(), make_meta("del.mp4"));
        on_media_deleted("asset_global_del");
        assert!(MEDIA_DELETE_EPOCH.load(Ordering::Acquire) > before);
        assert!(
            media_cache()
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .get_meta(&hub, "asset_global_del")
                .is_none()
        );
    }

    #[tokio::test]
    async fn head_and_304_do_zero_reads_and_cached_ranges_hit_ram() {
        let hub = Arc::new(Hub::new(0));
        let raw_blobs = MemBlobs::new()
            .open(std::path::Path::new("serve-media-meta-test"))
            .unwrap();
        let reads = Arc::new(AtomicUsize::new(0));
        let blobs: Arc<dyn Blobs> = Arc::new(CountingBlobs {
            inner: raw_blobs,
            reads: reads.clone(),
        });
        let total = 512 * 1024usize;
        let payload: Vec<u8> = (0..total).map(|i| ((i * 31) % 251) as u8).collect();
        let sha256 = hex_lower(&Sha256::digest(&payload));
        let blob_name = format!("{sha256}.mp4");
        blobs.put(&blob_name, &payload).unwrap();

        let tombstones = crate::gallery::Tombstones::default();
        let meta = CachedAssetMeta {
            hub: Arc::downgrade(&hub),
            blob: blob_name,
            mime_type: "video/mp4".to_owned(),
            sha256: sha256.clone(),
            total: total as u64,
            blobs,
            tombstones: tombstones.clone(),
            generation: tombstones.generation(),
            delete_epoch: MEDIA_DELETE_EPOCH.load(Ordering::Acquire),
            disk_path: None,
            last_used: 0,
        };

        // 1. HEAD request reads ZERO bytes from blobs and returns full headers + Content-Length.
        let head_resp = serve_media_meta(
            &hub,
            Method::HEAD,
            "asset_vid".to_owned(),
            meta.clone(),
            &HeaderMap::new(),
        )
        .await;
        assert_eq!(head_resp.status(), StatusCode::OK);
        assert_eq!(
            head_resp
                .headers()
                .get(header::CONTENT_LENGTH)
                .unwrap()
                .to_str()
                .unwrap(),
            total.to_string()
        );
        assert_eq!(
            head_resp
                .headers()
                .get(header::ACCEPT_RANGES)
                .unwrap()
                .to_str()
                .unwrap(),
            "bytes"
        );
        let head_body = axum::body::to_bytes(head_resp.into_body(), 1024)
            .await
            .unwrap();
        assert!(head_body.is_empty());
        assert_eq!(reads.load(Ordering::SeqCst), 0);

        // 2. If-None-Match 304 reads ZERO bytes from blobs.
        let mut inm_headers = HeaderMap::new();
        inm_headers.insert(
            header::IF_NONE_MATCH,
            HeaderValue::from_str(&format!("\"{sha256}\"")).unwrap(),
        );
        let not_mod = serve_media_meta(
            &hub,
            Method::GET,
            "asset_vid".to_owned(),
            meta.clone(),
            &inm_headers,
        )
        .await;
        assert_eq!(not_mod.status(), StatusCode::NOT_MODIFIED);
        assert_eq!(reads.load(Ordering::SeqCst), 0);

        // 3. First `Range: bytes=0-1` probe populates BOTH head 256 KB & tail 128 KB slabs.
        let mut probe_headers = HeaderMap::new();
        probe_headers.insert(header::RANGE, HeaderValue::from_static("bytes=0-1"));
        let probe = serve_media_meta(
            &hub,
            Method::GET,
            "asset_vid".to_owned(),
            meta.clone(),
            &probe_headers,
        )
        .await;
        assert_eq!(probe.status(), StatusCode::PARTIAL_CONTENT);
        assert_eq!(
            probe
                .headers()
                .get(header::CONTENT_RANGE)
                .unwrap()
                .to_str()
                .unwrap(),
            format!("bytes 0-1/{total}")
        );
        let probe_bytes = axum::body::to_bytes(probe.into_body(), 1024).await.unwrap();
        assert_eq!(probe_bytes.as_ref(), &payload[0..2]);
        let reads_after_warm = reads.load(Ordering::SeqCst);
        assert!(reads_after_warm > 0);

        // 4. Subsequent head range AND tail `moov` range hit RAM with ZERO additional reads!
        let mut head_range = HeaderMap::new();
        head_range.insert(header::RANGE, HeaderValue::from_static("bytes=0-65535"));
        let r1 = serve_media_meta(
            &hub,
            Method::GET,
            "asset_vid".to_owned(),
            meta.clone(),
            &head_range,
        )
        .await;
        assert_eq!(r1.status(), StatusCode::PARTIAL_CONTENT);
        let r1_bytes = axum::body::to_bytes(r1.into_body(), 128 * 1024)
            .await
            .unwrap();
        assert_eq!(r1_bytes.as_ref(), &payload[0..65_536]);

        let tail_start = total - 65_536;
        let tail_end = total - 1;
        let mut tail_range = HeaderMap::new();
        tail_range.insert(
            header::RANGE,
            HeaderValue::from_str(&format!("bytes={tail_start}-{tail_end}")).unwrap(),
        );
        let r2 =
            serve_media_meta(&hub, Method::GET, "asset_vid".to_owned(), meta, &tail_range).await;
        assert_eq!(r2.status(), StatusCode::PARTIAL_CONTENT);
        let r2_bytes = axum::body::to_bytes(r2.into_body(), 128 * 1024)
            .await
            .unwrap();
        assert_eq!(r2_bytes.as_ref(), &payload[tail_start..=tail_end]);
        assert_eq!(
            reads.load(Ordering::SeqCst),
            reads_after_warm,
            "head and tail range requests must be served from RAM with zero disk reads"
        );
    }

    #[tokio::test]
    async fn stream_blob_uses_single_fd_on_disk_and_aborts_on_tombstone() {
        let blobs = MemBlobs::new()
            .open(std::path::Path::new("stream-blob-test"))
            .unwrap();
        let total = CHUNK + 123_456;
        let data: Vec<u8> = (0..total).map(|i| (i % 251) as u8).collect();
        let temp_path = std::env::temp_dir().join(format!(
            "clarp-media-stream-{}-{}.bin",
            std::process::id(),
            MEDIA_DELETE_EPOCH.load(Ordering::Relaxed)
        ));
        std::fs::write(&temp_path, &data).unwrap();

        let tombstones = crate::gallery::Tombstones::default();
        let body = stream_blob(StreamRequest {
            blobs: blobs.clone(),
            blob: "missing_in_mem.bin".to_owned(),
            disk_path: Some(temp_path.clone()),
            total: total as u64,
            first: 1024,
            length: (total - 1024) as u64,
            tombstone: Some((
                tombstones.clone(),
                "asset_stream".to_owned(),
                tombstones.generation(),
            )),
            short_error: "incomplete media",
        });
        let received = axum::body::to_bytes(body, total + 1024).await.unwrap();
        assert_eq!(received.as_ref(), &data[1024..]);
        let _ = std::fs::remove_file(&temp_path);

        // Mid-stream / pre-stream tombstone aborts cleanly.
        blobs.put("doomed.bin", &data[..4096]).unwrap();
        let gen0 = tombstones.generation();
        tombstones.mark("asset_aborted");
        let aborted = stream_blob(StreamRequest {
            blobs,
            blob: "doomed.bin".to_owned(),
            disk_path: None,
            total: 4096,
            first: 0,
            length: 4096,
            tombstone: Some((tombstones, "asset_aborted".to_owned(), gen0)),
            short_error: "incomplete media",
        });
        assert!(axum::body::to_bytes(aborted, 8192).await.is_err());
    }

    #[test]
    fn mp4_duration_parser_handles_v0_v1_faststart_non_faststart_and_invalid() {
        // 1. Faststart MP4 with mvhd v0 (timescale=1000, duration=12345 => 12345 ms).
        let ftyp = iso_box(b"ftyp", b"isom\x00\x00\x02\x00isommp41");
        let moov_v0 = iso_box(b"moov", &mvhd_v0(1_000, 12_345));
        let mdat = iso_box(b"mdat", &[0u8; 64]);
        let mut faststart = Vec::new();
        faststart.extend_from_slice(&ftyp);
        faststart.extend_from_slice(&moov_v0);
        faststart.extend_from_slice(&mdat);
        let faststart_ms = mp4_duration_from_reader(faststart.len() as u64, |off, want| {
            let start = usize::try_from(off).ok()?;
            let end = start.checked_add(want)?.min(faststart.len());
            Some(faststart[start..end].to_vec())
        });
        assert_eq!(faststart_ms, Some(12_345));

        // 2. 64-bit mvhd v1 preceded by a `udta` box inside `moov` (90_000 timescale, 450_000 dur => 5000 ms).
        let mut moov_v1_body = iso_box(b"udta", &[0u8; 24]);
        moov_v1_body.extend_from_slice(&mvhd_v1(90_000, 450_000));
        let moov_v1 = iso_box(b"moov", &moov_v1_body);
        let mut v1_file = Vec::new();
        v1_file.extend_from_slice(&ftyp);
        v1_file.extend_from_slice(&moov_v1);
        let v1_ms = mp4_duration_from_reader(v1_file.len() as u64, |off, want| {
            let start = usize::try_from(off).ok()?;
            let end = start.checked_add(want)?.min(v1_file.len());
            Some(v1_file[start..end].to_vec())
        });
        assert_eq!(v1_ms, Some(5_000));

        // 3. Non-faststart MP4 with huge 100 MiB 64-bit largesize `mdat` before trailing `moov`.
        //    Verify the parser seeks past `mdat` without ever reading `mdat` payload bytes!
        let mdat_offset = ftyp.len() as u64;
        let mdat_size = 100 * 1024 * 1024u64;
        let mut mdat_hdr = Vec::with_capacity(16);
        mdat_hdr.extend_from_slice(&1u32.to_be_bytes()); // size32 == 1 -> 64-bit largesize
        mdat_hdr.extend_from_slice(b"mdat");
        mdat_hdr.extend_from_slice(&mdat_size.to_be_bytes());
        let trailing_moov = iso_box(b"moov", &mvhd_v0(48_000, 240_000)); // 5000 ms
        let moov_offset = mdat_offset + mdat_size;
        let virtual_total = moov_offset + trailing_moov.len() as u64;
        let non_faststart_ms = mp4_duration_from_reader(virtual_total, |off, want| {
            if off < mdat_offset {
                let s = usize::try_from(off).ok()?;
                let e = (s + want).min(ftyp.len());
                Some(ftyp[s..e].to_vec())
            } else if off == mdat_offset && want <= mdat_hdr.len() {
                Some(mdat_hdr[..want].to_vec())
            } else if off >= moov_offset {
                let s = usize::try_from(off - moov_offset).ok()?;
                let e = (s + want).min(trailing_moov.len());
                Some(trailing_moov[s..e].to_vec())
            } else {
                panic!("parser must skip mdat payload without reading offset {off}");
            }
        });
        assert_eq!(non_faststart_ms, Some(5_000));

        // 4. Fragmented / indefinite duration (0 or u32::MAX) and non-MP4 return None cleanly.
        let mut frag = ftyp.clone();
        frag.extend_from_slice(&iso_box(b"moov", &mvhd_v0(1_000, 0)));
        assert_eq!(
            mp4_duration_from_reader(frag.len() as u64, |off, want| {
                let s = usize::try_from(off).ok()?;
                Some(frag[s..(s + want).min(frag.len())].to_vec())
            }),
            None
        );
        assert_eq!(
            mp4_duration_from_reader(16, |_, _| Some(b"not an mp4 file!".to_vec())),
            None
        );
        assert_eq!(
            mp4_duration_from_reader(16, |_, _| Some(b"\x00\x00\x00\x03ftyp12345678".to_vec())),
            None
        );
    }
}
