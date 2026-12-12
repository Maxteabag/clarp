use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::routing::{get, post};
use axum::{Json, Router};
use futures_util::stream::{self, Stream, StreamExt};
use org_core::{
    canonical_json_bytes, now_ms, record_audit, ApiError, AppState, Principal, RoomSseEvent,
};
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::convert::Infallible;
use tokio_stream::wrappers::BroadcastStream;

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
        .query_row(
            "SELECT id, group_slug, max_hops, stopped
             FROM rooms WHERE id = ?1",
            params![room_id],
            |r| {
                Ok(RoomRow {
                    id: r.get(0)?,
                    group_slug: r.get(1)?,
                    max_hops: r.get(2)?,
                    stopped: r.get::<_, i64>(3)? != 0,
                })
            },
        )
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
        .query_row(
            "SELECT is_guest FROM room_members WHERE room_id = ?1 AND user_id = ?2",
            params![room_id, principal.user_id],
            |r| r.get(0),
        )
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

fn load_messages_after(
    conn: &Connection,
    room_id: &str,
    after_seq: i64,
    limit: i64,
) -> Result<Vec<RoomMessage>, ApiError> {
    let mut stmt = conn.prepare(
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
        let mentions_json: String = r.get(8)?;
        let artifacts_json: String = r.get(11)?;
        out.push(RoomMessage {
            id: r.get(0)?,
            seq: r.get(1)?,
            room_id: r.get(2)?,
            from_user_id: r.get(3)?,
            from_display_name: r.get(4)?,
            from_agent: r.get(5)?,
            trust_tier: r.get(6)?,
            body: r.get(7)?,
            mentions: serde_json::from_str(&mentions_json).unwrap_or_default(),
            reply_to: r.get(9)?,
            hop_count: r.get(10)?,
            artifacts: serde_json::from_str(&artifacts_json).unwrap_or_default(),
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

    state.db.with_conn(|conn| {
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

    let message = state.db.with_conn(|conn| {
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

        conn.execute(
            "INSERT INTO room_messages (
                id, room_id, from_user_id, from_display_name, from_agent, trust_tier,
                body, mentions_json, reply_to, hop_count, artifacts_json, ts_ms, org_signature
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, '')",
            params![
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
            ],
        )?;
        let seq = conn.last_insert_rowid();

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

        conn.execute(
            "UPDATE room_messages SET org_signature = ?1 WHERE seq = ?2",
            params![org_signature, seq],
        )?;

        Ok(RoomMessage {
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
        })
    })?;

    let event_data = serde_json::to_value(&message)?;
    state.room_events.publish(
        &room_id,
        RoomSseEvent {
            event_type: "message".to_string(),
            id: message.seq.to_string(),
            data: event_data,
        },
    );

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

fn to_sse_event(ev: RoomSseEvent) -> Result<Event, Infallible> {
    let built = Event::default()
        .event(ev.event_type)
        .id(ev.id)
        .json_data(ev.data)
        .unwrap_or_else(|_| Event::default().data("{}"));
    Ok(built)
}

async fn stream_events(
    State(state): State<AppState>,
    principal: Principal,
    Path(room_id): Path<String>,
    headers: HeaderMap,
    Query(query): Query<EventsQuery>,
) -> Result<Sse<impl Stream<Item = Result<Event, Infallible>>>, ApiError> {
    let last_event_id = headers
        .get("last-event-id")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.trim().parse::<i64>().ok())
        .or(query.after_seq);

    // Subscribe BEFORE loading catch-up rows to prevent missing concurrent messages.
    let rx = state.room_events.subscribe(&room_id);

    let catch_up_msgs = state.db.with_conn(|conn| {
        let _ = authorize_room(conn, &principal, &room_id)?;
        if let Some(after_seq) = last_event_id {
            load_messages_after(conn, &room_id, after_seq, 500)
        } else {
            Ok(Vec::new())
        }
    })?;

    let max_caught_up_seq = catch_up_msgs.last().map_or(0, |m| m.seq);
    let catch_up_events: Vec<Result<Event, Infallible>> = catch_up_msgs
        .into_iter()
        .map(|msg| {
            let seq_str = msg.seq.to_string();
            let data = serde_json::to_value(msg).unwrap_or(Value::Null);
            to_sse_event(RoomSseEvent {
                event_type: "message".to_string(),
                id: seq_str,
                data,
            })
        })
        .collect();

    let live_stream = BroadcastStream::new(rx).filter_map(move |item| {
        let next = match item {
            Ok(ev) => {
                if ev.event_type == "message" {
                    if let Ok(seq) = ev.id.parse::<i64>() {
                        if seq <= max_caught_up_seq {
                            return std::future::ready(None);
                        }
                    }
                }
                Some(to_sse_event(ev))
            }
            Err(_) => None,
        };
        std::future::ready(next)
    });

    let combined = stream::iter(catch_up_events).chain(live_stream);
    Ok(Sse::new(combined).keep_alive(KeepAlive::default()))
}

async fn stop_room(
    State(state): State<AppState>,
    principal: Principal,
    Path(room_id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    let now = now_ms();
    let last_seq = state.db.with_conn(|conn| {
        let _ = authorize_room(conn, &principal, &room_id)?;
        conn.execute(
            "UPDATE rooms SET stopped = 1 WHERE id = ?1",
            params![room_id],
        )?;
        let last_seq: i64 = conn
            .query_row(
                "SELECT COALESCE(MAX(seq), 0) FROM room_messages WHERE room_id = ?1",
                params![room_id],
                |r| r.get(0),
            )
            .unwrap_or(0);
        record_audit(
            conn,
            Some(&principal.user_id),
            "room.stop",
            &format!("room:{room_id}"),
            "allowed",
            &json!({ "room_id": room_id, "stopped": true }),
        )?;
        Ok(last_seq)
    })?;

    state.room_events.publish(
        &room_id,
        RoomSseEvent {
            event_type: "room-stopped".to_string(),
            id: last_seq.to_string(),
            data: json!({
                "room_id": room_id,
                "stopped": true,
                "stopped_by": principal.user_id,
                "ts_ms": now,
            }),
        },
    );

    Ok(Json(json!({
        "ok": true,
        "room_id": room_id,
        "stopped": true,
    })))
}

async fn resume_room(
    State(state): State<AppState>,
    principal: Principal,
    Path(room_id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    state.db.with_conn(|conn| {
        let _ = authorize_room(conn, &principal, &room_id)?;
        conn.execute(
            "UPDATE rooms SET stopped = 0 WHERE id = ?1",
            params![room_id],
        )?;
        record_audit(
            conn,
            Some(&principal.user_id),
            "room.resume",
            &format!("room:{room_id}"),
            "allowed",
            &json!({ "room_id": room_id, "stopped": false }),
        )?;
        Ok(())
    })?;

    Ok(Json(json!({
        "ok": true,
        "room_id": room_id,
        "stopped": false,
    })))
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
mod tests;
