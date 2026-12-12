//! Organization configuration, error types, and signed policy bundle models.

use std::fmt;

use serde::{Deserialize, Serialize};

/// Configuration for connecting a `pod-host` instance to a self-hosted `pod-org-host`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OrgConfig {
    /// Base URL of `pod-org-host` (e.g. `https://org.example.com` or `http://127.0.0.1:8787`).
    pub org_url: String,
    /// Host bearer token minted during Device Code approval or Runner enrollment.
    pub host_token: String,
    /// Base64-encoded 32-byte raw Ed25519 public key of `pod-org-host`.
    pub org_public_key: String,
}

impl OrgConfig {
    /// Builds a normalized configuration, trimming any trailing slash on `org_url`.
    pub fn new(
        org_url: impl Into<String>,
        host_token: impl Into<String>,
        org_public_key: impl Into<String>,
    ) -> Self {
        let raw_url = org_url.into();
        let org_url = raw_url.trim_end_matches('/').to_string();
        Self {
            org_url,
            host_token: host_token.into(),
            org_public_key: org_public_key.into(),
        }
    }
}

/// Errors returned while fetching, verifying, or applying an org policy bundle.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OrgError {
    /// Transport failure contacting `pod-org-host`.
    Transport(String),
    /// Unexpected HTTP status code from `pod-org-host`.
    HttpStatus(u16, String),
    /// Invalid JSON or malformed payload structure.
    InvalidPayload(String),
    /// Invalid base64 encoding or wrong Ed25519 key/signature length.
    InvalidKeyOrSignature(String),
    /// Ed25519 signature verification failed.
    SignatureInvalid,
    /// Skill content SHA-256 digest did not match the declared digest.
    SkillDigestMismatch {
        name: String,
        expected: String,
        actual: String,
    },
    /// Server returned a policy revision older than the cached revision.
    RevisionRollback { cached: u64, received: u64 },
    /// Server returned `304 Not Modified`, but no cached bundle is available.
    MissingCachedBundle,
    /// Failed to materialize a file on disk.
    Io(String),
}

impl fmt::Display for OrgError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Transport(msg) => write!(f, "org transport error: {msg}"),
            Self::HttpStatus(code, body) => write!(f, "org http status {code}: {body}"),
            Self::InvalidPayload(msg) => write!(f, "org invalid payload: {msg}"),
            Self::InvalidKeyOrSignature(msg) => write!(f, "org invalid key or signature: {msg}"),
            Self::SignatureInvalid => f.write_str("org bundle Ed25519 signature invalid"),
            Self::SkillDigestMismatch {
                name,
                expected,
                actual,
            } => write!(
                f,
                "org skill '{name}' sha256 mismatch: expected {expected}, got {actual}"
            ),
            Self::RevisionRollback { cached, received } => write!(
                f,
                "org bundle revision rollback detected: cached {cached} > received {received}"
            ),
            Self::MissingCachedBundle => {
                f.write_str("org server returned 304 Not Modified without a cached bundle")
            }
            Self::Io(msg) => write!(f, "org io error: {msg}"),
        }
    }
}

impl std::error::Error for OrgError {}

/// A single mandatory org or group policy rule.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OrgRule {
    pub id: String,
    pub text: String,
    /// One of `"approval_required"`, `"deny"`, or `"instruction"`.
    pub enforcement: String,
}

fn default_true() -> bool {
    true
}

/// A curated model routing profile exposed in managed or gateway mode.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelProfile {
    pub id: String,
    pub label: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub default: bool,
    #[serde(default)]
    pub local_only: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub supports_effort: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub upstream_model: Option<String>,
}

/// Organization-wide model routing policy distributed inside `GET /v1/bundle`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RoutingPolicy {
    #[serde(default)]
    pub managed_mode: bool,
    #[serde(default)]
    pub gateway_url: String,
    #[serde(default)]
    pub allow_raw_models: bool,
    #[serde(default)]
    pub dlp_fallback_profile: Option<String>,
    #[serde(default)]
    pub profiles: Vec<ModelProfile>,
}

/// A versioned org or group skill pack distributed inside `GET /v1/bundle`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OrgSkill {
    pub name: String,
    pub version: String,
    pub scope: String,
    pub content: String,
    pub sha256: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub policy: String,
    #[serde(default)]
    pub locked: bool,
    #[serde(default = "default_true")]
    pub enabled: bool,
}

/// A caller-visible MCP server entry inside `GET /v1/bundle`.
///
/// Upstream secret headers are intentionally absent from this type and are never
/// materialized onto a personal `pod-host`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OrgMcpServer {
    pub id: String,
    pub name: String,
    /// `"streamable_http"` or `"stdio"`.
    pub transport: String,
    #[serde(default)]
    pub url: Option<String>,
    #[serde(default)]
    pub command: Option<String>,
    #[serde(default)]
    pub args: Vec<String>,
    pub scope: String,
    /// `"required"`, `"approved"`, or `"denied"`.
    #[serde(default)]
    pub policy: String,
    #[serde(default)]
    pub requires_approval_tools: Vec<String>,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub locked: bool,
    #[serde(default)]
    pub auth_mode: String,
    #[serde(default)]
    pub allowed_tools: Vec<String>,
    #[serde(default = "default_true")]
    pub enabled: bool,
}

/// Signed effective policy and skill bundle returned by `GET /v1/bundle`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PolicyBundle {
    pub org_id: String,
    pub revision: u64,
    pub issued_at: i64,
    pub user_id: String,
    #[serde(default)]
    pub groups: Vec<String>,
    pub effective_classification: String,
    #[serde(default)]
    pub require_local_stt: bool,
    #[serde(default)]
    pub managed_mode: bool,
    #[serde(default)]
    pub routing: Option<RoutingPolicy>,
    #[serde(default)]
    pub org_rules: Vec<OrgRule>,
    #[serde(default)]
    pub group_rules: Vec<OrgRule>,
    #[serde(default)]
    pub denied_tools: Vec<String>,
    #[serde(default)]
    pub denied_domains: Vec<String>,
    #[serde(default)]
    pub skills: Vec<OrgSkill>,
    #[serde(default)]
    pub mcp_servers: Vec<OrgMcpServer>,
    pub signature: String,
}

/// Outcome of polling `GET /v1/bundle` with `ETag` / `If-None-Match`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BundleFetchOutcome {
    /// A new or updated bundle was fetched, verified, and cached.
    Updated(PolicyBundle),
    /// Server responded `304 Not Modified`; the verified cached bundle remains active.
    NotModified(PolicyBundle),
}
