//! Only the configured origin ever receives credentials or speech. Never
//! forward a Worker error body, request, or transport diagnostic to logs.

use std::io::Read;
use std::time::Duration;

use serde::Deserialize;
use serde_json::{Value, json};

use super::{Error, Result, Settings, store::Link};

fn client() -> ureq::Agent {
    ureq::Agent::config_builder()
        .proxy(None)
        .max_redirects(0)
        .http_status_as_error(false)
        .timeout_global(Some(Duration::from_secs(30)))
        .build()
        .into()
}

type Reply = http::Response<ureq::Body>;

fn accepted(reply: Reply) -> Result<Reply> {
    match reply.status().as_u16() {
        200 => Ok(reply),
        401 => Err(Error::Revoked),
        402 => Err(Error::Quota),
        403 => Err(Error::Entitlement),
        409 => Err(Error::Duplicate),
        429 => Err(Error::Busy),
        _ => Err(Error::Upstream),
    }
}

fn json_body<T: serde::de::DeserializeOwned>(mut reply: Reply) -> Result<T> {
    let reader = reply.body_mut().as_reader().take(65536);
    serde_json::from_reader(reader).map_err(|_| Error::Upstream)
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Claimed {
    computer_id: String,
    account_id: String,
    credential: String,
}

pub(super) fn claim(
    settings: &Settings,
    computer: &str,
    code: &str,
    claim_hash: String,
) -> Result<Link> {
    let reply = client()
        .post(format!("{}/v1/computers/claim", settings.origin))
        .send_json(json!({"claimCode":code, "computerId":computer}))
        .map_err(|_| Error::Upstream)?;
    if matches!(reply.status().as_u16(), 400 | 401) {
        return Err(Error::Claim);
    }
    let answer: Claimed = json_body(accepted(reply)?)?;
    let link = Link {
        origin: settings.origin.clone(),
        computer: answer.computer_id,
        account: answer.account_id,
        credential: answer.credential,
        claim_hash,
        disconnecting: false,
    };
    if !link.valid(&settings.origin, computer) || code.split('.').nth(1) != Some(&link.account) {
        return Err(Error::Upstream);
    }
    Ok(link)
}

pub(super) fn usage(link: &Link) -> Result<()> {
    let reply = client()
        .get(format!("{}/v1/usage", link.origin))
        .header("Authorization", format!("Bearer {}", link.credential))
        .call()
        .map_err(|_| Error::Upstream)?;
    let _: serde_json::Map<String, Value> = json_body(accepted(reply)?)?;
    Ok(())
}

pub(super) fn revoke(link: &Link) -> Result<()> {
    let reply = client()
        .delete(format!("{}/v1/computers/{}", link.origin, link.computer))
        .header("Authorization", format!("Bearer {}", link.credential))
        .call()
        .map_err(|_| Error::Upstream)?;
    if reply.status() == 401 {
        return Ok(());
    }
    let result: Value = json_body(accepted(reply)?)?;
    if result["revoked"] != true {
        return Err(Error::Upstream);
    }
    Ok(())
}

pub(super) fn speak(link: &Link, voice: &Settings, text: &str, key: &str) -> Result<Vec<u8>> {
    let reply = client()
        .post(format!("{}/v1/tts", link.origin))
        .header("Authorization", format!("Bearer {}", link.credential))
        .header("Idempotency-Key", key)
        .send_json(json!({
            "provider": voice.provider, "model": voice.model,
            "language": voice.language, "text": text,
        }))
        .map_err(|_| Error::Upstream)?;
    let mut reply = accepted(reply)?;
    let header = |name| {
        reply
            .headers()
            .get(name)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
    };
    if !header("content-type")
        .split(';')
        .next()
        .is_some_and(|s| s.trim().eq_ignore_ascii_case("audio/mpeg"))
        || header("x-clarp-generation-id").trim().is_empty()
    {
        return Err(Error::Upstream);
    }
    let bytes = reply
        .body_mut()
        .with_config()
        .limit(32 * 1024 * 1024)
        .read_to_vec()
        .map_err(|_| Error::Upstream)?;
    if bytes.is_empty() {
        return Err(Error::Upstream);
    }
    Ok(bytes)
}
