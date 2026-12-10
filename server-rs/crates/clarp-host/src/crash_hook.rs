//! Structured panic visibility and private directory hardening for `clarp-host`.
//!
//! Installs a process-wide panic hook that writes a single-line, redacted JSON record
//! (thread name, source location, and sanitized payload — never environment variables or
//! credentials) to stderr and to a size-bounded `crash-markers.jsonl` file inside `data_dir`.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::json;

/// Bounded crash marker file written under `data_dir` when any thread panics.
pub const CRASH_MARKER_FILE: &str = "crash-markers.jsonl";
/// Maximum retained byte size of [`CRASH_MARKER_FILE`].
pub const MAX_CRASH_LOG_BYTES: usize = 256 * 1024;
const MAX_PAYLOAD_CHARS: usize = 2048;

/// Creates `path` (and missing parents) and enforces `0o700` permissions on Unix.
pub fn ensure_private_dir(path: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

/// Installs the structured panic hook for `clarp-host`.
pub fn install(data_dir: PathBuf) {
    std::panic::set_hook(Box::new(move |info| {
        let thread = std::thread::current()
            .name()
            .unwrap_or("unnamed")
            .to_string();
        let location = info
            .location()
            .map(|loc| (loc.file(), loc.line(), loc.column()));
        let raw_payload = if let Some(msg) = info.payload().downcast_ref::<&str>() {
            *msg
        } else if let Some(msg) = info.payload().downcast_ref::<String>() {
            msg.as_str()
        } else {
            "non-string panic payload"
        };
        let ts_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .ok()
            .and_then(|d| i64::try_from(d.as_millis()).ok())
            .unwrap_or(0);
        let record = format_panic_record(&thread, location, raw_payload, ts_ms);
        eprintln!("clarp-host: panic: {record}");
        append_crash_marker(&data_dir, &record);
    }));
}

/// Formats a single-line JSON panic record with bounded, token-redacted payload text.
pub fn format_panic_record(
    thread: &str,
    location: Option<(&str, u32, u32)>,
    payload: &str,
    ts_ms: i64,
) -> String {
    let loc = location
        .map(|(file, line, col)| format!("{file}:{line}:{col}"))
        .unwrap_or_else(|| "unknown".to_string());
    let sanitized = sanitize_payload(payload);
    json!({
        "ts_ms": ts_ms,
        "thread": thread,
        "location": loc,
        "payload": sanitized,
    })
    .to_string()
}

/// Redacts common bearer/token patterns and caps length so panic logs stay safe and bounded.
pub fn sanitize_payload(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len().min(MAX_PAYLOAD_CHARS));
    let mut chars = raw.chars().take(MAX_PAYLOAD_CHARS).peekable();
    let mut buf = String::new();
    while let Some(c) = chars.next() {
        buf.push(c);
        if c.is_whitespace() || chars.peek().is_none() {
            out.push_str(&redact_token_word(&buf));
            buf.clear();
        }
    }
    out
}

fn redact_token_word(word: &str) -> String {
    let trimmed = word.trim();
    if trimmed.is_empty() {
        return word.to_string();
    }
    let lower = trimmed.to_ascii_lowercase();
    let prefix_secret = [
        "cld_", "clp_", "sk-", "ghp_", "gho_", "aiza", "xoxb-", "xoxp-",
    ]
    .iter()
    .any(|prefix| lower.starts_with(prefix));
    let url_userinfo = (lower.starts_with("http://") || lower.starts_with("https://"))
        && trimmed.contains('@')
        && trimmed
            .split('@')
            .next()
            .is_some_and(|head| head.matches(':').count() >= 2);
    let kv_secret = trimmed.split_once('=').is_some_and(|(k, v)| {
        let kl = k.to_ascii_lowercase();
        !v.is_empty()
            && (kl.contains("token")
                || kl.contains("secret")
                || kl.contains("password")
                || kl.contains("authorization")
                || kl.contains("x-clarp-turn"))
    });
    let signed_turn = is_signed_turn_token(trimmed);
    if prefix_secret || url_userinfo || signed_turn {
        let trailing: String = word
            .chars()
            .rev()
            .take_while(|c| c.is_whitespace())
            .collect();
        return format!("[REDACTED]{trailing}");
    }
    if kv_secret && let Some((k, _)) = word.split_once('=') {
        let trailing: String = word
            .chars()
            .rev()
            .take_while(|c| c.is_whitespace())
            .collect();
        return format!("{k}=[REDACTED]{trailing}");
    }
    word.to_string()
}

/// Detects signed `X-Clarp-Turn` tokens (`1.<hex>.<turn>.<hmac-hex>`).
fn is_signed_turn_token(s: &str) -> bool {
    let mut parts = s.split('.');
    let (Some(ver), Some(agent), Some(turn), Some(sig), None) = (
        parts.next(),
        parts.next(),
        parts.next(),
        parts.next(),
        parts.next(),
    ) else {
        return false;
    };
    ver == "1"
        && !agent.is_empty()
        && agent.bytes().all(|b| b.is_ascii_hexdigit())
        && !turn.is_empty()
        && turn.bytes().all(|b| b.is_ascii_digit())
        && sig.len() >= 16
        && sig.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Appends `line` to `<data_dir>/crash-markers.jsonl`, keeping file size strictly bounded
/// to [`MAX_CRASH_LOG_BYTES`] and enforcing `0o600` permissions on Unix. Never panics.
pub fn append_crash_marker(data_dir: &Path, line: &str) {
    let _ = ensure_private_dir(data_dir);
    let path = data_dir.join(CRASH_MARKER_FILE);
    let entry = format!("{line}\n");
    let entry_bytes = entry.as_bytes();
    let existing = std::fs::read(&path).unwrap_or_default();
    let combined_len = existing.len().saturating_add(entry_bytes.len());
    let mut next_bytes = if combined_len <= MAX_CRASH_LOG_BYTES {
        let mut buf = existing;
        buf.extend_from_slice(entry_bytes);
        buf
    } else if entry_bytes.len() >= MAX_CRASH_LOG_BYTES {
        entry_bytes[entry_bytes.len() - MAX_CRASH_LOG_BYTES..].to_vec()
    } else {
        let keep_budget = MAX_CRASH_LOG_BYTES - entry_bytes.len();
        let tail_start = existing.len().saturating_sub(keep_budget);
        // Align kept tail on a newline boundary so JSONL lines remain valid.
        let aligned = existing[tail_start..]
            .iter()
            .position(|&b| b == b'\n')
            .map_or(existing.len(), |pos| tail_start + pos + 1);
        let mut buf = Vec::with_capacity(existing.len().saturating_sub(aligned) + entry_bytes.len());
        buf.extend_from_slice(&existing[aligned..]);
        buf.extend_from_slice(entry_bytes);
        buf
    };
    if next_bytes.len() > MAX_CRASH_LOG_BYTES {
        next_bytes.truncate(MAX_CRASH_LOG_BYTES);
    }
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        opts.mode(0o600);
    }
    if let Ok(mut file) = opts.open(&path) {
        let _ = file.write_all(&next_bytes);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    #[test]
    fn panic_record_redacts_secrets_and_includes_structured_fields() {
        let payload = "boom token=supersecret cld_abc123456 1.6f6d6172.7.0123456789abcdef0123456789abcdef https://user:pass@host.example/x";
        let line = format_panic_record("tokio-worker-1", Some(("src/main.rs", 42, 9)), payload, 1_700_000_000_000);
        let parsed: serde_json::Value = serde_json::from_str(&line).unwrap();
        assert_eq!(parsed["thread"], "tokio-worker-1");
        assert_eq!(parsed["location"], "src/main.rs:42:9");
        assert_eq!(parsed["ts_ms"], 1_700_000_000_000i64);
        let text = parsed["payload"].as_str().unwrap();
        assert!(!text.contains("supersecret"), "{text}");
        assert!(!text.contains("cld_abc123456"), "{text}");
        assert!(!text.contains("0123456789abcdef"), "{text}");
        assert!(!text.contains("user:pass"), "{text}");
        assert!(text.contains("[REDACTED]"), "{text}");
    }

    #[test]
    fn crash_marker_file_is_private_and_strictly_bounded() {
        let dir = std::env::temp_dir().join(format!("clarp-crash-hook-{}", crate::ids::hex(6)));
        ensure_private_dir(&dir).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = std::fs::metadata(&dir).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o700);
        }

        let big_payload = "x".repeat(1500);
        for i in 0..300 {
            let line = format_panic_record("worker", Some(("src/lib.rs", i, 1)), &big_payload, i64::from(i));
            append_crash_marker(&dir, &line);
        }

        let marker = dir.join(CRASH_MARKER_FILE);
        let bytes = std::fs::read(&marker).unwrap();
        assert!(bytes.len() <= MAX_CRASH_LOG_BYTES, "size={}", bytes.len());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = std::fs::metadata(&marker).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
        let text = String::from_utf8(bytes).unwrap();
        assert!(text.contains("\"ts_ms\":299"));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
