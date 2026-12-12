use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::routing::{get, post};
use axum::{Json, Router};
use org_core::{
    canonical_json_bytes, now_ms, record_audit, ApiError, AppState, Principal, RoomSseEvent,
};
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
mod room_stream;
use room_stream::stream_events;

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/v1/rooms", post(create_room).get(list_rooms))
        .route("/v1/rooms/{id}/messages", post(post_message))
        .route("/v1/rooms/{id}/history", get(get_history))
        .route("/v1/rooms/{id}/events", get(stream_events))
        .route("/v1/rooms/{id}/stop", post(stop_room))
        .route("/v1/rooms/{id}/resume", post(resume_room))
        .route("/v1/peers/{id}/card", get(get_peer_card))
}

#[derive(Debug, Deserialize)]
pub struct CreateRoomRequest {
    pub name: String,
    #[serde(default = "default_kind")]
    pub kind: String,
    #[serde(default)]
    pub group_slug: Option<String>,
    #[serde(default)]
    pub member_user_ids: Vec<String>,
    #[serde(default)]
    pub guest_user_ids: Vec<String>,
    #[serde(default = "default_max_hops")]
    pub max_hops: i64,
}

fn default_kind() -> String {
    "group".to_string()
}

fn default_max_hops() -> i64 {
    2
}

#[derive(Debug, Clone, Serialize)]
pub struct RoomSummary {
    pub room_id: String,
    pub name: String,
    pub kind: String,
    pub group_slug: Option<String>,
    pub max_hops: i64,
    pub stopped: bool,
    pub created_at: i64,
}

#[derive(Debug, Deserialize)]
pub struct PostMessageRequest {
    pub body: String,
    #[serde(default)]
    pub from_agent: Option<String>,
    #[serde(default)]
    pub mentions: Vec<String>,
    #[serde(default)]
    pub reply_to: Option<String>,
    #[serde(default)]
    pub hop_count: i64,
    #[serde(default)]
    pub artifacts: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RoomMessage {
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

#[derive(Debug, Deserialize)]
struct HistoryQuery {
    #[serde(default)]
    after_seq: i64,
    #[serde(default = "default_history_limit")]
    limit: i64,
}

fn default_history_limit() -> i64 {
    50
}

#[derive(Debug, Deserialize)]
struct EventsQuery {
    #[serde(default)]
    after_seq: Option<i64>,
}

#[derive(Debug, Clone)]
struct RoomRow {
    id: String,
    group_slug: Option<String>,
    max_hops: i64,
    stopped: bool,
}

fn load_room(conn: &Connection, room_id: &str) -> Result<Option<RoomRow>, ApiError> {
    let row = conn
        .prepare_cached(
            "SELECT id, group_slug, max_hops, stopped
             FROM rooms WHERE id = ?1",
        )?
        .query_row(params![room_id], |r| {
            Ok(RoomRow {
                id: r.get(0)?,
                group_slug: r.get(1)?,
                max_hops: r.get(2)?,
                stopped: r.get::<_, i64>(3)? != 0,
            })
        })
        .optional()?;
    Ok(row)
}

/// Verifies room ACL and returns `(room, is_explicit_guest_in_room)`.
fn authorize_room(
    conn: &Connection,
    principal: &Principal,
    room_id: &str,
) -> Result<(RoomRow, bool), ApiError> {
    let room = load_room(conn, room_id)?
        .ok_or_else(|| ApiError::not_found("room_not_found", "room not found"))?;

    let member_row: Option<i64> = conn
        .prepare_cached("SELECT is_guest FROM room_members WHERE room_id = ?1 AND user_id = ?2")?
        .query_row(params![room_id, principal.user_id], |r| r.get(0))
        .optional()?;

    let is_explicit_member = member_row.is_some();
    let is_room_guest = member_row == Some(1);

    if principal.is_external_guest() {
        if !is_explicit_member {
            return Err(ApiError::forbidden(
                "room_forbidden",
                "external guest is not assigned to this room",
            ));
        }
        return Ok((room, true));
    }

    let in_group = room
        .group_slug
        .as_deref()
        .is_some_and(|slug| principal.is_member_of(slug));

    if principal.is_org_admin() || is_explicit_member || in_group {
        Ok((room, is_room_guest))
    } else {
        Err(ApiError::forbidden(
            "room_forbidden",
            "caller does not have access to this room",
        ))
    }
}

/// Room history stores string lists as JSON. Decode directly from SQLite's
/// borrowed text and avoid an allocation for the common empty columns.
struct StoredList(Vec<String>);

impl rusqlite::types::FromSql for StoredList {
    fn column_result(value: rusqlite::types::ValueRef<'_>) -> rusqlite::types::FromSqlResult<Self> {
        Ok(Self(match value.as_str()? {
            "[]" => Vec::new(),
            // Both lists are signed. Substituting [] would replay a different
            // payload under the original signature.
            text => serde_json::from_str(text).map_err(|_| {
                rusqlite::types::FromSqlError::Other("invalid room message list".into())
            })?,
        }))
    }
}

fn load_messages_after(
    conn: &Connection,
    room_id: &str,
    after_seq: i64,
    limit: i64,
) -> Result<Vec<RoomMessage>, ApiError> {
    let mut stmt = conn.prepare_cached(
        "SELECT id, seq, room_id, from_user_id, from_display_name, from_agent, trust_tier,
                body, mentions_json, reply_to, hop_count, artifacts_json, ts_ms, org_signature
         FROM room_messages
         WHERE room_id = ?1 AND seq > ?2
         ORDER BY seq ASC
         LIMIT ?3",
    )?;
    let mut rows = stmt.query(params![room_id, after_seq, limit])?;
    let mut out = Vec::new();
    while let Some(r) = rows.next()? {
        out.push(RoomMessage {
            id: r.get(0)?,
            seq: r.get(1)?,
            room_id: r.get(2)?,
            from_user_id: r.get(3)?,
            from_display_name: r.get(4)?,
            from_agent: r.get(5)?,
            trust_tier: r.get(6)?,
            body: r.get(7)?,
            mentions: r.get::<_, StoredList>(8)?.0,
            reply_to: r.get(9)?,
            hop_count: r.get(10)?,
            artifacts: r.get::<_, StoredList>(11)?.0,
            ts_ms: r.get(12)?,
            org_signature: r.get(13)?,
        });
    }
    Ok(out)
}

async fn create_room(
    State(state): State<AppState>,
    principal: Principal,
    Json(req): Json<CreateRoomRequest>,
) -> Result<(StatusCode, Json<Value>), ApiError> {
    if principal.is_external_guest() {
        return Err(ApiError::forbidden(
            "guest_forbidden",
            "external guests cannot create rooms",
        ));
    }
    if req.name.trim().is_empty() {
        return Err(ApiError::bad_request(
            "invalid_room",
            "room name must be non-empty",
        ));
    }
    if !matches!(req.kind.as_str(), "group" | "dm") {
        return Err(ApiError::bad_request(
            "invalid_room_kind",
            "kind must be 'group' or 'dm'",
        ));
    }
    if req.max_hops < 0 {
        return Err(ApiError::bad_request(
            "invalid_max_hops",
            "max_hops must be non-negative",
        ));
    }
    if let Some(ref slug) = req.group_slug {
        if !principal.is_org_admin() && !principal.is_member_of(slug) {
            return Err(ApiError::forbidden(
                "forbidden_group",
                "caller must belong to the target group to create a group room",
            ));
        }
    }

    let room_id = format!("room_{}", uuid::Uuid::new_v4().simple());
    let now = now_ms();

    state.db.with_active_account(&principal, |conn| {
        conn.execute(
            "INSERT INTO rooms (id, name, kind, group_slug, max_hops, stopped, created_by, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, 0, ?6, ?7)",
            params![
                room_id,
                req.name,
                req.kind,
                req.group_slug,
                req.max_hops,
                principal.user_id,
                now
            ],
        )?;

        if !principal.is_runner {
            conn.execute(
                "INSERT OR IGNORE INTO room_members (room_id, user_id, is_guest)
                 VALUES (?1, ?2, 0)",
                params![room_id, principal.user_id],
            )?;
        }

        for uid in &req.member_user_ids {
            conn.execute(
                "INSERT INTO room_members (room_id, user_id, is_guest)
                 VALUES (?1, ?2, 0)
                 ON CONFLICT(room_id, user_id) DO UPDATE SET is_guest = 0",
                params![room_id, uid],
            )?;
        }

        for uid in &req.guest_user_ids {
            conn.execute(
                "INSERT INTO room_members (room_id, user_id, is_guest)
                 VALUES (?1, ?2, 1)
                 ON CONFLICT(room_id, user_id) DO UPDATE SET is_guest = 1",
                params![room_id, uid],
            )?;
        }

        record_audit(
            conn,
            Some(&principal.user_id),
            "room.create",
            &format!("room:{room_id}"),
            "allowed",
            &json!({
                "room_id": room_id,
                "name": req.name,
                "kind": req.kind,
                "group_slug": req.group_slug,
                "max_hops": req.max_hops,
            }),
        )?;
        Ok(())
    })?;

    Ok((
        StatusCode::CREATED,
        Json(json!({
            "room_id": room_id,
            "name": req.name,
            "kind": req.kind,
            "group_slug": req.group_slug,
            "max_hops": req.max_hops,
            "stopped": false,
            "created_at": now,
        })),
    ))
}

async fn list_rooms(
    State(state): State<AppState>,
    principal: Principal,
) -> Result<Json<Value>, ApiError> {
    let rooms = state.db.with_conn(|conn| {
        let mut stmt = conn.prepare(
            "SELECT id, name, kind, group_slug, max_hops, stopped, created_at
             FROM rooms ORDER BY created_at ASC, id ASC",
        )?;
        let mut rows = stmt.query([])?;
        let mut out = Vec::new();
        while let Some(r) = rows.next()? {
            let room_id: String = r.get(0)?;
            let group_slug: Option<String> = r.get(3)?;
            let is_member: bool = conn
                .query_row(
                    "SELECT 1 FROM room_members WHERE room_id = ?1 AND user_id = ?2",
                    params![room_id, principal.user_id],
                    |_| Ok(1i64),
                )
                .optional()?
                .is_some();

            let allowed = if principal.is_external_guest() {
                is_member
            } else {
                principal.is_org_admin()
                    || is_member
                    || group_slug
                        .as_deref()
                        .is_some_and(|slug| principal.is_member_of(slug))
            };
            if !allowed {
                continue;
            }
            out.push(RoomSummary {
                room_id,
                name: r.get(1)?,
                kind: r.get(2)?,
                group_slug,
                max_hops: r.get(4)?,
                stopped: r.get::<_, i64>(5)? != 0,
                created_at: r.get(6)?,
            });
        }
        Ok(out)
    })?;

    Ok(Json(json!({ "rooms": rooms })))
}

async fn post_message(
    State(state): State<AppState>,
    principal: Principal,
    Path(room_id): Path<String>,
    Json(req): Json<PostMessageRequest>,
) -> Result<(StatusCode, Json<RoomMessage>), ApiError> {
    if req.body.is_empty() {
        return Err(ApiError::bad_request(
            "empty_body",
            "message body must not be empty",
        ));
    }
    if req.hop_count < 0 {
        return Err(ApiError::bad_request(
            "invalid_hop_count",
            "hop_count must be non-negative",
        ));
    }

    let message = state.db.with_active_account(&principal, |conn| {
        let (room, is_room_guest) = authorize_room(conn, &principal, &room_id)?;
        if room.stopped {
            return Err(ApiError::conflict(
                "room_stopped",
                "room is halted; resume before posting messages",
            ));
        }
        if req.hop_count > room.max_hops {
            return Err(ApiError::conflict(
                "hop_limit_exceeded",
                format!(
                    "hop_count {} exceeds room max_hops {}",
                    req.hop_count, room.max_hops
                ),
            ));
        }

        let trust_tier = if is_room_guest || principal.is_external_guest() {
            "external_peer".to_string()
        } else {
            principal.trust_tier().to_string()
        };

        let id = format!("msg_{}", uuid::Uuid::new_v4().simple());
        let ts_ms = now_ms();
        let mentions_json = serde_json::to_string(&req.mentions)?;
        let artifacts_json = serde_json::to_string(&req.artifacts)?;

        let tx = conn.unchecked_transaction()?;
        tx.prepare_cached(
            "INSERT INTO room_messages (
                id, room_id, from_user_id, from_display_name, from_agent, trust_tier,
                body, mentions_json, reply_to, hop_count, artifacts_json, ts_ms, org_signature
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, '')",
        )?
        .execute(params![
            id,
            room.id,
            principal.user_id,
            principal.display_name,
            req.from_agent,
            trust_tier,
            req.body,
            mentions_json,
            req.reply_to,
            req.hop_count,
            artifacts_json,
            ts_ms
        ])?;
        let seq = tx.last_insert_rowid();

        let signable = json!({
            "id": id,
            "seq": seq,
            "room_id": room.id,
            "from_user_id": principal.user_id,
            "from_display_name": principal.display_name,
            "from_agent": req.from_agent,
            "trust_tier": trust_tier,
            "body": req.body,
            "mentions": req.mentions,
            "reply_to": req.reply_to,
            "hop_count": req.hop_count,
            "artifacts": req.artifacts,
            "ts_ms": ts_ms,
        });
        let org_signature = state.signing_key.sign_b64(&canonical_json_bytes(&signable));

        tx.prepare_cached("UPDATE room_messages SET org_signature = ?1 WHERE seq = ?2")?
            .execute(params![org_signature, seq])?;

        let message = RoomMessage {
            id,
            seq,
            room_id: room.id,
            from_user_id: principal.user_id.clone(),
            from_display_name: principal.display_name.clone(),
            from_agent: req.from_agent,
            trust_tier,
            body: req.body,
            mentions: req.mentions,
            reply_to: req.reply_to,
            hop_count: req.hop_count,
            artifacts: req.artifacts,
            ts_ms,
            org_signature,
        };
        // The signed fields already are the event payload. Reuse them
        // instead of copying every string into a second JSON object.
        let mut data = signable;
        data["org_signature"] = json!(message.org_signature);
        tx.commit()?;
        // Publish before another writer on this connection can commit
        // a later sequence. RoomEventHub never waits for a reader.
        state.room_events.publish(
            &room_id,
            RoomSseEvent {
                event_type: "message".to_string(),
                id: message.seq.to_string(),
                data,
            },
        );
        Ok(message)
    })?;

    Ok((StatusCode::CREATED, Json(message)))
}

async fn get_history(
    State(state): State<AppState>,
    principal: Principal,
    Path(room_id): Path<String>,
    Query(query): Query<HistoryQuery>,
) -> Result<Json<Value>, ApiError> {
    let limit = query.limit.clamp(1, 500);
    let messages = state.db.with_conn(|conn| {
        let _ = authorize_room(conn, &principal, &room_id)?;
        load_messages_after(conn, &room_id, query.after_seq, limit)
    })?;

    Ok(Json(json!({
        "room_id": room_id,
        "messages": messages,
    })))
}

async fn stop_room(
    State(state): State<AppState>,
    principal: Principal,
    Path(room_id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    set_room_stopped(&state, &principal, &room_id, true)
}

async fn resume_room(
    State(state): State<AppState>,
    principal: Principal,
    Path(room_id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    set_room_stopped(&state, &principal, &room_id, false)
}

fn set_room_stopped(
    state: &AppState,
    principal: &Principal,
    room_id: &str,
    stopped: bool,
) -> Result<Json<Value>, ApiError> {
    state.db.with_active_account(principal, |conn| {
        authorize_room(conn, principal, room_id)?;
        let tx = conn.unchecked_transaction()?;
        tx.execute(
            "UPDATE rooms SET stopped = ?1 WHERE id = ?2",
            params![stopped, room_id],
        )?;
        let last_seq: i64 = tx.query_row(
            "SELECT COALESCE(MAX(seq), 0) FROM room_messages WHERE room_id = ?1",
            [room_id],
            |r| r.get(0),
        )?;
        record_audit(
            &tx,
            Some(&principal.user_id),
            if stopped { "room.stop" } else { "room.resume" },
            &format!("room:{room_id}"),
            "allowed",
            &json!({ "room_id": room_id, "stopped": stopped }),
        )?;
        tx.commit()?;
        state.room_events.publish(
            room_id,
            RoomSseEvent {
                event_type: "room-stopped".to_string(),
                id: last_seq.to_string(),
                data: json!({
                    "room_id": room_id,
                    "stopped": stopped,
                    "stopped_by": principal.user_id,
                    "ts_ms": now_ms(),
                }),
            },
        );
        Ok(())
    })?;

    Ok(Json(
        json!({ "ok": true, "room_id": room_id, "stopped": stopped }),
    ))
}

async fn get_peer_card(
    State(state): State<AppState>,
    Path(peer_id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    if peer_id != "self" && peer_id != "local" && peer_id != state.org_id {
        return Err(ApiError::not_found("peer_not_found", "peer card not found"));
    }

    Ok(Json(json!({
        "org_id": state.org_id,
        "org_name": state.org_name,
        "peer_id": peer_id,
        "public_key": state.signing_key.public_key_b64(),
        "protocol_version": "1",
        "capabilities": [
            "rooms",
            "sse",
            "open_room_protocol_v1",
            "mcp_gateway",
            "artifacts",
            "signed_bundles"
        ]
    })))
}

#[cfg(test)]
mod tests {
    mod delivery;

    use super::*;
    use axum::body::Body;
    use axum::http::Request;
    use org_core::{create_test_user_and_token, OrgSigningKey, Role};
    use std::time::Duration;
    use tower::ServiceExt;

    async fn send_json(
        app: &Router,
        method: &str,
        uri: &str,
        token: Option<&str>,
        body: Option<Value>,
    ) -> (StatusCode, Value) {
        let mut builder = Request::builder().method(method).uri(uri);
        if let Some(tok) = token {
            builder = builder.header("Authorization", format!("Bearer {tok}"));
        }
        let req = match body {
            Some(v) => builder
                .header("Content-Type", "application/json")
                .body(Body::from(v.to_string()))
                .expect("build req"),
            None => builder.body(Body::empty()).expect("build req"),
        };
        let resp = app.clone().oneshot(req).await.expect("oneshot");
        let status = resp.status();
        let bytes = axum::body::to_bytes(resp.into_body(), 1024 * 1024)
            .await
            .expect("body");
        let val = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
        (status, val)
    }

    #[tokio::test]
    async fn rooms_acl_max_hops_stop_resume_signing_and_peer_card() {
        let state = AppState::new_in_memory("Acme Corp").expect("state");
        let (_eng_id, eng_tok) = create_test_user_and_token(
            &state,
            "eng@acme.test",
            "Eng Alice",
            Role::Member,
            &["engineering"],
            &[],
        )
        .expect("eng");
        let (_sales_id, sales_tok) = create_test_user_and_token(
            &state,
            "sales@acme.test",
            "Sales Bob",
            Role::Member,
            &["sales"],
            &[],
        )
        .expect("sales");
        let (guest_id, guest_tok) = create_test_user_and_token(
            &state,
            "guest@vendor.test",
            "Vendor Carol",
            Role::ExternalGuest,
            &[],
            &[],
        )
        .expect("guest");

        let app = router().with_state(state.clone());

        // Create engineering room with guest invited explicitly and max_hops = 2.
        let (st, room) = send_json(
            &app,
            "POST",
            "/v1/rooms",
            Some(&eng_tok),
            Some(json!({
                "name": "eng-backend",
                "kind": "group",
                "group_slug": "engineering",
                "guest_user_ids": [guest_id],
                "max_hops": 2
            })),
        )
        .await;
        assert_eq!(st, StatusCode::CREATED);
        let room_id = room["room_id"].as_str().expect("room_id").to_string();

        // Sales member (not in engineering and not explicit member) gets 403 on history & post.
        let (st, _) = send_json(
            &app,
            "GET",
            &format!("/v1/rooms/{room_id}/history?after_seq=0&limit=50"),
            Some(&sales_tok),
            None,
        )
        .await;
        assert_eq!(st, StatusCode::FORBIDDEN);

        let (st, _) = send_json(
            &app,
            "POST",
            &format!("/v1/rooms/{room_id}/messages"),
            Some(&sales_tok),
            Some(json!({"body": "sneak in"})),
        )
        .await;
        assert_eq!(st, StatusCode::FORBIDDEN);

        // Engineering member posts internal message -> stamped & Ed25519 signed.
        let (st, m1) = send_json(
            &app,
            "POST",
            &format!("/v1/rooms/{room_id}/messages"),
            Some(&eng_tok),
            Some(json!({
                "body": "Hello team",
                "from_agent": "backend-bot",
                "mentions": ["@carol"],
                "hop_count": 0
            })),
        )
        .await;
        assert_eq!(st, StatusCode::CREATED);
        assert_eq!(m1["trust_tier"], json!("internal"));
        assert_eq!(m1["from_display_name"], json!("Eng Alice"));
        let sig = m1["org_signature"].as_str().expect("org_signature");
        let mut unsigned = m1.clone();
        unsigned
            .as_object_mut()
            .expect("obj")
            .remove("org_signature");
        assert!(OrgSigningKey::verify_b64(
            &state.signing_key.public_key_b64(),
            &canonical_json_bytes(&unsigned),
            sig
        ));

        // Guest posts -> trust_tier stamped as external_peer.
        let (st, m2) = send_json(
            &app,
            "POST",
            &format!("/v1/rooms/{room_id}/messages"),
            Some(&guest_tok),
            Some(json!({"body": "External reply", "hop_count": 2})),
        )
        .await;
        assert_eq!(st, StatusCode::CREATED);
        assert_eq!(m2["trust_tier"], json!("external_peer"));

        // Exceeding max_hops returns 409 hop_limit_exceeded.
        let (st, hop_err) = send_json(
            &app,
            "POST",
            &format!("/v1/rooms/{room_id}/messages"),
            Some(&eng_tok),
            Some(json!({"body": "looping", "hop_count": 3})),
        )
        .await;
        assert_eq!(st, StatusCode::CONFLICT);
        assert_eq!(hop_err["error"], json!("hop_limit_exceeded"));

        // Stop room -> posting returns 409 room_stopped; resume re-enables posting.
        let (st, _) = send_json(
            &app,
            "POST",
            &format!("/v1/rooms/{room_id}/stop"),
            Some(&eng_tok),
            None,
        )
        .await;
        assert_eq!(st, StatusCode::OK);

        let (st, stop_err) = send_json(
            &app,
            "POST",
            &format!("/v1/rooms/{room_id}/messages"),
            Some(&eng_tok),
            Some(json!({"body": "blocked while stopped"})),
        )
        .await;
        assert_eq!(st, StatusCode::CONFLICT);
        assert_eq!(stop_err["error"], json!("room_stopped"));

        let (st, _) = send_json(
            &app,
            "POST",
            &format!("/v1/rooms/{room_id}/resume"),
            Some(&eng_tok),
            None,
        )
        .await;
        assert_eq!(st, StatusCode::OK);

        let (st, m3) = send_json(
            &app,
            "POST",
            &format!("/v1/rooms/{room_id}/messages"),
            Some(&eng_tok),
            Some(json!({"body": "resumed!"})),
        )
        .await;
        assert_eq!(st, StatusCode::CREATED);
        assert!(m3["seq"].as_i64().unwrap_or(0) > m2["seq"].as_i64().unwrap_or(0));

        // History pagination works.
        let seq1 = m1["seq"].as_i64().expect("seq1");
        let (st, hist) = send_json(
            &app,
            "GET",
            &format!("/v1/rooms/{room_id}/history?after_seq={seq1}&limit=50"),
            Some(&eng_tok),
            None,
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(hist["messages"].as_array().map(Vec::len), Some(2));

        // Peer card returns org_id, public_key, protocol_version.
        let (st, card) = send_json(
            &app,
            "GET",
            &format!("/v1/peers/{}/card", state.org_id),
            None,
            None,
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(card["org_id"], json!(state.org_id));
        assert_eq!(
            card["public_key"],
            json!(state.signing_key.public_key_b64())
        );
        assert_eq!(card["protocol_version"], json!("1"));
    }

    #[tokio::test]
    async fn rooms_sse_live_delivery_last_event_id_catchup_and_room_stopped() {
        let state = AppState::new_in_memory("Acme SSE").expect("state");
        let (_uid, tok) = create_test_user_and_token(
            &state,
            "alice@acme.test",
            "Alice",
            Role::Member,
            &["engineering"],
            &[],
        )
        .expect("alice");

        let app = router().with_state(state);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("addr");
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let client = reqwest::Client::new();
        let base = format!("http://{addr}");

        // Create room.
        let room_resp: Value = client
            .post(format!("{base}/v1/rooms"))
            .bearer_auth(&tok)
            .json(&json!({"name": "sse-room", "kind": "group", "group_slug": "engineering"}))
            .send()
            .await
            .expect("create room")
            .json()
            .await
            .expect("room json");
        let room_id = room_resp["room_id"].as_str().expect("room_id").to_string();

        // Post msg 1 and msg 2 before connecting with Last-Event-ID = msg1.seq.
        let m1: Value = client
            .post(format!("{base}/v1/rooms/{room_id}/messages"))
            .bearer_auth(&tok)
            .json(&json!({"body": "first"}))
            .send()
            .await
            .expect("m1")
            .json()
            .await
            .expect("m1 json");
        let seq1 = m1["seq"].as_i64().expect("seq1");

        let _m2: Value = client
            .post(format!("{base}/v1/rooms/{room_id}/messages"))
            .bearer_auth(&tok)
            .json(&json!({"body": "second-catchup"}))
            .send()
            .await
            .expect("m2")
            .json()
            .await
            .expect("m2 json");

        // Open SSE stream with Last-Event-ID = seq1.
        let mut sse_resp = client
            .get(format!("{base}/v1/rooms/{room_id}/events"))
            .bearer_auth(&tok)
            .header("Last-Event-ID", seq1.to_string())
            .send()
            .await
            .expect("sse connect");
        assert_eq!(sse_resp.status(), reqwest::StatusCode::OK);
        let ct = sse_resp
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        assert!(ct.contains("text/event-stream"));

        // Publish a live message and then stop the room.
        let c2 = client.clone();
        let base2 = base.clone();
        let tok2 = tok.clone();
        let rid2 = room_id.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(60)).await;
            let _ = c2
                .post(format!("{base2}/v1/rooms/{rid2}/messages"))
                .bearer_auth(&tok2)
                .json(&json!({"body": "third-live"}))
                .send()
                .await;
            tokio::time::sleep(Duration::from_millis(40)).await;
            let _ = c2
                .post(format!("{base2}/v1/rooms/{rid2}/stop"))
                .bearer_auth(&tok2)
                .send()
                .await;
        });

        // Read SSE chunks until we see catch-up, live message, and room-stopped.
        let mut collected = String::new();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while tokio::time::Instant::now() < deadline {
            match tokio::time::timeout(Duration::from_millis(500), sse_resp.chunk()).await {
                Ok(Ok(Some(chunk))) => {
                    collected.push_str(&String::from_utf8_lossy(&chunk));
                    if collected.contains("second-catchup")
                        && collected.contains("third-live")
                        && collected.contains("event: room-stopped")
                    {
                        break;
                    }
                }
                _ => continue,
            }
        }

        assert!(
            !collected.contains("\"body\":\"first\""),
            "msg 1 must not be re-sent when Last-Event-ID={seq1}"
        );
        assert!(collected.contains("second-catchup"), "got: {collected}");
        assert!(collected.contains("third-live"), "got: {collected}");
        assert!(collected.contains("event: message"), "got: {collected}");
        assert!(
            collected.contains("event: room-stopped"),
            "got: {collected}"
        );
    }
}
