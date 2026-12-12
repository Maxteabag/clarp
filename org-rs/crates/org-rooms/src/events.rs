use super::access::authorize_room;
use super::load_messages_after;
use axum::extract::{Path, Query, State};
use axum::http::HeaderMap;
use axum::response::sse::{Event, KeepAlive, Sse};
use futures_util::stream::{self, Stream, StreamExt};
use org_core::{auth::Session, ApiError, AppState, RoomSseEvent};
use serde::Deserialize;
use serde_json::Value;
use std::convert::Infallible;
use std::future::ready;
use std::time::Duration;
use tokio::time::timeout;
use tokio_stream::wrappers::BroadcastStream;

const IDLE_RECHECK: Duration = Duration::from_secs(1);

#[derive(Deserialize)]
pub(super) struct EventsQuery {
    after_seq: Option<i64>,
}

fn to_sse_event(ev: RoomSseEvent) -> Event {
    Event::default()
        .event(ev.event_type)
        .id(ev.id)
        .json_data(ev.data)
        .unwrap_or_else(|_| Event::default().data("{}"))
}

pub(super) async fn stream_events(
    State(state): State<AppState>,
    session: Session,
    Path(room_id): Path<String>,
    headers: HeaderMap,
    Query(query): Query<EventsQuery>,
) -> Result<Sse<impl Stream<Item = Result<Event, Infallible>>>, ApiError> {
    let last_event_id = headers
        .get("last-event-id")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.trim().parse::<i64>().ok())
        .or(query.after_seq);

    let (subscriber, rx) = session.read(&state.db, |conn, principal| {
        authorize_room(conn, &principal, &room_id)?;
        Ok((principal.user_id, state.room_events.subscribe(&room_id)))
    })?;

    // Start the history snapshot after subscribing, so a concurrent commit
    // appears in history, the broadcast queue, or both. Deduplicate by seq.
    let messages = match last_event_id {
        Some(seq) => state
            .db
            .with_conn(|conn| load_messages_after(conn, &room_id, seq, 500))?,
        None => Vec::new(),
    };
    let last_seq = messages.last().map_or(0, |m| m.seq);
    let catch_up = stream::iter(messages).map(|msg| RoomSseEvent {
        event_type: "message".to_string(),
        id: msg.seq.to_string(),
        data: serde_json::to_value(msg).unwrap_or(Value::Null),
    });
    let live = BroadcastStream::new(rx).filter_map(move |item| {
        ready(item.ok().filter(|ev| {
            ev.event_type != "message" || !ev.id.parse::<i64>().is_ok_and(|seq| seq <= last_seq)
        }))
    });
    let events = catch_up.chain(live).map(to_sse_event);
    let allowed = move || {
        session
            .read(&state.db, |conn, current| {
                authorize_room(conn, &current, &room_id)?;
                Ok(current.user_id == subscriber)
            })
            .unwrap_or(false)
    };

    // Check at the response boundary, including each buffered replay or live
    // event. A quiet room has no broadcasts to wake a revoked subscription.
    let checked = stream::unfold((events, allowed), |(mut events, allowed)| async move {
        loop {
            let event = match timeout(IDLE_RECHECK, events.next()).await {
                Ok(next) => Some(next?),
                Err(_) => None,
            };
            if !allowed() {
                return None;
            }
            if let Some(event) = event {
                return Some((Ok(event), (events, allowed)));
            }
        }
    });
    Ok(Sse::new(checked).keep_alive(KeepAlive::default()))
}
