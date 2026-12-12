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

#[tokio::test]
async fn mobile_events_only_batch_ready_frames_in_order() {
    use futures_util::StreamExt;
    let request = Request::builder()
        .uri("/events?gzip=1")
        .header("x-pod-stream", "mobile-v1")
        .header(header::ACCEPT_ENCODING, "gzip")
        .body(Body::empty())
        .unwrap();
    let response = router().oneshot(request).await.unwrap();
    let mut chunks = response.into_body().into_data_stream();
    let mut sizes = Vec::new();
    let mut compressed = Vec::new();
    while let Some(chunk) = chunks.next().await {
        let chunk = chunk.unwrap();
        compressed.extend_from_slice(&chunk);
        sizes.push(chunk.len());
    }
    assert_eq!(sizes.len(), 8, "seven groups and one gzip trailer");
    let mut decoded = String::new();
    GzDecoder::new(compressed.as_slice())
        .read_to_string(&mut decoded)
        .unwrap();
    let all: String = (0..50)
        .map(|n| format!("data: {n} {}\n\n", "x".repeat(80)))
        .collect();
    assert_eq!(decoded, all);
}

#[tokio::test]
async fn mobile_stream_does_not_wait_for_next_frame_or_swallow_errors() {
    use futures_util::{FutureExt, StreamExt, stream};
    let parts = stream::iter([Ok::<_, std::io::Error>("first")]).chain(stream::pending());
    let mut stream = ready_frames(Body::from_stream(parts)).into_data_stream();
    assert_eq!(
        stream.next().now_or_never().unwrap().unwrap().unwrap(),
        "first"
    );
    assert!(stream.next().now_or_never().is_none());
    let parts = stream::iter([Ok("safe"), Err(std::io::Error::other("failed"))]);
    let mut stream = ready_frames(Body::from_stream(parts)).into_data_stream();
    assert_eq!(stream.next().await.unwrap().unwrap(), "safe");
    assert!(stream.next().await.unwrap().is_err());
}
