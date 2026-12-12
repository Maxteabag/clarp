use std::collections::BTreeMap;

use serde_json::Value;

use crate::json::{Object, array, boolean, integer, object, string};
use crate::sse::SseMessage;

use super::models::*;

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
    let name = string(obj, "name");
    let raw_id = string(obj, "id");
    let id = if raw_id.is_empty() { name.clone() } else { raw_id };
    let policy_raw = string(obj, "policy");
    let policy = if policy_raw.is_empty() {
        "approved".to_owned()
    } else {
        policy_raw
    };
    let locked = boolean(obj, "locked") || policy == "required";
    let enabled = obj.get("enabled").and_then(Value::as_bool).unwrap_or(true);
    OrgSkill {
        id,
        name,
        description: string(obj, "description"),
        version: string(obj, "version"),
        scope: string(obj, "scope"),
        policy,
        locked,
        enabled,
        tags: string_vec(obj, "tags"),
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
    let policy = string(obj, "policy");
    let locked = boolean(obj, "locked") || policy == "required";
    let enabled = obj.get("enabled").and_then(Value::as_bool).unwrap_or(true);
    let auth_raw = string(obj, "auth_mode");
    let auth_mode = if auth_raw.is_empty() {
        "none".to_owned()
    } else {
        auth_raw
    };
    OrgMcpServer {
        id: string(obj, "id"),
        name: string(obj, "name"),
        description: string(obj, "description"),
        transport: string(obj, "transport"),
        url: opt_string(obj, "url"),
        command: opt_string(obj, "command"),
        args: string_vec(obj, "args"),
        scope: string(obj, "scope"),
        policy,
        locked,
        enabled,
        auth_mode,
        allowed_tools: string_vec(obj, "allowed_tools"),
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
        managed_mode: boolean(obj, "managed_mode"),
        routing: obj
            .get("routing")
            .and_then(Value::as_object)
            .map(super::parse_routing_policy),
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
            stopped: msg.data.get("stopped").and_then(Value::as_bool).unwrap_or(true),
            snapshot: boolean(&msg.data, "snapshot"),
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

