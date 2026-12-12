//! Tier 2 `pod-host --org` client integration.
//!
//! Re-exports the pure organization policy, verification, governance, and Room safety domain
//! from [`clarp_org`] and adds the stateful [`OrgBundleClient`] HTTP poller (`ETag` /
//! `If-None-Match` + monotonic revision guard).

pub mod activity;
pub(crate) mod front_desk;
mod skills;

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, RwLock};
use std::time::Duration;

use serde_json::Value;

pub use clarp_org::{
    BundleFetchOutcome, CapabilityProfile, EffectivePolicy, EgressDlpResult, InboundRoomMessage,
    ModelProfile, OrgConfig, OrgError, OrgMcpServer, OrgRule, OrgSkill, PolicyBundle,
    PromptShieldResult, RoutingPolicy, ToolDecision, TrustTier, apply_prompt_shield,
    canonical_bundle_payload, decode_base64_flexible, encode_base64, format_attributed_turn,
    materialize_strict_mcp_config, scrub_egress, sha256_hex, verify_bundle_signature,
    verify_bundle_skills, write_strict_mcp_config_file,
};

/// Thread-safe holder for the Host's active verified [`PolicyBundle`].
///
/// Empty by default so self-hosted instances incur zero overhead and remain in `self_hosted` mode.
#[derive(Clone, Default)]
pub struct OrgState {
    inner: Arc<RwLock<Option<PolicyBundle>>>,
    desk: Arc<std::sync::OnceLock<front_desk::Client>>,
    generation: Arc<AtomicU64>,
    requires_bundle: Arc<AtomicBool>,
}

impl OrgState {
    pub fn new() -> Self {
        Self::default()
    }

    /// Returns a clone of the currently active verified bundle, if any.
    pub fn bundle(&self) -> Option<PolicyBundle> {
        self.inner
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    pub(crate) fn require_bundle(&self) {
        self.requires_bundle.store(true, Ordering::Release);
        self.generation.fetch_add(1, Ordering::Release);
    }

    pub(crate) fn gateway(
        &self,
        config: &crate::config::GatewayConfig,
    ) -> crate::config::EffectiveGateway {
        let current = self
            .inner
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        self.gateway_for_bundle(config, current.as_ref())
    }

    pub(crate) fn gateway_for_bundle(
        &self,
        config: &crate::config::GatewayConfig,
        bundle: Option<&PolicyBundle>,
    ) -> crate::config::EffectiveGateway {
        // Enrollment starts before the first asynchronous signed policy fetch.
        // Never expose the personal catalogue in that interval or after a failed fetch.
        if bundle.is_none() && self.requires_bundle.load(Ordering::Acquire) {
            let mut pending = crate::config::GatewayConfig::default();
            pending.managed_mode = true;
            return crate::config::EffectiveGateway::resolve(&pending, None);
        }
        crate::config::EffectiveGateway::resolve(config, bundle)
    }

    /// A grant or label can change at the same policy revision (including revision zero).
    pub(crate) fn generation(&self) -> u64 {
        self.generation.load(Ordering::Acquire)
    }

    /// Check a previously verified policy without cloning its skills on every audio frame.
    /// A bundle can be replaced at the same revision, so revision alone is insufficient.
    pub(crate) fn still_verified(&self, signature: Option<&str>) -> bool {
        self.inner
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
            .map(|bundle| bundle.signature.as_str())
            == signature
    }

    /// Returns the revision of the currently active bundle (`0` when none is installed).
    pub fn revision(&self) -> u64 {
        self.inner
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
            .map_or(0, |b| b.revision)
    }

    /// Verifies the Ed25519 signature, skill SHA-256 hashes, and monotonic revision of `raw_json`
    /// before installing it as the active bundle.
    pub fn install_verified(
        &self,
        raw_json: &Value,
        org_public_key_b64: &str,
    ) -> Result<PolicyBundle, OrgError> {
        verify_bundle_signature(raw_json, org_public_key_b64)?;
        let bundle: PolicyBundle = serde_json::from_value(raw_json.clone())
            .map_err(|err| OrgError::InvalidPayload(err.to_string()))?;
        verify_bundle_skills(&bundle)?;
        let mut slot = self
            .inner
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(prev) = slot.as_ref()
            && bundle.revision < prev.revision
        {
            return Err(OrgError::RevisionRollback {
                cached: prev.revision,
                received: bundle.revision,
            });
        }
        *slot = Some(bundle.clone());
        self.generation.fetch_add(1, Ordering::Release);
        Ok(bundle)
    }

    /// Replaces the active bundle with an already-verified [`PolicyBundle`] (for example returned
    /// by [`OrgBundleClient::fetch_bundle`]).
    pub fn set_verified(&self, bundle: PolicyBundle) {
        let mut slot = self
            .inner
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *slot = Some(bundle);
        self.generation.fetch_add(1, Ordering::Release);
    }

    /// Clears the active bundle.
    pub fn clear(&self) {
        let mut slot = self
            .inner
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *slot = None;
        self.generation.fetch_add(1, Ordering::Release);
    }
}

/// Stateful HTTP client for fetching, verifying, and caching signed `GET /v1/bundle` payloads.
pub struct OrgBundleClient {
    config: OrgConfig,
    agent: ureq::Agent,
    cached_etag: Option<String>,
    cached_bundle: Option<PolicyBundle>,
    highest_revision: u64,
}

impl OrgBundleClient {
    /// Creates a new bundle client with a 15-second global request timeout and no redirects.
    pub fn new(config: OrgConfig) -> Self {
        let http_cfg = ureq::Agent::config_builder()
            .timeout_global(Some(Duration::from_secs(15)))
            .max_redirects(0)
            .http_status_as_error(false)
            .build();
        Self {
            config,
            agent: http_cfg.into(),
            cached_etag: None,
            cached_bundle: None,
            highest_revision: 0,
        }
    }

    fn refresh(&mut self, state: &OrgState) -> Result<(), OrgError> {
        match self.fetch_bundle() {
            Ok(BundleFetchOutcome::Updated(bundle)) => {
                eprintln!(
                    "clarp-host: org policy bundle updated (rev={}, skills={}, mcp={})",
                    bundle.revision,
                    bundle.skills.len(),
                    bundle.mcp_servers.len()
                );
                state.set_verified(bundle);
                Ok(())
            }
            Ok(BundleFetchOutcome::NotModified(_)) => Ok(()),
            Err(error) => {
                if matches!(error, OrgError::HttpStatus(401 | 403, _)) {
                    state.clear();
                }
                Err(error)
            }
        }
    }

    /// Returns the most recently verified bundle, if any.
    pub fn cached_bundle(&self) -> Option<&PolicyBundle> {
        self.cached_bundle.as_ref()
    }

    /// Returns the cached `ETag`, if any.
    pub fn cached_etag(&self) -> Option<&str> {
        self.cached_etag.as_deref()
    }

    /// Fetches `GET /v1/bundle`, sending `If-None-Match` when an `ETag` is cached.
    ///
    /// On `200 OK`, validates the Ed25519 signature, verifies all skill SHA-256 hashes,
    /// checks monotonic `revision` against any previously cached bundle, and updates the cache.
    pub fn fetch_bundle(&mut self) -> Result<BundleFetchOutcome, OrgError> {
        let url = format!("{}/v1/bundle", self.config.org_url);
        let mut req = self.agent.get(&url).header(
            "Authorization",
            &format!("Bearer {}", self.config.host_token),
        );
        if let Some(etag) = &self.cached_etag {
            req = req.header("If-None-Match", etag);
        }
        let mut response = req
            .call()
            .map_err(|err| OrgError::Transport(err.to_string()))?;
        let status = response.status().as_u16();
        if matches!(status, 401 | 403) {
            // Never accept an old 304 after access was withdrawn. Keep the
            // revision floor even though the role grant itself must go.
            self.cached_bundle = None;
            self.cached_etag = None;
            return Err(OrgError::HttpStatus(
                status,
                "organization access denied".into(),
            ));
        }
        if status == 304 {
            let Some(cached) = self.cached_bundle.clone() else {
                return Err(OrgError::MissingCachedBundle);
            };
            return Ok(BundleFetchOutcome::NotModified(cached));
        }
        let etag = response
            .headers()
            .get("etag")
            .and_then(|val| val.to_str().ok())
            .map(str::to_owned);
        let body_bytes = response
            .body_mut()
            .with_config()
            .limit(4 * 1024 * 1024)
            .read_to_vec()
            .map_err(|err| OrgError::Transport(err.to_string()))?;
        if status != 200 {
            let text = String::from_utf8_lossy(&body_bytes).into_owned();
            return Err(OrgError::HttpStatus(status, text));
        }
        let raw_json: Value = serde_json::from_slice(&body_bytes)
            .map_err(|err| OrgError::InvalidPayload(err.to_string()))?;
        verify_bundle_signature(&raw_json, &self.config.org_public_key)?;
        let bundle: PolicyBundle = serde_json::from_value(raw_json)
            .map_err(|err| OrgError::InvalidPayload(err.to_string()))?;
        verify_bundle_skills(&bundle)?;
        if bundle.revision < self.highest_revision {
            return Err(OrgError::RevisionRollback {
                cached: self.highest_revision,
                received: bundle.revision,
            });
        }
        self.highest_revision = bundle.revision;
        self.cached_etag = etag;
        self.cached_bundle = Some(bundle.clone());
        Ok(BundleFetchOutcome::Updated(bundle))
    }
}

/// Discovers `org_public_key` from `GET <org_url>/.well-known/pod-org.json` when no pinned
/// public key was provided in environment variables.
fn discover_org_public_key(org_url: &str) -> Result<String, OrgError> {
    let http_cfg = ureq::Agent::config_builder()
        .timeout_global(Some(Duration::from_secs(15)))
        .max_redirects(0)
        .http_status_as_error(false)
        .build();
    let agent: ureq::Agent = http_cfg.into();
    let url = format!("{}/.well-known/pod-org.json", org_url.trim_end_matches('/'));
    let mut resp = agent
        .get(&url)
        .call()
        .map_err(|err| OrgError::Transport(err.to_string()))?;
    let status = resp.status().as_u16();
    let body = resp
        .body_mut()
        .with_config()
        .limit(512 * 1024)
        .read_to_vec()
        .map_err(|err| OrgError::Transport(err.to_string()))?;
    if status != 200 {
        return Err(OrgError::HttpStatus(
            status,
            String::from_utf8_lossy(&body).into_owned(),
        ));
    }
    let val: Value =
        serde_json::from_slice(&body).map_err(|err| OrgError::InvalidPayload(err.to_string()))?;
    val.get("org_public_key")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .ok_or_else(|| OrgError::InvalidPayload("discovery missing org_public_key".into()))
}

/// Validate the parsed destination and use that same canonical spelling in
/// the HTTP client. Never accept userinfo or a query containing a secret.
pub(crate) fn org_base(raw: &str) -> Option<String> {
    if !raw.starts_with("https://") && !raw.starts_with("http://") {
        return None;
    }
    let url = url::Url::parse(raw).ok()?;
    let local = match url.host()? {
        url::Host::Domain(name) => name == "localhost",
        url::Host::Ipv4(ip) => ip.is_loopback(),
        url::Host::Ipv6(ip) => ip.is_loopback(),
    };
    (url.username().is_empty()
        && url.password().is_none()
        && url.query().is_none()
        && url.fragment().is_none()
        && (url.scheme() == "https" || local))
        .then(|| url.as_str().trim_end_matches('/').to_owned())
}

pub(crate) fn host_token() -> Option<String> {
    std::env::var("POD_ORG_TOKEN")
        .or_else(|_| std::env::var("CLARP_ORG_TOKEN"))
        .ok()
        .or_else(|| {
            if std::env::var("POD_HOST_MODE").as_deref() == Ok("managed") {
                std::env::var("POD_ORG_HOST_TOKEN").ok()
            } else {
                None
            }
        })
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

/// Starts a background poller that keeps `org_state` synced with the Ed25519-signed
/// `GET /v1/bundle` when `--org <URL>` and `POD_ORG_TOKEN` (or `CLARP_ORG_TOKEN`) are configured.
pub fn maybe_spawn_bundle_poller(org_url: Option<&str>, org_state: OrgState) {
    let Some(url) = org_url.and_then(org_base) else {
        return;
    };
    let Some(host_token) = host_token() else {
        return;
    };
    org_state.require_bundle();
    if let Some(client) = front_desk::Client::new(&url, &host_token) {
        let _ = org_state.desk.set(client);
    }
    let pinned_key = std::env::var("POD_ORG_PUBLIC_KEY")
        .or_else(|_| std::env::var("CLARP_ORG_PUBLIC_KEY"))
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let _ = std::thread::Builder::new()
        .name("org-bundle-poller".to_string())
        .spawn(move || {
            let mut client: Option<OrgBundleClient> = None;
            loop {
                if client.is_none() {
                    let key_res = match &pinned_key {
                        Some(k) => Ok(k.clone()),
                        None => discover_org_public_key(&url),
                    };
                    match key_res {
                        Ok(pub_key) => {
                            let cfg = OrgConfig {
                                org_url: url.clone(),
                                org_public_key: pub_key,
                                host_token: host_token.clone(),
                            };
                            client = Some(OrgBundleClient::new(cfg));
                        }
                        Err(_) => {
                            eprintln!("clarp-host: org discovery failed");
                        }
                    }
                }
                if let Some(c) = client.as_mut()
                    && c.refresh(&org_state).is_err()
                {
                    eprintln!("clarp-host: org bundle poll failed");
                }
                std::thread::sleep(Duration::from_secs(60));
            }
        });
}

#[cfg(test)]
mod tests;
