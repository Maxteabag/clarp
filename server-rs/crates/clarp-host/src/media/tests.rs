#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::sync::PoisonError;
use std::sync::atomic::Ordering;

use axum::http::{Method, header};
use clarp_ports::blobs::Blobs;

use super::cache::{CachedAssetMeta, MEDIA_DELETE_EPOCH, MediaReadCache, media_cache};
use super::probe::{mp4_duration_from_reader, parse_ffprobe_duration_ms, wav_duration_ms};
use super::serve::{StreamRequest, serve_media_meta, stream_blob};
use crate::hub::Hub;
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
    let total = (HEAD_SLAB_BYTES + TAIL_SLAB_BYTES + 64 * 1024) as u64;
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
    // A late, smaller fill must keep both already cached full slabs.
    cache.put_slabs(
        &hub,
        "video.mp4".to_owned(),
        total,
        Some(Bytes::copy_from_slice(&head[..16])),
        Some((
            total - 16,
            Bytes::copy_from_slice(&tail[tail.len() - 16..]),
        )),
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
    assert!(cache.get_slice(&hub, "video.mp4", HEAD_SLAB_BYTES as u64, 1024).is_none());

    // Fill beyond the byte cap: the oldest slabs are evicted.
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
    let total = 2 * HEAD_SLAB_BYTES;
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

    // 3. First `Range: bytes=0-1` probe populates both head and tail slabs.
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
    assert_eq!(reads_after_warm, 2);

    // Small windows hit the initial slabs. Larger requests grow each slab once.
    for (first, length, expected_new_reads) in [
        (0, 65_536, 0),
        (total - 65_536, 65_536, 0),
        (0, HEAD_SLAB_BYTES, 1),
        (total - TAIL_SLAB_BYTES, TAIL_SLAB_BYTES, 1),
        (0, HEAD_SLAB_BYTES, 0),
        (total - TAIL_SLAB_BYTES, TAIL_SLAB_BYTES, 0),
    ] {
        let mut headers = HeaderMap::new();
        let last = first + length - 1;
        headers.insert(
            header::RANGE,
            HeaderValue::from_str(&format!("bytes={first}-{last}")).unwrap(),
        );
        let before = reads.load(Ordering::SeqCst);
        let response = serve_media_meta(
            &hub,
            Method::GET,
            "asset_vid".to_owned(),
            meta.clone(),
            &headers,
        )
        .await;
        assert_eq!(response.status(), StatusCode::PARTIAL_CONTENT);
        let body = axum::body::to_bytes(response.into_body(), length)
            .await
            .unwrap();
        assert_eq!(body.as_ref(), &payload[first..=last]);
        assert_eq!(reads.load(Ordering::SeqCst) - before, expected_new_reads);
    }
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

/// Run explicitly with `cargo test -p clarp-host --lib media_lab_benchmark -- --ignored --nocapture`.
#[tokio::test]
#[ignore = "manual media I/O benchmark"]
async fn media_lab_benchmark() {
    use std::time::Instant;

    use futures_util::StreamExt;

    let payload = Bytes::from(vec![0x5a; 16 * 1024 * 1024]);
    let total = payload.len() as u64;
    let path = std::env::temp_dir().join(format!("pod-media-lab-{}", crate::ids::secret(12)));
    std::fs::write(&path, &payload).unwrap();
    let _cleanup = scopeguard_for_benchmark(path.clone());
    let blobs = MemBlobs::new()
        .open(std::path::Path::new("media-lab-benchmark"))
        .unwrap();
    let hub = Arc::new(Hub::new(0));
    warm_published_slabs(&hub, "lab.mp4".to_owned(), &payload);

    println!("chunk={CHUNK} head={HEAD_SLAB_BYTES} tail={TAIL_SLAB_BYTES} cap={SLAB_CACHE_MAX_BYTES}");
    for (case, first, length, iterations) in [
        ("warm_probe", 0, 2, 101),
        ("warm_head", 0, 1024 * 1024, 101),
        ("warm_tail", total - 512 * 1024, 512 * 1024, 101),
        ("cold_probe", 0, 2, 101),
        ("disk_stream", 0, total, 21),
    ] {
        let mut times = Vec::new();
        let mut chunks = 0;
        let mut frames = 0;
        let mut range = HeaderMap::new();
        range.insert(
            header::RANGE,
            HeaderValue::from_str(&format!("bytes={first}-{}", first + length - 1)).unwrap(),
        );
        for _ in 0..iterations {
            let cold_hub;
            let hub = if case == "cold_probe" {
                cold_hub = Arc::new(Hub::new(0));
                &cold_hub
            } else {
                &hub
            };
            let tombstones = crate::gallery::Tombstones::default();
            let meta = CachedAssetMeta {
                hub: Arc::downgrade(hub),
                blob: "lab.mp4".to_owned(),
                mime_type: "video/mp4".to_owned(),
                sha256: "aa".repeat(32),
                total,
                blobs: blobs.clone(),
                generation: tombstones.generation(),
                tombstones,
                delete_epoch: MEDIA_DELETE_EPOCH.load(Ordering::Acquire),
                disk_path: Some(path.clone()),
                last_used: 0,
            };
            let start = Instant::now();
            let response = serve_media_meta(hub, Method::GET, "lab".to_owned(), meta, &range).await;
            assert_eq!(response.status(), StatusCode::PARTIAL_CONTENT);
            let mut body = response.into_body().into_data_stream();
            let mut received = 0;
            chunks = 0;
            frames = 0;
            while let Some(piece) = body.next().await {
                let piece = piece.unwrap();
                received += piece.len();
                chunks += 1;
                frames += piece.len().div_ceil(clarp_kernel::connector::CHUNK);
                assert_eq!((piece.first(), piece.last()), (Some(&0x5a), Some(&0x5a)));
            }
            times.push(start.elapsed().as_secs_f64() * 1_000_000.0);
            assert_eq!(received as u64, length);
        }
        times.sort_by(f64::total_cmp);
        println!(
            "{case} n={iterations} median_us={:.3} p95_us={:.3} host_chunks={chunks} relay_frames={frames}",
            times[times.len() / 2],
            times[(times.len() * 95).div_ceil(100) - 1]
        );
    }
}

fn scopeguard_for_benchmark(path: std::path::PathBuf) -> impl Drop {
    struct RemoveFile(std::path::PathBuf);
    impl Drop for RemoveFile {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }
    RemoveFile(path)
}
