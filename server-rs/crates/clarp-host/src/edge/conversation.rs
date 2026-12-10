//! A conversation: what an agent said, read a page at a time, and the rows an app changes.

use super::*;

#[derive(Debug, Default, Deserialize)]
pub(super) struct LogQuery {
    pub(super) session: String,
    pub(super) limit: Option<usize>,
    pub(super) after_revision: Option<u64>,
    pub(super) before: Option<String>,
    pub(super) view: Option<String>,
    /// `0`, `false` or `no`: without what a watcher or the Host's own routine began.
    pub(super) include_automated: Option<String>,
    /// `0`, `false` or `no`: with one header for a row's tools instead of every card whole.
    pub(super) include_tool_details: Option<String>,
    /// `1`, `true` or `yes`: cap page row bytes at 256 KiB and preview rows over 128 KiB (issue 881).
    pub(super) budget: Option<String>,
    pub(super) coordination: Option<String>,
    pub(super) coordination_read: Option<String>,
    /// What a client asks of its sends' delivery (send_delivery_state).
    pub(super) delivery_since: Option<String>,
    pub(super) delivery_until: Option<String>,
    pub(super) delivery_stop_generation: Option<String>,
    pub(super) delivery_bootstrap: Option<String>,
    pub(super) delivery_runtime_release: Option<String>,
    pub(super) delivery_runtime_instance: Option<String>,
}

pub(super) async fn log(
    State(app): State<App>,
    Extension(principal): Extension<Principal>,
    Query(query): Query<LogQuery>,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    let owner_reader = is_owner_reader(&principal, &headers);
    let no_delivery_params = query.delivery_since.is_none()
        && query.delivery_until.is_none()
        && query.delivery_stop_generation.is_none()
        && query.delivery_bootstrap.is_none()
        && query.delivery_runtime_release.is_none()
        && query.delivery_runtime_instance.is_none();
    let limited = matches!(
        principal,
        Principal::Device {
            scope: Scope::Limited,
            ..
        }
    );
    let after_revision = query.after_revision.filter(|rev| *rev > 0);
    let cache_key =
        if owner_reader
            && no_delivery_params
            && let Some(member) = app.anyone(&query.session)
        {
            let view = member.agent.view();
            if !view.glanced
                && member
                    .agent
                    .kept_while_opening(&member.record.agent_id)
                    .is_empty()
            {
                let directory = app.fleet.directory();
                let mutation_epoch = app.snapshot_cache.mutation_epoch.load(Ordering::Acquire);
                let limit = query.limit.unwrap_or(100).clamp(1, 5_000);
                let include_automated = !query.include_automated.as_deref().is_some_and(|said| {
                    said == "0"
                        || said.eq_ignore_ascii_case("false")
                        || said.eq_ignore_ascii_case("no")
                });
                let include_tool_details =
                    !query.include_tool_details.as_deref().is_some_and(|said| {
                        said == "0"
                            || said.eq_ignore_ascii_case("false")
                            || said.eq_ignore_ascii_case("no")
                    });
                let budget = query.budget.as_deref().is_some_and(|said| {
                    said == "1"
                        || said.eq_ignore_ascii_case("true")
                        || said.eq_ignore_ascii_case("yes")
                });
                Some((
                    LogCacheKey {
                        agent_id: member.record.agent_id.clone(),
                        limited,
                        mutation_epoch,
                        head_revision: view.status.head_revision,
                        after_revision,
                        limit,
                        before: query.before.clone(),
                        view_param: query
                            .view
                            .as_deref()
                            .map(python::strip)
                            .filter(|s| !s.is_empty())
                            .map(str::to_owned),
                        include_automated,
                        include_tool_details,
                        budget,
                        coordination: query.coordination.clone(),
                        coordination_read: query.coordination_read.clone(),
                    },
                    member,
                    view,
                    directory,
                ))
            } else {
                None
            }
        } else {
            None
        };
    if let Some((key, _, view, directory)) = &cache_key {
        let hit = {
            let entries = app
                .log_cache
                .0
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            entries
                .iter()
                .find(|entry| {
                    entry.key == *key
                        && weak_arc_eq(&entry.view, view)
                        && weak_arc_eq(&entry.directory, directory)
                })
                .map(|entry| (Arc::clone(&entry.etag), entry.exact_digest, entry.body.clone()))
        };
        if let Some((etag, exact_digest, body)) = hit {
            if if_none_match_hits(&headers, &etag) {
                return Ok(crate::tagged::not_modified(&etag));
            }
            return Ok(cached_snapshot_response(&etag, exact_digest, body));
        }
    }
    let answer = log_answer(&app, query).await?;
    if let Some((key, member, view, directory)) = cache_key {
        let mut serialized = Vec::with_capacity(32 * 1024);
        let serialized_ok = serde_json::to_writer(&mut serialized, &answer).is_ok();
        drop(answer);
        if !serialized_ok {
            return Err(ApiError::new(
                StatusCode::INTERNAL_SERVER_ERROR,
                "failed to serialize log response",
            ));
        }
        if serialized.capacity() > serialized.len() + serialized.len() / 8 {
            serialized.shrink_to_fit();
        }
        let bytes = axum::body::Bytes::from(serialized);
        if bytes.len() <= LOG_CACHE_MAX_BYTES {
            let caller = crate::tagged::Caller {
                reader: crate::bound_privacy::Reader::Owner,
                limited,
            };
            let digested = if bytes.len() < LOG_INLINE_DIGEST_MAX {
                let raw = crate::tagged::tag_raw(&caller, &bytes);
                Some((crate::tagged::hex16(&raw), crate::tagged::ExactDigest(raw)))
            } else {
                let hashed = bytes.clone();
                crate::packed::run_heavy(move || {
                    let raw = crate::tagged::tag_raw(&caller, &hashed);
                    (crate::tagged::hex16(&raw), crate::tagged::ExactDigest(raw))
                })
                .await
            };
            if let Some((etag, exact_digest)) = digested {
                let etag: Arc<str> = Arc::from(etag);
                let post_view = member.agent.view();
                let view_ok = Arc::ptr_eq(&post_view, &view)
                    || (!post_view.glanced
                        && post_view.broken.is_none()
                        && post_view.status.head_revision == key.head_revision
                        && post_view.status.live.is_none()
                        && post_view.status.queue_depth == 0);
                let still_clean = view_ok
                    && Arc::ptr_eq(&app.fleet.directory(), &directory)
                    && app.snapshot_cache.mutation_epoch.load(Ordering::Acquire)
                        == key.mutation_epoch
                    && member
                        .agent
                        .kept_while_opening(&member.record.agent_id)
                        .is_empty();
                if still_clean {
                    let mut entries = app
                        .log_cache
                        .0
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    entries.retain(|entry| {
                        entry.view.strong_count() > 0
                            && entry.directory.strong_count() > 0
                            && !(entry.key.agent_id == key.agent_id
                                && entry.key.limited == key.limited
                                && entry.key.after_revision == key.after_revision
                                && entry.key.limit == key.limit
                                && entry.key.before == key.before
                                && entry.key.view_param == key.view_param
                                && entry.key.include_automated == key.include_automated
                                && entry.key.include_tool_details == key.include_tool_details
                                && entry.key.budget == key.budget
                                && entry.key.coordination == key.coordination
                                && entry.key.coordination_read == key.coordination_read)
                    });
                    let mut total_bytes: usize = entries.iter().map(|entry| entry.body.len()).sum();
                    while entries.len() >= LOG_CACHE_MAX
                        || total_bytes.saturating_add(bytes.len()) > LOG_CACHE_TOTAL_MAX_BYTES
                    {
                        if entries.is_empty() {
                            break;
                        }
                        let evicted = entries.remove(0);
                        total_bytes = total_bytes.saturating_sub(evicted.body.len());
                    }
                    entries.push(CachedLogEntry {
                        key,
                        view: Arc::downgrade(&post_view),
                        directory: Arc::downgrade(&directory),
                        etag: Arc::clone(&etag),
                        exact_digest,
                        body: bytes.clone(),
                    });
                }
                if if_none_match_hits(&headers, &etag) {
                    return Ok(crate::tagged::not_modified(&etag));
                }
                return Ok(cached_snapshot_response(&etag, exact_digest, bytes));
            }
        }
        return Ok(Response::builder()
            .status(StatusCode::OK)
            .header(header::CONTENT_TYPE, "application/json")
            .body(axum::body::Body::from(bytes))
            .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response()));
    }
    Ok(Json(answer).into_response())
}

/// The answer to `GET /log` with this query.
pub(super) async fn log_answer(app: &App, query: LogQuery) -> Result<Value, ApiError> {
    if let Some((low, high)) = crate::pairs::parse_pair_session(&query.session) {
        let limit = query.limit.unwrap_or(100).clamp(1, 5_000);
        let after_revision = query.after_revision.filter(|revision| *revision > 0);
        let include_tool_details = !query
            .include_tool_details
            .as_deref()
            .is_some_and(|said| matches!(said.to_lowercase().as_str(), "0" | "false" | "no"));
        return crate::pairs::log(
            app,
            &low,
            &high,
            limit,
            after_revision,
            query.before.as_deref(),
            include_tool_details,
        )
        .await;
    }
    let mode =
        clarp_kernel::hidden_coordination::Mode::parse(query.coordination.as_deref().unwrap_or(""))
            .map_err(|why| ApiError::new(StatusCode::BAD_REQUEST, why))?;
    use clarp_kernel::chat_view::View;
    let view = query
        .view
        .as_deref()
        .map(python::strip)
        .filter(|raw| !raw.is_empty())
        .map(|raw| {
            View::parse(raw).ok_or_else(|| {
                ApiError::new(
                    StatusCode::BAD_REQUEST,
                    "view must be conversation or session",
                )
            })
        })
        .transpose()?;
    let Some(member) = app.anyone(&query.session) else {
        // An agent the Host does not have has no conversation: the answer is the one for an
        // agent that has not said anything yet, and not an error.
        let home = std::env::var("HOME").unwrap_or_default();
        return Ok(wire::no_conversation(&home));
    };
    let limit = query.limit.unwrap_or(100).clamp(1, 5_000);
    let include_automated = !query
        .include_automated
        .as_deref()
        .is_some_and(|said| matches!(said.to_lowercase().as_str(), "0" | "false" | "no"));
    // A helper's chat holds the turns other agents give it as its conversation (issue 745). The
    // actor keeps a chat once read so a helper's, whatever the agent's role becomes.
    let which = Which::chat(include_automated).of_helper(member.record.is_helper_chat());
    // Only an agent that can leave a note for its user has rows for the agents.
    let hides = coordination::can_leave_note(
        &member.record.agent_id,
        Some(&member.record.backend),
        app.turns.has_key(),
    );
    let directory = app.fleet.directory();
    let policy = mode
        .map(|mode| crate::hidden_coordination::policy(&directory, &member.record.agent_id, mode));
    let which = if hides && policy.is_some_and(|policy| policy.hidden) {
        which.hide_coordination()
    } else {
        which
    };
    let which = if view == Some(View::Conversation) {
        which.conversation_view(hides)
    } else {
        which
    };
    // "After revision 0" is how a client that has nothing yet asks: it gets the newest page.
    let after = query.after_revision.filter(|revision| *revision > 0);
    let older = query.before.is_some();
    let (page, replace) = if let Some(revision) = after {
        let page = member.agent.after(revision, limit, which).await?;
        // A client that holds another conversation must drop what it has.
        let replace = page.ended_for(revision);
        (page, replace)
    } else if let Some(id) = query.before {
        let older = member.agent.before(id, limit, which).await?;
        if policy.is_some() && older.is_none() {
            return Err(ApiError::new(
                StatusCode::CONFLICT,
                "unknown history cursor",
            ));
        }
        (older.unwrap_or_default(), false)
    } else {
        (member.agent.tail(limit, which).await?, false)
    };
    // A send kept while the agent is opened is where its send will put it (issue 935).
    let page = if older {
        page
    } else {
        with_kept(&member, page, after).await
    };
    // This view may have advanced since the actor returned the page. It only
    // supplies conversation identity. The page owns the cursor for its rows.
    let status = &member.agent.view().status;
    let replace = replace
        || (after.is_some()
            && policy.is_some_and(|policy| {
                policy.replaces(query.coordination_read.as_deref().unwrap_or(""))
            }));
    let mut answer = wire::log_response(&member.record, status, &page, replace, hides);
    if let Some(policy) = policy {
        answer["coordination"] = json!(policy);
    }
    crate::hidden_coordination::gaps(&mut answer, &page, &directory);
    answer["includes_automated"] = json!(include_automated);
    let no = |said: &Option<String>| {
        let said = said.as_deref().map(str::to_lowercase);
        matches!(said.as_deref(), Some("0" | "false" | "no"))
    };
    if no(&query.include_tool_details) {
        wire::without_tool_details(&mut answer);
    }
    // The delivery of the user sends: their rows, the scope and the generation, and a page of
    // the feed where the client asks for one. This Host owns its turns itself: it answers in
    // the in-process mode, under an instance of this start of the Host.
    let asked = |name: &str| match name {
        "delivery_since" => query.delivery_since.as_deref(),
        "delivery_until" => query.delivery_until.as_deref(),
        "delivery_stop_generation" => query.delivery_stop_generation.as_deref(),
        "delivery_bootstrap" => query.delivery_bootstrap.as_deref(),
        "delivery_runtime_release" => query.delivery_runtime_release.as_deref(),
        "delivery_runtime_instance" => query.delivery_runtime_instance.as_deref(),
        _ => None,
    };
    let delivery = clarp_kernel::delivery::Query::read(asked)
        .map_err(|why| ApiError::new(StatusCode::BAD_REQUEST, why))?;
    let scope = clarp_kernel::delivery::Scope {
        server_id: app.server_id.clone(),
        agent_id: member.record.agent_id.clone(),
        release: clarp_kernel::delivery::IN_PROCESS_RELEASE.to_string(),
        instance: app.hub.epoch().to_string(),
    };
    let turns = match answer["turns"].take() {
        Value::Array(turns) => turns,
        _ => Vec::new(),
    };
    let (turns, fields) = member.agent.delivery(turns, delivery, scope).await?;
    answer["turns"] = Value::Array(turns);
    if let Some(answer) = answer.as_object_mut() {
        answer.extend(fields);
    }
    // The other agents a row names are named as the roster has them now.
    let directory = app.fleet.directory();
    wire::roster_names(&mut answer, &|agent_id| directory.shown_as(agent_id));
    if let Some(view) = view
        && !answer["missing"].as_bool().unwrap_or_default()
    {
        answer["view"] = json!(view);
    }
    // The chat list's line of this chat as the Host has it now, made as the snapshot's row
    // makes it (feature `chat_preview_parts`): an app that read the chat shows it on the chat's
    // row and makes no line of its own.
    let mut line = preview_fields(&directory, &member);
    answer["last_message"] = line["last_message"].take();
    answer["last_message_preview"] = line["last_message_preview"].take();
    // Roll up descendant helper turn tokens and cost onto the parent turn's row (issue 903).
    let helper_costs = crate::usage::helper_turn_costs(app, &member.record.agent_id).await;
    if !helper_costs.is_empty()
        && let Some(rows) = answer["turns"].as_array_mut()
    {
        for row in rows.iter_mut() {
            let Some(turn_obj) = row.get_mut("turn").and_then(Value::as_object_mut) else {
                continue;
            };
            let Some(turn_id) = turn_obj.get("turn_id").and_then(Value::as_str) else {
                continue;
            };
            let Some(hc) = helper_costs.get(turn_id) else {
                continue;
            };
            let own_in = turn_obj
                .get("tokens_in")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let own_out = turn_obj
                .get("tokens_out")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let own_cost = turn_obj.get("cost_usd").and_then(Value::as_f64);
            turn_obj.insert("helper_turns".to_owned(), json!(hc.helper_turns));
            turn_obj.insert("helper_tokens_in".to_owned(), json!(hc.helper_tokens_in));
            turn_obj.insert("helper_tokens_out".to_owned(), json!(hc.helper_tokens_out));
            if let Some(cost) = hc.helper_cost_usd {
                turn_obj.insert("helper_cost_usd".to_owned(), json!(cost));
            }
            turn_obj.insert(
                "total_tokens_in".to_owned(),
                json!(own_in.saturating_add(hc.helper_tokens_in)),
            );
            turn_obj.insert(
                "total_tokens_out".to_owned(),
                json!(own_out.saturating_add(hc.helper_tokens_out)),
            );
            if let Some(total_cost) = match (own_cost, hc.helper_cost_usd) {
                (None, None) => None,
                (a, b) => Some(a.unwrap_or(0.0) + b.unwrap_or(0.0)),
            } {
                turn_obj.insert("total_cost_usd".to_owned(), json!(total_cost));
            }
        }
    }
    let budget = query
        .budget
        .as_deref()
        .is_some_and(|said| matches!(said.to_lowercase().as_str(), "1" | "true" | "yes"));
    if budget {
        wire::apply_log_budget(&mut answer, after.is_some());
    }
    Ok(answer)
}

/// A page of an agent that is still being opened, with the plain send of the owner's kept for it
/// meanwhile (`crate::accepted`, issue 935) where the agent's own send will put it: the first one
/// kept for an agent whose glance takes a send at once starts its turn, and is the newest row of
/// its conversation; every other one waits, and is in its queue (`queue`), placed against the same
/// glance. Each kept send is in one of the two, never in neither: an app that finds a waiting send
/// of its own in neither takes it for one deleted. Its revision is above every revision the log
/// had and below every one the agent's opening writes: the row its send then writes, with the same
/// id, comes after it for a client that holds it.
pub(super) async fn with_kept(
    member: &Member,
    mut page: clarp_actor::conversation::Page,
    after: Option<u64>,
) -> clarp_actor::conversation::Page {
    // Placed against the glance itself, as its queue places the others (`queue`).
    if member.agent.glance_takes_at_once().await != Some(true) {
        return page;
    }
    let kept = member.agent.kept_while_opening(&member.record.agent_id);
    let Some(first) = kept.into_iter().next() else {
        return page;
    };
    let id = first.message.id.clone();
    if page.entries.iter().any(|row| row.entry.id() == id)
        || matches!(member.agent.row(id).await, Ok(Some(_)))
    {
        return page;
    }
    let revision = page.head_revision + 1;
    if after.is_some_and(|after| revision <= after) {
        return page;
    }
    let ts_ms = page.entries.last().map_or(first.at_ms, |row| {
        first.at_ms.max(row.ts_ms.saturating_add(1))
    });
    page.entries.push(clarp_actor::conversation::Versioned::of(
        clarp_kernel::conversation::Entry::Message(first.message),
        revision,
        ts_ms,
    ));
    page.latest_revision = page.latest_revision.max(revision);
    page.head_revision = page.head_revision.max(revision);
    page
}

/// `GET /message-tool-details?session=&message_id=`: the cards of one row whole, for an app
/// that was given their header and is asked to open them.
pub(super) async fn tool_details(
    State(app): State<App>,
    Query(query): Query<HashMap<String, String>>,
) -> Result<Json<Value>, ApiError> {
    let said = |name: &str| query.get(name).map_or("", |given| given.trim());
    let (session, message_id) = (said("session"), said("message_id"));
    if session.is_empty() || message_id.is_empty() {
        return Err(ApiError::new(
            StatusCode::BAD_REQUEST,
            "session and message_id required",
        ));
    }
    let none = || ApiError::new(StatusCode::NOT_FOUND, "message not found");
    let member = app.anyone(session).ok_or_else(none)?;
    let version = member.agent.row(message_id.to_string()).await?;
    let row = wire::row(&version.ok_or_else(none)?);
    Ok(Json(json!({
        "message_id": message_id,
        "tools": row["tools"],
        "display_cells": row["display_cells"],
    })))
}

/// `GET /agents/{session}/cost`: daily own + helper token and cost rollup for one agent
/// (feature `turn_helper_cost`, issue 903).
pub(super) async fn agent_cost(
    State(app): State<App>,
    Extension(principal): Extension<Principal>,
    Path(session): Path<String>,
) -> Result<Json<Value>, ApiError> {
    if matches!(
        principal,
        Principal::Device {
            scope: Scope::Limited,
            ..
        }
    ) {
        return Err(ApiError::new(
            StatusCode::FORBIDDEN,
            "full device access required",
        ));
    }
    let member = app
        .anyone(session.trim())
        .ok_or_else(|| ApiError::new(StatusCode::NOT_FOUND, "agent not found"))?;
    let mut cost = crate::usage::daily_cost_for_agent(&app, &member.record.agent_id).await;
    cost["session"] = json!(member.record.session);
    Ok(Json(cost))
}

/// `GET /agents/{session}/diff`: structured git diff of the agent's worktree against its base
/// (feature `review_diff`, issue 872).
pub(super) async fn agent_diff(
    State(app): State<App>,
    Extension(principal): Extension<Principal>,
    Path(session): Path<String>,
    Query(query): Query<HashMap<String, String>>,
) -> Result<Json<crate::review_diff::DiffResponse>, ApiError> {
    if matches!(
        principal,
        Principal::Device {
            scope: Scope::Limited,
            ..
        }
    ) {
        return Err(ApiError::new(
            StatusCode::FORBIDDEN,
            "full device access required",
        ));
    }
    let member = app
        .anyone(session.trim())
        .ok_or_else(|| ApiError::new(StatusCode::NOT_FOUND, "agent not found"))?;
    let base = match query.get("base").map(String::as_str) {
        Some(raw) if !raw.trim().is_empty() => Some(
            crate::review_diff::valid_base_ref(raw)
                .ok_or_else(|| ApiError::new(StatusCode::BAD_REQUEST, "invalid base ref"))?,
        ),
        _ => None,
    };
    let diff = crate::review_diff::compute(&member.record.cwd, base).await;
    Ok(Json(diff))
}

/// `POST /agents/{session}/diff-comments`: formats owner review line comments into one message
/// naming each file and line and sends it to the agent (feature `review_diff`, issue 872).
pub(super) async fn agent_diff_comments(
    State(app): State<App>,
    Extension(principal): Extension<Principal>,
    headers: HeaderMap,
    Path(session): Path<String>,
    Json(request): Json<crate::review_diff::DiffCommentsRequest>,
) -> Result<Json<Value>, ApiError> {
    let by = crate::controls::MutationCaller::from_request(&app, &principal, &headers).await?;
    let member = app
        .member(session.trim())
        .ok_or_else(|| ApiError::new(StatusCode::NOT_FOUND, "agent not found"))?;
    by.require_readable(&member.record)?;
    let valid_count = request
        .comments
        .iter()
        .filter(|c| !c.path.trim().is_empty() && !c.body.trim().is_empty())
        .count();
    if valid_count == 0 {
        return Err(ApiError::new(
            StatusCode::BAD_REQUEST,
            "at least one line comment with path and body is required",
        ));
    }
    let text =
        crate::review_diff::format_comments_message(request.summary.as_deref(), &request.comments);
    let message_id = format!("u-{}", ids::uuid());
    let message = Message {
        id: message_id.clone(),
        text,
        origin: Origin::User,
        trace_id: Some(ids::hex(8)),
        sender: None,
        client: None,
        ..Message::default()
    };
    let sent = member.agent.send(message, Admission::Queue).await?;
    Ok(Json(json!({
        "ok": true,
        "session": member.record.session,
        "agent_id": member.record.agent_id,
        "comment_count": valid_count,
        "message_id": message_id,
        "queued": sent.queued,
    })))
}

/// `GET /log-row?session=&id=`: one conversation row whole, as a page without `budget=1` would
/// answer it, with its `revision` (feature `log_budget`, issue 881).
pub(super) async fn log_row(
    State(app): State<App>,
    Query(query): Query<HashMap<String, String>>,
) -> Result<Json<Value>, ApiError> {
    let said = |name: &str| query.get(name).map_or("", |given| given.trim());
    let (session, id) = (said("session"), said("id"));
    if session.is_empty() || id.is_empty() {
        return Err(ApiError::new(
            StatusCode::BAD_REQUEST,
            "session and id required",
        ));
    }
    let none = || ApiError::new(StatusCode::NOT_FOUND, "row not found");
    let member = app.anyone(session).ok_or_else(none)?;
    let version = member.agent.row(id.to_string()).await?.ok_or_else(none)?;
    let revision = version.revision;
    let row = wire::row(&version);
    let directory = app.fleet.directory();
    let mut wrapper = json!({ "turns": [row] });
    wire::roster_names(&mut wrapper, &|agent_id| directory.shown_as(agent_id));
    let row = wrapper["turns"][0].take();
    Ok(Json(json!({
        "session": member.record.session,
        "agent_id": member.record.agent_id,
        "id": id,
        "revision": revision,
        "row": row,
    })))
}
