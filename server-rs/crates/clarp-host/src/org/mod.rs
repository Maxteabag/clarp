//! Tier 2 `pod-host --org` client integration.
//!
//! Re-exports the pure organization policy, verification, governance, and Room safety domain
//! from [`clarp_org`] and adds the stateful [`OrgBundleClient`] HTTP poller (`ETag` /
//! `If-None-Match` + monotonic revision guard).

use std::time::Duration;

use serde_json::Value;

pub use clarp_org::{
    BundleFetchOutcome, CapabilityProfile, EffectivePolicy, EgressDlpResult, InboundRoomMessage,
    OrgConfig, OrgError, OrgMcpServer, OrgRule, OrgSkill, PolicyBundle, PromptShieldResult,
    ToolDecision, TrustTier, apply_prompt_shield, canonical_bundle_payload,
    decode_base64_flexible, encode_base64, format_attributed_turn, materialize_strict_mcp_config,
    scrub_egress, sha256_hex, verify_bundle_signature, verify_bundle_skills,
    write_strict_mcp_config_file,
};

/// Stateful HTTP client for fetching, verifying, and caching signed `GET /v1/bundle` payloads.
pub struct OrgBundleClient {
    config: OrgConfig,
    agent: ureq::Agent,
    cached_etag: Option<String>,
    cached_bundle: Option<PolicyBundle>,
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
        if let Some(prev) = &self.cached_bundle
            && bundle.revision < prev.revision
        {
            return Err(OrgError::RevisionRollback {
                cached: prev.revision,
                received: bundle.revision,
            });
        }
        self.cached_etag = etag;
        self.cached_bundle = Some(bundle.clone());
        Ok(BundleFetchOutcome::Updated(bundle))
    }
}

#[cfg(test)]
mod tests;
