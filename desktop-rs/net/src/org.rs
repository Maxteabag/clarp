//! Async HTTP and live room event stream client for `pod-org-host`,
//! executing canonical requests built by `clarp_core::org_client`.

use std::sync::Arc;
use std::time::Duration;

use clarp_core::json::Object;
use clarp_core::org_client::{
    self, OrgAgentTransferResult, OrgAgentTurnResult, OrgApiBuilder, OrgApiRequest,
    OrgApprovalCard, OrgArtifactDetail, OrgArtifactSummary, OrgAuditEntry, OrgAuditVerify,
    OrgAuthSession, OrgBundleFetch, OrgConfig, OrgCreateRoom, OrgDeviceApprove, OrgDevicePoll,
    OrgDeviceStart, OrgGroupCreated, OrgGroupPolicyInput, OrgHealth, OrgInviteCreated,
    OrgMcpServer, OrgOidcConfig, OrgOidcStart, OrgPeerCard, OrgPolicyInput, OrgPublishArtifact,
    OrgRefreshResult, OrgRegisterMcpServer, OrgRoomMessage, OrgRoomStreamEvent, OrgRoomSummary,
    OrgRunnerCreated, OrgRunnerEnrolled, OrgScimGroup, OrgScimToken, OrgScimUser,
    OrgSendRoomMessage, OrgSharedAgent, OrgSkill, OrgTransferAgent, OrgUserProfile,
};
use clarp_core::sse::SseParser;
use reqwest::Method;
use serde_json::Value;
use tokio::runtime::Handle;
use tokio::task::JoinHandle;

use crate::USER_AGENT;

#[derive(Debug, Clone)]
#[allow(clippy::large_enum_variant)]
pub enum OrgRoomStreamSignal {
    Connected(bool),
    Event(OrgRoomStreamEvent),
    Error(String),
}

/// A policy page is meaningful only with a current profile. Independent
/// sections can be unavailable on older servers or during a partial outage.
pub struct OrgPolicyOverview {
    pub profile: OrgUserProfile,
    pub users: Option<Vec<OrgUserProfile>>,
    pub skills: Option<Vec<OrgSkill>>,
    pub bundle: Option<OrgBundleFetch>,
}

/// Async client talking to one `pod-org-host` server.
#[derive(Clone)]
pub struct OrgHttpClient {
    http: reqwest::Client,
    stream_http: reqwest::Client,
    pub(crate) api: OrgApiBuilder,
}

impl OrgHttpClient {
    pub fn new(base_url: impl Into<String>, access_token: impl Into<String>) -> Self {
        let http = reqwest::Client::builder()
            .user_agent(USER_AGENT)
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(20))
            .build()
            .expect("org HTTP client builds");
        let stream_http = reqwest::Client::builder()
            .user_agent(USER_AGENT)
            .redirect(reqwest::redirect::Policy::none())
            .tcp_nodelay(true)
            .tcp_keepalive(Some(Duration::from_secs(30)))
            .build()
            .expect("org stream client builds");
        Self {
            http,
            stream_http,
            api: OrgApiBuilder::new(base_url, access_token),
        }
    }

    pub fn from_config(config: &OrgConfig) -> Self {
        Self::new(config.effective_base_url(), config.access_token.clone())
    }

    pub(crate) async fn send_raw(&self, req: OrgApiRequest) -> Result<(u16, Option<String>, String), String> {
        let method = Method::from_bytes(req.method.as_bytes())
            .map_err(|e| format!("Invalid request method: {e}"))?;
        let mut builder = self.http.request(method, &req.url);
        for (k, v) in &req.headers {
            builder = builder.header(k.as_str(), v.as_str());
        }
        if let Some(body) = req.body {
            let text =
                serde_json::to_string(&body).map_err(|e| format!("Could not encode request: {e}"))?;
            builder = builder
                .header("Content-Type", "application/json")
                .body(text);
        }
        let resp = builder
            .send()
            .await
            .map_err(|e| format!("Could not reach organization server: {e}"))?;
        let status = resp.status().as_u16();
        let etag = resp
            .headers()
            .get("etag")
            .and_then(|v| v.to_str().ok())
            .map(str::to_owned);
        let body = resp
            .text()
            .await
            .map_err(|e| format!("Could not read server response: {e}"))?;
        Ok((status, etag, body))
    }

    pub(crate) async fn send_object(&self, req: OrgApiRequest) -> Result<(u16, Option<String>, Object), String> {
        let (status, etag, body) = self.send_raw(req).await?;
        Ok((status, etag, Self::decode_object(status, &body)?))
    }

    pub(crate) fn decode_object(status: u16, body: &str) -> Result<Object, String> {
        if !(200..300).contains(&status) {
            return Err(org_client::format_api_error(status, body));
        }
        if body.trim().is_empty() {
            return Ok(Object::new());
        }
        let val: Value = serde_json::from_str(body)
            .map_err(|e| format!("Unexpected response format: {e}"))?;
        let obj = val
            .as_object()
            .cloned()
            .ok_or_else(|| "Unexpected response structure from server".to_owned())?;
        Ok(obj)
    }

    // ---- Health
    pub async fn healthz(&self) -> Result<OrgHealth, String> {
        let (_, _, obj) = self.send_object(self.api.healthz()).await?;
        Ok(org_client::parse_healthz(&obj))
    }

    // ---- Tier 1 Auth
    pub async fn bootstrap(
        &self,
        bootstrap_token: &str,
        display_name: &str,
        email: &str,
        device_name: &str,
        device_public_key: Option<&str>,
    ) -> Result<OrgAuthSession, String> {
        let (_, _, obj) = self
            .send_object(self.api.bootstrap(
                bootstrap_token,
                display_name,
                email,
                device_name,
                device_public_key,
            ))
            .await?;
        Ok(org_client::parse_auth_session(&obj))
    }

    pub async fn create_invite(
        &self,
        email: &str,
        display_name: &str,
        role: &str,
        groups: &[String],
        room_ids: &[String],
        ttl_seconds: i64,
    ) -> Result<OrgInviteCreated, String> {
        let (_, _, obj) = self
            .send_object(self.api.create_invite(
                email,
                display_name,
                role,
                groups,
                room_ids,
                ttl_seconds,
            ))
            .await?;
        Ok(org_client::parse_invite_created(&obj))
    }

    pub async fn join_invite(
        &self,
        code: &str,
        device_name: &str,
        device_public_key: Option<&str>,
    ) -> Result<OrgAuthSession, String> {
        let (_, _, obj) = self
            .send_object(self.api.join_invite(code, device_name, device_public_key))
            .await?;
        Ok(org_client::parse_auth_session(&obj))
    }

    pub async fn refresh(&self, refresh_token: &str) -> Result<OrgRefreshResult, String> {
        let (_, _, obj) = self.send_object(self.api.refresh(refresh_token)).await?;
        Ok(org_client::parse_refresh(&obj))
    }

    pub async fn revoke_device(&self, device_id: &str) -> Result<(), String> {
        let _ = self.send_object(self.api.revoke_device(device_id)).await?;
        Ok(())
    }

    pub async fn device_start(
        &self,
        host_name: &str,
        host_public_key: Option<&str>,
        mode: &str,
    ) -> Result<OrgDeviceStart, String> {
        let (_, _, obj) = self
            .send_object(self.api.device_start(host_name, host_public_key, mode))
            .await?;
        Ok(org_client::parse_device_start(&obj))
    }

    pub async fn device_approve(&self, user_code: &str) -> Result<OrgDeviceApprove, String> {
        let (_, _, obj) = self.send_object(self.api.device_approve(user_code)).await?;
        Ok(org_client::parse_device_approve(&obj))
    }

    pub async fn device_poll(&self, device_code: &str) -> Result<OrgDevicePoll, String> {
        let (_, _, obj) = self.send_object(self.api.device_poll(device_code)).await?;
        Ok(org_client::parse_device_poll(&obj))
    }

    pub async fn create_runner(
        &self,
        name: &str,
        groups: &[String],
    ) -> Result<OrgRunnerCreated, String> {
        let (_, _, obj) = self.send_object(self.api.create_runner(name, groups)).await?;
        Ok(org_client::parse_runner_created(&obj))
    }

    pub async fn enroll_runner(
        &self,
        enrollment_token: &str,
        host_public_key: Option<&str>,
    ) -> Result<OrgRunnerEnrolled, String> {
        let (_, _, obj) = self
            .send_object(self.api.enroll_runner(enrollment_token, host_public_key))
            .await?;
        Ok(org_client::parse_runner_enrolled(&obj))
    }

    // ---- Tier 2 Auth: OIDC & SCIM 2.0
    pub async fn get_oidc_config(&self) -> Result<OrgOidcConfig, String> {
        let (_, _, obj) = self.send_object(self.api.get_oidc_config()).await?;
        Ok(org_client::parse_oidc_config(&obj))
    }

    pub async fn set_oidc_config(&self, cfg: &OrgOidcConfig) -> Result<(), String> {
        let _ = self.send_object(self.api.set_oidc_config(cfg)).await?;
        Ok(())
    }

    pub async fn oidc_start(
        &self,
        redirect_uri: &str,
        code_challenge: &str,
        device_name: &str,
    ) -> Result<OrgOidcStart, String> {
        let (_, _, obj) = self
            .send_object(self.api.oidc_start(redirect_uri, code_challenge, device_name))
            .await?;
        Ok(org_client::parse_oidc_start(&obj))
    }

    pub async fn oidc_callback(
        &self,
        state: &str,
        code: &str,
        code_verifier: &str,
    ) -> Result<OrgAuthSession, String> {
        let (_, _, obj) = self
            .send_object(self.api.oidc_callback(state, code, code_verifier))
            .await?;
        Ok(org_client::parse_auth_session(&obj))
    }

    pub async fn create_scim_token(&self) -> Result<OrgScimToken, String> {
        let (_, _, obj) = self.send_object(self.api.create_scim_token()).await?;
        Ok(org_client::parse_scim_token(&obj))
    }

    pub async fn scim_list_users(&self, scim_token: &str) -> Result<Vec<OrgScimUser>, String> {
        let (_, _, obj) = self.send_object(self.api.scim_list_users(scim_token)).await?;
        Ok(org_client::parse_scim_users_list(&obj))
    }

    pub async fn scim_create_user(
        &self,
        scim_token: &str,
        user_name: &str,
        display_name: &str,
        email: &str,
        role: Option<&str>,
    ) -> Result<OrgScimUser, String> {
        let (_, _, obj) = self
            .send_object(self.api.scim_create_user(
                scim_token,
                user_name,
                display_name,
                email,
                role,
            ))
            .await?;
        Ok(org_client::parse_scim_user(&obj))
    }

    pub async fn scim_deactivate_user(
        &self,
        scim_token: &str,
        user_id: &str,
        active: bool,
    ) -> Result<OrgScimUser, String> {
        let (_, _, obj) = self
            .send_object(self.api.scim_deactivate_user(scim_token, user_id, active))
            .await?;
        Ok(org_client::parse_scim_user(&obj))
    }

    pub async fn scim_list_groups(&self, scim_token: &str) -> Result<Vec<OrgScimGroup>, String> {
        let (_, _, obj) = self
            .send_object(self.api.scim_list_groups(scim_token))
            .await?;
        Ok(org_client::parse_scim_groups_list(&obj))
    }

    // ---- Directory, Groups, Policies & Skills
    pub async fn me(&self) -> Result<OrgUserProfile, String> {
        let (_, _, obj) = self.send_object(self.api.me()).await?;
        Ok(org_client::parse_user_profile(&obj))
    }

    pub async fn policy_overview(&self, etag: Option<&str>) -> Result<OrgPolicyOverview, String> {
        let profile = self.me().await?;
        if profile.role == "external_guest" {
            return Ok(OrgPolicyOverview { profile, users: None, skills: None, bundle: None });
        }
        let (users, skills, bundle) = tokio::join!(
            self.list_users(),
            self.list_skills(),
            self.get_bundle(etag),
        );
        Ok(OrgPolicyOverview {
            profile,
            users: users.ok(),
            skills: skills.ok(),
            bundle: bundle.ok(),
        })
    }

    pub async fn list_users(&self) -> Result<Vec<OrgUserProfile>, String> {
        let (_, _, obj) = self.send_object(self.api.list_users()).await?;
        Ok(org_client::parse_users_list(&obj))
    }

    pub async fn create_group(
        &self,
        slug: &str,
        name: &str,
        data_classification: &str,
    ) -> Result<OrgGroupCreated, String> {
        let (_, _, obj) = self
            .send_object(self.api.create_group(slug, name, data_classification))
            .await?;
        Ok(org_client::parse_group_created(&obj))
    }

    pub async fn add_group_member(
        &self,
        slug: &str,
        user_id: &str,
        is_group_admin: bool,
    ) -> Result<(), String> {
        let _ = self
            .send_object(self.api.add_group_member(slug, user_id, is_group_admin))
            .await?;
        Ok(())
    }

    pub async fn set_org_policy(&self, policy: &OrgPolicyInput) -> Result<u64, String> {
        let (_, _, obj) = self.send_object(self.api.set_org_policy(policy)).await?;
        Ok(clarp_core::json::integer(&obj, "policy_revision").max(0) as u64)
    }

    pub async fn set_group_policy(
        &self,
        slug: &str,
        policy: &OrgGroupPolicyInput,
    ) -> Result<u64, String> {
        let (_, _, obj) = self
            .send_object(self.api.set_group_policy(slug, policy))
            .await?;
        Ok(clarp_core::json::integer(&obj, "policy_revision").max(0) as u64)
    }

    pub async fn list_skills(&self) -> Result<Vec<OrgSkill>, String> {
        let (_, _, obj) = self.send_object(self.api.list_skills()).await?;
        Ok(org_client::parse_skills_list(&obj))
    }

    pub async fn publish_skill(
        &self,
        name: &str,
        version: &str,
        scope: &str,
        content: &str,
    ) -> Result<OrgSkill, String> {
        let (_, _, obj) = self
            .send_object(self.api.publish_skill(name, version, scope, content))
            .await?;
        let mut skill = org_client::parse_skill(&obj);
        if skill.content.is_empty() {
            skill.content = content.to_owned();
        }
        Ok(skill)
    }

    pub async fn get_bundle(&self, etag: Option<&str>) -> Result<OrgBundleFetch, String> {
        let (status, resp_etag, body) = self.send_raw(self.api.get_bundle(etag)).await?;
        if status == 304 {
            return Ok(OrgBundleFetch::NotModified { etag: resp_etag });
        }
        if !(200..300).contains(&status) {
            return Err(org_client::format_api_error(status, &body));
        }
        let val: Value = serde_json::from_str(&body)
            .map_err(|e| format!("Unexpected policy bundle format: {e}"))?;
        let obj = val
            .as_object()
            .ok_or_else(|| "Unexpected policy bundle structure".to_owned())?;
        Ok(OrgBundleFetch::Updated(Box::new(
            org_client::parse_signed_bundle(obj, resp_etag),
        )))
    }

    // ---- MCP Registry & Approvals
    pub async fn list_mcp_servers(&self) -> Result<Vec<OrgMcpServer>, String> {
        let (_, _, obj) = self.send_object(self.api.list_mcp_servers()).await?;
        Ok(org_client::parse_mcp_servers_list(&obj))
    }

    pub async fn register_mcp_server(
        &self,
        server: &OrgRegisterMcpServer,
    ) -> Result<OrgMcpServer, String> {
        let (_, _, obj) = self
            .send_object(self.api.register_mcp_server(server))
            .await?;
        Ok(org_client::parse_mcp_server(&obj))
    }

    pub async fn call_mcp_gateway(
        &self,
        server_id: &str,
        method: &str,
        params: Value,
        approval_id: Option<&str>,
    ) -> Result<Value, String> {
        let (status, _, body) = self
            .send_raw(
                self.api
                    .call_mcp_gateway(server_id, method, params, approval_id),
            )
            .await?;
        if !(200..300).contains(&status) {
            return Err(org_client::format_api_error(status, &body));
        }
        serde_json::from_str(&body).map_err(|e| format!("Unexpected gateway response: {e}"))
    }

    pub async fn list_approvals(&self) -> Result<Vec<OrgApprovalCard>, String> {
        let (_, _, obj) = self.send_object(self.api.list_approvals()).await?;
        Ok(org_client::parse_approvals_list(&obj))
    }

    pub async fn resolve_approval(
        &self,
        approval_id: &str,
        approved: bool,
        note: Option<&str>,
    ) -> Result<OrgApprovalCard, String> {
        let (_, _, obj) = self
            .send_object(self.api.resolve_approval(approval_id, approved, note))
            .await?;
        Ok(org_client::parse_approval_card(&obj))
    }

    // ---- Shared Artifacts
    pub async fn list_artifacts(
        &self,
        scope: Option<&str>,
        q: Option<&str>,
    ) -> Result<Vec<OrgArtifactSummary>, String> {
        let (_, _, obj) = self.send_object(self.api.list_artifacts(scope, q)).await?;
        Ok(org_client::parse_artifacts_list(&obj))
    }

    pub async fn get_artifact(&self, id: &str) -> Result<OrgArtifactDetail, String> {
        let (_, _, obj) = self.send_object(self.api.get_artifact(id)).await?;
        Ok(org_client::parse_artifact_detail(&obj))
    }

    pub async fn publish_artifact(
        &self,
        artifact: &OrgPublishArtifact,
    ) -> Result<OrgArtifactSummary, String> {
        let (_, _, obj) = self
            .send_object(self.api.publish_artifact(artifact))
            .await?;
        let mut summary = org_client::parse_artifact_summary(&obj);
        if summary.title.is_empty() {
            summary.title = artifact.title.clone();
        }
        if summary.scope.is_empty() {
            summary.scope = artifact.scope.clone();
        }
        Ok(summary)
    }

    // ---- Rooms & Open Room Protocol v1
    pub async fn list_rooms(&self) -> Result<Vec<OrgRoomSummary>, String> {
        let (_, _, obj) = self.send_object(self.api.list_rooms()).await?;
        Ok(org_client::parse_rooms_list(&obj))
    }

    pub async fn create_room(&self, room: &OrgCreateRoom) -> Result<OrgRoomSummary, String> {
        let (_, _, obj) = self.send_object(self.api.create_room(room)).await?;
        Ok(org_client::parse_room_summary(&obj))
    }

    pub async fn room_history(
        &self,
        room_id: &str,
        after_seq: i64,
        limit: i64,
    ) -> Result<Vec<OrgRoomMessage>, String> {
        let (_, _, obj) = self
            .send_object(self.api.room_history(room_id, after_seq, limit))
            .await?;
        Ok(org_client::parse_room_history(&obj))
    }

    pub async fn send_room_message(
        &self,
        room_id: &str,
        msg: &OrgSendRoomMessage,
    ) -> Result<OrgRoomMessage, String> {
        let (_, _, obj) = self
            .send_object(self.api.send_room_message(room_id, msg))
            .await?;
        Ok(org_client::parse_room_message(&obj))
    }

    pub async fn stop_room(&self, room_id: &str) -> Result<(), String> {
        let _ = self.send_object(self.api.stop_room(room_id)).await?;
        Ok(())
    }

    pub async fn resume_room(&self, room_id: &str) -> Result<(), String> {
        let _ = self.send_object(self.api.resume_room(room_id)).await?;
        Ok(())
    }

    pub async fn peer_card(&self, peer_id: &str) -> Result<OrgPeerCard, String> {
        let (_, _, obj) = self.send_object(self.api.peer_card(peer_id)).await?;
        Ok(org_client::parse_peer_card(&obj))
    }

    /// Spawns a background live stream task for `GET /v1/rooms/:id/events`
    /// with `Last-Event-ID` catch-up and capped reconnect backoff.
    pub fn spawn_room_events_stream(
        &self,
        runtime: &Handle,
        room_id: String,
        initial_last_seq: i64,
        sink: impl Fn(OrgRoomStreamSignal) + Send + Sync + 'static,
    ) -> JoinHandle<()> {
        let client = self.stream_http.clone();
        let api = self.api.clone();
        let sink = Arc::new(sink);
        runtime.spawn(async move {
            let mut last_seq = initial_last_seq;
            let mut backoff_ms = 500u64;
            loop {
                let req_spec = api.room_events(&room_id, Some(last_seq));
                let mut builder = client.get(&req_spec.url);
                for (k, v) in &req_spec.headers {
                    builder = builder.header(k.as_str(), v.as_str());
                }
                match builder.send().await {
                    Ok(mut resp) => {
                        let status = resp.status().as_u16();
                        if !(200..300).contains(&status) {
                            let body = resp.text().await.unwrap_or_default();
                            sink(OrgRoomStreamSignal::Connected(false));
                            sink(OrgRoomStreamSignal::Error(org_client::format_api_error(
                                status, &body,
                            )));
                            if status == 401 || status == 403 || status == 404 {
                                return;
                            }
                        } else {
                            let connected_at = std::time::Instant::now();
                            let mut received_event = false;
                            sink(OrgRoomStreamSignal::Connected(true));
                            let mut parser = SseParser::default();
                            loop {
                                match resp.chunk().await {
                                    Ok(Some(chunk)) => match parser.try_feed(&chunk) {
                                        Ok(messages) => {
                                            for msg in messages {
                                                received_event = true;
                                                if let Ok(seq) = msg.id.trim().parse::<i64>()
                                                    && seq > last_seq
                                                {
                                                    last_seq = seq;
                                                }
                                                if let Some(ev) = org_client::parse_room_stream_event(&msg)
                                                {
                                                    if let OrgRoomStreamEvent::Message(ref m) = ev
                                                        && m.seq > last_seq
                                                    {
                                                        last_seq = m.seq;
                                                    }
                                                    sink(OrgRoomStreamSignal::Event(ev));
                                                }
                                            }
                                        }
                                        Err(err) => {
                                            sink(OrgRoomStreamSignal::Error(format!(
                                                "Live room stream error: {err}"
                                            )));
                                            break;
                                        }
                                    },
                                    Ok(None) => break,
                                    Err(e) => {
                                        sink(OrgRoomStreamSignal::Error(format!(
                                            "Live room stream interrupted: {e}"
                                        )));
                                        break;
                                    }
                                }
                            }
                            if crate::sse::should_reset_backoff(connected_at.elapsed(), received_event) {
                                backoff_ms = 500;
                            }
                            sink(OrgRoomStreamSignal::Connected(false));
                        }
                    }
                    Err(e) => {
                        sink(OrgRoomStreamSignal::Connected(false));
                        sink(OrgRoomStreamSignal::Error(format!(
                            "Could not connect to live room stream: {e}"
                        )));
                    }
                }
                tokio::time::sleep(Duration::from_millis(backoff_ms)).await;
                backoff_ms = (backoff_ms * 2).min(10_000);
            }
        })
    }

    // ---- Shared Org Agents
    pub async fn list_agents(&self, group_slug: Option<&str>) -> Result<Vec<OrgSharedAgent>, String> {
        let (_, _, obj) = self.send_object(self.api.list_agents(group_slug)).await?;
        Ok(org_client::parse_shared_agents_list(&obj))
    }

    pub async fn transfer_agent(
        &self,
        req: &OrgTransferAgent,
    ) -> Result<OrgAgentTransferResult, String> {
        let (_, _, obj) = self.send_object(self.api.transfer_agent(req)).await?;
        Ok(org_client::parse_agent_transfer_result(&obj))
    }

    pub async fn send_agent_turn(
        &self,
        agent_id: &str,
        body: &str,
    ) -> Result<OrgAgentTurnResult, String> {
        let (_, _, obj) = self
            .send_object(self.api.send_agent_turn(agent_id, body))
            .await?;
        Ok(org_client::parse_agent_turn_result(&obj))
    }

    // ---- Immutable Audit Log
    pub async fn list_audit(&self, since_ms: i64, limit: i64) -> Result<Vec<OrgAuditEntry>, String> {
        let (_, _, obj) = self
            .send_object(self.api.list_audit(since_ms, limit))
            .await?;
        Ok(org_client::parse_audit_list(&obj))
    }

    pub async fn verify_audit(&self) -> Result<OrgAuditVerify, String> {
        let (_, _, obj) = self.send_object(self.api.verify_audit()).await?;
        Ok(org_client::parse_audit_verify(&obj))
    }
}
