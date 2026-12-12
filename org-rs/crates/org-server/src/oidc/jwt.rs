use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
use org_core::{now_ms, ApiError};
use ring::signature::{
    RsaPublicKeyComponents, UnparsedPublicKey, ECDSA_P256_SHA256_FIXED, RSA_PKCS1_2048_8192_SHA256,
};
use serde::Deserialize;
use serde_json::Value;

#[derive(Debug, Deserialize)]
pub(super) struct JwksDocument {
    keys: Vec<JwkKey>,
}

#[derive(Debug, Deserialize)]
struct JwkKey {
    kty: String,
    kid: Option<String>,
    crv: Option<String>,
    n: Option<String>,
    e: Option<String>,
    x: Option<String>,
    y: Option<String>,
}

#[derive(Debug, Deserialize)]
struct JwtHeader {
    alg: String,
    kid: Option<String>,
}

pub(super) fn verify_jwt_with_jwks(
    id_token: &str,
    jwks: &JwksDocument,
    expected_iss: &str,
    expected_aud: &str,
) -> Result<Value, ApiError> {
    let parts: Vec<&str> = id_token.split('.').collect();
    if parts.len() != 3 {
        return Err(ApiError::unauthorized(
            "invalid_id_token",
            "malformed JWT structure",
        ));
    }
    let header_bytes = URL_SAFE_NO_PAD
        .decode(parts[0])
        .map_err(|_| ApiError::unauthorized("invalid_id_token", "invalid JWT header base64"))?;
    let payload_bytes = URL_SAFE_NO_PAD
        .decode(parts[1])
        .map_err(|_| ApiError::unauthorized("invalid_id_token", "invalid JWT payload base64"))?;
    let sig_bytes = URL_SAFE_NO_PAD
        .decode(parts[2])
        .map_err(|_| ApiError::unauthorized("invalid_id_token", "invalid JWT signature base64"))?;

    let header: JwtHeader = serde_json::from_slice(&header_bytes)
        .map_err(|_| ApiError::unauthorized("invalid_id_token", "invalid JWT header JSON"))?;
    let signing_input = format!("{}.{}", parts[0], parts[1]);

    let matching_keys: Vec<&JwkKey> = jwks
        .keys
        .iter()
        .filter(|k| match (&header.kid, &k.kid) {
            (Some(hk), Some(kk)) => hk == kk,
            (Some(_), None) => false,
            (None, _) => true,
        })
        .collect();

    if matching_keys.is_empty() {
        return Err(ApiError::unauthorized(
            "jwks_key_not_found",
            "no matching signing key found in JWKS",
        ));
    }

    let mut verified = false;
    match header.alg.as_str() {
        "RS256" => {
            for key in matching_keys {
                if key.kty != "RSA" {
                    continue;
                }
                let (Some(n_b64), Some(e_b64)) = (&key.n, &key.e) else {
                    continue;
                };
                let (Ok(n), Ok(e)) = (URL_SAFE_NO_PAD.decode(n_b64), URL_SAFE_NO_PAD.decode(e_b64))
                else {
                    continue;
                };
                let comps = RsaPublicKeyComponents { n, e };
                if comps
                    .verify(
                        &RSA_PKCS1_2048_8192_SHA256,
                        signing_input.as_bytes(),
                        &sig_bytes,
                    )
                    .is_ok()
                {
                    verified = true;
                    break;
                }
            }
        }
        "ES256" => {
            for key in matching_keys {
                if key.kty != "EC" || key.crv.as_deref() != Some("P-256") {
                    continue;
                }
                let (Some(x_b64), Some(y_b64)) = (&key.x, &key.y) else {
                    continue;
                };
                let (Ok(x), Ok(y)) = (URL_SAFE_NO_PAD.decode(x_b64), URL_SAFE_NO_PAD.decode(y_b64))
                else {
                    continue;
                };
                if x.len() > 32 || y.len() > 32 {
                    continue;
                }
                let mut uncompressed = [0u8; 65];
                uncompressed[0] = 0x04;
                uncompressed[1 + (32 - x.len())..33].copy_from_slice(&x);
                uncompressed[33 + (32 - y.len())..65].copy_from_slice(&y);
                let pk = UnparsedPublicKey::new(&ECDSA_P256_SHA256_FIXED, &uncompressed);
                if pk.verify(signing_input.as_bytes(), &sig_bytes).is_ok() {
                    verified = true;
                    break;
                }
            }
        }
        _ => {
            return Err(ApiError::unauthorized(
                "unsupported_jwt_alg",
                "only RS256 and ES256 ID tokens are accepted",
            ));
        }
    }

    if !verified {
        return Err(ApiError::unauthorized(
            "invalid_jwt_signature",
            "ID token signature verification failed",
        ));
    }

    let claims: Value = serde_json::from_slice(&payload_bytes)
        .map_err(|_| ApiError::unauthorized("invalid_id_token", "invalid JWT claims JSON"))?;

    let iss = claims.get("iss").and_then(Value::as_str).unwrap_or("");
    if iss != expected_iss {
        return Err(ApiError::unauthorized(
            "invalid_issuer",
            "ID token issuer mismatch",
        ));
    }

    let aud_ok = match claims.get("aud") {
        Some(Value::String(s)) => s == expected_aud,
        Some(Value::Array(arr)) => arr.iter().any(|v| v.as_str() == Some(expected_aud)),
        _ => false,
    };
    if !aud_ok {
        return Err(ApiError::unauthorized(
            "invalid_audience",
            "ID token audience mismatch",
        ));
    }

    let exp = claims.get("exp").and_then(Value::as_i64).unwrap_or(0);
    let now_secs = now_ms() / 1000;
    if exp <= now_secs {
        return Err(ApiError::unauthorized("token_expired", "ID token expired"));
    }

    Ok(claims)
}
