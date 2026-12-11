//! Organization rooms list, message timeline, SSE streaming, stop/resume, and peer cards.

use clarp_core::org_client::{OrgCreateRoom, OrgRoomMessage, OrgRoomStreamEvent, OrgSendRoomMessage};
use clarp_net::org::OrgRoomStreamSignal;
use slint::{ComponentHandle, Model, ModelRc, SharedString, VecModel};

use crate::{AppWindow, OrgBridge, OrgRoomItem, OrgRoomMessageItem, model_sync};

use super::{
    STATE, current_client, format_ts_ms, set_busy, set_error, set_status, short_hash,
};

pub(super) fn stop_room_stream() {
    STATE.with(|s| {
        let mut state = s.borrow_mut();
        state.room_visit = state.room_visit.wrapping_add(1);
        if !state.selected_room_id.is_empty() {
            state.resume_room_id = std::mem::take(&mut state.selected_room_id);
        }
        if let Some(handle) = state.room_stream.take() {
            handle.abort();
        }
    });
    if let Some(window) = crate::window() {
        window.global::<OrgBridge>().set_room_stream_live(false);
    }
}

// The previous room is a suggestion for re-entry, never an active subscription.
// The same room can be opened twice before the first history response arrives.
fn current_visit() -> u64 {
    STATE.with(|s| s.borrow().room_visit)
}

pub(super) fn clear_session(window: &AppWindow) {
    stop_room_stream();
    STATE.with(|s| {
        let mut state = s.borrow_mut();
        state.resume_room_id.clear();
        state.rooms.clear();
        state.room_messages.clear();
    });
    sync_rooms_model(window);
    sync_room_messages_model(window);
    let bridge = window.global::<OrgBridge>();
    bridge.set_room_composer_text(SharedString::new());
    bridge.set_room_composer_agent(SharedString::new());
    bridge.set_active_tab("connect".into());
}

fn sync_rooms_model(window: &AppWindow) {
    let (items, selected) = STATE.with(|s| {
        let st = s.borrow();
        let sel = st
            .rooms
            .iter()
            .find(|r| r.room_id == st.selected_room_id)
            .cloned();
        let rows: Vec<OrgRoomItem> = st
            .rooms
            .iter()
            .map(|r| OrgRoomItem {
                room_id: r.room_id.clone().into(),
                name: r.name.clone().into(),
                kind: r.kind.clone().into(),
                group_slug: r.group_slug.clone().unwrap_or_default().into(),
                max_hops: r.max_hops as i32,
                stopped: r.stopped,
                selected: r.room_id == st.selected_room_id,
            })
            .collect();
        (rows, sel)
    });
    let bridge = window.global::<OrgBridge>();
    model_sync::sync_model_rc(&bridge.get_rooms(), items, |m| bridge.set_rooms(m));
    if let Some(room) = selected {
        bridge.set_selected_room_id(room.room_id.clone().into());
        bridge.set_selected_room_name(room.name.clone().into());
        let meta = room.group_slug.clone().unwrap_or_default();
        bridge.set_selected_room_meta(meta.into());
        bridge.set_selected_room_stopped(room.stopped);
    } else {
        bridge.set_selected_room_id(SharedString::new());
        bridge.set_selected_room_name(SharedString::new());
        bridge.set_selected_room_meta(SharedString::new());
        bridge.set_selected_room_stopped(false);
    }
}

fn project_message(message: &OrgRoomMessage) -> OrgRoomMessageItem {
    OrgRoomMessageItem {
        id: message.id.as_str().into(),
        seq: message.seq as i32,
        from_display_name: message.from_display_name.as_str().into(),
        from_agent: message.from_agent.as_deref().unwrap_or_default().into(),
        trust_tier: message.trust_tier.as_str().into(),
        body: message.body.as_str().into(),
        body_styled: crate::view::styled(&message.body, false),
        hop_count: message.hop_count as i32,
        time_label: format_ts_ms(message.ts_ms).into(),
    }
}

fn sync_room_messages_model(window: &AppWindow) {
    let rows = STATE.with(|s| s.borrow().room_messages.iter().map(project_message).collect());
    let bridge = window.global::<OrgBridge>();
    model_sync::sync_model_rc(&bridge.get_room_messages(), rows, |m| {
        bridge.set_room_messages(m)
    });
}

// History and room changes always do a full sync. A live append leaves the
// existing Slint rows and their parsed Markdown intact.
fn append_projection(model: &ModelRc<OrgRoomMessageItem>, old_len: usize, row: OrgRoomMessageItem) -> bool {
    let Some(rows) = model.as_any().downcast_ref::<VecModel<OrgRoomMessageItem>>() else {
        return false;
    };
    if rows.row_count() != old_len {
        return false;
    }
    rows.push(row);
    true
}

fn append_message(window: &AppWindow, room_id: &str, message: OrgRoomMessage) {
    let change = STATE.with(|s| {
        let mut state = s.borrow_mut();
        if state.selected_room_id != room_id
            || state.room_messages.iter().rev().any(|old| old.seq == message.seq)
        {
            return None;
        }
        let change = (state.room_messages.len(), project_message(&message));
        state.room_messages.push(message);
        Some(change)
    });
    // A model notification can re-enter the UI, so release the state borrow first.
    if let Some((old_len, row)) = change {
        let model = window.global::<OrgBridge>().get_room_messages();
        if !append_projection(&model, old_len, row) {
            sync_room_messages_model(window);
        }
    }
}

pub(super) fn run_refresh_rooms(window: &AppWindow) {
    let Some((runtime, client, cfg)) = current_client(window) else {
        return;
    };
    if !cfg.has_session() {
        set_error(window, "Sign in on the Overview & Connect tab first.");
        return;
    }
    set_busy(window, true);
    let visit = current_visit();
    runtime.spawn(async move {
        let res = client.list_rooms().await;
        let _ = slint::invoke_from_event_loop(move || {
            let Some(window) = crate::window() else { return };
            if current_visit() != visit {
                return;
            }
            match res {
                Ok(rooms) => {
                    let auto_select = STATE.with(|s| {
                        let mut st = s.borrow_mut();
                        st.rooms = rooms;
                        if st.selected_room_id.is_empty() {
                            st.rooms.iter()
                                .find(|room| room.room_id == st.resume_room_id)
                                .or_else(|| st.rooms.first())
                                .map(|room| room.room_id.clone())
                        } else {
                            None
                        }
                    });
                    sync_rooms_model(&window);
                    set_busy(&window, false);
                    if let Some(first_id) = auto_select {
                        run_select_room(&window, first_id);
                    }
                }
                Err(err) => set_error(&window, err),
            }
        });
    });
}

fn run_select_room(window: &AppWindow, room_id: String) {
    stop_room_stream();
    STATE.with(|s| {
        let mut st = s.borrow_mut();
        st.selected_room_id = room_id.clone();
        st.room_messages.clear();
    });
    sync_rooms_model(window);
    sync_room_messages_model(window);

    let Some((runtime, client, cfg)) = current_client(window) else {
        return;
    };
    if !cfg.has_session() || room_id.is_empty() {
        return;
    }
    set_busy(window, true);
    let stream_rt = runtime.clone();
    let stream_client = client.clone();
    let rid_for_history = room_id.clone();
    let visit = current_visit();
    let history = runtime.spawn(async move {
        let hist = client.room_history(&rid_for_history, 0, 100).await;
        let _ = slint::invoke_from_event_loop(move || {
            let Some(window) = crate::window() else { return };
            let still_selected = STATE.with(|s| s.borrow().selected_room_id == rid_for_history);
            if !still_selected || current_visit() != visit {
                return;
            }
            match hist {
                Ok(msgs) => {
                    let last_seq = msgs.last().map_or(0, |m| m.seq);
                    STATE.with(|s| s.borrow_mut().room_messages = msgs);
                    sync_room_messages_model(&window);
                    set_busy(&window, false);

                    let rid_stream = rid_for_history.clone();
                    let handle = stream_client.spawn_room_events_stream(
                        &stream_rt,
                        rid_stream.clone(),
                        last_seq,
                        move |signal| {
                            let target_room = rid_stream.clone();
                            let _ = slint::invoke_from_event_loop(move || {
                                let Some(window) = crate::window() else { return };
                                if current_visit() != visit {
                                    return;
                                }
                                if window.get_surface() != "organization" {
                                    stop_room_stream();
                                    return;
                                }
                                let active = STATE.with(|s| s.borrow().selected_room_id == target_room);
                                if !active {
                                    return;
                                }
                                match signal {
                                    OrgRoomStreamSignal::Connected(live) => {
                                        window.global::<OrgBridge>().set_room_stream_live(live);
                                    }
                                    OrgRoomStreamSignal::Event(OrgRoomStreamEvent::Message(msg)) => {
                                        append_message(&window, &target_room, msg);
                                    }
                                    OrgRoomStreamSignal::Event(OrgRoomStreamEvent::RoomStopped {
                                        room_id,
                                        ..
                                    }) => {
                                        STATE.with(|s| {
                                            let mut st = s.borrow_mut();
                                            for r in &mut st.rooms {
                                                if r.room_id == room_id {
                                                    r.stopped = true;
                                                }
                                            }
                                        });
                                        sync_rooms_model(&window);
                                        set_status(&window, "Room halted by emergency stop.");
                                    }
                                    OrgRoomStreamSignal::Error(err) => {
                                        window.global::<OrgBridge>().set_room_stream_live(false);
                                        set_error(&window, err);
                                    }
                                }
                            });
                        },
                    );
                    STATE.with(|s| s.borrow_mut().room_stream = Some(handle));
                }
                Err(err) => set_error(&window, err),
            }
        });
    });
    STATE.with(|s| s.borrow_mut().room_stream = Some(history));
}

pub(super) fn wire(bridge: &OrgBridge<'_>) {
    // ---- Rooms callbacks
    bridge.on_refresh_rooms(|| {
        if let Some(window) = crate::window() {
            run_refresh_rooms(&window);
        }
    });

    bridge.on_select_room(|room_id| {
        if let Some(window) = crate::window() {
            run_select_room(&window, room_id.to_string());
        }
    });

    bridge.on_create_room(|| {
        let Some(window) = crate::window() else { return };
        let Some((runtime, client, _)) = current_client(&window) else {
            return;
        };
        let b = window.global::<OrgBridge>();
        let name = b.get_new_room_name().to_string();
        let kind = b.get_new_room_kind().to_string();
        let group = b.get_new_room_group().to_string();
        let max_hops = b.get_new_room_max_hops().trim().parse::<i64>().unwrap_or(2);
        if name.trim().is_empty() {
            set_error(&window, "Enter a room name.");
            return;
        }
        let req = OrgCreateRoom {
            name,
            kind,
            group_slug: (!group.trim().is_empty()).then(|| group.trim().to_owned()),
            member_user_ids: Vec::new(),
            guest_user_ids: Vec::new(),
            max_hops,
        };
        set_busy(&window, true);
        runtime.spawn(async move {
            let res = client.create_room(&req).await;
            let _ = slint::invoke_from_event_loop(move || {
                let Some(window) = crate::window() else { return };
                match res {
                    Ok(room) => {
                        let room_id = room.room_id.clone();
                        window
                            .global::<OrgBridge>()
                            .set_new_room_name(SharedString::new());
                        STATE.with(|s| s.borrow_mut().rooms.push(room));
                        sync_rooms_model(&window);
                        set_status(&window, "Room created.");
                        run_select_room(&window, room_id);
                    }
                    Err(err) => set_error(&window, err),
                }
            });
        });
    });

    bridge.on_send_room_message(|| {
        let Some(window) = crate::window() else { return };
        let Some((runtime, client, _)) = current_client(&window) else {
            return;
        };
        let b = window.global::<OrgBridge>();
        let room_id = STATE.with(|s| s.borrow().selected_room_id.clone());
        let body = b.get_room_composer_text().to_string();
        let agent = b.get_room_composer_agent().to_string();
        if room_id.is_empty() || body.trim().is_empty() {
            return;
        }
        let mentions: Vec<String> = body
            .split_whitespace()
            .filter(|w| w.starts_with('@') && w.len() > 1)
            .map(str::to_owned)
            .collect();
        let msg = OrgSendRoomMessage {
            body,
            from_agent: (!agent.trim().is_empty()).then(|| agent.trim().to_owned()),
            mentions,
            reply_to: None,
            hop_count: 0,
            artifacts: Vec::new(),
        };
        b.set_room_composer_text(SharedString::new());
        let visit = current_visit();
        runtime.spawn(async move {
            let res = client.send_room_message(&room_id, &msg).await;
            let _ = slint::invoke_from_event_loop(move || {
                let Some(window) = crate::window() else { return };
                if current_visit() != visit {
                    return;
                }
                match res {
                    Ok(sent) => {
                        let target = sent.room_id.clone();
                        append_message(&window, &target, sent);
                    }
                    Err(err) => set_error(&window, err),
                }
            });
        });
    });

    bridge.on_toggle_room_stopped(|| {
        let Some(window) = crate::window() else { return };
        let Some((runtime, client, _)) = current_client(&window) else {
            return;
        };
        let (room_id, stopped) = STATE.with(|s| {
            let st = s.borrow();
            let stopped = st
                .rooms
                .iter()
                .find(|r| r.room_id == st.selected_room_id)
                .is_some_and(|r| r.stopped);
            (st.selected_room_id.clone(), stopped)
        });
        if room_id.is_empty() {
            return;
        }
        set_busy(&window, true);
        runtime.spawn(async move {
            let res = if stopped {
                client.resume_room(&room_id).await
            } else {
                client.stop_room(&room_id).await
            };
            let _ = slint::invoke_from_event_loop(move || {
                let Some(window) = crate::window() else { return };
                match res {
                    Ok(()) => {
                        let next_stopped = !stopped;
                        STATE.with(|s| {
                            for r in &mut s.borrow_mut().rooms {
                                if r.room_id == room_id {
                                    r.stopped = next_stopped;
                                }
                            }
                        });
                        sync_rooms_model(&window);
                        set_status(
                            &window,
                            if next_stopped {
                                "Room halted (emergency stop active)."
                            } else {
                                "Room resumed; posting re-enabled."
                            },
                        );
                    }
                    Err(err) => set_error(&window, err),
                }
            });
        });
    });

    bridge.on_load_peer_card(|| {
        let Some(window) = crate::window() else { return };
        let Some((runtime, client, _)) = current_client(&window) else {
            return;
        };
        set_busy(&window, true);
        runtime.spawn(async move {
            let res = client.peer_card("self").await;
            let _ = slint::invoke_from_event_loop(move || {
                let Some(window) = crate::window() else { return };
                match res {
                    Ok(card) => {
                        let summary = format!(
                            "Peer Card ({}) · Protocol v{} · Capabilities: {} · Key: {}",
                            card.org_name,
                            card.protocol_version,
                            card.capabilities.join(", "),
                            short_hash(&card.public_key)
                        );
                        window
                            .global::<OrgBridge>()
                            .set_peer_card_summary(summary.into());
                        set_busy(&window, false);
                    }
                    Err(err) => set_error(&window, err),
                }
            });
        });
    });

}

#[cfg(test)]
mod tests {
    use super::*;

    fn message(n: i64) -> OrgRoomMessage {
        OrgRoomMessage {
            id: format!("m{n}"),
            room_id: "one".into(),
            seq: n,
            from_display_name: "Sample".into(),
            ts_ms: 1_700_000_000_000 + n,
            body: format!("Message **{n}** with a [link](https://example.org)."),
            ..Default::default()
        }
    }

    #[test]
    fn leaving_a_room_rejects_its_late_history() {
        let rid_for_history = String::from("one");
        STATE.with(|s| s.borrow_mut().selected_room_id = rid_for_history.clone());
        let original_visit = current_visit();
        stop_room_stream();
        let still_selected = STATE.with(|s| s.borrow().selected_room_id == rid_for_history);
        assert!(!still_selected, "late history could start a new stream after leaving the room");
        STATE.with(|s| {
            assert_eq!(s.borrow().resume_room_id, rid_for_history);
            s.borrow_mut().selected_room_id = rid_for_history;
        });
        assert_ne!(current_visit(), original_visit);
        STATE.with(|s| *s.borrow_mut() = Default::default());
    }

    #[test]
    fn appends_match_full_projection_and_reuse_the_model() {
        let model = ModelRc::new(VecModel::<OrgRoomMessageItem>::default());
        let alias = model.clone();
        let rows: Vec<_> = (1..=20).map(message).collect();
        for (index, row) in rows.iter().enumerate() {
            assert!(append_projection(&model, index, project_message(row)));
        }
        let full: Vec<_> = rows.iter().map(project_message).collect();
        assert!(model_sync::model_rc_eq(&alias, &ModelRc::new(VecModel::from(full))));
    }

    #[test]
    fn detached_or_out_of_sync_model_requests_full_rebuild() {
        assert!(!append_projection(&ModelRc::default(), 0, project_message(&message(1))));
        let model = ModelRc::new(VecModel::<OrgRoomMessageItem>::default());
        assert!(!append_projection(&model, 1, project_message(&message(2))));
        assert_eq!(model.row_count(), 0);
    }
}
