use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use axum::body::Bytes;
use clarp_kernel::media::MAX_BYTES;
#[cfg(test)]
use tokio::process::Command;

const REMUX_TIMEOUT: Duration = Duration::from_secs(15);
// Bound the work on uploads made up of millions of tiny top-level boxes.
const MAX_TOP_LEVEL_BOXES: usize = 4096;

pub(super) fn mp4_needs_faststart(bytes: &[u8]) -> bool {
    moov_follows_mdat(bytes) == Some(true)
}

/// Walk top-level headers and skip payloads, including large `mdat` boxes.
fn moov_follows_mdat(mut bytes: &[u8]) -> Option<bool> {
    let mut has_ftyp = false;
    let mut has_mdat = false;
    let mut moov_is_late = None;
    for _ in 0..MAX_TOP_LEVEL_BOXES {
        if bytes.is_empty() {
            return if has_ftyp && has_mdat {
                moov_is_late
            } else {
                None
            };
        }
        let size = u32::from_be_bytes(bytes.get(..4)?.try_into().ok()?);
        let kind = bytes.get(4..8)?;
        let (size, header_size) = match size {
            0 => (bytes.len(), 8),
            1 => (
                usize::try_from(u64::from_be_bytes(bytes.get(8..16)?.try_into().ok()?)).ok()?,
                16,
            ),
            size => (size as usize, 8),
        };
        let header_size = header_size + if kind == b"uuid" { 16 } else { 0 };
        let payload = bytes.get(header_size..size)?;
        match kind {
            b"free" | b"skip" | b"wide" => {}
            b"ftyp" if !has_ftyp && payload.len() >= 8 && payload.len().is_multiple_of(4) => {
                has_ftyp = true;
            }
            b"ftyp" => return None,
            _ if !has_ftyp => return None,
            b"moov" if moov_is_late.is_none() && payload.len() >= 8 => {
                moov_is_late = Some(has_mdat);
            }
            b"moov" => return None,
            b"mdat" => has_mdat = true,
            _ => {}
        }
        bytes = bytes.get(size..)?;
    }
    None
}

pub(super) async fn prepare(blob: Bytes, data_dir: &Path) -> Bytes {
    if !mp4_needs_faststart(&blob) {
        return blob;
    }
    remux(blob.clone(), data_dir).await.unwrap_or(blob)
}

struct ScratchDir(PathBuf);

impl ScratchDir {
    fn create(parent: &Path) -> std::io::Result<Self> {
        let path = parent.join(format!("media-faststart-{}", crate::ids::secret(18)));
        std::fs::DirBuilder::new().mode(0o700).create(&path)?;
        Ok(Self(path))
    }
}

impl Drop for ScratchDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

async fn remux(blob: Bytes, data_dir: &Path) -> Option<Bytes> {
    let parent = data_dir.to_owned();
    let scratch = tokio::task::spawn_blocking(move || {
        let scratch = ScratchDir::create(&parent)?;
        std::fs::write(scratch.0.join("input.mp4"), &blob)?;
        Ok::<_, std::io::Error>(scratch)
    })
    .await
    .ok()?
    .ok()?;

    let mut child = crate::child::asynchronous("ffmpeg")
        .env_clear()
        .envs(std::env::var_os("PATH").map(|path| ("PATH", path)))
        .current_dir(&scratch.0)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .args([
            "-nostdin",
            "-xerror",
            "-y",
            "-f",
            "mov",
            "-protocol_whitelist",
            "file",
            "-enable_drefs",
            "0",
            "-i",
            "input.mp4",
            "-map",
            "0",
            "-map_metadata",
            "0",
            "-map_chapters",
            "0",
            "-c",
            "copy",
            "-movflags",
            "+faststart",
            "-fs",
        ])
        // Bound disk use even if a crafted sample table expands a small upload.
        .arg((2 * MAX_BYTES).to_string())
        .arg("output.mp4")
        .spawn()
        .ok()?;
    match tokio::time::timeout(REMUX_TIMEOUT, child.wait()).await {
        Ok(Ok(status)) if status.success() => {}
        Err(_) => {
            let _ = child.kill().await;
            return None;
        }
        _ => return None,
    }

    let output = scratch.0.join("output.mp4");
    let size = tokio::fs::metadata(&output).await.ok()?.len();
    if !(1..=MAX_BYTES as u64).contains(&size) {
        return None;
    }
    let bytes = tokio::fs::read(output).await.ok()?;
    (moov_follows_mdat(&bytes) == Some(false)).then(|| Bytes::from(bytes))
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use super::*;

    const FTYP: &[u8] = b"\0\0\0\x10ftypisom\0\0\0\0";
    const MOOV: &[u8] = b"\0\0\0\x10moov\0\0\0\x08mvhd";
    const MDAT: &[u8] = b"\0\0\0\x0cmdatdata";

    #[test]
    fn distinguishes_box_order_with_padding() {
        let free = b"\0\0\0\x08free";
        let wide = b"\0\0\0\x08wide";
        assert!(!mp4_needs_faststart(&[FTYP, free, MOOV, MDAT].concat()));
        assert!(mp4_needs_faststart(
            &[FTYP, wide, MDAT, free, MOOV].concat()
        ));
    }

    #[test]
    fn handles_extended_and_to_eof_sizes() {
        let extended = b"\0\0\0\x01mdat\0\0\0\0\0\0\0\x14data";
        assert!(mp4_needs_faststart(&[FTYP, extended, MOOV].concat()));
        let to_eof = b"\0\0\0\0mdatdata";
        assert_eq!(
            moov_follows_mdat(&[FTYP, MOOV, to_eof].concat()),
            Some(false)
        );
        assert!(!mp4_needs_faststart(&[FTYP, to_eof, MOOV].concat()));
    }

    #[test]
    fn rejects_missing_duplicate_and_malformed_boxes() {
        for bytes in [
            b"non-MP4".to_vec(),
            [FTYP, MDAT].concat(),
            [MDAT, MOOV].concat(),
            [FTYP, FTYP, MDAT, MOOV].concat(),
            [FTYP, MDAT, MOOV, MOOV].concat(),
            [FTYP, MDAT, &MOOV[..15]].concat(),
            [FTYP, MDAT, MOOV, b"x"].concat(),
            [FTYP, b"\0\0\0\x04free", MDAT, MOOV].concat(),
            [FTYP, b"\0\0\0\x01mdat", MOOV].concat(),
            [
                FTYP,
                b"\0\0\0\x01mdat\xff\xff\xff\xff\xff\xff\xff\xff",
                MOOV,
            ]
            .concat(),
            [FTYP, b"\0\0\0\x08uuid", MDAT, MOOV].concat(),
        ] {
            assert_eq!(moov_follows_mdat(&bytes), None);
            assert!(!mp4_needs_faststart(&bytes));
        }
    }

    #[tokio::test]
    async fn faststart_and_bad_input_keep_the_original_buffer() {
        let scratch = ScratchDir::create(&std::env::temp_dir()).unwrap();
        for bytes in [[FTYP, MOOV, MDAT].concat(), [FTYP, MDAT, MOOV].concat()] {
            let input = Bytes::from(bytes);
            let output = prepare(input.clone(), &scratch.0).await;
            assert_eq!(input.as_ptr(), output.as_ptr());
            assert_eq!(std::fs::read_dir(&scratch.0).unwrap().count(), 0);
        }
    }

    #[tokio::test]
    async fn remuxes_a_real_mp4_when_ffmpeg_is_available() {
        let scratch = ScratchDir::create(&std::env::temp_dir()).unwrap();
        let status = Command::new("ffmpeg")
            .current_dir(&scratch.0)
            .args([
                "-nostdin",
                "-v",
                "error",
                "-f",
                "lavfi",
                "-i",
                "color=s=32x32:r=5:d=1",
                "-c:v",
                "mpeg4",
                "original.mp4",
            ])
            .status()
            .await;
        if status
            .as_ref()
            .is_err_and(|err| err.kind() == std::io::ErrorKind::NotFound)
        {
            return;
        }
        assert!(status.unwrap().success());
        let input = Bytes::from(std::fs::read(scratch.0.join("original.mp4")).unwrap());
        assert!(mp4_needs_faststart(&input));
        let output = prepare(input.clone(), &scratch.0).await;
        assert_eq!(moov_follows_mdat(&output), Some(false));
        assert_ne!(output, input);
        assert_eq!(std::fs::read_dir(&scratch.0).unwrap().count(), 1);

        // Compare compressed packets and timing. The remux should leave the video track intact.
        std::fs::write(scratch.0.join("optimized.mp4"), &output).unwrap();
        let mut packet_digests = Vec::new();
        for name in ["original.mp4", "optimized.mp4"] {
            let result = Command::new("ffmpeg")
                .current_dir(&scratch.0)
                .args([
                    "-v",
                    "error",
                    "-i",
                    name,
                    "-map",
                    "0",
                    "-c",
                    "copy",
                    "-f",
                    "framehash",
                    "-",
                ])
                .output()
                .await
                .unwrap();
            assert!(result.status.success());
            packet_digests.push(result.stdout);
        }
        assert_eq!(packet_digests[0], packet_digests[1]);
    }

    #[test]
    #[ignore = "manual MP4 scanner benchmark"]
    fn media_lab_benchmark_scanner() {
        use std::hint::black_box;
        use std::time::Instant;

        let mut mdat = vec![0; 16 * 1024 * 1024];
        let size = mdat.len() as u32;
        mdat[..4].copy_from_slice(&size.to_be_bytes());
        mdat[4..8].copy_from_slice(b"mdat");
        for (case, input, needs_faststart) in [
            ("already_faststart", [FTYP, MOOV, &mdat].concat(), false),
            ("late_moov", [FTYP, &mdat, MOOV].concat(), true),
        ] {
            let mut times = Vec::new();
            for _ in 0..10_001 {
                let start = Instant::now();
                let needs = black_box(mp4_needs_faststart(black_box(&input)));
                times.push(start.elapsed().as_nanos());
                assert_eq!(needs, needs_faststart);
            }
            times.sort_unstable();
            println!(
                "{case} n={} median_ns={} p95_ns={}",
                times.len(),
                times[times.len() / 2],
                times[(times.len() * 95).div_ceil(100) - 1]
            );
        }
    }
}
