use crate::error::ApiError;
use base64::{engine::general_purpose::STANDARD, Engine as _};
use ring::aead::{Aad, LessSafeKey, Nonce, UnboundKey, AES_256_GCM};
use ring::rand::{SecureRandom, SystemRandom};
use ring::signature::{Ed25519KeyPair, KeyPair, UnparsedPublicKey, ED25519};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fs;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

const SECRET_SEAL_PREFIX: &str = "enc:v1:";
const SECRET_SEAL_AAD: &[u8] = b"pod-org-managed-host-token-v1";

pub struct OrgSigningKey {
    keypair: Ed25519KeyPair,
    public_key_bytes: Vec<u8>,
    seal_key: LessSafeKey,
}

impl OrgSigningKey {
    pub fn load_or_generate(path: &Path) -> Result<Self, ApiError> {
        if path.exists() {
            let bytes = fs::read(path)?;
            Self::from_pkcs8(&bytes)
        } else {
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent)?;
            }
            let rng = SystemRandom::new();
            let pkcs8 = Ed25519KeyPair::generate_pkcs8(&rng)
                .map_err(|_| ApiError::internal("failed to generate Ed25519 keypair"))?;
            fs::write(path, pkcs8.as_ref())?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
            }
            Self::from_pkcs8(pkcs8.as_ref())
        }
    }

    pub fn generate_ephemeral() -> Result<Self, ApiError> {
        let rng = SystemRandom::new();
        let pkcs8 = Ed25519KeyPair::generate_pkcs8(&rng)
            .map_err(|_| ApiError::internal("failed to generate Ed25519 keypair"))?;
        Self::from_pkcs8(pkcs8.as_ref())
    }

    fn from_pkcs8(pkcs8: &[u8]) -> Result<Self, ApiError> {
        let keypair = Ed25519KeyPair::from_pkcs8(pkcs8)
            .map_err(|_| ApiError::internal("invalid Ed25519 PKCS#8 key"))?;
        let public_key_bytes = keypair.public_key().as_ref().to_vec();
        let mut hasher = Sha256::new();
        hasher.update(b"pod-org-seal-key-v1:");
        hasher.update(pkcs8);
        let digest = hasher.finalize();
        let unbound = UnboundKey::new(&AES_256_GCM, &digest)
            .map_err(|_| ApiError::internal("failed to derive AES-256-GCM seal key"))?;
        Ok(Self {
            keypair,
            public_key_bytes,
            seal_key: LessSafeKey::new(unbound),
        })
    }

    pub fn seal_secret(&self, plaintext: &str) -> Result<String, ApiError> {
        if plaintext.is_empty() {
            return Ok(String::new());
        }
        let rng = SystemRandom::new();
        let mut nonce_bytes = [0u8; 12];
        rng.fill(&mut nonce_bytes)
            .map_err(|_| ApiError::internal("failed to generate AEAD nonce"))?;
        let nonce = Nonce::assume_unique_for_key(nonce_bytes);
        let mut buf = plaintext.as_bytes().to_vec();
        self.seal_key
            .seal_in_place_append_tag(nonce, Aad::from(SECRET_SEAL_AAD), &mut buf)
            .map_err(|_| ApiError::internal("failed to encrypt secret"))?;
        let mut combined = Vec::with_capacity(12 + buf.len());
        combined.extend_from_slice(&nonce_bytes);
        combined.extend_from_slice(&buf);
        Ok(format!("{SECRET_SEAL_PREFIX}{}", STANDARD.encode(combined)))
    }

    pub fn open_secret(&self, stored: &str) -> Result<String, ApiError> {
        if stored.is_empty() {
            return Ok(String::new());
        }
        let Some(encoded) = stored.strip_prefix(SECRET_SEAL_PREFIX) else {
            return Ok(stored.to_string());
        };
        let combined = STANDARD
            .decode(encoded)
            .map_err(|_| ApiError::internal("failed to decode sealed secret"))?;
        if combined.len() <= 12 {
            return Err(ApiError::internal("sealed secret is truncated"));
        }
        let mut nonce_bytes = [0u8; 12];
        nonce_bytes.copy_from_slice(&combined[..12]);
        let nonce = Nonce::assume_unique_for_key(nonce_bytes);
        let mut ciphertext = combined[12..].to_vec();
        let plain = self
            .seal_key
            .open_in_place(nonce, Aad::from(SECRET_SEAL_AAD), &mut ciphertext)
            .map_err(|_| ApiError::internal("failed to decrypt sealed secret"))?;
        String::from_utf8(plain.to_vec())
            .map_err(|_| ApiError::internal("decrypted secret is not valid utf-8"))
    }

    pub fn public_key_bytes(&self) -> &[u8] {
        &self.public_key_bytes
    }

    pub fn public_key_b64(&self) -> String {
        STANDARD.encode(&self.public_key_bytes)
    }

    pub fn sign_b64(&self, message: &[u8]) -> String {
        let sig = self.keypair.sign(message);
        STANDARD.encode(sig.as_ref())
    }

    pub fn verify_b64(public_key_b64: &str, message: &[u8], signature_b64: &str) -> bool {
        let Ok(pub_bytes) = STANDARD.decode(public_key_b64) else {
            return false;
        };
        let Ok(sig_bytes) = STANDARD.decode(signature_b64) else {
            return false;
        };
        let pk = UnparsedPublicKey::new(&ED25519, pub_bytes);
        pk.verify(message, &sig_bytes).is_ok()
    }
}

pub fn sha256_hex(data: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(data);
    let digest = hasher.finalize();
    hex_encode(&digest)
}

pub fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    std::hint::black_box(diff) == 0
}

pub fn hex_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

pub fn random_token_hex(num_bytes: usize) -> String {
    let rng = SystemRandom::new();
    let mut buf = vec![0u8; num_bytes];
    if rng.fill(&mut buf).is_err() {
        // Fallback to UUID bytes if CSPRNG unexpectedly fails.
        let mut fallback = Vec::with_capacity(num_bytes);
        while fallback.len() < num_bytes {
            fallback.extend_from_slice(uuid::Uuid::new_v4().as_bytes());
        }
        fallback.truncate(num_bytes);
        return hex_encode(&fallback);
    }
    hex_encode(&buf)
}

pub fn random_user_code() -> String {
    const ALPHABET: &[u8] = b"ABCDEFGHJKLMNPQRSTUVWXYZ23456789";
    let rng = SystemRandom::new();
    let mut buf = [0u8; 8];
    let _ = rng.fill(&mut buf);
    let mut chars = Vec::with_capacity(9);
    for (i, &b) in buf.iter().enumerate() {
        if i == 4 {
            chars.push(b'-');
        }
        chars.push(ALPHABET[(b as usize) % ALPHABET.len()]);
    }
    String::from_utf8(chars).unwrap_or_else(|_| "ABCD-EFGH".to_string())
}

pub fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

fn canonicalize_value(value: &Value) -> Value {
    match value {
        Value::Object(map) => {
            let sorted: BTreeMap<&String, Value> = map
                .iter()
                .map(|(k, v)| (k, canonicalize_value(v)))
                .collect();
            let mut out = Map::with_capacity(sorted.len());
            for (k, v) in sorted {
                out.insert(k.clone(), v);
            }
            Value::Object(out)
        }
        Value::Array(arr) => Value::Array(arr.iter().map(canonicalize_value).collect()),
        other => other.clone(),
    }
}

pub fn canonical_json_bytes(value: &Value) -> Vec<u8> {
    let canonical = canonicalize_value(value);
    serde_json::to_vec(&canonical).unwrap_or_default()
}
