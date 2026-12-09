use serde_json::{Map, Value, json};
use url::Url;

use super::{
    DEFAULT_ORG_BASE_URL, OrgApiRequest, OrgConfig, OrgCreateRoom, OrgGroupPolicyInput,
    OrgOidcConfig, OrgPolicyInput, OrgPublishArtifact, OrgRegisterMcpServer, OrgSendRoomMessage,
    OrgTransferAgent, normalize_org_base_url, sha256_hex,
};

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

