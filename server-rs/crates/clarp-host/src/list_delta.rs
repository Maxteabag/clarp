//! Optional instance manipulation for the two tagged lists. The normal read, authorization,
//! privacy filter, conditional check and content negotiation all finish first. Only replace
//! a full response when the patch beats the actual representation chosen for this request.
use axum::body::{Body, Bytes, HttpBody};
use axum::extract::{Request, State};
use axum::http::{HeaderValue, Method, StatusCode, header};
use axum::middleware::Next;
use axum::response::Response;
use sha2::{Digest, Sha256};
use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex, PoisonError};

use crate::tagged::{Caller, ExactDigest};

const TOKEN: &str = "pod-copy";
const MAX: usize = 4 << 20;
const BUDGET: usize = 12 << 20;
const MIN: usize = 4096;
const MAX_RECORDS: usize = 16384;
// Includes negotiation, exact base id, IM, Delta-Base and content type changes.
const HEADROOM: usize = 192;

pub(crate) fn eligible(size: u64) -> bool {
    (MIN as u64..=MAX as u64).contains(&size)
}

#[derive(Clone)]
pub(crate) struct Source(pub Bytes);

#[derive(Clone, Default)]
pub(crate) struct Cache(Arc<Mutex<VecDeque<Base>>>);

#[derive(PartialEq)]
struct Scope {
    caller: Caller,
    key: [u8; 32],
}

struct Base {
    scope: Scope,
    tag: HeaderValue,
    // Artifact tags deliberately ignore clock digits. Never use another
    // client's different exact bytes just because its weak tag matched.
    exact: Option<String>,
    bytes: Bytes,
}

impl Cache {
    fn exchange(
        &self,
        next: Base,
        held: Option<&HeaderValue>,
        base_hash: Option<&str>,
    ) -> Option<Bytes> {
        let mut ring = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let prior = held.and_then(|tag| {
            ring.iter()
                .rev()
                .find(|b| b.scope == next.scope && &b.tag == tag && b.exact.as_deref() == base_hash)
                .map(|b| b.bytes.clone())
        });
        ring.retain(|b| b.scope != next.scope || b.tag != next.tag || b.exact != next.exact);
        let mut size = next.bytes.len() + ring.iter().map(|b| b.bytes.len()).sum::<usize>();
        while ring.len() >= 16 || size > BUDGET {
            size -= ring.pop_front()?.bytes.len();
        }
        ring.push_back(next);
        prior
    }
}

fn negotiation(request: &Request) -> Option<[u8; 32]> {
    let headers = request.headers();
    if request.method() != Method::GET
        || !matches!(request.uri().path(), "/agents/snapshot" | "/artifacts")
        || headers.contains_key(header::RANGE)
        || (headers.contains_key(header::ACCEPT_ENCODING) && !crate::packed::plain_taken(headers))
        || headers.get("a-im")? != TOKEN
        || headers.get_all("a-im").iter().count() != 1
        || headers.get_all("x-pod-base").iter().count() > 1
        || headers.get_all(header::IF_NONE_MATCH).iter().count() > 1
        || headers.get_all(header::AUTHORIZATION).iter().count() != 1
    {
        return None;
    }
    let mut digest = Sha256::new();
    digest.update(headers.get(header::AUTHORIZATION)?.as_bytes());
    digest.update([0]);
    digest.update(request.uri().path_and_query()?.as_str().as_bytes());
    Some(digest.finalize().into())
}

#[derive(Clone, Copy)]
pub(crate) struct Requested;

pub(crate) async fn layer(State(cache): State<Cache>, mut req: Request, next: Next) -> Response {
    let Some(key) = negotiation(&req) else {
        return next.run(req).await;
    };
    let held = req.headers().get(header::IF_NONE_MATCH).cloned();
    let artifacts = req.uri().path() == "/artifacts";
    let base_hash = req.headers().get("x-pod-base").cloned();
    req.extensions_mut().insert(Requested);
    let mut reply = next.run(req).await;
    let Some(Source(bytes)) = reply.extensions_mut().remove::<Source>() else {
        return reply;
    };
    let Some(caller) = reply.extensions().get::<Caller>().cloned() else {
        return reply;
    };
    let Some(tag) = reply.headers().get(header::ETAG).cloned() else {
        return reply;
    };
    if reply.status() != StatusCode::OK {
        return reply;
    }
    let exact = if artifacts {
        let Some(digest) = reply.extensions().get::<ExactDigest>() else {
            return reply;
        };
        Some(crate::tagged::hex16(&digest.0))
    } else {
        None
    };
    let base = Base {
        exact,
        scope: Scope { caller, key },
        tag,
        bytes: bytes.clone(),
    };
    let Some(prior) = cache.exchange(
        base,
        held.as_ref(),
        base_hash.as_ref().and_then(|v| v.to_str().ok()),
    ) else {
        return reply;
    };
    let Some(limit) = reply.body().size_hint().exact() else {
        return reply;
    };
    let encoding = reply.headers().get(header::CONTENT_ENCODING).cloned();
    let Some((patch, packed)) = crate::packed::run_heavy(move || {
        let patch = encode(&prior, &bytes, limit as usize)?;
        Some(pack_patch(patch, encoding.as_ref()))
    })
    .await
    .flatten() else {
        return reply;
    };
    *reply.status_mut() = StatusCode::IM_USED;
    *reply.body_mut() = Body::from(patch);
    reply.extensions_mut().remove::<ExactDigest>();
    let headers = reply.headers_mut();
    headers.remove(header::CONTENT_LENGTH);
    if !packed {
        headers.remove(header::CONTENT_ENCODING);
    }
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/octet-stream"),
    );
    headers.insert("im", HeaderValue::from_static(TOKEN));
    headers.append(header::VARY, HeaderValue::from_static("A-IM, X-Pod-Base"));
    if let Some(tag) = held {
        headers.insert("delta-base", tag);
    }
    reply
}

// A changed row can itself be repetitive JSON. Reuse the selected coding
// only if it also beats the raw delta including Content-Encoding overhead.
fn pack_patch(patch: Vec<u8>, encoding: Option<&HeaderValue>) -> (Vec<u8>, bool) {
    if patch.len() >= 256 {
        let candidate = match encoding.and_then(|value| value.to_str().ok()) {
            Some("br") => crate::packed::brotli_compress(&patch),
            Some("zstd") => crate::packed::zstd_compress(&patch),
            Some("gzip") => crate::packed::gzip(&patch),
            _ => None,
        };
        if let Some(smaller) = candidate
            && smaller.len() + 24 < patch.len()
        {
            return (smaller, true);
        }
    }
    (patch, false)
}

fn number(out: &mut Vec<u8>, mut n: usize) {
    while n >= 128 {
        out.push((n as u8) | 128);
        n >>= 7;
    }
    out.push(n as u8);
}

// Sample the old body, then extend each hit both ways to recover unaligned boundaries.
// Absolute offsets let whole rows move without turning every later row into a literal.
fn encode(old: &[u8], new: &[u8], limit: usize) -> Option<Vec<u8>> {
    const ANCHOR: usize = 16;
    let budget = limit.checked_sub(HEADROOM)?.min(512 << 10);
    if budget < 36 {
        return None;
    }
    let index: HashMap<&[u8], usize> = old
        .windows(ANCHOR)
        .enumerate()
        .step_by(64)
        .map(|(offset, key)| (key, offset))
        .collect();
    let mut out = Sha256::digest(new).to_vec();
    number(&mut out, new.len());
    let (mut pos, mut start, mut records) = (0, 0, 0);
    let mut expected = 0usize;
    while pos + ANCHOR <= new.len() {
        // A future anchor can recover at most one index stride of
        // unsampled prefix before its match. Quit early on unrelated bodies.
        if out.len() + (pos - start).saturating_sub(64) > budget || records >= MAX_RECORDS {
            return None;
        }
        let key = &new[pos..pos + ANCHOR];
        let offset = expected + (pos - start);
        let hit = if old.get(offset..offset + ANCHOR) == Some(key) {
            offset
        } else if let Some(&hit) = index.get(key) {
            hit
        } else {
            pos += 1;
            continue;
        };
        let mut from = hit;
        let floor = start.max(pos.saturating_sub(64));
        while pos > floor && from > 0 && old[from - 1] == new[pos - 1] {
            from -= 1;
            pos -= 1;
        }
        if start < pos {
            number(&mut out, (pos - start) << 1);
            out.extend_from_slice(&new[start..pos]);
            records += 1;
        }
        let mut end = hit + ANCHOR;
        while end < old.len() && new.get(pos + end - from) == Some(&old[end]) {
            end += 1;
        }
        number(&mut out, ((end - from) << 1) | 1);
        number(&mut out, from);
        records += 1;
        pos += end - from;
        start = pos;
        expected = end;
    }
    if start < new.len() {
        number(&mut out, (new.len() - start) << 1);
        out.extend_from_slice(&new[start..]);
        records += 1;
    }
    (records <= MAX_RECORDS && out.len() < budget).then_some(out)
}

#[cfg(test)]
#[path = "list_delta_tests.rs"]
mod tests;
