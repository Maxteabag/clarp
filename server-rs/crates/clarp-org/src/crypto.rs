//! Canonical bundle serialization, Ed25519 signature verification, base64 codec, and SHA-256 checks.

use std::collections::BTreeMap;
use std::fmt::Write as _;

use ring::signature::{ED25519, UnparsedPublicKey};
use serde_json::{Map, Value};
use sha2::{Digest as _, Sha256};

use crate::model::{OrgError, PolicyBundle};

const BASE64_TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

/// Encodes `bytes` as standard padded base64 (RFC 4648).
pub fn encode_base64(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b0 = chunk[0];
        let b1 = chunk.get(1).copied().unwrap_or(0);
        let b2 = chunk.get(2).copied().unwrap_or(0);
        let triple = ((b0 as u32) << 16) | ((b1 as u32) << 8) | (b2 as u32);
        out.push(BASE64_TABLE[((triple >> 18) & 0x3f) as usize] as char);
        out.push(BASE64_TABLE[((triple >> 12) & 0x3f) as usize] as char);
        if chunk.len() > 1 {
            out.push(BASE64_TABLE[((triple >> 6) & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(BASE64_TABLE[(triple & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

fn decode_b64_char(byte: u8) -> Option<u8> {
    match byte {
        b'A'..=b'Z' => Some(byte - b'A'),
        b'a'..=b'z' => Some(byte - b'a' + 26),
        b'0'..=b'9' => Some(byte - b'0' + 52),
        b'+' => Some(62),
        b'/' => Some(63),
        _ => None,
    }
}

fn decode_standard_base64(padded: &str) -> Option<Vec<u8>> {
    let bytes = padded.as_bytes();
    if bytes.is_empty() || !bytes.len().is_multiple_of(4) {
        return None;
    }
    let mut out = Vec::with_capacity((bytes.len() / 4) * 3);
    let (chunks, _) = bytes.as_chunks::<4>();
    for (idx, chunk) in chunks.iter().enumerate() {
        let last_chunk = idx + 1 == bytes.len() / 4;
        let v0 = decode_b64_char(chunk[0])?;
        let v1 = decode_b64_char(chunk[1])?;
        if chunk[2] == b'=' {
            if !last_chunk || chunk[3] != b'=' {
                return None;
            }
            out.push((v0 << 2) | (v1 >> 4));
        } else if chunk[3] == b'=' {
            if !last_chunk {
                return None;
            }
            let v2 = decode_b64_char(chunk[2])?;
            out.push((v0 << 2) | (v1 >> 4));
            out.push((v1 << 4) | (v2 >> 2));
        } else {
            let v2 = decode_b64_char(chunk[2])?;
            let v3 = decode_b64_char(chunk[3])?;
            out.push((v0 << 2) | (v1 >> 4));
            out.push((v1 << 4) | (v2 >> 2));
            out.push((v2 << 6) | v3);
        }
    }
    Some(out)
}

/// Decodes standard or URL-safe base64 (with or without `=` padding).
pub fn decode_base64_flexible(input: &str) -> Result<Vec<u8>, OrgError> {
    let compact: String = input
        .chars()
        .filter(|ch| !ch.is_ascii_whitespace())
        .map(|ch| match ch {
            '-' => '+',
            '_' => '/',
            other => other,
        })
        .collect();
    if compact.is_empty() {
        return Err(OrgError::InvalidKeyOrSignature(
            "empty base64 string".into(),
        ));
    }
    let padded = match compact.len() % 4 {
        0 => compact,
        1 => {
            return Err(OrgError::InvalidKeyOrSignature(
                "invalid base64 length".into(),
            ));
        }
        rem => {
            let mut s = compact;
            for _ in 0..(4 - rem) {
                s.push('=');
            }
            s
        }
    };
    decode_standard_base64(&padded)
        .ok_or_else(|| OrgError::InvalidKeyOrSignature("malformed base64 encoding".into()))
}

/// Recursively sorts every JSON object's keys lexicographically for deterministic signing.
fn canonicalize_value(value: &Value) -> Value {
    match value {
        Value::Object(map) => {
            let mut sorted: BTreeMap<&str, Value> = BTreeMap::new();
            for (k, v) in map {
                sorted.insert(k.as_str(), canonicalize_value(v));
            }
            let mut out = Map::with_capacity(sorted.len());
            for (k, v) in sorted {
                out.insert(k.to_string(), v);
            }
            Value::Object(out)
        }
        Value::Array(items) => Value::Array(items.iter().map(canonicalize_value).collect()),
        other => other.clone(),
    }
}

/// Produces the canonical JSON payload bytes covered by the bundle's Ed25519 `signature`.
///
/// The top-level `"signature"` field is stripped and all object keys are sorted
/// lexicographically at every nesting depth before compact JSON serialization.
pub fn canonical_bundle_payload(bundle_json: &Value) -> Result<Vec<u8>, OrgError> {
    let Some(obj) = bundle_json.as_object() else {
        return Err(OrgError::InvalidPayload(
            "bundle payload must be a JSON object".into(),
        ));
    };
    let mut without_sig = Map::with_capacity(obj.len());
    for (k, v) in obj {
        if k != "signature" {
            without_sig.insert(k.clone(), v.clone());
        }
    }
    let canonical = canonicalize_value(&Value::Object(without_sig));
    serde_json::to_vec(&canonical).map_err(|err| OrgError::InvalidPayload(err.to_string()))
}

/// Verifies the Ed25519 signature of a raw `GET /v1/bundle` JSON value against the org's
/// base64-encoded 32-byte Ed25519 public key.
pub fn verify_bundle_signature(
    bundle_json: &Value,
    org_public_key_b64: &str,
) -> Result<(), OrgError> {
    let sig_b64 = bundle_json
        .get("signature")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| OrgError::InvalidKeyOrSignature("missing signature field".into()))?;
    let pubkey_bytes = decode_base64_flexible(org_public_key_b64)?;
    if pubkey_bytes.len() != 32 {
        return Err(OrgError::InvalidKeyOrSignature(format!(
            "Ed25519 public key must be 32 bytes, got {}",
            pubkey_bytes.len()
        )));
    }
    let sig_bytes = decode_base64_flexible(sig_b64)?;
    if sig_bytes.len() != 64 {
        return Err(OrgError::InvalidKeyOrSignature(format!(
            "Ed25519 signature must be 64 bytes, got {}",
            sig_bytes.len()
        )));
    }
    let payload = canonical_bundle_payload(bundle_json)?;
    let verifier = UnparsedPublicKey::new(&ED25519, pubkey_bytes);
    verifier
        .verify(&payload, &sig_bytes)
        .map_err(|_| OrgError::SignatureInvalid)
}

/// Computes lowercase hexadecimal SHA-256 of `bytes`.
pub fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(64);
    for byte in digest {
        let _ = write!(out, "{byte:02x}");
    }
    out
}

/// Verifies that every skill in `bundle` matches its declared SHA-256 content digest.
pub fn verify_bundle_skills(bundle: &PolicyBundle) -> Result<(), OrgError> {
    for skill in &bundle.skills {
        let actual = sha256_hex(skill.content.as_bytes());
        if !actual.eq_ignore_ascii_case(skill.sha256.trim()) {
            return Err(OrgError::SkillDigestMismatch {
                name: skill.name.clone(),
                expected: skill.sha256.clone(),
                actual,
            });
        }
    }
    Ok(())
}
