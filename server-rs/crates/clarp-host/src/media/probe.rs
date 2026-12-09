use std::process::Stdio;
use std::sync::PoisonError;

use clarp_kernel::media::Asset;

use super::cache::media_cache;
use super::serve::slice_from_slabs;
use super::{ISO_MAX_BOXES, MOOV_HEAD_READ, PROBE_TIMEOUT};
use crate::edge::App;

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
pub(super) fn mp4_duration_from_moov_slice(moov_payload: &[u8]) -> Option<i64> {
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
pub(super) fn mp4_duration_from_reader<F>(total: u64, mut read_at: F) -> Option<i64>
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

pub(super) fn parse_ffprobe_duration_ms(output: &str) -> Option<i64> {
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
pub(super) fn wav_duration_ms(head: &[u8], total_len: u64) -> Option<i64> {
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
