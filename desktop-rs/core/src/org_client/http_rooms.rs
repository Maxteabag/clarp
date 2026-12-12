use serde_json::{Map, Value, json};

use super::http::{OrgApiBuilder, encode_segment};
use super::{
    OrgApiRequest, OrgCreateRoom, OrgPublishArtifact, OrgSendRoomMessage, OrgTransferAgent,
};

impl OrgApiBuilder {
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
        headers.push(("X-Pod-Room-State".to_owned(), "1".to_owned()));
        if let Some(seq) = last_event_id.filter(|s| *s >= 0) {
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
