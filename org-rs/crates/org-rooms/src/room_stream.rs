//! SSE delivery for a single room. A subscriber reads a bounded page at
//! a time and follows the broadcast channel only after replay is complete.
//! A slow reader can recover from the durable log without reconnecting.

use super::{
    authorize_room, load_messages_after, ApiError, AppState, EventsQuery, Principal, RoomMessage,
};
use axum::extract::{Path, Query, State};
use axum::http::HeaderMap;
use axum::response::sse::{Event, KeepAlive, Sse};
use futures_util::stream::{self, Stream};
use org_core::RoomSseEvent;
use rusqlite::Connection;
use serde_json::json;
use tokio::sync::broadcast::{error::RecvError, Receiver};
use tokio::sync::watch;

// Deliver the first events promptly, then amortize later database visits.
const FIRST_PAGE: i64 = 32;
const PAGE: i64 = 500;

pub(super) async fn stream_events(
    State(state): State<AppState>,
    principal: Principal,
    Path(room_id): Path<String>,
    headers: HeaderMap,
    Query(query): Query<EventsQuery>,
) -> Result<Sse<impl Stream<Item = Result<Event, ApiError>>>, ApiError> {
    let after = headers
        .get("last-event-id")
        .and_then(|v| v.to_str().ok())
        .and_then(|value| value.trim().parse::<i64>().ok())
        .or(query.after_seq);
    // Older clients consider any room-stopped event a pause, even when
    // stopped is false. Never send them a resume or an initial snapshot.
    let status = headers.get("x-pod-room-state").is_some_and(|v| v == "1");
    let source = RoomSource {
        state,
        principal,
        room_id,
        status,
    };
    let stream = source.subscribe(after)?;
    let events = stream::try_unfold((source, stream), |(source, mut stream)| async move {
        Ok(stream
            .next(&source)
            .await?
            .map(|event| (event, (source, stream))))
    });
    Ok(Sse::new(events).keep_alive(KeepAlive::default()))
}

struct RoomSource {
    state: AppState,
    principal: Principal,
    room_id: String,
    status: bool,
}

impl RoomSource {
    fn subscribe(&self, after: Option<i64>) -> Result<RoomStream, ApiError> {
        self.state.db.with_active_account(&self.principal, |conn| {
            let (room, _) = authorize_room(conn, &self.principal, &self.room_id)?;
            // Writers notify the hub while holding this same connection.
            // The global row ID bounds the snapshot, but is never sent as
            // an event ID: clients see only their own room's messages.
            let (receiver, start) = self.state.room_events.subscribe_with_history(&self.room_id);
            let after = after.map(|n| n.max(start));
            let rows = match after {
                Some(cursor) => load_messages_after(conn, &self.room_id, cursor, FIRST_PAGE)?,
                None => vec![],
            };
            // A caller that resumed later in history tells us nothing about
            // the preceding rows. Only extend a gap proven from the start.
            if after == Some(start) {
                if let Some(first) = rows.first() {
                    if first.seq - 1 > start {
                        self.state
                            .room_events
                            .note_empty_prefix(&self.room_id, first.seq - 1);
                    }
                }
            }
            // A short nonempty result already identifies the end of this
            // room's history. Otherwise bound future pages (or an ahead
            // cursor) by the latest committed sequence in the same snapshot.
            let through = match (rows.last(), rows.len() < FIRST_PAGE as usize) {
                (Some(last), true) => last.seq,
                (None, _) if after == Some(0) => 0,
                _ => conn
                    .prepare_cached("SELECT COALESCE(MAX(seq), 0) FROM room_messages")?
                    .query_row([], |r| r.get::<_, i64>(0))?,
            };
            Ok(RoomStream {
                receiver,
                removals: self.state.room_events.account_removals(),
                recheck_through: 0,
                through,
                cursor: after.unwrap_or(through).min(through),
                more: rows.last().is_some_and(|r| r.seq < through),
                pending: rows.into_iter(),
                snapshot: self.status.then_some(room.stopped),
            })
        })
    }
}

struct RoomStream {
    receiver: Receiver<RoomSseEvent>,
    removals: watch::Receiver<()>,
    recheck_through: i64,
    through: i64,
    cursor: i64,
    pending: std::vec::IntoIter<RoomMessage>,
    more: bool,
    snapshot: Option<bool>,
}

impl RoomStream {
    /// Recheck only rows that might already have been buffered at removal.
    /// AUTOINCREMENT retains the last assigned sequence even if that row was
    /// deleted. Keeping the existing receiver preserves pause events and order.
    fn account_changed(&mut self, source: &RoomSource) -> Result<bool, ApiError> {
        self.removals.borrow_and_update();
        source.state.db.with_conn(|conn| {
            if !source.principal.account_is_active(conn)? {
                return Ok(false);
            }
            self.recheck_through = conn.query_row(
                "SELECT COALESCE((SELECT seq FROM sqlite_sequence WHERE name='room_messages'), 0)",
                [],
                |row| row.get(0),
            )?;
            Ok(true)
        })
    }

    fn retained(&self, source: &RoomSource, seq: i64) -> Result<bool, ApiError> {
        if seq > self.recheck_through {
            return Ok(true);
        }
        source.state.db.with_conn(|conn| {
            Ok(conn
                .prepare_cached(
                    "SELECT EXISTS(SELECT 1 FROM room_messages WHERE seq = ?1 AND room_id = ?2)",
                )?
                .query_row(rusqlite::params![seq, source.room_id], |row| row.get(0))?)
        })
    }

    fn load_page(&mut self, conn: &Connection, room: &str) -> Result<(), ApiError> {
        let mut rows = load_messages_after(conn, room, self.cursor, PAGE)?;
        // A later page can race appends. Those rows belong to the live tail.
        rows.retain(|row| row.seq <= self.through);
        self.more =
            rows.len() == PAGE as usize && rows.last().is_some_and(|r| r.seq < self.through);
        self.pending = rows.into_iter();
        Ok(())
    }

    async fn next(&mut self, source: &RoomSource) -> Result<Option<Event>, ApiError> {
        loop {
            if self.removals.has_changed().unwrap_or(true) && !self.account_changed(source)? {
                return Ok(None);
            }
            if let Some(message) = self.pending.next() {
                self.cursor = message.seq;
                if !self.retained(source, message.seq)? {
                    continue;
                }
                // JSON escapes embedded newlines. Format once and hand the
                // complete line to SSE instead of writing each token through
                // the line splitter.
                let data = serde_json::to_string(&message)
                    .map_err(|_| ApiError::internal("could not encode room message"))?;
                let event = Event::default()
                    .event("message")
                    .id(message.seq.to_string())
                    .data(data);
                return Ok(Some(event));
            }
            if self.more {
                source
                    .state
                    .db
                    .with_conn(|conn| self.load_page(conn, &source.room_id))?;
                continue;
            }
            if let Some(stopped) = self.snapshot.take() {
                let event = Event::default()
                    .event("room-stopped")
                    .json_data(
                        json!({"room_id":source.room_id, "stopped":stopped, "snapshot":true}),
                    )
                    .map_err(|_| ApiError::internal("could not encode room state"))?;
                return Ok(Some(event));
            }
            let received = tokio::select! {
                biased;
                changed = self.removals.changed() => {
                    if changed.is_err() || !self.account_changed(source)? {
                        return Ok(None);
                    }
                    continue;
                }
                event = self.receiver.recv() => event,
            };
            match received {
                Err(RecvError::Closed) => return Ok(None),
                Err(RecvError::Lagged(_)) => {
                    *self = source.subscribe(Some(self.cursor))?;
                }
                Ok(update) => {
                    if self.removals.has_changed().unwrap_or(true)
                        && !self.account_changed(source)?
                    {
                        return Ok(None);
                    }
                    if update.event_type == "message" {
                        if let Ok(seq) = update.id.parse::<i64>() {
                            if seq <= self.cursor {
                                continue;
                            }
                            self.cursor = seq;
                            if !self.retained(source, seq)? {
                                continue;
                            }
                        }
                    } else if update.event_type == "room-stopped"
                        && !source.status
                        && update.data["stopped"] == false
                    {
                        continue;
                    }
                    let data = serde_json::to_string(&update.data)
                        .map_err(|_| ApiError::internal("could not encode room update"))?;
                    let event = Event::default()
                        .event(update.event_type)
                        .id(update.id)
                        .data(data);
                    return Ok(Some(event));
                }
            }
        }
    }
}
