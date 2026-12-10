//! HTTP route handlers and session-changed event helpers for session history.

use super::*;

// ---- agent lookup, busy check, events -------------------------------------------------------

fn busy_response() -> Response {
    (
        StatusCode::CONFLICT,
        Json(json!({ "ok": false, "error": "agent is busy" })),
    )
        .into_response()
}

fn not_found_response(message: &str) -> Response {
    (
        StatusCode::NOT_FOUND,
        Json(json!({ "ok": false, "error": message })),
    )
        .into_response()
}

fn bad_request_response(message: &str) -> Response {
    (
        StatusCode::BAD_REQUEST,
        Json(json!({ "ok": false, "error": message })),
    )
        .into_response()
}

fn conflict_response(message: &str) -> Response {
    (
        StatusCode::CONFLICT,
        Json(json!({ "ok": false, "error": message })),
    )
        .into_response()
}

fn resolve_agent(app: &App, session: &str) -> Result<Arc<Member>, Box<Response>> {
    let directory = app.fleet.directory();
    if let Some(member) = directory.named(session) {
        if member.record.is_janitor || member.record.is_oracle_internal {
            return Err(Box::new(conflict_response(
                "this agent does not support session history",
            )));
        }
        return Ok(member.clone());
    }
    if directory.janitor(session).is_some() || directory.oracle_internal_named(session).is_some() {
        return Err(Box::new(conflict_response(
            "this agent does not support session history",
        )));
    }
    Err(Box::new(not_found_response("no such agent")))
}

fn is_agent_busy(member: &Member) -> bool {
    if !crate::agent_transit::running_of(&member.record.agent_id).is_null() {
        return true;
    }
    let view = member.agent.view();
    let status = &view.status;
    status.live.is_some() || status.queue_depth > 0 || !status.waiting.is_empty()
}

fn publish_session_changed(
    app: &App,
    record: &AgentRecord,
    conversation_id: &str,
    head_revision: u64,
    now_ms: i64,
) {
    if record.is_oracle_internal {
        return;
    }
    app.hub.publish(
        json!({
            "type": "transcript-updated",
            "agent_id": record.agent_id,
            "session": record.session,
            "head_revision": head_revision,
            "conversation_id": conversation_id,
        }),
        now_ms,
    );
    app.hub.publish(
        json!({
            "type": "agent-status",
            "agent_id": record.agent_id,
            "session": record.session,
            "conversation_id": conversation_id,
            "head_revision": head_revision,
        }),
        now_ms,
    );
    app.hub
        .publish(wire::roster("session-changed", &record.session), now_ms);
    app.hub.availability_moved(&record.agent_id);
}

async fn persist_conversation_id(app: &App, agent_id: &str, conversation_id: &str) {
    match app
        .fleet
        .amend_any(
            agent_id.to_string(),
            Amend::ConversationId(conversation_id.to_string()),
        )
        .await
    {
        Ok(Ok(_)) => {}
        Ok(Err(why)) => app
            .fleet
            .unkept("session-history", &format!("amend refused: {why:?}")),
        Err(why) => app.fleet.unkept("session-history", &why.0),
    }
}

fn parse_new_session_mode(body: &Bytes) -> Result<NewSessionMode, Box<Response>> {
    if body.is_empty() || body.iter().all(u8::is_ascii_whitespace) {
        return Ok(NewSessionMode::Fresh);
    }
    let value: Value = match serde_json::from_slice(body) {
        Ok(value) => value,
        Err(_) => return Err(Box::new(bad_request_response("bad json"))),
    };
    let Some(obj) = value.as_object() else {
        return Err(Box::new(bad_request_response(
            "request body must be a JSON object",
        )));
    };
    match obj.get("mode") {
        None | Some(Value::Null) => Ok(NewSessionMode::Fresh),
        Some(Value::String(mode)) => match mode.trim() {
            "" | "fresh" => Ok(NewSessionMode::Fresh),
            "compacted" => Ok(NewSessionMode::Compacted),
            _ => Err(Box::new(bad_request_response(
                "invalid mode; expected 'fresh' or 'compacted'",
            ))),
        },
        Some(_) => Err(Box::new(bad_request_response("mode must be a string"))),
    }
}

// ---- HTTP handlers --------------------------------------------------------------------------

/// `GET /agents/{session}/sessions`
async fn list_sessions(State(app): State<App>, AxumPath(session): AxumPath<String>) -> Response {
    let member = match resolve_agent(&app, &session) {
        Ok(member) => member,
        Err(resp) => return *resp,
    };
    let record = &member.record;
    let view = member.agent.view();
    let messages = match extract_messages(&member.agent).await {
        Ok(messages) => messages,
        Err(err) => return err.into_response(),
    };
    let started_at_ms = messages
        .first()
        .map_or(record.created_at_ms, |m| m.timestamp_ms);
    let updated_at_ms = messages.last().map_or(started_at_ms, |m| m.timestamp_ms);
    let active = ActiveSessionSummary {
        conversation_id: record.conversation_id.clone(),
        backend: record.backend.clone(),
        model: record.model.clone(),
        backend_session: view.status.backend_session.clone(),
        message_count: messages.len(),
        started_at_ms,
        updated_at_ms,
        preview: derive_preview(&messages),
    };
    let dir = history_dir(&app, &record.agent_id);
    let sessions = match load_index(&dir) {
        Ok(sessions) => sessions,
        Err(why) => {
            return ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, why).into_response();
        }
    };
    Json(json!({
        "session": record.session,
        "agent_id": record.agent_id,
        "active": active,
        "sessions": sessions,
    }))
    .into_response()
}

/// `GET /agents/{session}/sessions/{history_id}`
async fn get_session(
    State(app): State<App>,
    AxumPath((session, history_id)): AxumPath<(String, String)>,
) -> Response {
    let member = match resolve_agent(&app, &session) {
        Ok(member) => member,
        Err(resp) => return *resp,
    };
    if !valid_history_id(&history_id) {
        return not_found_response("session history entry not found");
    }
    let dir = history_dir(&app, &member.record.agent_id);
    let snapshot = match load_snapshot(&dir, &history_id) {
        Ok(Some(snapshot)) => snapshot,
        Ok(None) => return not_found_response("session history entry not found"),
        Err(why) => {
            return ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, why).into_response();
        }
    };
    Json(json!({
        "session": member.record.session,
        "agent_id": member.record.agent_id,
        "entry": snapshot.entry,
        "messages": snapshot.messages,
    }))
    .into_response()
}

/// `POST /agents/{session}/sessions/new`
async fn new_session(
    State(app): State<App>,
    AxumPath(session): AxumPath<String>,
    body: Bytes,
) -> Response {
    let mode = match parse_new_session_mode(&body) {
        Ok(mode) => mode,
        Err(resp) => return *resp,
    };
    let member = match resolve_agent(&app, &session) {
        Ok(member) => member,
        Err(resp) => return *resp,
    };
    if let Err(why) = member.agent.require_here() {
        return ApiError::from(why).into_response();
    }
    let Some(_flight) = InFlightGuard::try_acquire(&member.record.agent_id) else {
        return busy_response();
    };
    if is_agent_busy(&member) {
        return busy_response();
    }
    let lock = agent_lock(&member.record.agent_id);
    let _guard = lock.lock().await;
    if is_agent_busy(&member) {
        return busy_response();
    }

    let messages = match extract_messages(&member.agent).await {
        Ok(messages) => messages,
        Err(err) => return err.into_response(),
    };
    let now_ms = app.clock.now_ms();
    let compacted_summary = if mode == NewSessionMode::Compacted && !messages.is_empty() {
        Some(produce_compacted_summary(&app, &member, &messages).await)
    } else {
        None
    };

    // Re-check after async summarization in case a turn started meanwhile.
    if is_agent_busy(&member) {
        return busy_response();
    }

    let dir = history_dir(&app, &member.record.agent_id);
    let backend_session = member.agent.view().status.backend_session.clone();
    let archived_snapshot = if !messages.is_empty() {
        let entry = build_entry(
            &member.record,
            backend_session,
            &messages,
            mode.as_str(),
            compacted_summary.clone(),
            now_ms,
        );
        let snapshot = SessionSnapshot { entry, messages };
        if let Err(why) = write_snapshot(&dir, &snapshot) {
            return ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, why).into_response();
        }
        Some(snapshot)
    } else {
        None
    };

    let new_conversation_id = crate::ids::uuid();
    let seed = match (&mode, &compacted_summary) {
        (NewSessionMode::Compacted, Some(summary)) => SessionSeed::Compacted {
            opening: build_compacted_opening(summary),
            notice: Some(build_compacted_notice_row(summary, now_ms)),
        },
        _ => SessionSeed::Fresh,
    };

    let rotated = match member
        .agent
        .rotate_session(new_conversation_id.clone(), seed)
        .await
    {
        Ok(Ok(rotated)) => rotated,
        Ok(Err(RotateRefused::Busy)) => {
            if let Some(snapshot) = &archived_snapshot {
                cleanup_file(&snapshot_path(&dir, &snapshot.entry.history_id));
            }
            return busy_response();
        }
        Err(why) => {
            if let Some(snapshot) = &archived_snapshot {
                cleanup_file(&snapshot_path(&dir, &snapshot.entry.history_id));
            }
            return ApiError::from(why).into_response();
        }
    };

    let archived_entry = if let Some(snapshot) = archived_snapshot {
        let mut entries = match load_index(&dir) {
            Ok(entries) => entries,
            Err(why) => {
                eprintln!("clarp-host: session history index load failed: {why}");
                Vec::new()
            }
        };
        entries.push(snapshot.entry.clone());
        if let Err(why) = write_index(&dir, entries) {
            eprintln!("clarp-host: session history index write failed: {why}");
        }
        Some(snapshot.entry)
    } else {
        None
    };

    persist_conversation_id(&app, &member.record.agent_id, &rotated.conversation_id).await;
    publish_session_changed(
        &app,
        &member.record,
        &rotated.conversation_id,
        rotated.head_revision,
        app.clock.now_ms(),
    );

    Json(json!({
        "ok": true,
        "mode": mode.as_str(),
        "conversation_id": rotated.conversation_id,
        "archived_session": archived_entry,
        "compacted_summary": compacted_summary,
    }))
    .into_response()
}

/// `POST /agents/{session}/sessions/{history_id}/restore`
async fn restore_session(
    State(app): State<App>,
    AxumPath((session, history_id)): AxumPath<(String, String)>,
) -> Response {
    let member = match resolve_agent(&app, &session) {
        Ok(member) => member,
        Err(resp) => return *resp,
    };
    if !valid_history_id(&history_id) {
        return not_found_response("session history entry not found");
    }
    if let Err(why) = member.agent.require_here() {
        return ApiError::from(why).into_response();
    }
    let Some(_flight) = InFlightGuard::try_acquire(&member.record.agent_id) else {
        return busy_response();
    };
    if is_agent_busy(&member) {
        return busy_response();
    }
    let lock = agent_lock(&member.record.agent_id);
    let _guard = lock.lock().await;
    if is_agent_busy(&member) {
        return busy_response();
    }

    let dir = history_dir(&app, &member.record.agent_id);
    let target = match load_snapshot(&dir, &history_id) {
        Ok(Some(snapshot)) => snapshot,
        Ok(None) => return not_found_response("session history entry not found"),
        Err(why) => {
            return ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, why).into_response();
        }
    };

    let current_messages = match extract_messages(&member.agent).await {
        Ok(messages) => messages,
        Err(err) => return err.into_response(),
    };
    let now_ms = app.clock.now_ms();
    let current_backend_session = member.agent.view().status.backend_session.clone();
    let archived_current_snapshot = if !current_messages.is_empty() {
        let entry = build_entry(
            &member.record,
            current_backend_session,
            &current_messages,
            "switched",
            None,
            now_ms,
        );
        let snapshot = SessionSnapshot {
            entry,
            messages: current_messages,
        };
        if let Err(why) = write_snapshot(&dir, &snapshot) {
            return ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, why).into_response();
        }
        Some(snapshot)
    } else {
        None
    };

    let restored_rows: Vec<ImportedRow> = target
        .messages
        .iter()
        .map(session_message_to_imported_row)
        .collect();
    let can_resume_native = target.entry.backend == member.record.backend
        && target
            .entry
            .backend_session
            .as_deref()
            .is_some_and(clarp_kernel::native_session_name);
    let (restored_backend_session, restored_opening) = if can_resume_native {
        (target.entry.backend_session.clone(), None)
    } else {
        (
            None,
            build_restored_opening(&target.messages, target.entry.compacted_summary.as_deref()),
        )
    };

    let new_conversation_id = crate::ids::uuid();
    let seed = SessionSeed::Restored {
        rows: restored_rows,
        backend_session: restored_backend_session,
        opening: restored_opening,
    };

    let rotated = match member
        .agent
        .rotate_session(new_conversation_id.clone(), seed)
        .await
    {
        Ok(Ok(rotated)) => rotated,
        Ok(Err(RotateRefused::Busy)) => {
            if let Some(snapshot) = &archived_current_snapshot {
                cleanup_file(&snapshot_path(&dir, &snapshot.entry.history_id));
            }
            return busy_response();
        }
        Err(why) => {
            if let Some(snapshot) = &archived_current_snapshot {
                cleanup_file(&snapshot_path(&dir, &snapshot.entry.history_id));
            }
            return ApiError::from(why).into_response();
        }
    };

    let mut entries = match load_index(&dir) {
        Ok(entries) => entries,
        Err(why) => {
            eprintln!("clarp-host: session history index load failed: {why}");
            Vec::new()
        }
    };
    entries.retain(|entry| entry.history_id != history_id);
    let archived_current = archived_current_snapshot.map(|snapshot| {
        entries.push(snapshot.entry.clone());
        snapshot.entry
    });
    if let Err(why) = write_index(&dir, entries) {
        eprintln!("clarp-host: session history index write failed: {why}");
    }
    cleanup_file(&snapshot_path(&dir, &history_id));

    persist_conversation_id(&app, &member.record.agent_id, &rotated.conversation_id).await;
    publish_session_changed(
        &app,
        &member.record,
        &rotated.conversation_id,
        rotated.head_revision,
        app.clock.now_ms(),
    );

    Json(json!({
        "ok": true,
        "conversation_id": rotated.conversation_id,
        "restored": target.entry,
        "archived_current": archived_current,
    }))
    .into_response()
}

/// `DELETE /agents/{session}/sessions/{history_id}`
async fn delete_session(
    State(app): State<App>,
    AxumPath((session, history_id)): AxumPath<(String, String)>,
) -> Response {
    let member = match resolve_agent(&app, &session) {
        Ok(member) => member,
        Err(resp) => return *resp,
    };
    if !valid_history_id(&history_id) {
        return not_found_response("session history entry not found");
    }
    let lock = agent_lock(&member.record.agent_id);
    let _guard = lock.lock().await;
    let dir = history_dir(&app, &member.record.agent_id);
    let mut entries = match load_index(&dir) {
        Ok(entries) => entries,
        Err(why) => {
            return ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, why).into_response();
        }
    };
    let before = entries.len();
    entries.retain(|entry| entry.history_id != history_id);
    let existed_file = snapshot_path(&dir, &history_id).is_file();
    if entries.len() == before && !existed_file {
        return not_found_response("session history entry not found");
    }
    if let Err(why) = write_index(&dir, entries) {
        return ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, why).into_response();
    }
    cleanup_file(&snapshot_path(&dir, &history_id));
    Json(json!({
        "ok": true,
        "history_id": history_id,
    }))
    .into_response()
}

pub fn routes() -> Router<App> {
    Router::new()
        .route("/agents/{session}/sessions", get(list_sessions))
        .route("/agents/{session}/sessions/new", post(new_session))
        .route(
            "/agents/{session}/sessions/{history_id}",
            get(get_session).delete(delete_session),
        )
        .route(
            "/agents/{session}/sessions/{history_id}/restore",
            post(restore_session),
        )
}

