//! Wire protocol types, Settings persistence, request builders, response parsers,
//! deep-link parsing, and DLP redaction summaries for `pod-org-host` (`contract/org/SPEC.md`).
//!
//! Pure and network-free so `clarp-core` stays testable without an HTTP runtime;
//! `clarp_net::org::OrgHttpClient` executes these requests and streams room events.

use std::collections::BTreeMap;

use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use url::Url;

use crate::json::{Object, array, boolean, integer, object, string};
use crate::settings::Settings;
use crate::sse::SseMessage;

// ---- Settings persistence keys

pub const ORG_BASE_URL_KEY: &str = "org/baseUrl";
pub const ORG_ACCESS_TOKEN_KEY: &str = "org/accessToken";
pub const ORG_REFRESH_TOKEN_KEY: &str = "org/refreshToken";
pub const ORG_NAME_KEY: &str = "org/orgName";
pub const ORG_ID_KEY: &str = "org/orgId";
pub const ORG_USER_ID_KEY: &str = "org/userId";
pub const ORG_ROLE_KEY: &str = "org/role";
pub const ORG_DEVICE_ID_KEY: &str = "org/deviceId";
pub const ORG_SCIM_TOKEN_KEY: &str = "org/scimToken";

pub const DEFAULT_ORG_BASE_URL: &str = "http://127.0.0.1:7690";

/// Persisted connection & session state for `pod-org-host`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OrgConfig {
    pub base_url: String,
    pub access_token: String,
    pub refresh_token: String,
    pub org_name: String,
    pub org_id: String,
    pub user_id: String,
    pub role: String,
    pub device_id: String,
    pub scim_token: String,
}

impl OrgConfig {
    pub fn load(settings: &Settings) -> Self {
        Self {
            base_url: settings.string(ORG_BASE_URL_KEY, ""),
            access_token: settings.string(ORG_ACCESS_TOKEN_KEY, ""),
            refresh_token: settings.string(ORG_REFRESH_TOKEN_KEY, ""),
            org_name: settings.string(ORG_NAME_KEY, ""),
            org_id: settings.string(ORG_ID_KEY, ""),
            user_id: settings.string(ORG_USER_ID_KEY, ""),
            role: settings.string(ORG_ROLE_KEY, ""),
            device_id: settings.string(ORG_DEVICE_ID_KEY, ""),
            scim_token: settings.string(ORG_SCIM_TOKEN_KEY, ""),
        }
    }

    pub fn save(&self, settings: &mut Settings) {
        let base = normalize_org_base_url(&self.base_url);
        settings.set(ORG_BASE_URL_KEY, base);
        settings.set(ORG_ACCESS_TOKEN_KEY, self.access_token.clone());
        settings.set(ORG_REFRESH_TOKEN_KEY, self.refresh_token.clone());
        settings.set(ORG_NAME_KEY, self.org_name.clone());
        settings.set(ORG_ID_KEY, self.org_id.clone());
        settings.set(ORG_USER_ID_KEY, self.user_id.clone());
        settings.set(ORG_ROLE_KEY, self.role.clone());
        if !self.device_id.is_empty() {
            settings.set(ORG_DEVICE_ID_KEY, self.device_id.clone());
        } else {
            settings.remove(ORG_DEVICE_ID_KEY);
        }
        if !self.scim_token.is_empty() {
            settings.set(ORG_SCIM_TOKEN_KEY, self.scim_token.clone());
        } else {
            settings.remove(ORG_SCIM_TOKEN_KEY);
        }
    }

    pub fn clear_auth(&mut self, settings: &mut Settings) {
        self.access_token.clear();
        self.refresh_token.clear();
        self.user_id.clear();
        self.role.clear();
        self.device_id.clear();
        settings.remove(ORG_ACCESS_TOKEN_KEY);
        settings.remove(ORG_REFRESH_TOKEN_KEY);
        settings.remove(ORG_USER_ID_KEY);
        settings.remove(ORG_ROLE_KEY);
        settings.remove(ORG_DEVICE_ID_KEY);
    }

    pub fn effective_base_url(&self) -> String {
        let trimmed = normalize_org_base_url(&self.base_url);
        if trimmed.is_empty() {
            DEFAULT_ORG_BASE_URL.to_owned()
        } else {
            trimmed
        }
    }

    pub fn has_session(&self) -> bool {
        !self.access_token.trim().is_empty()
    }

    pub fn is_org_admin(&self) -> bool {
        matches!(self.role.as_str(), "org_owner" | "org_admin")
    }

    pub fn is_org_owner(&self) -> bool {
        self.role == "org_owner"
    }
}

/// Trims whitespace and trailing slashes from an org server URL.
pub fn normalize_org_base_url(raw: &str) -> String {
    raw.trim().trim_end_matches('/').to_owned()
}

/// Computes lowercase hex SHA-256 of `bytes` (used for versioned skills).
pub fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

// ---- Deep-link parser (`pod://org-join?...`)

/// Parsed result of either a raw invite code or a `pod://org-join?...` deep link.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OrgJoinLink {
    pub code: String,
    pub org_id: Option<String>,
    pub server_url: Option<String>,
}

/// Accepts either a raw invite code (`code_...`) or a `pod://org-join?...` deep link
/// and extracts `code`, optional `org_id`, and optional server URL (`url`/`server`/`base_url`).
pub fn parse_org_join_link(input: &str) -> OrgJoinLink {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return OrgJoinLink::default();
    }
    if let Ok(parsed) = Url::parse(trimmed)
        && parsed.scheme().eq_ignore_ascii_case("pod")
        && parsed.host_str().is_some_and(|h| h.eq_ignore_ascii_case("org-join"))
    {
        let mut out = OrgJoinLink::default();
        for (k, v) in parsed.query_pairs() {
            let val = v.trim();
            if val.is_empty() {
                continue;
            }
            match k.as_ref() {
                "code" | "invite" => out.code = val.to_owned(),
                "org_id" | "org" => out.org_id = Some(val.to_owned()),
                "url" | "server" | "base_url" | "baseUrl" => {
                    out.server_url = Some(normalize_org_base_url(val));
                }
                _ => {}
            }
        }
        return out;
    }
    OrgJoinLink {
        code: trimmed.to_owned(),
        org_id: None,
        server_url: None,
    }
}

/// Formats a human-readable DLP scrubber summary after graduating a local agent.
pub fn format_dlp_redaction_summary(redactions_count: usize, redacted_fields: &[String]) -> String {
    if redactions_count == 0 {
        return "DLP scrubber: 0 secrets or local paths detected (clean handoff).".to_owned();
    }
    let noun = if redactions_count == 1 {
        "item"
    } else {
        "items"
    };
    if redacted_fields.is_empty() {
        format!("DLP scrubber redacted {redactions_count} sensitive {noun}.")
    } else {
        format!(
            "DLP scrubber redacted {redactions_count} sensitive {noun} in: {}.",
            redacted_fields.join(", ")
        )
    }
}

/// Formats a server error body into a clean human-readable message.
pub fn format_api_error(status: u16, body: &str) -> String {
    if let Ok(Value::Object(obj)) = serde_json::from_str::<Value>(body) {
        let msg = string(&obj, "message");
        let code = string(&obj, "error");
        if !msg.is_empty() && !code.is_empty() {
            return format!("{msg} ({code})");
        }
        if !msg.is_empty() {
            return msg;
        }
        if !code.is_empty() {
            return format!("Request rejected ({code}, code {status})");
        }
    }
    let snippet = body.trim();
    if snippet.is_empty() {
        format!("Server returned error code {status}")
    } else if snippet.len() > 160 {
        format!("Server error ({status}): {}...", &snippet[..160])
    } else {
        format!("Server error ({status}): {snippet}")
    }
}

// ---- Wire models

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OrgHealth {
    pub ok: bool,
    pub org_id: String,
    pub org_name: String,
    pub public_key: String,
    pub version: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OrgUserProfile {
    pub id: String,
    pub email: String,
    pub display_name: String,
    pub role: String,
    pub active: bool,
    pub groups: Vec<String>,
    pub admin_groups: Vec<String>,
    pub group_admin_group_ids: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OrgAuthSession {
    pub user: OrgUserProfile,
    pub device_id: String,
    pub access_token: String,
    pub refresh_token: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OrgRefreshResult {
    pub access_token: String,
    pub refresh_token: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OrgInviteCreated {
    pub invite_id: String,
    pub code: String,
    pub join_url: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OrgDeviceStart {
    pub device_code: String,
    pub user_code: String,
    pub expires_in: i64,
    pub interval: i64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OrgDeviceApprove {
    pub ok: bool,
    pub host_id: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OrgDevicePoll {
    pub status: String,
    pub host_id: String,
    pub host_token: String,
    pub org_id: String,
    pub org_public_key: String,
    pub user_id: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OrgRunnerCreated {
    pub runner_id: String,
    pub enrollment_token: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OrgRunnerEnrolled {
    pub runner_id: String,
    pub host_token: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OrgOidcConfig {
    pub enabled: bool,
    pub issuer_url: String,
    pub client_id: String,
    pub client_secret: Option<String>,
    pub jwks_uri: String,
    pub authorization_endpoint: String,
    pub token_endpoint: String,
    pub group_claim: String,
    pub group_role_map: BTreeMap<String, String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OrgOidcStart {
    pub state: String,
    pub authorization_url: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OrgScimToken {
    pub scim_token: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OrgScimUser {
    pub id: String,
    pub user_name: String,
    pub display_name: String,
    pub email: String,
    pub active: bool,
    pub external_id: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OrgScimGroup {
    pub id: String,
    pub slug: String,
    pub display_name: String,
    pub members: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OrgGroupCreated {
    pub id: String,
    pub slug: String,
    pub name: String,
    pub data_classification: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OrgPolicyRule {
    pub id: String,
    pub text: String,
    pub enforcement: String,
    pub group_slug: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OrgPolicyInput {
    pub rules: Vec<OrgPolicyRule>,
    pub denied_tools: Vec<String>,
    pub denied_domains: Vec<String>,
    pub data_classification: String,
    pub require_local_stt: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OrgGroupPolicyInput {
    pub rules: Vec<OrgPolicyRule>,
    pub skills: Vec<String>,
    pub denied_tools: Vec<String>,
    pub denied_domains: Vec<String>,
    pub data_classification: Option<String>,
    pub require_local_stt: Option<bool>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OrgSkill {
    pub name: String,
    pub version: String,
    pub scope: String,
    pub content: String,
    pub sha256: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OrgMcpServer {
    pub id: String,
    pub name: String,
    pub transport: String,
    pub url: Option<String>,
    pub command: Option<String>,
    pub args: Vec<String>,
    pub scope: String,
    pub policy: String,
    pub requires_approval_tools: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OrgRegisterMcpServer {
    pub id: String,
    pub name: String,
    pub transport: String,
    pub url: Option<String>,
    pub command: Option<String>,
    pub args: Vec<String>,
    pub scope: String,
    pub policy: String,
    pub requires_approval_tools: Vec<String>,
    pub upstream_headers: BTreeMap<String, String>,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct OrgApprovalCard {
    pub approval_id: String,
    pub server_id: String,
    pub tool_name: String,
    pub arguments_json: String,
    pub requested_by_user_id: String,
    pub agent_id: Option<String>,
    pub status: String,
    pub resolved_by_user_id: Option<String>,
    pub resolved_at: Option<i64>,
    pub created_at: i64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OrgSignedBundle {
    pub org_id: String,
    pub revision: u64,
    pub issued_at: i64,
    pub user_id: String,
    pub groups: Vec<String>,
    pub effective_classification: String,
    pub require_local_stt: bool,
    pub org_rules: Vec<OrgPolicyRule>,
    pub group_rules: Vec<OrgPolicyRule>,
    pub denied_tools: Vec<String>,
    pub denied_domains: Vec<String>,
    pub skills: Vec<OrgSkill>,
    pub mcp_servers: Vec<OrgMcpServer>,
    pub signature: String,
    pub etag: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OrgBundleFetch {
    NotModified { etag: Option<String> },
    Updated(Box<OrgSignedBundle>),
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OrgArtifactSummary {
    pub artifact_id: String,
    pub title: String,
    pub summary: String,
    pub content_type: String,
    pub sha256: String,
    pub scope: String,
    pub owner_user_id: String,
    pub source_room_id: Option<String>,
    pub source_agent: Option<String>,
    pub created_at: i64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OrgArtifactDetail {
    pub summary: OrgArtifactSummary,
    pub content: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OrgPublishArtifact {
    pub title: String,
    pub summary: String,
    pub content_type: String,
    pub content: String,
    pub scope: String,
    pub source_room_id: Option<String>,
    pub source_agent: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OrgRoomSummary {
    pub room_id: String,
    pub name: String,
    pub kind: String,
    pub group_slug: Option<String>,
    pub max_hops: i64,
    pub stopped: bool,
    pub created_at: i64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OrgCreateRoom {
    pub name: String,
    pub kind: String,
    pub group_slug: Option<String>,
    pub member_user_ids: Vec<String>,
    pub guest_user_ids: Vec<String>,
    pub max_hops: i64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OrgRoomMessage {
    pub id: String,
    pub seq: i64,
    pub room_id: String,
    pub from_user_id: String,
    pub from_display_name: String,
    pub from_agent: Option<String>,
    pub trust_tier: String,
    pub body: String,
    pub mentions: Vec<String>,
    pub reply_to: Option<String>,
    pub hop_count: i64,
    pub artifacts: Vec<String>,
    pub ts_ms: i64,
    pub org_signature: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OrgSendRoomMessage {
    pub body: String,
    pub from_agent: Option<String>,
    pub mentions: Vec<String>,
    pub reply_to: Option<String>,
    pub hop_count: i64,
    pub artifacts: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OrgPeerCard {
    pub org_id: String,
    pub org_name: String,
    pub peer_id: String,
    pub public_key: String,
    pub protocol_version: String,
    pub capabilities: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OrgRoomStreamEvent {
    Message(OrgRoomMessage),
    RoomStopped {
        room_id: String,
        stopped_by: String,
        ts_ms: i64,
    },
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OrgTranscriptEntry {
    pub role: String,
    pub text: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OrgTransferAgent {
    pub name: String,
    pub group_slug: String,
    pub mode: String,
    pub summary: String,
    pub skills: Vec<String>,
    pub artifacts: Vec<String>,
    pub transcript: Vec<OrgTranscriptEntry>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OrgSharedAgent {
    pub agent_id: String,
    pub name: String,
    pub group_slug: String,
    pub mode: String,
    pub summary: String,
    pub skills: Vec<String>,
    pub artifacts: Vec<String>,
    pub transcript: Vec<OrgTranscriptEntry>,
    pub redactions_count: usize,
    pub redacted_fields: Vec<String>,
    pub created_by: String,
    pub created_at: i64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OrgAgentTransferResult {
    pub agent_id: String,
    pub name: String,
    pub group_slug: String,
    pub mode: String,
    pub summary: String,
    pub redactions_count: usize,
    pub redacted_fields: Vec<String>,
    pub created_at: i64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OrgAgentTurnResult {
    pub turn_id: String,
    pub agent_id: String,
    pub from_user_id: String,
    pub from_display_name: String,
    pub attributed_prompt: String,
    pub ts_ms: i64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OrgAuditEntry {
    pub seq: i64,
    pub ts_ms: i64,
    pub actor_user_id: String,
    pub action: String,
    pub resource: String,
    pub outcome: String,
    pub prev_hash: String,
    pub entry_hash: String,
    pub metadata_json: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OrgAuditVerify {
    pub ok: bool,
    pub checked: i64,
}

// ---- Request builder (pure, unit-testable URL/header/body construction)

#[derive(Debug, Clone, PartialEq)]
pub struct OrgApiRequest {
    pub method: &'static str,
    pub url: String,
    pub headers: Vec<(String, String)>,
    pub body: Option<Value>,
}

/// Builds canonical `pod-org-host` requests from `base_url` and bearer `access_token`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OrgApiBuilder {
    base_url: String,
    access_token: String,
}

impl OrgApiBuilder {
    pub fn new(base_url: impl Into<String>, access_token: impl Into<String>) -> Self {
        let normalized = normalize_org_base_url(&base_url.into());
        Self {
            base_url: if normalized.is_empty() {
                DEFAULT_ORG_BASE_URL.to_owned()
            } else {
                normalized
            },
            access_token: access_token.into().trim().to_owned(),
        }
    }

    pub fn from_config(config: &OrgConfig) -> Self {
        Self::new(config.effective_base_url(), config.access_token.clone())
    }

    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    fn endpoint(&self, path: &str) -> String {
        format!("{}{path}", self.base_url)
    }

    fn endpoint_with_query(&self, path: &str, params: &[(&str, String)]) -> String {
        let base = self.endpoint(path);
        if params.iter().all(|(_, v)| v.is_empty()) {
            return base;
        }
        let Ok(mut url) = Url::parse(&base) else {
            return base;
        };
        {
            let mut pairs = url.query_pairs_mut();
            for (k, v) in params {
                if !v.is_empty() {
                    pairs.append_pair(k, v);
                }
            }
        }
        url.into()
    }

    fn bearer_headers(&self, token_override: Option<&str>) -> Vec<(String, String)> {
        let tok = token_override
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(&self.access_token);
        if tok.is_empty() {
            Vec::new()
        } else {
            vec![("Authorization".to_owned(), format!("Bearer {tok}"))]
        }
    }

    // ---- Health
    pub fn healthz(&self) -> OrgApiRequest {
        OrgApiRequest {
            method: "GET",
            url: self.endpoint("/healthz"),
            headers: Vec::new(),
            body: None,
        }
    }

    // ---- Tier 1 Auth
    pub fn bootstrap(
        &self,
        bootstrap_token: &str,
        display_name: &str,
        email: &str,
        device_name: &str,
        device_public_key: Option<&str>,
    ) -> OrgApiRequest {
        let mut body = Map::new();
        body.insert("bootstrap_token".into(), json!(bootstrap_token.trim()));
        body.insert("display_name".into(), json!(display_name.trim()));
        body.insert("email".into(), json!(email.trim()));
        body.insert("device_name".into(), json!(device_name.trim()));
        if let Some(pk) = device_public_key.filter(|s| !s.trim().is_empty()) {
            body.insert("device_public_key".into(), json!(pk.trim()));
        }
        OrgApiRequest {
            method: "POST",
            url: self.endpoint("/v1/auth/bootstrap"),
            headers: Vec::new(),
            body: Some(Value::Object(body)),
        }
    }

    pub fn create_invite(
        &self,
        email: &str,
        display_name: &str,
        role: &str,
        groups: &[String],
        room_ids: &[String],
        ttl_seconds: i64,
    ) -> OrgApiRequest {
        OrgApiRequest {
            method: "POST",
            url: self.endpoint("/v1/invites"),
            headers: self.bearer_headers(None),
            body: Some(json!({
                "email": email.trim(),
                "display_name": display_name.trim(),
                "role": role.trim(),
                "groups": groups,
                "room_ids": room_ids,
                "ttl_seconds": ttl_seconds.max(60),
            })),
        }
    }

    pub fn join_invite(
        &self,
        code: &str,
        device_name: &str,
        device_public_key: Option<&str>,
    ) -> OrgApiRequest {
        let mut body = Map::new();
        body.insert("code".into(), json!(code.trim()));
        body.insert("device_name".into(), json!(device_name.trim()));
        if let Some(pk) = device_public_key.filter(|s| !s.trim().is_empty()) {
            body.insert("device_public_key".into(), json!(pk.trim()));
        }
        OrgApiRequest {
            method: "POST",
            url: self.endpoint("/v1/auth/join"),
            headers: Vec::new(),
            body: Some(Value::Object(body)),
        }
    }

    pub fn refresh(&self, refresh_token: &str) -> OrgApiRequest {
        OrgApiRequest {
            method: "POST",
            url: self.endpoint("/v1/auth/refresh"),
            headers: Vec::new(),
            body: Some(json!({ "refresh_token": refresh_token.trim() })),
        }
    }

    pub fn revoke_device(&self, device_id: &str) -> OrgApiRequest {
        OrgApiRequest {
            method: "DELETE",
            url: self.endpoint(&format!("/v1/devices/{}", encode_segment(device_id))),
            headers: self.bearer_headers(None),
            body: None,
        }
    }

    pub fn device_start(
        &self,
        host_name: &str,
        host_public_key: Option<&str>,
        mode: &str,
    ) -> OrgApiRequest {
        let mut body = Map::new();
        body.insert("host_name".into(), json!(host_name.trim()));
        body.insert("mode".into(), json!(mode.trim()));
        if let Some(pk) = host_public_key.filter(|s| !s.trim().is_empty()) {
            body.insert("host_public_key".into(), json!(pk.trim()));
        }
        OrgApiRequest {
            method: "POST",
            url: self.endpoint("/v1/auth/device/start"),
            headers: Vec::new(),
            body: Some(Value::Object(body)),
        }
    }

    pub fn device_approve(&self, user_code: &str) -> OrgApiRequest {
        OrgApiRequest {
            method: "POST",
            url: self.endpoint("/v1/auth/device/approve"),
            headers: self.bearer_headers(None),
            body: Some(json!({ "user_code": user_code.trim().to_ascii_uppercase() })),
        }
    }

    pub fn device_poll(&self, device_code: &str) -> OrgApiRequest {
        OrgApiRequest {
            method: "POST",
            url: self.endpoint("/v1/auth/device/poll"),
            headers: Vec::new(),
            body: Some(json!({ "device_code": device_code.trim() })),
        }
    }

    pub fn create_runner(&self, name: &str, groups: &[String]) -> OrgApiRequest {
        OrgApiRequest {
            method: "POST",
            url: self.endpoint("/v1/runners"),
            headers: self.bearer_headers(None),
            body: Some(json!({
                "name": name.trim(),
                "groups": groups,
            })),
        }
    }

    pub fn enroll_runner(
        &self,
        enrollment_token: &str,
        host_public_key: Option<&str>,
    ) -> OrgApiRequest {
        let mut body = Map::new();
        body.insert("enrollment_token".into(), json!(enrollment_token.trim()));
        if let Some(pk) = host_public_key.filter(|s| !s.trim().is_empty()) {
            body.insert("host_public_key".into(), json!(pk.trim()));
        }
        OrgApiRequest {
            method: "POST",
            url: self.endpoint("/v1/runners/enroll"),
            headers: Vec::new(),
            body: Some(Value::Object(body)),
        }
    }

    // ---- Tier 2 Auth: OIDC/PKCE & SCIM 2.0
    pub fn get_oidc_config(&self) -> OrgApiRequest {
        OrgApiRequest {
            method: "GET",
            url: self.endpoint("/v1/auth/oidc/config"),
            headers: self.bearer_headers(None),
            body: None,
        }
    }

    pub fn set_oidc_config(&self, cfg: &OrgOidcConfig) -> OrgApiRequest {
        let mut body = Map::new();
        body.insert("enabled".into(), json!(cfg.enabled));
        body.insert("issuer_url".into(), json!(cfg.issuer_url.trim()));
        body.insert("client_id".into(), json!(cfg.client_id.trim()));
        if let Some(secret) = cfg.client_secret.as_deref().filter(|s| !s.is_empty()) {
            body.insert("client_secret".into(), json!(secret));
        }
        body.insert("jwks_uri".into(), json!(cfg.jwks_uri.trim()));
        body.insert(
            "authorization_endpoint".into(),
            json!(cfg.authorization_endpoint.trim()),
        );
        body.insert("token_endpoint".into(), json!(cfg.token_endpoint.trim()));
        body.insert(
            "group_claim".into(),
            json!(if cfg.group_claim.trim().is_empty() {
                "groups"
            } else {
                cfg.group_claim.trim()
            }),
        );
        body.insert("group_role_map".into(), json!(cfg.group_role_map));
        OrgApiRequest {
            method: "PUT",
            url: self.endpoint("/v1/auth/oidc/config"),
            headers: self.bearer_headers(None),
            body: Some(Value::Object(body)),
        }
    }

    pub fn oidc_start(
        &self,
        redirect_uri: &str,
        code_challenge: &str,
        device_name: &str,
    ) -> OrgApiRequest {
        OrgApiRequest {
            method: "POST",
            url: self.endpoint("/v1/auth/oidc/start"),
            headers: Vec::new(),
            body: Some(json!({
                "redirect_uri": redirect_uri.trim(),
                "code_challenge": code_challenge.trim(),
                "code_challenge_method": "S256",
                "device_name": device_name.trim(),
            })),
        }
    }

    pub fn oidc_callback(&self, state: &str, code: &str, code_verifier: &str) -> OrgApiRequest {
        OrgApiRequest {
            method: "POST",
            url: self.endpoint("/v1/auth/oidc/callback"),
            headers: Vec::new(),
            body: Some(json!({
                "state": state.trim(),
                "code": code.trim(),
                "code_verifier": code_verifier.trim(),
            })),
        }
    }

    pub fn create_scim_token(&self) -> OrgApiRequest {
        OrgApiRequest {
            method: "POST",
            url: self.endpoint("/v1/auth/scim/token"),
            headers: self.bearer_headers(None),
            body: Some(json!({})),
        }
    }

    pub fn scim_list_users(&self, scim_token: &str) -> OrgApiRequest {
        OrgApiRequest {
            method: "GET",
            url: self.endpoint("/scim/v2/Users"),
            headers: self.bearer_headers(Some(scim_token)),
            body: None,
        }
    }

    pub fn scim_create_user(
        &self,
        scim_token: &str,
        user_name: &str,
        display_name: &str,
        email: &str,
        role: Option<&str>,
    ) -> OrgApiRequest {
        let mut body = Map::new();
        body.insert("userName".into(), json!(user_name.trim()));
        body.insert("displayName".into(), json!(display_name.trim()));
        body.insert(
            "emails".into(),
            json!([{ "value": email.trim(), "primary": true }]),
        );
        body.insert("active".into(), json!(true));
        if let Some(r) = role.filter(|s| !s.trim().is_empty()) {
            body.insert("role".into(), json!(r.trim()));
        }
        OrgApiRequest {
            method: "POST",
            url: self.endpoint("/scim/v2/Users"),
            headers: self.bearer_headers(Some(scim_token)),
            body: Some(Value::Object(body)),
        }
    }

    pub fn scim_deactivate_user(
        &self,
        scim_token: &str,
        user_id: &str,
        active: bool,
    ) -> OrgApiRequest {
        OrgApiRequest {
            method: "PATCH",
            url: self.endpoint(&format!("/scim/v2/Users/{}", encode_segment(user_id))),
            headers: self.bearer_headers(Some(scim_token)),
            body: Some(json!({ "active": active })),
        }
    }

    pub fn scim_list_groups(&self, scim_token: &str) -> OrgApiRequest {
        OrgApiRequest {
            method: "GET",
            url: self.endpoint("/scim/v2/Groups"),
            headers: self.bearer_headers(Some(scim_token)),
            body: None,
        }
    }

    // ---- Directory, Groups, Policies & Skills
    pub fn me(&self) -> OrgApiRequest {
        OrgApiRequest {
            method: "GET",
            url: self.endpoint("/v1/me"),
            headers: self.bearer_headers(None),
            body: None,
        }
    }

    pub fn list_users(&self) -> OrgApiRequest {
        OrgApiRequest {
            method: "GET",
            url: self.endpoint("/v1/users"),
            headers: self.bearer_headers(None),
            body: None,
        }
    }

    pub fn create_group(
        &self,
        slug: &str,
        name: &str,
        data_classification: &str,
    ) -> OrgApiRequest {
        OrgApiRequest {
            method: "POST",
            url: self.endpoint("/v1/groups"),
            headers: self.bearer_headers(None),
            body: Some(json!({
                "slug": slug.trim(),
                "name": name.trim(),
                "data_classification": data_classification.trim(),
            })),
        }
    }

    pub fn add_group_member(
        &self,
        slug: &str,
        user_id: &str,
        is_group_admin: bool,
    ) -> OrgApiRequest {
        OrgApiRequest {
            method: "POST",
            url: self.endpoint(&format!("/v1/groups/{}/members", encode_segment(slug))),
            headers: self.bearer_headers(None),
            body: Some(json!({
                "user_id": user_id.trim(),
                "is_group_admin": is_group_admin,
            })),
        }
    }

    pub fn set_org_policy(&self, policy: &OrgPolicyInput) -> OrgApiRequest {
        let rules: Vec<Value> = policy
            .rules
            .iter()
            .map(|r| {
                json!({
                    "id": r.id,
                    "text": r.text,
                    "enforcement": r.enforcement,
                })
            })
            .collect();
        OrgApiRequest {
            method: "PUT",
            url: self.endpoint("/v1/policies/org"),
            headers: self.bearer_headers(None),
            body: Some(json!({
                "rules": rules,
                "denied_tools": policy.denied_tools,
                "denied_domains": policy.denied_domains,
                "data_classification": if policy.data_classification.trim().is_empty() {
                    "internal"
                } else {
                    policy.data_classification.trim()
                },
                "require_local_stt": policy.require_local_stt,
            })),
        }
    }

    pub fn set_group_policy(&self, slug: &str, policy: &OrgGroupPolicyInput) -> OrgApiRequest {
        let rules: Vec<Value> = policy
            .rules
            .iter()
            .map(|r| {
                json!({
                    "id": r.id,
                    "text": r.text,
                    "enforcement": r.enforcement,
                })
            })
            .collect();
        let mut body = Map::new();
        body.insert("rules".into(), Value::Array(rules));
        body.insert("skills".into(), json!(policy.skills));
        body.insert("denied_tools".into(), json!(policy.denied_tools));
        body.insert("denied_domains".into(), json!(policy.denied_domains));
        if let Some(dc) = policy.data_classification.as_deref().filter(|s| !s.is_empty()) {
            body.insert("data_classification".into(), json!(dc));
        }
        if let Some(stt) = policy.require_local_stt {
            body.insert("require_local_stt".into(), json!(stt));
        }
        OrgApiRequest {
            method: "PUT",
            url: self.endpoint(&format!("/v1/groups/{}/policy", encode_segment(slug))),
            headers: self.bearer_headers(None),
            body: Some(Value::Object(body)),
        }
    }

    pub fn list_skills(&self) -> OrgApiRequest {
        OrgApiRequest {
            method: "GET",
            url: self.endpoint("/v1/skills"),
            headers: self.bearer_headers(None),
            body: None,
        }
    }

    pub fn publish_skill(
        &self,
        name: &str,
        version: &str,
        scope: &str,
        content: &str,
    ) -> OrgApiRequest {
        let digest = sha256_hex(content.as_bytes());
        OrgApiRequest {
            method: "POST",
            url: self.endpoint("/v1/skills"),
            headers: self.bearer_headers(None),
            body: Some(json!({
                "name": name.trim(),
                "version": version.trim(),
                "scope": scope.trim(),
                "content": content,
                "sha256": digest,
            })),
        }
    }

    pub fn get_bundle(&self, etag: Option<&str>) -> OrgApiRequest {
        let mut headers = self.bearer_headers(None);
        if let Some(tag) = etag.map(str::trim).filter(|s| !s.is_empty()) {
            headers.push(("If-None-Match".to_owned(), tag.to_owned()));
        }
        OrgApiRequest {
            method: "GET",
            url: self.endpoint("/v1/bundle"),
            headers,
            body: None,
        }
    }

    // ---- MCP Registry & Approvals
    pub fn list_mcp_servers(&self) -> OrgApiRequest {
        OrgApiRequest {
            method: "GET",
            url: self.endpoint("/v1/mcp/servers"),
            headers: self.bearer_headers(None),
            body: None,
        }
    }

    pub fn register_mcp_server(&self, server: &OrgRegisterMcpServer) -> OrgApiRequest {
        let mut body = Map::new();
        body.insert("id".into(), json!(server.id.trim()));
        body.insert("name".into(), json!(server.name.trim()));
        body.insert("transport".into(), json!(server.transport.trim()));
        if let Some(url) = server.url.as_deref().filter(|s| !s.trim().is_empty()) {
            body.insert("url".into(), json!(url.trim()));
        }
        if let Some(cmd) = server.command.as_deref().filter(|s| !s.trim().is_empty()) {
            body.insert("command".into(), json!(cmd.trim()));
        }
        body.insert("args".into(), json!(server.args));
        body.insert("scope".into(), json!(server.scope.trim()));
        body.insert("policy".into(), json!(server.policy.trim()));
        body.insert(
            "requires_approval_tools".into(),
            json!(server.requires_approval_tools),
        );
        body.insert("upstream_headers".into(), json!(server.upstream_headers));
        OrgApiRequest {
            method: "POST",
            url: self.endpoint("/v1/mcp/servers"),
            headers: self.bearer_headers(None),
            body: Some(Value::Object(body)),
        }
    }

    pub fn call_mcp_gateway(
        &self,
        server_id: &str,
        method: &str,
        params: Value,
        approval_id: Option<&str>,
    ) -> OrgApiRequest {
        let mut headers = self.bearer_headers(None);
        if let Some(apr) = approval_id.map(str::trim).filter(|s| !s.is_empty()) {
            headers.push(("x-pod-approval-id".to_owned(), apr.to_owned()));
        }
        OrgApiRequest {
            method: "POST",
            url: self.endpoint(&format!("/v1/mcp/gateway/{}", encode_segment(server_id))),
            headers,
            body: Some(json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": method,
                "params": params,
            })),
        }
    }

    pub fn list_approvals(&self) -> OrgApiRequest {
        OrgApiRequest {
            method: "GET",
            url: self.endpoint("/v1/approvals"),
            headers: self.bearer_headers(None),
            body: None,
        }
    }

    pub fn resolve_approval(
        &self,
        approval_id: &str,
        approved: bool,
        note: Option<&str>,
    ) -> OrgApiRequest {
        let mut body = Map::new();
        body.insert("approved".into(), json!(approved));
        body.insert(
            "decision".into(),
            json!(if approved { "approved" } else { "rejected" }),
        );
        if let Some(n) = note.map(str::trim).filter(|s| !s.is_empty()) {
            body.insert("note".into(), json!(n));
        }
        OrgApiRequest {
            method: "POST",
            url: self.endpoint(&format!(
                "/v1/approvals/{}/resolve",
                encode_segment(approval_id)
            )),
            headers: self.bearer_headers(None),
            body: Some(Value::Object(body)),
        }
    }

    // ---- Shared Artifacts
    pub fn list_artifacts(&self, scope: Option<&str>, q: Option<&str>) -> OrgApiRequest {
        let mut params = Vec::new();
        if let Some(s) = scope.map(str::trim).filter(|s| !s.is_empty() && *s != "all") {
            params.push(("scope", s.to_owned()));
        }
        if let Some(query) = q.map(str::trim).filter(|s| !s.is_empty()) {
            params.push(("q", query.to_owned()));
        }
        OrgApiRequest {
            method: "GET",
            url: self.endpoint_with_query("/v1/artifacts", &params),
            headers: self.bearer_headers(None),
            body: None,
        }
    }

    pub fn get_artifact(&self, id: &str) -> OrgApiRequest {
        OrgApiRequest {
            method: "GET",
            url: self.endpoint(&format!("/v1/artifacts/{}", encode_segment(id))),
            headers: self.bearer_headers(None),
            body: None,
        }
    }

    pub fn publish_artifact(&self, artifact: &OrgPublishArtifact) -> OrgApiRequest {
        let mut body = Map::new();
        body.insert("title".into(), json!(artifact.title.trim()));
        body.insert("summary".into(), json!(artifact.summary.trim()));
        body.insert(
            "content_type".into(),
            json!(if artifact.content_type.trim().is_empty() {
                "text/markdown"
            } else {
                artifact.content_type.trim()
            }),
        );
        body.insert("content".into(), json!(artifact.content));
        body.insert("scope".into(), json!(artifact.scope.trim()));
        if let Some(room) = artifact
            .source_room_id
            .as_deref()
            .filter(|s| !s.trim().is_empty())
        {
            body.insert("source_room_id".into(), json!(room.trim()));
        }
        if let Some(agent) = artifact
            .source_agent
            .as_deref()
            .filter(|s| !s.trim().is_empty())
        {
            body.insert("source_agent".into(), json!(agent.trim()));
        }
        OrgApiRequest {
            method: "POST",
            url: self.endpoint("/v1/artifacts"),
            headers: self.bearer_headers(None),
            body: Some(Value::Object(body)),
        }
    }

    // ---- Rooms & Open Room Protocol v1
    pub fn list_rooms(&self) -> OrgApiRequest {
        OrgApiRequest {
            method: "GET",
            url: self.endpoint("/v1/rooms"),
            headers: self.bearer_headers(None),
            body: None,
        }
    }

    pub fn create_room(&self, room: &OrgCreateRoom) -> OrgApiRequest {
        let mut body = Map::new();
        body.insert("name".into(), json!(room.name.trim()));
        body.insert(
            "kind".into(),
            json!(if room.kind.trim().is_empty() {
                "group"
            } else {
                room.kind.trim()
            }),
        );
        if let Some(slug) = room
            .group_slug
            .as_deref()
            .filter(|s| !s.trim().is_empty())
        {
            body.insert("group_slug".into(), json!(slug.trim()));
        }
        body.insert("member_user_ids".into(), json!(room.member_user_ids));
        body.insert("guest_user_ids".into(), json!(room.guest_user_ids));
        body.insert("max_hops".into(), json!(room.max_hops.max(0)));
        OrgApiRequest {
            method: "POST",
            url: self.endpoint("/v1/rooms"),
            headers: self.bearer_headers(None),
            body: Some(Value::Object(body)),
        }
    }

    pub fn room_history(&self, room_id: &str, after_seq: i64, limit: i64) -> OrgApiRequest {
        let params = [
            ("after_seq", after_seq.max(0).to_string()),
            ("limit", limit.clamp(1, 500).to_string()),
        ];
        OrgApiRequest {
            method: "GET",
            url: self.endpoint_with_query(
                &format!("/v1/rooms/{}/history", encode_segment(room_id)),
                &params,
            ),
            headers: self.bearer_headers(None),
            body: None,
        }
    }

    pub fn room_events(&self, room_id: &str, last_event_id: Option<i64>) -> OrgApiRequest {
        let mut headers = self.bearer_headers(None);
        headers.push(("Accept".to_owned(), "text/event-stream".to_owned()));
        headers.push(("Cache-Control".to_owned(), "no-cache".to_owned()));
        if let Some(seq) = last_event_id.filter(|s| *s > 0) {
            headers.push(("Last-Event-ID".to_owned(), seq.to_string()));
        }
        OrgApiRequest {
            method: "GET",
            url: self.endpoint(&format!("/v1/rooms/{}/events", encode_segment(room_id))),
            headers,
            body: None,
        }
    }

    pub fn send_room_message(&self, room_id: &str, msg: &OrgSendRoomMessage) -> OrgApiRequest {
        let mut body = Map::new();
        body.insert("body".into(), json!(msg.body));
        if let Some(agent) = msg.from_agent.as_deref().filter(|s| !s.trim().is_empty()) {
            body.insert("from_agent".into(), json!(agent.trim()));
        }
        body.insert("mentions".into(), json!(msg.mentions));
        if let Some(reply) = msg.reply_to.as_deref().filter(|s| !s.trim().is_empty()) {
            body.insert("reply_to".into(), json!(reply.trim()));
        }
        body.insert("hop_count".into(), json!(msg.hop_count.max(0)));
        body.insert("artifacts".into(), json!(msg.artifacts));
        OrgApiRequest {
            method: "POST",
            url: self.endpoint(&format!("/v1/rooms/{}/messages", encode_segment(room_id))),
            headers: self.bearer_headers(None),
            body: Some(Value::Object(body)),
        }
    }

    pub fn stop_room(&self, room_id: &str) -> OrgApiRequest {
        OrgApiRequest {
            method: "POST",
            url: self.endpoint(&format!("/v1/rooms/{}/stop", encode_segment(room_id))),
            headers: self.bearer_headers(None),
            body: Some(json!({})),
        }
    }

    pub fn resume_room(&self, room_id: &str) -> OrgApiRequest {
        OrgApiRequest {
            method: "POST",
            url: self.endpoint(&format!("/v1/rooms/{}/resume", encode_segment(room_id))),
            headers: self.bearer_headers(None),
            body: Some(json!({})),
        }
    }

    pub fn peer_card(&self, peer_id: &str) -> OrgApiRequest {
        OrgApiRequest {
            method: "GET",
            url: self.endpoint(&format!("/v1/peers/{}/card", encode_segment(peer_id))),
            headers: self.bearer_headers(None),
            body: None,
        }
    }

    // ---- Shared Org Agents
    pub fn list_agents(&self, group_slug: Option<&str>) -> OrgApiRequest {
        let mut params = Vec::new();
        if let Some(slug) = group_slug.map(str::trim).filter(|s| !s.is_empty()) {
            params.push(("group_slug", slug.to_owned()));
        }
        OrgApiRequest {
            method: "GET",
            url: self.endpoint_with_query("/v1/agents", &params),
            headers: self.bearer_headers(None),
            body: None,
        }
    }

    pub fn transfer_agent(&self, req: &OrgTransferAgent) -> OrgApiRequest {
        let transcript: Vec<Value> = req
            .transcript
            .iter()
            .map(|t| json!({ "role": t.role, "text": t.text }))
            .collect();
        OrgApiRequest {
            method: "POST",
            url: self.endpoint("/v1/agents/transfer"),
            headers: self.bearer_headers(None),
            body: Some(json!({
                "name": req.name.trim(),
                "group_slug": req.group_slug.trim(),
                "mode": if req.mode.trim().is_empty() {
                    "clean_handoff"
                } else {
                    req.mode.trim()
                },
                "summary": req.summary,
                "skills": req.skills,
                "artifacts": req.artifacts,
                "transcript": transcript,
            })),
        }
    }

    pub fn send_agent_turn(&self, agent_id: &str, body: &str) -> OrgApiRequest {
        OrgApiRequest {
            method: "POST",
            url: self.endpoint(&format!("/v1/agents/{}/turns", encode_segment(agent_id))),
            headers: self.bearer_headers(None),
            body: Some(json!({ "body": body })),
        }
    }

    // ---- Immutable Audit Log
    pub fn list_audit(&self, since_ms: i64, limit: i64) -> OrgApiRequest {
        let params = [
            ("since_ms", since_ms.max(0).to_string()),
            ("limit", limit.clamp(1, 1000).to_string()),
        ];
        OrgApiRequest {
            method: "GET",
            url: self.endpoint_with_query("/v1/audit", &params),
            headers: self.bearer_headers(None),
            body: None,
        }
    }

    pub fn verify_audit(&self) -> OrgApiRequest {
        OrgApiRequest {
            method: "GET",
            url: self.endpoint("/v1/audit/verify"),
            headers: self.bearer_headers(None),
            body: None,
        }
    }
}

fn encode_segment(segment: &str) -> String {
    let mut out = String::with_capacity(segment.len());
    for byte in segment.trim().bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

fn string_vec(obj: &Object, key: &str) -> Vec<String> {
    array(obj, key)
        .into_iter()
        .filter_map(|v| v.as_str().map(str::to_owned))
        .collect()
}

fn opt_string(obj: &Object, key: &str) -> Option<String> {
    obj.get(key)
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

// ---- Response parsers

pub fn parse_healthz(obj: &Object) -> OrgHealth {
    OrgHealth {
        ok: boolean(obj, "ok"),
        org_id: string(obj, "org_id"),
        org_name: string(obj, "org_name"),
        public_key: string(obj, "public_key"),
        version: string(obj, "version"),
    }
}

pub fn parse_user_profile(obj: &Object) -> OrgUserProfile {
    let id = {
        let direct = string(obj, "id");
        if direct.is_empty() {
            string(obj, "user_id")
        } else {
            direct
        }
    };
    let active = if obj.contains_key("active") {
        boolean(obj, "active")
    } else {
        true
    };
    OrgUserProfile {
        id,
        email: string(obj, "email"),
        display_name: string(obj, "display_name"),
        role: string(obj, "role"),
        active,
        groups: string_vec(obj, "groups"),
        admin_groups: string_vec(obj, "admin_groups"),
        group_admin_group_ids: string_vec(obj, "group_admin_group_ids"),
    }
}

pub fn parse_auth_session(obj: &Object) -> OrgAuthSession {
    let user_obj = object(obj, "user");
    OrgAuthSession {
        user: parse_user_profile(&user_obj),
        device_id: string(obj, "device_id"),
        access_token: string(obj, "access_token"),
        refresh_token: string(obj, "refresh_token"),
    }
}

pub fn parse_refresh(obj: &Object) -> OrgRefreshResult {
    OrgRefreshResult {
        access_token: string(obj, "access_token"),
        refresh_token: string(obj, "refresh_token"),
    }
}

pub fn parse_invite_created(obj: &Object) -> OrgInviteCreated {
    OrgInviteCreated {
        invite_id: string(obj, "invite_id"),
        code: string(obj, "code"),
        join_url: string(obj, "join_url"),
    }
}

pub fn parse_device_start(obj: &Object) -> OrgDeviceStart {
    OrgDeviceStart {
        device_code: string(obj, "device_code"),
        user_code: string(obj, "user_code"),
        expires_in: integer(obj, "expires_in"),
        interval: integer(obj, "interval"),
    }
}

pub fn parse_device_approve(obj: &Object) -> OrgDeviceApprove {
    OrgDeviceApprove {
        ok: boolean(obj, "ok"),
        host_id: string(obj, "host_id"),
    }
}

pub fn parse_device_poll(obj: &Object) -> OrgDevicePoll {
    OrgDevicePoll {
        status: string(obj, "status"),
        host_id: string(obj, "host_id"),
        host_token: string(obj, "host_token"),
        org_id: string(obj, "org_id"),
        org_public_key: string(obj, "org_public_key"),
        user_id: string(obj, "user_id"),
    }
}

pub fn parse_runner_created(obj: &Object) -> OrgRunnerCreated {
    OrgRunnerCreated {
        runner_id: string(obj, "runner_id"),
        enrollment_token: string(obj, "enrollment_token"),
    }
}

pub fn parse_runner_enrolled(obj: &Object) -> OrgRunnerEnrolled {
    OrgRunnerEnrolled {
        runner_id: string(obj, "runner_id"),
        host_token: string(obj, "host_token"),
    }
}

pub fn parse_oidc_config(obj: &Object) -> OrgOidcConfig {
    let mut role_map = BTreeMap::new();
    for (k, v) in object(obj, "group_role_map") {
        if let Some(s) = v.as_str() {
            role_map.insert(k, s.to_owned());
        }
    }
    let group_claim = string(obj, "group_claim");
    OrgOidcConfig {
        enabled: boolean(obj, "enabled"),
        issuer_url: string(obj, "issuer_url"),
        client_id: string(obj, "client_id"),
        client_secret: opt_string(obj, "client_secret"),
        jwks_uri: string(obj, "jwks_uri"),
        authorization_endpoint: string(obj, "authorization_endpoint"),
        token_endpoint: string(obj, "token_endpoint"),
        group_claim: if group_claim.is_empty() {
            "groups".to_owned()
        } else {
            group_claim
        },
        group_role_map: role_map,
    }
}

pub fn parse_oidc_start(obj: &Object) -> OrgOidcStart {
    OrgOidcStart {
        state: string(obj, "state"),
        authorization_url: string(obj, "authorization_url"),
    }
}

pub fn parse_scim_token(obj: &Object) -> OrgScimToken {
    let tok = string(obj, "scim_token");
    OrgScimToken {
        scim_token: if tok.is_empty() {
            string(obj, "token")
        } else {
            tok
        },
    }
}

pub fn parse_scim_user(obj: &Object) -> OrgScimUser {
    let user_name = string(obj, "userName");
    let email = array(obj, "emails")
        .first()
        .and_then(Value::as_object)
        .map(|e| string(e, "value"))
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| user_name.clone());
    OrgScimUser {
        id: string(obj, "id"),
        user_name,
        display_name: string(obj, "displayName"),
        email,
        active: if obj.contains_key("active") {
            boolean(obj, "active")
        } else {
            true
        },
        external_id: opt_string(obj, "externalId"),
    }
}

pub fn parse_scim_users_list(obj: &Object) -> Vec<OrgScimUser> {
    array(obj, "Resources")
        .into_iter()
        .filter_map(|v| v.as_object().map(parse_scim_user))
        .collect()
}

pub fn parse_scim_group(obj: &Object) -> OrgScimGroup {
    let members = array(obj, "members")
        .into_iter()
        .filter_map(|m| {
            m.as_object()
                .map(|o| {
                    let display = string(o, "display");
                    if display.is_empty() {
                        string(o, "value")
                    } else {
                        display
                    }
                })
                .filter(|s| !s.is_empty())
        })
        .collect();
    OrgScimGroup {
        id: string(obj, "id"),
        slug: string(obj, "slug"),
        display_name: string(obj, "displayName"),
        members,
    }
}

pub fn parse_scim_groups_list(obj: &Object) -> Vec<OrgScimGroup> {
    array(obj, "Resources")
        .into_iter()
        .filter_map(|v| v.as_object().map(parse_scim_group))
        .collect()
}

pub fn parse_users_list(obj: &Object) -> Vec<OrgUserProfile> {
    array(obj, "users")
        .into_iter()
        .filter_map(|v| v.as_object().map(parse_user_profile))
        .collect()
}

pub fn parse_group_created(obj: &Object) -> OrgGroupCreated {
    OrgGroupCreated {
        id: string(obj, "id"),
        slug: string(obj, "slug"),
        name: string(obj, "name"),
        data_classification: string(obj, "data_classification"),
    }
}

fn parse_policy_rule(obj: &Object) -> OrgPolicyRule {
    OrgPolicyRule {
        id: string(obj, "id"),
        text: string(obj, "text"),
        enforcement: string(obj, "enforcement"),
        group_slug: opt_string(obj, "group_slug"),
    }
}

pub fn parse_skill(obj: &Object) -> OrgSkill {
    OrgSkill {
        name: string(obj, "name"),
        version: string(obj, "version"),
        scope: string(obj, "scope"),
        content: string(obj, "content"),
        sha256: string(obj, "sha256"),
    }
}

pub fn parse_skills_list(obj: &Object) -> Vec<OrgSkill> {
    array(obj, "skills")
        .into_iter()
        .filter_map(|v| v.as_object().map(parse_skill))
        .collect()
}

pub fn parse_mcp_server(obj: &Object) -> OrgMcpServer {
    OrgMcpServer {
        id: string(obj, "id"),
        name: string(obj, "name"),
        transport: string(obj, "transport"),
        url: opt_string(obj, "url"),
        command: opt_string(obj, "command"),
        args: string_vec(obj, "args"),
        scope: string(obj, "scope"),
        policy: string(obj, "policy"),
        requires_approval_tools: string_vec(obj, "requires_approval_tools"),
    }
}

pub fn parse_mcp_servers_list(obj: &Object) -> Vec<OrgMcpServer> {
    array(obj, "servers")
        .into_iter()
        .filter_map(|v| v.as_object().map(parse_mcp_server))
        .collect()
}

pub fn parse_approval_card(obj: &Object) -> OrgApprovalCard {
    let arguments_json = obj
        .get("arguments")
        .map(|v| serde_json::to_string(v).unwrap_or_default())
        .unwrap_or_default();
    let resolved_at = obj.get("resolved_at").and_then(Value::as_i64);
    OrgApprovalCard {
        approval_id: string(obj, "approval_id"),
        server_id: string(obj, "server_id"),
        tool_name: string(obj, "tool_name"),
        arguments_json,
        requested_by_user_id: string(obj, "requested_by_user_id"),
        agent_id: opt_string(obj, "agent_id"),
        status: string(obj, "status"),
        resolved_by_user_id: opt_string(obj, "resolved_by_user_id"),
        resolved_at,
        created_at: integer(obj, "created_at"),
    }
}

pub fn parse_approvals_list(obj: &Object) -> Vec<OrgApprovalCard> {
    array(obj, "approvals")
        .into_iter()
        .filter_map(|v| v.as_object().map(parse_approval_card))
        .collect()
}

pub fn parse_signed_bundle(obj: &Object, etag: Option<String>) -> OrgSignedBundle {
    OrgSignedBundle {
        org_id: string(obj, "org_id"),
        revision: integer(obj, "revision").max(0) as u64,
        issued_at: integer(obj, "issued_at"),
        user_id: string(obj, "user_id"),
        groups: string_vec(obj, "groups"),
        effective_classification: string(obj, "effective_classification"),
        require_local_stt: boolean(obj, "require_local_stt"),
        org_rules: array(obj, "org_rules")
            .into_iter()
            .filter_map(|v| v.as_object().map(parse_policy_rule))
            .collect(),
        group_rules: array(obj, "group_rules")
            .into_iter()
            .filter_map(|v| v.as_object().map(parse_policy_rule))
            .collect(),
        denied_tools: string_vec(obj, "denied_tools"),
        denied_domains: string_vec(obj, "denied_domains"),
        skills: array(obj, "skills")
            .into_iter()
            .filter_map(|v| v.as_object().map(parse_skill))
            .collect(),
        mcp_servers: array(obj, "mcp_servers")
            .into_iter()
            .filter_map(|v| v.as_object().map(parse_mcp_server))
            .collect(),
        signature: string(obj, "signature"),
        etag,
    }
}

pub fn parse_artifact_summary(obj: &Object) -> OrgArtifactSummary {
    let artifact_id = {
        let a = string(obj, "artifact_id");
        if a.is_empty() {
            string(obj, "id")
        } else {
            a
        }
    };
    OrgArtifactSummary {
        artifact_id,
        title: string(obj, "title"),
        summary: string(obj, "summary"),
        content_type: string(obj, "content_type"),
        sha256: string(obj, "sha256"),
        scope: string(obj, "scope"),
        owner_user_id: string(obj, "owner_user_id"),
        source_room_id: opt_string(obj, "source_room_id"),
        source_agent: opt_string(obj, "source_agent"),
        created_at: integer(obj, "created_at"),
    }
}

pub fn parse_artifacts_list(obj: &Object) -> Vec<OrgArtifactSummary> {
    array(obj, "artifacts")
        .into_iter()
        .filter_map(|v| v.as_object().map(parse_artifact_summary))
        .collect()
}

pub fn parse_artifact_detail(obj: &Object) -> OrgArtifactDetail {
    OrgArtifactDetail {
        summary: parse_artifact_summary(obj),
        content: string(obj, "content"),
    }
}

pub fn parse_room_summary(obj: &Object) -> OrgRoomSummary {
    let room_id = {
        let r = string(obj, "room_id");
        if r.is_empty() {
            string(obj, "id")
        } else {
            r
        }
    };
    OrgRoomSummary {
        room_id,
        name: string(obj, "name"),
        kind: string(obj, "kind"),
        group_slug: opt_string(obj, "group_slug"),
        max_hops: integer(obj, "max_hops"),
        stopped: boolean(obj, "stopped"),
        created_at: integer(obj, "created_at"),
    }
}

pub fn parse_rooms_list(obj: &Object) -> Vec<OrgRoomSummary> {
    array(obj, "rooms")
        .into_iter()
        .filter_map(|v| v.as_object().map(parse_room_summary))
        .collect()
}

pub fn parse_room_message(obj: &Object) -> OrgRoomMessage {
    OrgRoomMessage {
        id: string(obj, "id"),
        seq: integer(obj, "seq"),
        room_id: string(obj, "room_id"),
        from_user_id: string(obj, "from_user_id"),
        from_display_name: string(obj, "from_display_name"),
        from_agent: opt_string(obj, "from_agent"),
        trust_tier: string(obj, "trust_tier"),
        body: string(obj, "body"),
        mentions: string_vec(obj, "mentions"),
        reply_to: opt_string(obj, "reply_to"),
        hop_count: integer(obj, "hop_count"),
        artifacts: string_vec(obj, "artifacts"),
        ts_ms: integer(obj, "ts_ms"),
        org_signature: string(obj, "org_signature"),
    }
}

pub fn parse_room_history(obj: &Object) -> Vec<OrgRoomMessage> {
    array(obj, "messages")
        .into_iter()
        .filter_map(|v| v.as_object().map(parse_room_message))
        .collect()
}

pub fn parse_peer_card(obj: &Object) -> OrgPeerCard {
    OrgPeerCard {
        org_id: string(obj, "org_id"),
        org_name: string(obj, "org_name"),
        peer_id: string(obj, "peer_id"),
        public_key: string(obj, "public_key"),
        protocol_version: string(obj, "protocol_version"),
        capabilities: string_vec(obj, "capabilities"),
    }
}

pub fn parse_room_stream_event(msg: &SseMessage) -> Option<OrgRoomStreamEvent> {
    match msg.event.as_str() {
        "room-stopped" => Some(OrgRoomStreamEvent::RoomStopped {
            room_id: string(&msg.data, "room_id"),
            stopped_by: string(&msg.data, "stopped_by"),
            ts_ms: integer(&msg.data, "ts_ms"),
        }),
        "message" | "" => {
            let parsed = parse_room_message(&msg.data);
            if parsed.id.is_empty() && parsed.body.is_empty() {
                None
            } else {
                Some(OrgRoomStreamEvent::Message(parsed))
            }
        }
        _ => None,
    }
}

fn parse_transcript(obj: &Object) -> Vec<OrgTranscriptEntry> {
    array(obj, "transcript")
        .into_iter()
        .filter_map(|v| {
            v.as_object().map(|o| OrgTranscriptEntry {
                role: string(o, "role"),
                text: string(o, "text"),
            })
        })
        .collect()
}

pub fn parse_shared_agent(obj: &Object) -> OrgSharedAgent {
    OrgSharedAgent {
        agent_id: string(obj, "agent_id"),
        name: string(obj, "name"),
        group_slug: string(obj, "group_slug"),
        mode: string(obj, "mode"),
        summary: string(obj, "summary"),
        skills: string_vec(obj, "skills"),
        artifacts: string_vec(obj, "artifacts"),
        transcript: parse_transcript(obj),
        redactions_count: integer(obj, "redactions_count").max(0) as usize,
        redacted_fields: string_vec(obj, "redacted_fields"),
        created_by: string(obj, "created_by"),
        created_at: integer(obj, "created_at"),
    }
}

pub fn parse_shared_agents_list(obj: &Object) -> Vec<OrgSharedAgent> {
    array(obj, "agents")
        .into_iter()
        .filter_map(|v| v.as_object().map(parse_shared_agent))
        .collect()
}

pub fn parse_agent_transfer_result(obj: &Object) -> OrgAgentTransferResult {
    OrgAgentTransferResult {
        agent_id: string(obj, "agent_id"),
        name: string(obj, "name"),
        group_slug: string(obj, "group_slug"),
        mode: string(obj, "mode"),
        summary: string(obj, "summary"),
        redactions_count: integer(obj, "redactions_count").max(0) as usize,
        redacted_fields: string_vec(obj, "redacted_fields"),
        created_at: integer(obj, "created_at"),
    }
}

pub fn parse_agent_turn_result(obj: &Object) -> OrgAgentTurnResult {
    OrgAgentTurnResult {
        turn_id: string(obj, "turn_id"),
        agent_id: string(obj, "agent_id"),
        from_user_id: string(obj, "from_user_id"),
        from_display_name: string(obj, "from_display_name"),
        attributed_prompt: string(obj, "attributed_prompt"),
        ts_ms: integer(obj, "ts_ms"),
    }
}

pub fn parse_audit_entry(obj: &Object) -> OrgAuditEntry {
    let metadata_json = obj
        .get("metadata")
        .map(|v| serde_json::to_string(v).unwrap_or_default())
        .unwrap_or_default();
    OrgAuditEntry {
        seq: integer(obj, "seq"),
        ts_ms: integer(obj, "ts_ms"),
        actor_user_id: string(obj, "actor_user_id"),
        action: string(obj, "action"),
        resource: string(obj, "resource"),
        outcome: string(obj, "outcome"),
        prev_hash: string(obj, "prev_hash"),
        entry_hash: string(obj, "entry_hash"),
        metadata_json,
    }
}

pub fn parse_audit_list(obj: &Object) -> Vec<OrgAuditEntry> {
    array(obj, "entries")
        .into_iter()
        .filter_map(|v| v.as_object().map(parse_audit_entry))
        .collect()
}

pub fn parse_audit_verify(obj: &Object) -> OrgAuditVerify {
    OrgAuditVerify {
        ok: boolean(obj, "ok"),
        checked: integer(obj, "checked"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sse::SseParser;

    #[test]
    fn org_config_persists_and_clears_auth_in_settings() {
        let mut settings = Settings::in_memory();
        let mut cfg = OrgConfig {
            base_url: "https://org.acme.test///".into(),
            access_token: "pod_at_123".into(),
            refresh_token: "pod_rt_456".into(),
            org_name: "Acme Corp".into(),
            org_id: "org_abc".into(),
            user_id: "usr_1".into(),
            role: "org_owner".into(),
            device_id: "dev_9".into(),
            scim_token: "pod_scim_xyz".into(),
        };
        cfg.save(&mut settings);

        assert_eq!(settings.string(ORG_BASE_URL_KEY, ""), "https://org.acme.test");
        assert_eq!(settings.string(ORG_ACCESS_TOKEN_KEY, ""), "pod_at_123");
        assert_eq!(settings.string(ORG_REFRESH_TOKEN_KEY, ""), "pod_rt_456");
        assert_eq!(settings.string(ORG_NAME_KEY, ""), "Acme Corp");
        assert_eq!(settings.string(ORG_ID_KEY, ""), "org_abc");
        assert_eq!(settings.string(ORG_USER_ID_KEY, ""), "usr_1");
        assert_eq!(settings.string(ORG_ROLE_KEY, ""), "org_owner");

        let reloaded = OrgConfig::load(&settings);
        assert_eq!(reloaded.base_url, "https://org.acme.test");
        assert_eq!(reloaded.access_token, "pod_at_123");
        assert_eq!(reloaded.role, "org_owner");
        assert!(reloaded.is_org_owner());
        assert!(reloaded.is_org_admin());

        cfg.clear_auth(&mut settings);
        let cleared = OrgConfig::load(&settings);
        assert_eq!(cleared.base_url, "https://org.acme.test");
        assert!(!cleared.has_session());
        assert!(cleared.user_id.is_empty());
        assert!(cleared.role.is_empty());
    }

    #[test]
    fn pod_org_join_deep_link_and_raw_code_parser() {
        let deep = parse_org_join_link(
            "pod://org-join?org_id=org_123&code=code_abcdef&url=https%3A%2F%2Forg.acme.test%2F",
        );
        assert_eq!(deep.code, "code_abcdef");
        assert_eq!(deep.org_id.as_deref(), Some("org_123"));
        assert_eq!(deep.server_url.as_deref(), Some("https://org.acme.test"));

        let no_url = parse_org_join_link("pod://org-join?org_id=org_999&code=code_xyz");
        assert_eq!(no_url.code, "code_xyz");
        assert_eq!(no_url.org_id.as_deref(), Some("org_999"));
        assert_eq!(no_url.server_url, None);

        let raw = parse_org_join_link("  code_direct_token  ");
        assert_eq!(raw.code, "code_direct_token");
        assert_eq!(raw.org_id, None);
        assert_eq!(raw.server_url, None);

        let empty = parse_org_join_link("   ");
        assert!(empty.code.is_empty());
    }

    #[test]
    fn dlp_redaction_summary_formatting() {
        assert_eq!(
            format_dlp_redaction_summary(0, &[]),
            "DLP scrubber: 0 secrets or local paths detected (clean handoff)."
        );
        assert_eq!(
            format_dlp_redaction_summary(1, &["summary".into()]),
            "DLP scrubber redacted 1 sensitive item in: summary."
        );
        assert_eq!(
            format_dlp_redaction_summary(
                4,
                &["summary".into(), "transcript[0].text".into()]
            ),
            "DLP scrubber redacted 4 sensitive items in: summary, transcript[0].text."
        );
    }

    #[test]
    fn request_builder_constructs_urls_headers_and_bodies() {
        let api = OrgApiBuilder::new("https://org.acme.test/", "tok_abc");

        let health = api.healthz();
        assert_eq!(health.method, "GET");
        assert_eq!(health.url, "https://org.acme.test/healthz");
        assert!(health.headers.is_empty());

        let bundle = api.get_bundle(Some("\"deadbeef\""));
        assert_eq!(bundle.url, "https://org.acme.test/v1/bundle");
        assert!(bundle
            .headers
            .contains(&("Authorization".into(), "Bearer tok_abc".into())));
        assert!(bundle
            .headers
            .contains(&("If-None-Match".into(), "\"deadbeef\"".into())));

        let artifacts = api.list_artifacts(Some("group:sales"), Some("Q4 deck"));
        assert_eq!(
            artifacts.url,
            "https://org.acme.test/v1/artifacts?scope=group%3Asales&q=Q4+deck"
        );

        let all_artifacts = api.list_artifacts(Some("all"), None);
        assert_eq!(all_artifacts.url, "https://org.acme.test/v1/artifacts");

        let events = api.room_events("room_1", Some(42));
        assert_eq!(events.url, "https://org.acme.test/v1/rooms/room_1/events");
        assert!(events
            .headers
            .contains(&("Last-Event-ID".into(), "42".into())));
        assert!(events
            .headers
            .contains(&("Accept".into(), "text/event-stream".into())));

        let skill = api.publish_skill("sales-rfp", "1.0.0", "group:sales", "hello world");
        let skill_body = skill.body.expect("body");
        assert_eq!(
            skill_body["sha256"].as_str(),
            Some("b94d27b9934d3e08a52e52d7da7dabfac484efe37a5380ee9088f7ace2efcde9")
        );

        let approval = api.resolve_approval("apr_7", true, Some("looks good"));
        assert_eq!(
            approval.url,
            "https://org.acme.test/v1/approvals/apr_7/resolve"
        );
        let apr_body = approval.body.expect("body");
        assert_eq!(apr_body["approved"], json!(true));
        assert_eq!(apr_body["decision"], json!("approved"));
        assert_eq!(apr_body["note"], json!("looks good"));

        let scim = api.scim_deactivate_user("pod_scim_secret", "usr_42", false);
        assert_eq!(scim.method, "PATCH");
        assert_eq!(scim.url, "https://org.acme.test/scim/v2/Users/usr_42");
        assert!(scim
            .headers
            .contains(&("Authorization".into(), "Bearer pod_scim_secret".into())));
        assert_eq!(scim.body, Some(json!({ "active": false })));
    }

    #[test]
    fn response_parsers_handle_bundle_rooms_agents_approvals_and_audit() {
        let bundle_json = json!({
            "org_id": "org_1",
            "revision": 7,
            "issued_at": 1700000000000i64,
            "user_id": "usr_1",
            "groups": ["sales", "engineering"],
            "effective_classification": "confidential_local",
            "require_local_stt": true,
            "org_rules": [{"id": "no-ext", "text": "No external email", "enforcement": "deny"}],
            "group_rules": [{"group_slug": "sales", "id": "rfp", "text": "Review pricing", "enforcement": "approval_required"}],
            "denied_tools": ["shell_rm"],
            "denied_domains": ["pastebin.com"],
            "skills": [{"name": "sales-rfp", "version": "1.0.0", "scope": "group:sales", "content": "# RFP", "sha256": "abc"}],
            "mcp_servers": [{"id": "hubspot", "name": "HubSpot", "transport": "streamable_http", "url": "https://mcp.test", "scope": "group:sales", "policy": "approved", "requires_approval_tools": ["send_email"]}],
            "signature": "sig_b64"
        });
        let bundle = parse_signed_bundle(bundle_json.as_object().unwrap(), Some("\"e1\"".into()));
        assert_eq!(bundle.revision, 7);
        assert_eq!(bundle.effective_classification, "confidential_local");
        assert!(bundle.require_local_stt);
        assert_eq!(bundle.org_rules.len(), 1);
        assert_eq!(bundle.group_rules[0].group_slug.as_deref(), Some("sales"));
        assert_eq!(bundle.skills[0].name, "sales-rfp");
        assert_eq!(bundle.mcp_servers[0].requires_approval_tools, vec!["send_email"]);

        let transfer_json = json!({
            "agent_id": "agt_1",
            "name": "Sales Helper",
            "group_slug": "sales",
            "mode": "scrubbed_history",
            "summary": "Clean summary",
            "redactions_count": 3,
            "redacted_fields": ["summary", "transcript[0].text"],
            "created_at": 1700000001000i64
        });
        let transfer = parse_agent_transfer_result(transfer_json.as_object().unwrap());
        assert_eq!(transfer.agent_id, "agt_1");
        assert_eq!(transfer.redactions_count, 3);
        assert_eq!(transfer.redacted_fields.len(), 2);

        let audit_json = json!({
            "entries": [{
                "seq": 1,
                "ts_ms": 1700000000000i64,
                "actor_user_id": "usr_1",
                "action": "auth.bootstrap",
                "resource": "usr_1",
                "outcome": "success",
                "prev_hash": "0000",
                "entry_hash": "abcd",
                "metadata": {"device_id": "dev_1"}
            }]
        });
        let entries = parse_audit_list(audit_json.as_object().unwrap());
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].action, "auth.bootstrap");
        assert_eq!(entries[0].entry_hash, "abcd");

        let mut parser = SseParser::default();
        let raw_sse = b"event: message\nid: 5\ndata: {\"id\":\"msg_1\",\"seq\":5,\"room_id\":\"room_1\",\"from_user_id\":\"usr_1\",\"from_display_name\":\"Alice\",\"trust_tier\":\"internal\",\"body\":\"Hello room\",\"mentions\":[],\"hop_count\":0,\"artifacts\":[],\"ts_ms\":100,\"org_signature\":\"sig\"}\n\nevent: room-stopped\nid: 5\ndata: {\"room_id\":\"room_1\",\"stopped\":true,\"stopped_by\":\"usr_1\",\"ts_ms\":200}\n\n";
        let events: Vec<OrgRoomStreamEvent> = parser
            .feed(raw_sse)
            .iter()
            .filter_map(parse_room_stream_event)
            .collect();
        assert_eq!(events.len(), 2);
        match &events[0] {
            OrgRoomStreamEvent::Message(m) => {
                assert_eq!(m.seq, 5);
                assert_eq!(m.from_display_name, "Alice");
                assert_eq!(m.trust_tier, "internal");
            }
            _ => panic!("expected message event"),
        }
        match &events[1] {
            OrgRoomStreamEvent::RoomStopped { room_id, stopped_by, .. } => {
                assert_eq!(room_id, "room_1");
                assert_eq!(stopped_by, "usr_1");
            }
            _ => panic!("expected room-stopped event"),
        }
    }
}
