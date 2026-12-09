//! Identifiers minted for decisions, applications and facts: random, and never meaningful.

use std::io::Read;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

static FALLBACK: AtomicU64 = AtomicU64::new(0);

/// `count` random bytes as lowercase hex, from the system; if the system has none to give,
/// bytes that at least differ from call to call.
pub(crate) fn hex(count: usize) -> String {
    let mut bytes = vec![0u8; count];
    let read =
        std::fs::File::open("/dev/urandom").and_then(|mut source| source.read_exact(&mut bytes));
    if read.is_err() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(0);
        let mut state = (nanos ^ FALLBACK.fetch_add(0x9E37_79B9_7F4A_7C15, Ordering::Relaxed)) | 1;
        for byte in &mut bytes {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            *byte = (state >> 24) as u8;
        }
    }
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}
