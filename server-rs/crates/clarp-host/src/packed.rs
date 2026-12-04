//! What the Host answers whole, it sends gzipped to a client that takes gzip (issue 805).
//!
//! On 25 Nov 2026 a Host of about 310 agents answered the snapshot in about 1.25 MB and the
//! artifact list in about 8.6 MB, the same bytes whatever the phone said it takes; one phone
//! fetched over 400 MB of them in a day. The Python Host gzipped the same answers (its
//! `_send`: JSON and text of 1 KB and more, level 5), and the relay connector already asks
//! for gzip where the relay passes a packed answer through untouched.
//!
//! An answer is packed only when it is whole: its size is known before it is sent. A stream
//! (events, a terminal, a file read in parts) has no known size and goes as it comes, so its
//! framing never waits for a packer. A part of something (a range), a socket's upgrade, an
//! answer already packed, an answer with no body (`HEAD`, 204, 304) and media, which is
//! packed by its own format, go as they are.
//!
//! How it is packed depends on the path it takes (issue 932). Measured on 26 Nov 2026, level 5
//! added about 21 ms to an answer of 1 MB and 45 ms to one of 2 MB read over loopback, where
//! the line costs nothing; through the relay, packing made the same answers several times
//! faster. So a request from this machine that nobody handed on is answered plain when it
//! takes plain; whatever else comes (the LAN, the relay, a proxy, the tailnet, a socket that
//! says nothing) is packed as before. Only the socket decides that a request is from this
//! machine, never a header; a header that says a proxy stood between only takes it off it.
//! Level 1 straight over the LAN was measured too and dropped: it packs about half again as
//! large, and was slower at 25 and 50 Mbit/s for answers of 1 and 2 MB.

use axum::body::{Body, Bytes, HttpBody};
use axum::extract::{ConnectInfo, Request};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use clarp_kernel::trust;
use flate2::{Compression, write::GzEncoder};
use std::collections::VecDeque;
use std::io::Write;
use std::net::SocketAddr;
use std::sync::{Mutex, OnceLock, PoisonError};

use crate::tagged::ExactDigest;

/// Smaller than this, the gzip header and the time cost more than they save.
pub const SMALLEST: u64 = 1024;
/// Larger than this, an answer goes plain: a body of this size is no list an app reads, and
/// packing it would hold a worker thread for long.
pub const LARGEST: u64 = 64 << 20;
/// The Python Host's level: about as small as level 9 for JSON at a third of the time.
const LEVEL: u32 = 5;
/// Fast level for live SSE frames compressed inline per event.
const STREAM_LEVEL: u32 = 1;
/// Zstd compression level and bounded window when a client explicitly advertises `zstd`.
/// `window_log = 18` (256 KiB window) keeps per-compression CCtx scratch near ~1.5 MiB instead
/// of retaining ~10 MiB+ contexts across worker threads.
const ZSTD_LEVEL: i32 = 3;
const ZSTD_WINDOW_LOG: u32 = 18;
/// Brotli quality and window for clients advertising `br` (including iOS `URLSession`).
/// `quality = 3` (`H3`, 256 KiB buckets instead of 4.2 MiB `H54`) and `lgwin = 18` (256 KiB
/// ring buffer) cut per-compression scratch RSS by ~6x and roughly double cold compression speed
/// while keeping repetitive JSON payloads ~85-90% smaller than plain.
const BROTLI_QUALITY: u32 = 3;
const BROTLI_FAST_QUALITY: u32 = 2;
const BROTLI_LGWIN: u32 = 18;
const BROTLI_BUF_SIZE: usize = 16 * 1024;
/// Above this, level 1. Measured on 25 Nov 2026: this packer took about 1.2 s of CPU for a
/// 16 MB list at level 5, about 75 ms a MB. On a real list of 7.4 MB, level 1 packs to 34%
/// where level 5 packs to 27%, in less than half the time; a snapshot of 1.25 MB stays at
/// level 5 (11%).
const FAST_ABOVE: usize = 2 << 20;
const PACKED_CACHE_MAX: usize = 32;
const PACKED_CACHE_MAX_BYTES: usize = 4 << 20;
const PACKED_CACHE_TOTAL_MAX_BYTES: usize = 4 << 20;
/// Bodies at or above this size without an upstream `ExactDigest` (such as `/attention/inbox`,
/// `/agents/archived`, `/voice-catalog`, `/log`) hash the exact bytes on the heavy worker thread
/// before compressing so repeated fetches reuse pre-compressed `Bytes`.
const HASH_FOR_CACHE_MIN: usize = 64 << 10;

type HeavyJob = Box<dyn FnOnce() + Send + 'static>;

fn heavy_worker() -> Option<&'static tokio::sync::mpsc::UnboundedSender<HeavyJob>> {
    static WORKER: OnceLock<Option<tokio::sync::mpsc::UnboundedSender<HeavyJob>>> = OnceLock::new();
    WORKER
        .get_or_init(|| {
            let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<HeavyJob>();
            std::thread::Builder::new()
                .name("clarp-heavy".to_owned())
                .spawn(move || {
                    while let Some(job) = rx.blocking_recv() {
                        job();
                    }
                })
                .ok()
                .map(|_| tx)
        })
        .as_ref()
}

/// Runs CPU-heavy or large-buffer work (compression, multi-MB JSON serialization, SHA-256
/// hashing, dormant log reads) on a single dedicated worker thread so large transient buffers
/// reuse one glibc allocator arena instead of scattering 64 MiB arenas across Tokio's blocking
/// pool threads.
pub(crate) async fn run_heavy<F, R>(job: F) -> Option<R>
where
    F: FnOnce() -> R + Send + 'static,
    R: Send + 'static,
{
    if let Some(tx) = heavy_worker() {
        let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
        match tx.send(Box::new(move || {
            let _ = reply_tx.send(job());
        })) {
            Ok(()) => return reply_rx.await.ok(),
            Err(std::sync::mpsc::SendError(boxed)) => {
                let _ = tokio::task::spawn_blocking(boxed).await;
                return reply_rx.await.ok();
            }
        }
    }
    tokio::task::spawn_blocking(job).await.ok()
}

fn body_digest(plain: &[u8]) -> ExactDigest {
    use sha2::{Digest as _, Sha256};
    let finalized = Sha256::digest(plain);
    let mut raw = [0u8; 16];
    raw.copy_from_slice(&finalized[..16]);
    ExactDigest(raw)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Encoding {
    Gzip,
    Brotli,
    Zstd,
}

impl Encoding {
    fn header_value(self) -> HeaderValue {
        match self {
            Self::Gzip => HeaderValue::from_static("gzip"),
            Self::Brotli => HeaderValue::from_static("br"),
            Self::Zstd => HeaderValue::from_static("zstd"),
        }
    }
}

type PackedEntry = ((ExactDigest, Encoding), Bytes);

struct PackedCache {
    entries: VecDeque<PackedEntry>,
    total_bytes: usize,
}

fn packed_cache() -> &'static Mutex<PackedCache> {
    static CACHE: OnceLock<Mutex<PackedCache>> = OnceLock::new();
    CACHE.get_or_init(|| {
        Mutex::new(PackedCache {
            entries: VecDeque::with_capacity(PACKED_CACHE_MAX),
            total_bytes: 0,
        })
    })
}

fn cached_packed(digest: ExactDigest, encoding: Encoding) -> Option<Bytes> {
    let mut cache = packed_cache()
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let idx = cache
        .entries
        .iter()
        .position(|(key, _)| *key == (digest, encoding))?;
    let entry = cache.entries.remove(idx)?;
    let bytes = entry.1.clone();
    cache.entries.push_back(entry);
    Some(bytes)
}

fn store_packed(digest: ExactDigest, encoding: Encoding, bytes: Bytes) {
    if bytes.len() > PACKED_CACHE_MAX_BYTES {
        return;
    }
    let mut cache = packed_cache()
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    if cache
        .entries
        .iter()
        .any(|(key, _)| *key == (digest, encoding))
    {
        return;
    }
    while cache.entries.len() >= PACKED_CACHE_MAX
        || cache.total_bytes.saturating_add(bytes.len()) > PACKED_CACHE_TOTAL_MAX_BYTES
    {
        let Some((_, evicted)) = cache.entries.pop_front() else {
            break;
        };
        cache.total_bytes = cache.total_bytes.saturating_sub(evicted.len());
    }
    cache.total_bytes = cache.total_bytes.saturating_add(bytes.len());
    cache.entries.push_back(((digest, encoding), bytes));
}

/// Whether a request comes from this machine, handed on by nobody (`trust::local_request`),
/// by the socket it came on: there the line is the machine. A request with no socket (the
/// relay's connector hands its requests in without one) is not; `::ffff:127.0.0.1` is.
pub(crate) fn from_this_machine(request: &Request) -> bool {
    let Some(ConnectInfo(peer)) = request.extensions().get::<ConnectInfo<SocketAddr>>() else {
        return false;
    };
    trust::local_request_ip(
        peer.ip(),
        request
            .headers()
            .iter()
            .map(|(name, value)| (name.as_str(), value.as_bytes())),
    )
}

/// Whether a client takes an answer plain: unless it weighs `identity` at nothing, or weighs
/// `*` at nothing and names no `identity` it takes. A weight that is no number counts as
/// nothing here, so a doubtful header keeps the answer packed as before.
pub(crate) fn takes_plain(accept: &str) -> bool {
    let (mut identity, mut star) = (None::<bool>, None::<bool>);
    for part in accept.split(',') {
        let mut fields = part.split(';');
        let name = fields.next().unwrap_or_default().trim();
        let weight = fields.find_map(|field| {
            let (key, value) = field.split_once('=')?;
            key.trim().eq_ignore_ascii_case("q").then_some(value.trim())
        });
        let taken = weight.is_none_or(|weight| weight.parse::<f32>().is_ok_and(|q| q > 0.0));
        let held = if name.eq_ignore_ascii_case("identity") {
            &mut identity
        } else if name == "*" {
            &mut star
        } else {
            continue;
        };
        *held = Some(held.unwrap_or(true) && taken);
    }
    identity.or(star).unwrap_or(true)
}

/// Whether a request takes plain by all its `Accept-Encoding` fields together: a list may be
/// split over several (RFC 9110, 5.2), and `gzip` in one with `identity;q=0` in the next
/// refuses plain. A field that is no text keeps the answer packed.
fn plain_taken(headers: &HeaderMap) -> bool {
    let mut saw_any = false;
    let (mut identity, mut star) = (None::<bool>, None::<bool>);
    for value in headers.get_all(header::ACCEPT_ENCODING) {
        let Ok(text) = value.to_str() else {
            return false;
        };
        saw_any = true;
        for part in text.split(',') {
            let mut fields = part.split(';');
            let name = fields.next().unwrap_or_default().trim();
            let weight = fields.find_map(|field| {
                let (key, value) = field.split_once('=')?;
                key.trim().eq_ignore_ascii_case("q").then_some(value.trim())
            });
            let taken = weight.is_none_or(|weight| weight.parse::<f32>().is_ok_and(|q| q > 0.0));
            let held = if name.eq_ignore_ascii_case("identity") {
                &mut identity
            } else if name == "*" {
                &mut star
            } else {
                continue;
            };
            *held = Some(held.unwrap_or(true) && taken);
        }
    }
    saw_any && identity.or(star).unwrap_or(true)
}

/// Parses RFC 9110 quality weights for `zstd`, `br`, and `gzip` in a single allocation-free pass
/// across all `Accept-Encoding` header values.
fn chosen_encoding(method: &Method, headers: &HeaderMap) -> Option<Encoding> {
    if method == Method::HEAD || headers.contains_key(header::RANGE) {
        return None;
    }
    let (mut zstd_q, mut br_q, mut gzip_q) = (None::<f32>, None::<f32>, None::<f32>);
    for value in headers.get_all(header::ACCEPT_ENCODING) {
        let Ok(text) = value.to_str() else {
            continue;
        };
        for part in text.split(',') {
            let mut fields = part.split(';');
            let name = fields.next().unwrap_or_default().trim();
            let slot = if name.eq_ignore_ascii_case("zstd") {
                &mut zstd_q
            } else if name.eq_ignore_ascii_case("br") {
                &mut br_q
            } else if name.eq_ignore_ascii_case("gzip") {
                &mut gzip_q
            } else {
                continue;
            };
            let parsed = fields.find_map(|field| {
                let (key, value) = field.split_once('=')?;
                key.trim().eq_ignore_ascii_case("q").then_some(value.trim())
            });
            let q = match parsed {
                None => 1.0_f32,
                Some(raw) => match raw.parse::<f32>() {
                    Ok(q) if q.is_finite() && q > 0.0 => q.min(1.0),
                    _ => 0.0,
                },
            };
            *slot = Some(match *slot {
                Some(prev) => prev.min(q),
                None => q,
            });
        }
    }
    let candidates = [
        (Encoding::Zstd, zstd_q),
        (Encoding::Brotli, br_q),
        (Encoding::Gzip, gzip_q),
    ];
    let mut best: Option<(Encoding, f32)> = None;
    for (enc, q) in candidates {
        let Some(q) = q.filter(|q| *q > 0.0) else {
            continue;
        };
        if best.is_none_or(|(_, best_q)| q > best_q) {
            best = Some((enc, q));
        }
    }
    best.map(|(enc, _)| enc)
}

/// Whether a request takes its answer gzipped: one with a body, whole, from a client that
/// takes gzip.
pub fn asked(method: &Method, headers: &HeaderMap) -> bool {
    method != Method::HEAD
        && !headers.contains_key(header::RANGE)
        && headers
            .get(header::ACCEPT_ENCODING)
            .and_then(|value| value.to_str().ok())
            .is_some_and(clarp_kernel::connector::accepts_gzip)
}

pub async fn layer(request: Request, next: Next) -> Response {
    let encoding = chosen_encoding(request.method(), request.headers());
    let streamed = request
        .uri()
        .query()
        .is_some_and(|query| query.contains("gzip") && stream_asked(Some(query)))
        && asked(request.method(), request.headers());
    let plain_here =
        encoding.is_some() && from_this_machine(&request) && plain_taken(request.headers());
    let response = next.run(request).await;
    if streamed && event_stream(response.status(), response.headers()) {
        return packed_stream(response);
    }
    if !packable(response.status(), response.headers(), response.body()) {
        return response;
    }
    let (mut parts, body) = response.into_parts();
    // What a cache keeps of it depends on what was asked, also when it goes plain.
    parts
        .headers
        .append(header::VARY, HeaderValue::from_static("Accept-Encoding"));
    // From this machine, plain when plain is taken: packing costs more than the line saves.
    let Some(encoding) = encoding.filter(|_| !plain_here) else {
        return Response::from_parts(parts, body);
    };
    // Fast path: if the upstream response carried an ExactDigest and its pre-compressed variant
    // is already cached, serve it directly without polling `to_bytes` on the plain body.
    let plain_len = body
        .size_hint()
        .exact()
        .and_then(|n| usize::try_from(n).ok());
    let digest = parts.extensions.get::<ExactDigest>().copied();
    if let (Some(digest), Some(plain_len)) = (digest, plain_len)
        && let Some(packed) = cached_packed(digest, encoding)
    {
        if packed.len() < plain_len {
            parts.headers.remove(header::CONTENT_LENGTH);
            parts
                .headers
                .insert(header::CONTENT_ENCODING, encoding.header_value());
            return Response::from_parts(parts, Body::from(packed));
        }
        return Response::from_parts(parts, body);
    }
    // The size is known, so the body is already in memory: this reads no stream.
    let Ok(plain) = axum::body::to_bytes(body, usize::MAX).await else {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    };
    // Packing a large list runs on the single heavy worker thread so transient compressor scratch
    // buffers stay in one glibc arena instead of inflating Tokio's blocking pool.
    let packing = plain.clone();
    let packed = run_heavy(move || {
        let key =
            digest.or_else(|| (packing.len() >= HASH_FOR_CACHE_MIN).then(|| body_digest(&packing)));
        if let Some(key) = key
            && let Some(hit) = cached_packed(key, encoding)
        {
            return Some(hit);
        }
        let compressed = match encoding {
            Encoding::Gzip => gzip(&packing),
            Encoding::Brotli => brotli_compress(&packing),
            Encoding::Zstd => zstd_compress(&packing),
        }?;
        let bytes = Bytes::from(compressed);
        if let Some(key) = key
            && bytes.len() < packing.len()
        {
            store_packed(key, encoding, bytes.clone());
        }
        Some(bytes)
    })
    .await
    .flatten();
    match packed {
        Some(packed) if packed.len() < plain.len() => {
            parts.headers.remove(header::CONTENT_LENGTH);
            parts
                .headers
                .insert(header::CONTENT_ENCODING, encoding.header_value());
            Response::from_parts(parts, Body::from(packed))
        }
        _ => Response::from_parts(parts, Body::from(plain)),
    }
}

/// Whether a request for a stream of events asks for it gzipped as well (`gzip=1`, feature
/// `events_slim`, issue 879). An app that does not ask is sent the stream plain, whatever its
/// HTTP stack says it takes: an older app reads it as it always has.
fn stream_asked(query: Option<&str>) -> bool {
    url::form_urlencoded::parse(query.unwrap_or("").as_bytes())
        .any(|(key, value)| key == "gzip" && matches!(value.trim(), "1" | "true" | "yes"))
}

/// Whether an answer is a stream of events that is sent as it is made.
fn event_stream(status: StatusCode, headers: &HeaderMap) -> bool {
    status == StatusCode::OK
        && !headers.contains_key(header::CONTENT_ENCODING)
        && headers
            .get(header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .is_some_and(|kind| {
                kind.trim_start()
                    .to_ascii_lowercase()
                    .starts_with("text/event-stream")
            })
}

/// A stream of events gzipped as one gzip stream, each part flushed as it comes, so that an
/// event is never held back for the next: the client decodes each event when it arrives, and
/// what the events repeat (their keys, the agents' names) is sent once.
fn packed_stream(response: Response) -> Response {
    let (mut parts, body) = response.into_parts();
    parts.headers.remove(header::CONTENT_LENGTH);
    parts
        .headers
        .insert(header::CONTENT_ENCODING, HeaderValue::from_static("gzip"));
    parts
        .headers
        .append(header::VARY, HeaderValue::from_static("Accept-Encoding"));
    let encoder = GzEncoder::new(Vec::with_capacity(256), Compression::new(STREAM_LEVEL));
    let parts_of = futures_util::stream::unfold(
        (body.into_data_stream(), Some(encoder)),
        |(mut inner, encoder)| async move {
            use futures_util::StreamExt;
            let mut encoder = encoder?;
            loop {
                match inner.next().await {
                    Some(Ok(part)) => {
                        let packed = encoder.write_all(&part).and_then(|()| encoder.flush());
                        if packed.is_err() {
                            return None;
                        }
                        if encoder.get_ref().is_empty() {
                            continue;
                        }
                        let out = std::mem::replace(encoder.get_mut(), Vec::with_capacity(256));
                        let out = axum::body::Bytes::from(out);
                        return Some((Ok::<_, axum::Error>(out), (inner, Some(encoder))));
                    }
                    Some(Err(why)) => return Some((Err(why), (inner, None))),
                    // The stream ended: the gzip trailer, and nothing after it.
                    None => {
                        let rest = encoder.finish().ok()?;
                        let rest = axum::body::Bytes::from(rest);
                        return Some((Ok(rest), (inner, None)));
                    }
                }
            }
        },
    );
    Response::from_parts(parts, Body::from_stream(parts_of))
}

/// Whether an answer is one the Host packs for a client that takes gzip.
pub fn packable(status: StatusCode, headers: &HeaderMap, body: &Body) -> bool {
    let whole = body
        .size_hint()
        .exact()
        .is_some_and(|size| (SMALLEST..=LARGEST).contains(&size));
    let bodiless = status.is_informational()
        || matches!(
            status,
            StatusCode::NO_CONTENT | StatusCode::PARTIAL_CONTENT | StatusCode::NOT_MODIFIED
        );
    whole
        && !bodiless
        && !headers.contains_key(header::CONTENT_ENCODING)
        && !headers.contains_key(header::CONTENT_RANGE)
        && headers
            .get(header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .is_some_and(text)
}

/// The kinds the Python Host packs: JSON, text and scripts. An event stream is text but no
/// answer that ends; it is refused here as well as by its unknown size.
fn text(content_type: &str) -> bool {
    let kind = content_type.trim_start();
    let starts_icase = |prefix: &str| {
        kind.get(..prefix.len())
            .is_some_and(|head| head.eq_ignore_ascii_case(prefix))
    };
    !starts_icase("text/event-stream")
        && (starts_icase("application/json")
            || starts_icase("text/")
            || starts_icase("application/javascript"))
}

fn trim_vec(mut buf: Vec<u8>) -> Vec<u8> {
    if buf.capacity() > buf.len() + buf.len() / 8 {
        buf.shrink_to_fit();
    }
    buf
}

pub(crate) fn gzip(plain: &[u8]) -> Option<Vec<u8>> {
    let level = if plain.len() > FAST_ABOVE { 1 } else { LEVEL };
    let mut encoder = GzEncoder::new(Vec::with_capacity(plain.len() / 4), Compression::new(level));
    encoder.write_all(plain).ok()?;
    encoder.finish().ok().map(trim_vec)
}

pub(crate) fn brotli_compress(plain: &[u8]) -> Option<Vec<u8>> {
    let quality = if plain.len() > FAST_ABOVE {
        BROTLI_FAST_QUALITY
    } else {
        BROTLI_QUALITY
    };
    let mut encoder = brotli::CompressorWriter::new(
        Vec::with_capacity((plain.len() / 6).max(512)),
        BROTLI_BUF_SIZE,
        quality,
        BROTLI_LGWIN,
    );
    encoder.write_all(plain).ok()?;
    Some(trim_vec(encoder.into_inner()))
}

/// Compresses via a bounded-window streaming Zstd encoder without allocating a full-size
/// `ZSTD_compressBound` buffer or retaining multi-MB `ZSTD_CCtx` contexts in a global pool.
fn zstd_compress(plain: &[u8]) -> Option<Vec<u8>> {
    let mut encoder = zstd::stream::write::Encoder::new(
        Vec::with_capacity((plain.len() / 6).max(512)),
        ZSTD_LEVEL,
    )
    .ok()?;
    let _ = encoder.window_log(ZSTD_WINDOW_LOG);
    encoder.write_all(plain).ok()?;
    encoder.finish().ok().map(trim_vec)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use axum::Router;
    use axum::routing::get;
    use flate2::read::GzDecoder;
    use std::io::Read;
    use tower::ServiceExt;

    fn big_json() -> String {
        rows_json(400)
    }

    /// About 320 KB: an answer that level 5 packs, larger than the lists of most tests.
    fn medium_json() -> String {
        rows_json(4800)
    }

    fn rows_json(count: usize) -> String {
        let rows: Vec<String> = (0..count)
            .map(|n| {
                format!(r#"{{"session":"agent-{n}","busy":false,"title":"a row of the list"}}"#)
            })
            .collect();
        format!(r#"{{"agents":[{}]}}"#, rows.join(","))
    }

    fn router() -> Router {
        let json = big_json();
        let medium = medium_json();
        let events = || async {
            let parts = futures_util::stream::iter(
                (0..50)
                    .map(|n| Ok::<_, std::io::Error>(format!("data: {n} {}\n\n", "x".repeat(80)))),
            );
            Response::builder()
                .header(header::CONTENT_TYPE, "text/event-stream")
                .body(Body::from_stream(parts))
                .unwrap()
        };
        let picture = || async {
            Response::builder()
                .header(header::CONTENT_TYPE, "image/png")
                .body(Body::from(vec![7u8; 4096]))
                .unwrap()
        };
        let ranged = || async {
            Response::builder()
                .status(StatusCode::PARTIAL_CONTENT)
                .header(header::CONTENT_TYPE, "text/plain")
                .header(header::CONTENT_RANGE, "bytes 0-4095/9000")
                .body(Body::from("y".repeat(4096)))
                .unwrap()
        };
        let small = || async { axum::Json(serde_json::json!({"ok": true})) };
        Router::new()
            .route(
                "/big",
                get(move || {
                    let json = json.clone();
                    async move { ([(header::CONTENT_TYPE, "application/json")], json) }
                }),
            )
            .route(
                "/medium",
                get(move || {
                    let medium = medium.clone();
                    async move { ([(header::CONTENT_TYPE, "application/json")], medium) }
                }),
            )
            .route("/events", get(events))
            .route("/picture", get(picture))
            .route("/ranged", get(ranged))
            .route("/small", get(small))
            .layer(axum::middleware::from_fn(layer))
    }

    async fn fetch(path: &str, accept: Option<&str>) -> (Response, Vec<u8>) {
        let mut request = Request::builder().uri(path);
        if let Some(accept) = accept {
            request = request.header(header::ACCEPT_ENCODING, accept);
        }
        let response = router()
            .oneshot(request.body(Body::empty()).unwrap())
            .await
            .unwrap();
        let (parts, body) = response.into_parts();
        let bytes = axum::body::to_bytes(body, usize::MAX).await.unwrap();
        (Response::from_parts(parts, Body::empty()), bytes.to_vec())
    }

    /// A request as it comes on a socket from `peer` (`None`: as the relay's connector hands
    /// one in, with no socket), with its headers.
    async fn fetch_from(
        peer: Option<&str>,
        path: &str,
        headers: &[(&str, &str)],
    ) -> (Response, Vec<u8>) {
        let mut request = Request::builder().uri(path);
        for (name, value) in headers {
            request = request.header(*name, *value);
        }
        let mut request = request.body(Body::empty()).unwrap();
        if let Some(peer) = peer {
            let peer: SocketAddr = peer.parse().unwrap();
            request.extensions_mut().insert(ConnectInfo(peer));
        }
        let response = router().oneshot(request).await.unwrap();
        let (parts, body) = response.into_parts();
        let bytes = axum::body::to_bytes(body, usize::MAX).await.unwrap();
        (Response::from_parts(parts, Body::empty()), bytes.to_vec())
    }

    fn decoded(packed: &[u8]) -> Vec<u8> {
        let mut decoded = Vec::new();
        GzDecoder::new(packed).read_to_end(&mut decoded).unwrap();
        decoded
    }

    fn encoding(response: &Response) -> Option<&str> {
        response
            .headers()
            .get(header::CONTENT_ENCODING)
            .and_then(|value| value.to_str().ok())
    }

    #[tokio::test]
    async fn a_large_json_answer_is_gzipped_when_asked_and_decodes_to_the_plain_one() {
        let (plain_response, plain) = fetch("/big", None).await;
        assert_eq!(encoding(&plain_response), None);
        assert_eq!(plain, big_json().into_bytes());
        assert_eq!(
            plain_response.headers().get(header::VARY).unwrap(),
            "Accept-Encoding"
        );

        let (packed_response, packed) = fetch("/big", Some("gzip, deflate")).await;
        assert_eq!(encoding(&packed_response), Some("gzip"));
        assert_eq!(
            packed_response.headers().get(header::VARY).unwrap(),
            "Accept-Encoding"
        );
        assert!(
            packed.len() * 4 < plain.len(),
            "{} of {}",
            packed.len(),
            plain.len()
        );
        let mut decoded = Vec::new();
        GzDecoder::new(&packed[..])
            .read_to_end(&mut decoded)
            .unwrap();
        assert_eq!(decoded, plain);
    }

    #[tokio::test]
    async fn brotli_is_negotiated_for_ios_default_and_respects_quality_weights() {
        let plain = big_json().into_bytes();
        let (br_response, br_body) = fetch("/big", Some("gzip, deflate, br")).await;
        assert_eq!(encoding(&br_response), Some("br"));
        assert_eq!(
            br_response.headers().get(header::VARY).unwrap(),
            "Accept-Encoding"
        );
        let mut decoded = Vec::new();
        brotli::Decompressor::new(&br_body[..], 4096)
            .read_to_end(&mut decoded)
            .unwrap();
        assert_eq!(decoded, plain);
        assert!(
            br_body.len() * 4 < plain.len(),
            "{} of {}",
            br_body.len(),
            plain.len()
        );

        let (no_br, _) = fetch("/big", Some("br;q=0, gzip")).await;
        assert_eq!(encoding(&no_br), Some("gzip"));

        let (prefer_gz, _) = fetch("/big", Some("br;q=0.5, gzip;q=1.0")).await;
        assert_eq!(encoding(&prefer_gz), Some("gzip"));

        let (prefer_zstd, _) = fetch("/big", Some("zstd, br, gzip")).await;
        assert_eq!(encoding(&prefer_zstd), Some("zstd"));
    }

    #[tokio::test]
    async fn gzip_weighed_at_nothing_is_not_taken() {
        let (response, body) = fetch("/big", Some("gzip;q=0, identity")).await;
        assert_eq!(encoding(&response), None);
        assert_eq!(body, big_json().into_bytes());
    }

    #[tokio::test]
    async fn a_stream_is_never_packed() {
        let (response, body) = fetch("/events", Some("gzip")).await;
        assert_eq!(encoding(&response), None);
        assert!(response.headers().get(header::VARY).is_none());
        assert!(body.starts_with(b"data: 0 "));
    }

    #[tokio::test]
    async fn a_stream_that_asks_is_gzipped_event_by_event() {
        // Without gzip in the header, the word alone packs nothing.
        let (response, body) = fetch("/events?gzip=1", None).await;
        assert_eq!(encoding(&response), None);
        assert!(body.starts_with(b"data: 0 "));

        let (response, packed) = fetch("/events?live=a&gzip=1", Some("gzip")).await;
        assert_eq!(encoding(&response), Some("gzip"));
        assert_eq!(
            response.headers().get(header::VARY).unwrap(),
            "Accept-Encoding"
        );
        let mut decoded = Vec::new();
        GzDecoder::new(&packed[..])
            .read_to_end(&mut decoded)
            .unwrap();
        let plain: String = (0..50)
            .map(|n| format!("data: {n} {}\n\n", "x".repeat(80)))
            .collect();
        assert_eq!(decoded, plain.into_bytes());
        assert!(
            packed.len() * 3 < decoded.len(),
            "{} of {}",
            packed.len(),
            decoded.len()
        );
    }

    #[tokio::test]
    async fn each_event_of_a_packed_stream_can_be_read_when_it_comes() {
        let request = Request::builder()
            .uri("/events?gzip=1")
            .header(header::ACCEPT_ENCODING, "gzip")
            .body(Body::empty())
            .unwrap();
        let response = router().oneshot(request).await.unwrap();
        let mut parts = response.into_body().into_data_stream();
        let mut decoder = flate2::write::GzDecoder::new(Vec::new());
        use futures_util::StreamExt;
        use std::io::Write;
        for n in 0..3 {
            let part = parts.next().await.unwrap().unwrap();
            decoder.write_all(&part).unwrap();
            decoder.flush().unwrap();
            let read = String::from_utf8(std::mem::take(decoder.get_mut())).unwrap();
            assert_eq!(
                read,
                format!("data: {n} {}\n\n", "x".repeat(80)),
                "event {n} whole on its own"
            );
        }
    }

    #[tokio::test]
    async fn media_a_range_and_a_small_answer_go_as_they_are() {
        for path in ["/picture", "/ranged", "/small"] {
            let (response, _) = fetch(path, Some("gzip")).await;
            assert_eq!(encoding(&response), None, "{path}");
        }
    }

    const LOOPBACK: &str = "127.0.0.1:50123";

    #[tokio::test]
    async fn from_this_machine_an_answer_goes_plain_when_plain_is_taken() {
        for peer in [LOOPBACK, "[::1]:50123", "[::ffff:127.0.0.1]:50123"] {
            let (response, body) =
                fetch_from(Some(peer), "/big", &[("accept-encoding", "gzip")]).await;
            assert_eq!(encoding(&response), None, "{peer}");
            assert_eq!(
                response.headers().get(header::VARY).unwrap(),
                "Accept-Encoding"
            );
            assert_eq!(body, big_json().into_bytes(), "{peer}");
        }
        // A page this machine served is from this machine too.
        let (response, _) = fetch_from(
            Some(LOOPBACK),
            "/big",
            &[
                ("accept-encoding", "gzip"),
                ("origin", "http://localhost:8765"),
            ],
        )
        .await;
        assert_eq!(encoding(&response), None);
    }

    #[tokio::test]
    async fn from_this_machine_a_client_that_refuses_plain_is_still_sent_gzip() {
        for accept in [
            "gzip, identity;q=0",
            "gzip, *;q=0",
            "gzip;q=1, identity; q=0.000",
            "gzip, identity;q=nothing",
        ] {
            let (response, packed) =
                fetch_from(Some(LOOPBACK), "/big", &[("accept-encoding", accept)]).await;
            assert_eq!(encoding(&response), Some("gzip"), "{accept}");
            assert_eq!(decoded(&packed), big_json().into_bytes(), "{accept}");
        }
        // The list split over two fields: `gzip`, then `identity;q=0` in the next.
        let (response, packed) = fetch_from(
            Some(LOOPBACK),
            "/big",
            &[
                ("accept-encoding", "gzip"),
                ("accept-encoding", "identity;q=0"),
            ],
        )
        .await;
        assert_eq!(encoding(&response), Some("gzip"));
        assert_eq!(decoded(&packed), big_json().into_bytes());
        // `*` at nothing, but `identity` named as taken: plain.
        let (response, _) = fetch_from(
            Some(LOOPBACK),
            "/big",
            &[("accept-encoding", "gzip, *;q=0, identity")],
        )
        .await;
        assert_eq!(encoding(&response), None);
    }

    #[tokio::test]
    async fn a_proxy_on_this_machine_is_no_fast_path() {
        // Tailscale Serve, a tunnel, a forwarding proxy, a page from elsewhere: all enter on
        // loopback, and are packed as before.
        for marker in [
            ("x-forwarded-for", "100.101.102.103"),
            ("tailscale-user-login", "someone@example.com"),
            ("forwarded", "for=192.0.2.60"),
            ("cf-connecting-ip", "192.0.2.60"),
            ("x-clarp-transport", "relay"),
            ("origin", "https://elsewhere.example"),
            ("sec-fetch-site", "cross-site"),
        ] {
            let (response, packed) = fetch_from(
                Some(LOOPBACK),
                "/big",
                &[("accept-encoding", "gzip"), marker],
            )
            .await;
            assert_eq!(encoding(&response), Some("gzip"), "{marker:?}");
            assert_eq!(packed, gzip(big_json().as_bytes()).unwrap(), "{marker:?}");
        }
    }

    #[tokio::test]
    async fn off_this_machine_an_answer_is_packed_as_before() {
        let medium = medium_json().into_bytes();
        let wanted = gzip(&medium).unwrap();
        // The LAN (straight, v4, mapped and v6), the tailnet, the internet and the relay (no
        // socket): level 5, byte for byte what the Host sent before issue 932.
        for peer in [
            Some("192.168.1.20:50123"),
            Some("[::ffff:172.20.1.9]:50123"),
            Some("[fe80::1]:50123"),
            Some("100.101.102.103:50123"),
            Some("[fd7a:115c:a1e0::1]:50123"),
            Some("203.0.113.9:50123"),
            None,
        ] {
            let (response, packed) =
                fetch_from(peer, "/medium", &[("accept-encoding", "gzip")]).await;
            assert_eq!(encoding(&response), Some("gzip"), "{peer:?}");
            assert!(packed == wanted, "{peer:?}");
            assert_eq!(decoded(&packed), medium, "{peer:?}");
        }
    }

    #[tokio::test]
    async fn a_stream_asked_with_gzip_is_gzipped_on_every_path() {
        for peer in [Some(LOOPBACK), Some("192.168.1.20:50123"), None] {
            let (response, packed) =
                fetch_from(peer, "/events?gzip=1", &[("accept-encoding", "gzip")]).await;
            assert_eq!(encoding(&response), Some("gzip"), "{peer:?}");
            assert!(decoded(&packed).starts_with(b"data: 0 "), "{peer:?}");
        }
    }

    #[test]
    fn plain_is_taken_unless_it_is_weighed_at_nothing() {
        for accept in [
            "gzip",
            "gzip, deflate, br",
            "identity",
            "*",
            "gzip, *;q=0, identity;q=0.5",
            "",
        ] {
            assert!(takes_plain(accept), "{accept:?}");
        }
        for accept in [
            "gzip, identity;q=0",
            "gzip, IDENTITY ; Q=0.0",
            "gzip, *;q=0",
            "gzip, *;q=0, identity;q=0",
            "gzip, identity, identity;q=0",
            "gzip, identity;q=-1",
        ] {
            assert!(!takes_plain(accept), "{accept:?}");
        }
    }

    #[tokio::test]
    async fn a_request_for_a_range_is_answered_plain() {
        let request = Request::builder()
            .uri("/big")
            .header(header::ACCEPT_ENCODING, "gzip")
            .header(header::RANGE, "bytes=0-10")
            .body(Body::empty())
            .unwrap();
        let response = router().oneshot(request).await.unwrap();
        assert_eq!(encoding(&response), None);
    }

    #[tokio::test]
    async fn zstd_is_negotiated_when_explicitly_advertised_and_decodes_identically() {
        let (response, packed) = fetch("/big", Some("zstd, gzip")).await;
        assert_eq!(encoding(&response), Some("zstd"));
        let plain = zstd::decode_all(&packed[..]).unwrap();
        assert_eq!(plain, big_json().into_bytes());

        let (fallback, gz_packed) = fetch("/big", Some("zstd;q=0, gzip")).await;
        assert_eq!(encoding(&fallback), Some("gzip"));
        assert_eq!(decoded(&gz_packed), big_json().into_bytes());
    }

    #[tokio::test]
    async fn run_heavy_executes_jobs_and_bounded_window_zstd_and_brotli_roundtrip() {
        let sum = run_heavy(|| 21usize + 21usize).await;
        assert_eq!(sum, Some(42));

        let medium = medium_json().into_bytes();
        let zstd_out = zstd_compress(&medium).unwrap();
        assert!(zstd_out.len() * 4 < medium.len());
        assert_eq!(zstd::decode_all(&zstd_out[..]).unwrap(), medium);

        let br_out = brotli_compress(&medium).unwrap();
        assert!(br_out.len() * 4 < medium.len());
        let mut decoded = Vec::new();
        brotli::Decompressor::new(&br_out[..], 4096)
            .read_to_end(&mut decoded)
            .unwrap();
        assert_eq!(decoded, medium);
    }
}
