//! Only the configured origin ever receives credentials or speech. Never
//! forward a Worker error body, request, or transport diagnostic to logs.

use std::time::Duration;

use serde::Deserialize;
use serde_json::{Value, json};
use ureq::unversioned::resolver::{DefaultResolver, ResolvedSocketAddrs, Resolver};
use ureq::unversioned::transport::{DefaultConnector, NextTimeout};

use super::{Error, Result, Settings, store::Link};

// Check the actual addresses returned to the connector, without a second DNS
// lookup. Only TEST_URL can produce an HTTP origin, always a loopback literal.
#[derive(Debug)]
struct WorkerResolver;

impl Resolver for WorkerResolver {
    fn resolve(
        &self,
        uri: &http::Uri,
        config: &ureq::config::Config,
        timeout: NextTimeout,
    ) -> std::result::Result<ResolvedSocketAddrs, ureq::Error> {
        let addresses = DefaultResolver::default().resolve(uri, config, timeout)?;
        let test = uri.scheme_str() == Some("http");
        if addresses.iter().any(|addr| {
            let ip = addr.ip().to_canonical();
            ip.is_unspecified() || ip.is_loopback() != test || ip.is_multicast()
        }) {
            return Err(ureq::Error::HostNotFound);
        }
        Ok(addresses)
    }
}

fn client() -> ureq::Agent {
    let config = ureq::Agent::config_builder()
        .proxy(None)
        .max_redirects(0)
        .http_status_as_error(false)
        .timeout_global(Some(Duration::from_secs(30)))
        .build();
    ureq::Agent::with_parts(config, DefaultConnector::default(), WorkerResolver)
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
    let bytes = reply
        .body_mut()
        .with_config()
        .limit(65536)
        .read_to_vec()
        .map_err(|_| Error::Upstream)?;
    serde_json::from_slice(&bytes).map_err(|_| Error::Upstream)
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
    if !link.valid(&settings.origin, computer)
        || code.split('.').nth(1) != Some(link.account.as_str())
    {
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
    let header = |name: &str| {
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
    // The legacy local Worker mock returns a sentinel. Do not mistake
    // arbitrary success bodies for MPEG audio from a deployed Worker.
    let mock = link.origin.starts_with("http://") && bytes == b"mock-audio";
    let mp3 =
        bytes.starts_with(b"ID3") || matches!(bytes.as_slice(), [0xff, b, ..] if b & 0xe0 == 0xe0);
    if !mock && !mp3 {
        return Err(Error::Upstream);
    }
    Ok(bytes)
}
