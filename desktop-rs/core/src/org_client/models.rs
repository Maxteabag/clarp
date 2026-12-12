use std::collections::BTreeMap;

use serde_json::Value;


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
    pub id: String,
    pub name: String,
    pub description: String,
    pub version: String,
    pub scope: String,
    pub policy: String,
    pub locked: bool,
    pub enabled: bool,
    pub tags: Vec<String>,
    pub content: String,
    pub sha256: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OrgMcpServer {
    pub id: String,
    pub name: String,
    pub description: String,
    pub transport: String,
    pub url: Option<String>,
    pub command: Option<String>,
    pub args: Vec<String>,
    pub scope: String,
    pub policy: String,
    pub locked: bool,
    pub enabled: bool,
    pub auth_mode: String,
    pub allowed_tools: Vec<String>,
    pub requires_approval_tools: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OrgRegisterMcpServer {
    pub id: String,
    pub name: String,
    pub description: String,
    pub transport: String,
    pub url: Option<String>,
    pub command: Option<String>,
    pub args: Vec<String>,
    pub scope: String,
    pub policy: String,
    pub auth_mode: String,
    pub enabled: bool,
    pub allowed_tools: Vec<String>,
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
    pub managed_mode: bool,
    pub routing: Option<super::OrgRoutingPolicy>,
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
#[allow(clippy::large_enum_variant)]
pub enum OrgRoomStreamEvent {
    Message(OrgRoomMessage),
    RoomStopped {
        room_id: String,
        stopped: bool,
        snapshot: bool,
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

