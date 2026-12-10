//! Zero-allocation base64 PCM audio validation and live-voice JSON wire framing.

use serde_json::Value;

/// Maximum base64 character length accepted for a single live voice audio frame.
pub const SOUND_SIGNS_MAX: usize = 262_144;

/// Zero-allocation validation for standard base64 representing non-empty 16-bit PCM samples
/// (even decoded byte length, within `max_signs`).
pub fn valid_b64_pcm(audio: &str, max_signs: usize) -> bool {
    let bytes = audio.as_bytes();
    let len = bytes.len();
    if len == 0 || len > max_signs || !len.is_multiple_of(4) {
        return false;
    }
    let padded = bytes.iter().rev().take_while(|&&b| b == b'=').count();
    if padded > 2 {
        return false;
    }
    let body = &bytes[..len - padded];
    if !body
        .iter()
        .all(|&b| b.is_ascii_alphanumeric() || b == b'+' || b == b'/')
    {
        return false;
    }
    let decoded = (len / 4) * 3 - padded;
    decoded > 0 && decoded.is_multiple_of(2)
}

/// Decodes standard base64 into a reusable scratch buffer, clearing `out` on invalid input.
pub fn decode_b64_into(text: &str, out: &mut Vec<u8>) -> bool {
    out.clear();
    let signs = text.as_bytes();
    if !signs.len().is_multiple_of(4) {
        return false;
    }
    let padded = signs.iter().rev().take_while(|&&b| b == b'=').count();
    if padded > 2 {
        return false;
    }
    let value = |sign: u8| -> Option<u32> {
        Some(u32::from(match sign {
            b'A'..=b'Z' => sign - b'A',
            b'a'..=b'z' => sign - b'a' + 26,
            b'0'..=b'9' => sign - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => return None,
        }))
    };
    let last = signs.len() / 4;
    out.reserve(last * 3);
    for (place, four) in signs.chunks(4).enumerate() {
        let mut bits = 0u32;
        let filled = if place + 1 == last { 4 - padded } else { 4 };
        for (at, sign) in four.iter().enumerate() {
            let Some(digit) = (if at < filled { value(*sign) } else { Some(0) }) else {
                out.clear();
                return false;
            };
            bits = (bits << 6) | digit;
        }
        let whole = [(bits >> 16) as u8, (bits >> 8) as u8, bits as u8];
        out.extend_from_slice(&whole[..filled - 1]);
    }
    true
}

/// True when `text` consists exclusively of printable ASCII bytes that need no JSON escaping.
pub fn is_plain_json_ascii(text: &str) -> bool {
    text.bytes()
        .all(|b| (0x20..0x7f).contains(&b) && b != b'"' && b != b'\\')
}

/// Fast-path encoder for `session.output_audio.delta` when `piece` needs no JSON escaping.
/// Returns `None` when the caller must fall back to full escaped JSON serialization.
pub fn encode_voice_audio_delta_plain(piece: &str) -> Option<String> {
    if !is_plain_json_ascii(piece) {
        return None;
    }
    let mut out = String::with_capacity(piece.len() + 47);
    out.push_str(r#"{"type":"session.output_audio.delta","delta":""#);
    out.push_str(piece);
    out.push_str(r#""}"#);
    Some(out)
}

/// Formats `session.input_audio.append` with compact key-colon spacing matching the wire contract.
pub fn encode_phone_audio_append(audio: &str) -> String {
    let mut out = String::with_capacity(audio.len() + 49);
    out.push_str(r#"{"type": "session.input_audio.append", "audio": ""#);
    out.push_str(audio);
    out.push_str(r#""}"#);
    out
}

/// Validates that a phone audio JSON event carries valid base64 PCM audio.
pub fn valid_phone_audio(event: &Value, max_signs: usize) -> bool {
    event["audio"]
        .as_str()
        .is_some_and(|audio| valid_b64_pcm(audio, max_signs))
}
