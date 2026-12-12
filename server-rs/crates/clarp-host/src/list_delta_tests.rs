#![allow(clippy::unwrap_used, clippy::expect_used)]
use super::*;
use crate::bound_privacy::Reader;
use axum::Router;
use axum::http::HeaderMap;
use axum::middleware::{from_fn, from_fn_with_state};
use axum::response::IntoResponse;
use axum::routing::get;
use tower::ServiceExt;

fn number_from(input: &mut &[u8]) -> usize {
    let mut value = 0;
    for shift in (0..28).step_by(7) {
        let next = input[0];
        *input = &input[1..];
        value |= usize::from(next & 127) << shift;
        if next < 128 {
            return value;
        }
    }
    panic!("unterminated integer")
}

fn apply(base: &[u8], patch: &[u8]) -> Vec<u8> {
    let (expected, mut input) = patch.split_at(32);
    let size = number_from(&mut input);
    let mut out = Vec::new();
    while !input.is_empty() {
        let op = number_from(&mut input);
        let len = op >> 1;
        assert!(len > 0);
        if op & 1 == 0 {
            out.extend_from_slice(&input[..len]);
            input = &input[len..];
        } else {
            let offset = number_from(&mut input);
            out.extend_from_slice(&base[offset..offset + len]);
        }
    }
    assert_eq!(out.len(), size);
    assert_eq!(expected, &Sha256::digest(&out)[..]);
    out
}

#[test]
fn shifted_reordered_and_mutating_records_round_trip() {
    let old: Vec<u8> = (0..2048u32).flat_map(u32::to_be_bytes).collect();
    for shift in 0..128 {
        let mut new = old.clone();
        new.rotate_left(shift * 7);
        new.splice(shift..shift + 8, "å🌎".bytes());
        new.splice(3300..3700, old[5600..6400].iter().copied());
        new.extend_from_slice(b"tail");
        let encoded = encode(&old, &new, 2048).unwrap();
        assert_eq!(apply(&old, &encoded), new);
        assert!(encode(&old, &new, encoded.len() + HEADROOM).is_none());
    }
    assert!(encode(&old, &vec![255; 4096], 4096).is_none());
    assert!(encode(&old, &old, 80).is_none());
}

#[test]
fn cache_is_bounded_and_scope_includes_reader_and_device_class() {
    let cache = Cache::default();
    let make = |key, limited, reader| Base {
        scope: Scope {
            caller: Caller { reader, limited },
            key: [key; 32],
        },
        tag: HeaderValue::from_static("same"),
        exact: None,
        bytes: Bytes::from(vec![key; MAX]),
    };
    let held = HeaderValue::from_static("same");
    assert!(
        cache
            .exchange(make(1, false, Reader::Owner), None, None)
            .is_none()
    );
    assert!(
        cache
            .exchange(make(1, true, Reader::Owner), Some(&held), None)
            .is_none()
    );
    assert!(
        cache
            .exchange(make(1, false, Reader::Unknown), Some(&held), None)
            .is_none()
    );
    assert!(
        cache
            .exchange(make(1, false, Reader::Owner), Some(&held), None)
            .is_some()
    );
    for i in 2..7 {
        assert!(
            cache
                .exchange(make(i, false, Reader::Owner), Some(&held), None)
                .is_none()
        );
    }
    assert_eq!(cache.0.lock().unwrap().len(), BUDGET / MAX);
    assert!(
        cache
            .exchange(make(1, false, Reader::Owner), Some(&held), None)
            .is_none()
    );
}

fn rows(value: &str) -> Vec<u8> {
    serde_json::to_vec(&serde_json::json!({
        "agents": (0..500).map(|n| format!("agent-{n:03} in room {}", n * 37)).collect::<Vec<_>>(),
        "selected":value,
    }))
    .unwrap()
}

fn server() -> Router {
    async fn list(headers: HeaderMap) -> Response {
        let version = headers["version"].to_str().unwrap();
        let bytes = rows(version);
        let mut reply = ([(header::CONTENT_TYPE, "application/json")], bytes).into_response();
        if !headers.contains_key("unguarded") {
            reply.extensions_mut().insert(Caller {
                reader: Reader::Owner,
                limited: false,
            });
        }
        if headers.contains_key("pretagged") {
            reply
                .extensions_mut()
                .insert(crate::tagged::body_exact_digest(&rows(version)));
            reply
                .headers_mut()
                .insert(header::ETAG, format!("W/\"{version}\"").parse().unwrap());
        }
        reply
    }
    Router::new()
        .route("/agents/snapshot", get(list))
        .route("/artifacts", get(list))
        .layer(from_fn(crate::tagged::layer))
        .layer(from_fn(crate::packed::layer))
        .layer(from_fn_with_state(Cache::default(), layer))
}

async fn fetch(app: &Router, path: &str, version: &str, extra: &[(&str, &str)]) -> Response {
    let mut builder = Request::builder().uri(path).header("version", version);
    for (name, default) in [
        ("authorization", "Bearer alice"),
        ("a-im", TOKEN),
        ("accept-encoding", "br"),
    ] {
        if !extra.iter().any(|&(key, _)| key == name) {
            builder = builder.header(name, default);
        }
    }
    for &(key, value) in extra {
        builder = builder.header(key, value);
    }
    app.clone()
        .oneshot(builder.body(Body::empty()).unwrap())
        .await
        .unwrap()
}

#[tokio::test]
async fn authorized_deltas_use_original_json_and_beat_brotli_including_overhead() {
    let app = server();
    for (path, pretagged) in [("/agents/snapshot", false), ("/artifacts", true)] {
        let mut headers = Vec::new();
        if pretagged {
            headers.push(("pretagged", "1"));
        }
        let first = fetch(&app, path, "one", &headers).await;
        assert_eq!(first.status(), 200);
        assert_eq!(first.headers()[header::CONTENT_ENCODING], "br");
        let tag = first.headers()[header::ETAG].to_str().unwrap();
        let exact = crate::tagged::hex16(&crate::tagged::body_exact_digest(&rows("one")).0);
        headers.push(("if-none-match", tag));
        if pretagged {
            assert_eq!(fetch(&app, path, "two", &headers).await.status(), 200);
            headers.push(("x-pod-base", exact.as_str()));
        }
        if !pretagged {
            assert_eq!(fetch(&app, path, "one", &headers).await.status(), 304);
        }
        let changed = fetch(&app, path, "two", &headers).await;
        assert_eq!(changed.status(), 226);
        assert_eq!(changed.headers()["delta-base"], tag);
        assert_eq!(changed.headers()["im"], TOKEN);
        assert_eq!(changed.headers()[header::CACHE_CONTROL], "no-store");
        assert!(!changed.headers().contains_key(header::CONTENT_ENCODING));
        assert_ne!(changed.headers()[header::ETAG], tag);
        assert!(changed.extensions().get::<ExactDigest>().is_none());
        let bytes = axum::body::to_bytes(changed.into_body(), MAX)
            .await
            .unwrap();
        assert_eq!(apply(&rows("one"), &bytes), rows("two"));
        assert!(
            bytes.len() + HEADROOM < crate::packed::brotli_compress(&rows("two")).unwrap().len()
        );
    }
}

#[tokio::test]
async fn fallback_on_unknown_credential_query_reader_or_encoding() {
    let path = "/agents/snapshot";
    let app = server();
    let first = fetch(&app, path, "one", &[]).await;
    let tag = first.headers()[header::ETAG].to_str().unwrap();
    for (key, value) in [
        ("authorization", "Bearer bob"),
        ("a-im", "unknown"),
        ("unguarded", "1"),
        ("range", "bytes=0-99"),
        ("accept-encoding", "br, identity;q=0"),
        ("a-im", "pod-copy;q=0"),
    ] {
        let reply = fetch(&app, path, "two", &[("if-none-match", tag), (key, value)]).await;
        assert_eq!(reply.status(), 200, "{key}");
        assert!(!reply.headers().contains_key("im"));
    }
    for other in ["/agents/snapshot?include_archived=0", "/artifacts"] {
        let reply = fetch(&app, other, "two", &[("if-none-match", tag)]).await;
        assert_eq!(reply.status(), 200);
    }
}

#[test]
fn different_clock_digits_need_different_copy_bases() {
    let cache = Cache::default();
    let held = HeaderValue::from_static("weak");
    let make = |clock: &str| Base {
        scope: Scope {
            caller: Caller {
                reader: Reader::Owner,
                limited: false,
            },
            key: [1; 32],
        },
        tag: held.clone(),
        exact: Some(clock.into()),
        bytes: Bytes::copy_from_slice(clock.as_bytes()),
    };
    cache.exchange(make("first"), None, None);
    cache.exchange(make("second"), None, None);
    assert!(cache.exchange(make("third"), Some(&held), None).is_none());
    assert!(
        cache
            .exchange(make("third"), Some(&held), Some("bad"))
            .is_none()
    );
    assert_eq!(
        cache
            .exchange(make("third"), Some(&held), Some("first"))
            .unwrap(),
        "first"
    );
    assert_eq!(
        cache
            .exchange(make("third"), Some(&held), Some("second"))
            .unwrap(),
        "second"
    );
}

#[test]
fn compressed_literals_use_the_negotiated_codec_only_when_smaller() {
    let patch = vec![b'a'; 4096];
    for coding in ["gzip", "zstd", "br"] {
        let (compressed, kept) = pack_patch(patch.clone(), Some(&HeaderValue::from_static(coding)));
        assert!(kept);
        assert!(compressed.len() + 24 < patch.len());
        let (short, kept) = pack_patch(vec![1, 2, 3], Some(&HeaderValue::from_static(coding)));
        assert!(!kept);
        assert_eq!(short, [1, 2, 3]);
    }
    assert_eq!(pack_patch(patch.clone(), None), (patch, false));
}
