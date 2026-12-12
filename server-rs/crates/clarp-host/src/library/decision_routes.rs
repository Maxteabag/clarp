//! HTTP routes, resolution, push notifications, and attention inbox for decisions.

use super::*;

pub(super) async fn create_decision(
    State(app): State<App>,
    body: axum::body::Bytes,
) -> Result<Response, ApiError> {
    let artifact = request(&app, &object(&body)?).await?;
    Ok((StatusCode::CREATED, Json(json!({ "artifact": artifact }))).into_response())
}

/// Asks the user something for an agent, from what a request says. Answers the artifact
/// the request is, as it is shown.
pub(crate) async fn request(app: &App, data: &Map<String, Value>) -> Result<Value, ApiError> {
    let session = said(data, "session", "");
    let Some(member) = app.member(session.trim()) else {
        return Err(conflict(decisions::ask_of_nobody(
            &ask_of(data),
            app.clock.now_ms(),
        )));
    };
    asked_of(app, &member, data).await
}

/// Asks the user something for this agent or janitor, from what a request says: the
/// artifact the request is, as it is shown. The Quota keeper asks its owner so.
pub(crate) async fn asked_of(
    app: &App,
    member: &Member,
    data: &Map<String, Value>,
) -> Result<Value, ApiError> {
    let asked = ask_agent(member, Want::Request(Box::new(ask_of(data))))
        .await?
        .artifact;
    push_request(app, &asked);
    Ok(asked)
}

/// What a request for a decision asks, from its fields.
pub(super) fn ask_of(data: &Map<String, Value>) -> Ask {
    let given = |key: &str, otherwise: Value| data.get(key).cloned().unwrap_or(otherwise);
    Ask {
        title: said(data, "title", "Decision"),
        question: json!(said(data, "question", "")),
        context: json!(said(data, "context", "")),
        yes_label: json!(said(data, "yes_label", "Yes")),
        no_label: json!(said(data, "no_label", "No")),
        payload: data.get("payload").cloned(),
        reference_id: said(data, "reference_id", ""),
        expires_at: data.get("expires_at").cloned(),
        response_type: given("response_type", json!("approval")),
        options: data.get("options").cloned(),
        allow_custom_text: data.get("allow_custom_text").cloned(),
        recommended_option_id: data.get("recommended_option_id").cloned(),
        blocks_progress: given("blocks_progress", json!(false)),
        priority_reason: given("priority_reason", json!("")),
        urgency: given("urgency", json!("normal")),
        response_effort: given("response_effort", json!("review")),
        deadline_at: data.get("deadline_at").cloned(),
        input_hint: data.get("input_hint").cloned(),
    }
}

/// Tells the phones of a request that was just made. A request is the one thing an agent
/// cannot finish without its user, and an agent that asks in the middle of a turn goes on
/// working: without this the request would sit unseen until the user opened that chat.
pub(super) fn push_request(app: &App, artifact: &Value) {
    let decision = &artifact["decision"];
    let text = |value: &Value| value.as_str().unwrap_or("").to_string();
    let decision_id = text(&decision["decision_id"]);
    if decision_id.is_empty() || decision["status"].as_str().unwrap_or("pending") != "pending" {
        return;
    }
    // An agent the user muted pages nobody, also when it asks. The request waits in the
    // inbox like any other. A quiet agent (a janitor: the Quota keeper's card) pages nobody
    // either, as the Python Host's push of a request is suppressed for it (`quiet-agent`).
    let directory = app.fleet.directory();
    let asker = artifact["agent_id"].as_str().unwrap_or("");
    let muted = directory
        .members
        .iter()
        .any(|member| member.record.agent_id == asker && member.record.muted);
    let quiet = directory
        .janitors
        .iter()
        .any(|janitor| janitor.record.agent_id == asker && janitor.record.is_quiet());
    if muted || quiet {
        return;
    }
    // A push goes through the phone maker's service: of an agent bound to a model provider of
    // its own it says that it asks, not what.
    let bound = directory
        .members
        .iter()
        .find(|member| member.record.agent_id == asker && member.record.bound());
    let or = |said: String, otherwise: String| if said.is_empty() { otherwise } else { said };
    let (title, question, title_loc, body_loc, options) = match bound {
        Some(member) => {
            let asks = Loc::new(
                "notify.body.asks",
                &[crate::pusher::display_name(&member.record)],
            );
            let open = Loc::new("notify.body.open_to_answer", &[]);
            // What it asks is withheld, so nothing answers it from a banner: no choices and no
            // answering category. A tap opens the card, behind the app's own sign-in.
            (
                asks.english(),
                open.english(),
                Some(asks),
                Some(open),
                Vec::new(),
            )
        }
        None => (
            text(&artifact["title"]),
            or(text(&decision["question"]), text(&artifact["summary"])),
            None,
            None,
            if decision["response_type"] == "approval" {
                approval_options(
                    decision["yes_label"].as_str().unwrap_or(""),
                    decision["no_label"].as_str().unwrap_or(""),
                )
            } else {
                decision["options"].as_array().cloned().unwrap_or_default()
            },
        ),
    };
    // The owner's choice of questions (`needs_you`). Where it is on, the apps are told at
    // once, so a desk shows it while the phones wait (`crate::pusher::ESCALATE_AFTER`).
    let event = clarp_kernel::notify_events::Event::NeedsYou;
    if !crate::notify_settings::settings(&directory).alerts(event, asker, false, true) {
        return;
    }
    let session = text(&artifact["session"]);
    let persona = or(text(&artifact["agent_name"]), "Clarp".to_string());
    // How it is answered, where it may be answered from a notification; empty where what it
    // asks is withheld.
    // A banner cannot show the full arguments. Open the card before
    // offering an action and never put private arguments in a push.
    let connector = artifact["payload"]["oauth_connector"].is_string();
    let options = if connector { Vec::new() } else { options };
    let response_type = if bound.is_some() || connector {
        String::new()
    } else {
        text(&decision["response_type"])
    };
    let text_input = response_type == "text_input";
    let mut told = serde_json::json!({
        "type": "user-notification",
        "event": event.id(),
        "alert": true,
        "notification_id": push::decision_notification_id(&decision_id),
        "agent_id": asker,
        "session": session,
        "persona": persona,
        "origin": "decision",
        "reason": "decision",
        "decision_id": decision_id,
        "artifact_id": text(&artifact["artifact_id"]),
        "response_type": response_type,
        "revision": decision["revision"].as_i64().unwrap_or(1),
        "title": title,
        "preview": question,
        "cause_message_id": "",
        "source_message_id": "",
        "done_ts": app.clock.now_ms(),
        "badge": false,
        "unread": false,
        "push": true,
        "muted": false,
    });
    // The answers a desk can offer as buttons, as the push offers them.
    let category = push::decision_category(&response_type, options.len(), text_input);
    if let Some(offered) = push::offered_options(&category, &options) {
        told["options"] = serde_json::json!(offered);
    }
    if let Some(loc) = &body_loc {
        told["body_loc_key"] = serde_json::json!(loc.key);
        told["body_loc_args"] = serde_json::json!(loc.args);
    }
    let now = app.clock.now_ms();
    let order = crate::pusher::observe_order(app.clock.as_ref());
    crate::pusher::stamp_order_event(order, &mut told);
    app.hub.publish(told, now);
    app.pusher.requested(Requested {
        order,
        agent_id: asker.to_string(),
        response_type,
        options,
        title_loc,
        body_loc,
        session: text(&artifact["session"]),
        persona: or(text(&artifact["agent_name"]), "Clarp".to_string()),
        title,
        question,
        decision_id,
        artifact_id: text(&artifact["artifact_id"]),
        time_sensitive: push::needs_interruption(
            decision["blocks_progress"] == true,
            decision["urgency"].as_str().unwrap_or(""),
        ),
        text_input,
        revision: decision["revision"].as_i64().unwrap_or(1),
        expires_at: decision["expires_at"].as_i64(),
        ..Requested::default()
    });
}

/// The two answers of an approval, as a notification's buttons: the card's own words for yes
/// and no, or Yes and No where it gave none. Their ids are the choices `resolve` takes.
pub(super) fn approval_options(yes: &str, no: &str) -> Vec<Value> {
    clarp_artifacts::model::approval_options(yes, no)
}

/// A request ended (answered, dismissed, withdrawn): its notification is taken down on every
/// phone, wherever it was answered.
pub(super) fn push_ended(app: &App, member: &crate::fleet::Member, decision_id: &str) {
    app.pusher.read(crate::pusher::Read {
        order: Default::default(),
        session: member.record.session.clone(),
        decision_id: decision_id.to_string(),
    });
}

/// `POST /decisions/<id>/resolve`, `/dismiss` and `/withdraw`.
pub(super) async fn post_decision(
    State(app): State<App>,
    Extension(principal): Extension<Principal>,
    Path(rest): Path<String>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Result<Json<Value>, ApiError> {
    // A header that is no text is a token that names nobody.
    let turn = headers
        .get(crate::turn_identity::HEADER)
        .map(|token| token.to_str().unwrap_or_default());
    let data = object(&body)?;
    Ok(Json(
        decide(&app, &rest, turn, Some(&principal), &data).await?,
    ))
}

/// Ends a request: the user answers or discards it, the agent takes it back. `rest` is what
/// follows `/decisions/`: the request's id and `/resolve`, `/dismiss` or `/withdraw`.
/// `turn`: the token the caller presents as an agent's turn (`X-Clarp-Turn`, or what the call
/// of a tool carries), where it presents one. The direct HTTP principal is absent when a
/// Host tool calls this internally. Answers the body of the answer.
pub(crate) async fn decide(
    app: &App,
    rest: &str,
    turn: Option<&str>,
    principal: Option<&Principal>,
    data: &Map<String, Value>,
) -> Result<Value, ApiError> {
    let found = rest
        .trim_matches('/')
        .rsplit_once('/')
        .filter(|(_, action)| {
            matches!(
                *action,
                "resolve" | "dismiss" | "withdraw" | "undo" | "match"
            )
        });
    let Some((decision_id, action)) = found else {
        return Err(ApiError::plain(StatusCode::NOT_FOUND, "not found"));
    };
    let decision_id = decision_id.trim_matches('/').to_string();
    let is_agent_token = principal == Some(&Principal::Tools);
    let tool_caller = if is_agent_token {
        let caller = crate::turn_identity::presented(app, turn).await?;
        let who = caller
            .as_ref()
            .map_or("unattributed", |c| c.record.session.as_str());
        eprintln!("clarp-host: agent ({who}) POST /decisions/{decision_id}/{action}");
        caller
    } else {
        None
    };
    if action == "match" {
        return spoken(app, &decision_id, data);
    }
    let mut want = match action {
        "undo" => {
            let expected = whole(data, "expected_revision")?;
            Want::Undo {
                expected_revision: decisions::integer(&expected, "expected_revision", 1)
                    .map_err(conflict)?,
                decision_id: decision_id.clone(),
            }
        }
        "resolve" => {
            let on_behalf = data
                .get("on_behalf_session")
                .filter(|value| !value.is_null());
            let on_behalf_session = match on_behalf.map(Value::as_str) {
                None => None,
                Some(Some(session)) if !session.trim().is_empty() => Some(session.to_string()),
                Some(_) => {
                    let why = "on_behalf_session must be a nonempty session";
                    return Err(refused(StatusCode::BAD_REQUEST, why));
                }
            };
            let choice = data.get("choice").filter(|value| !value.is_null());
            let answer = data.get("answer").filter(|value| !value.is_null());
            if choice.is_some() == answer.is_some() {
                let why = "exactly one of choice or answer is required";
                return Err(refused(StatusCode::BAD_REQUEST, why));
            }
            let choice = match choice.map(|choice| choice.as_str().map(|c| c.trim().to_lowercase()))
            {
                None => None,
                Some(Some(choice)) if matches!(choice.as_str(), "accepted" | "rejected") => {
                    Some(json!(choice))
                }
                Some(_) => return Err(refused(StatusCode::BAD_REQUEST, "invalid decision choice")),
            };
            let expected = whole(data, "expected_revision")?;
            let hold_ms = forms::undo_ms(data.get("undo_ms"))
                .map_err(|why| refused(StatusCode::BAD_REQUEST, why.message))?;
            // The message the answer becomes is spoken only when the app asks for it.
            let synthesize_audio = match data.get("synthesize_audio") {
                None | Some(Value::Null) => false,
                Some(Value::Bool(audio)) => *audio,
                Some(_) => {
                    let why = "synthesize_audio must be a boolean";
                    return Err(refused(StatusCode::BAD_REQUEST, why));
                }
            };
            // Whose turn asks, where one says it is a turn: a token that names nobody is
            // refused, and an agent never answers as the user.
            let caller = match &tool_caller {
                Some(caller) => Some(Arc::clone(caller)),
                None => crate::turn_identity::presented(app, turn).await?,
            };
            if caller.is_some() && on_behalf_session.is_none() {
                let why = "agent resolution requires on_behalf_session";
                return Err(refused(StatusCode::FORBIDDEN, why));
            }
            // In the user's place: those the owner names, the session of the turn that asks, and
            // whether an agent has the session that answers (every agent counts, the janitors
            // and those put away too, as on the Python Host).
            let (designated, verified, known) = match &on_behalf_session {
                None => (Vec::new(), String::new(), false),
                Some(acting) => {
                    let owners = crate::owner::OwnerFile::new(app.config.speech_keys.clone());
                    let designated = owners.read().as_ref().map(crate::owner::on_behalf_sessions);
                    let verified = caller.as_ref().map(|member| member.record.session.clone());
                    let directory = app.fleet.directory();
                    let mut everyone = directory.members.iter().chain(directory.janitors.iter());
                    let known = everyone.any(|member| member.record.session == acting.trim());
                    (
                        designated.unwrap_or_default(),
                        verified.unwrap_or_default(),
                        known,
                    )
                }
            };
            Want::Resolve {
                expected_revision: decisions::integer(&expected, "expected_revision", 1)
                    .map_err(conflict)?,
                decision_id: decision_id.clone(),
                choice,
                answer: answer.cloned(),
                on_behalf_session,
                designated,
                verified,
                known,
                synthesize_audio,
                hold_ms,
            }
        }
        "dismiss" => {
            let expected = whole(data, "expected_revision")?;
            Want::Dismiss {
                expected_revision: decisions::integer(&expected, "expected_revision", 1)
                    .map_err(conflict)?,
                decision_id: decision_id.clone(),
            }
        }
        _ => {
            let session = data.get("session").and_then(Value::as_str);
            let Some(session) = session.filter(|session| !session.trim().is_empty()) else {
                return Err(refused(StatusCode::BAD_REQUEST, "session required"));
            };
            Want::Withdraw {
                decision_id: decision_id.clone(),
                session: session.to_string(),
            }
        }
    };
    let on_behalf = match &want {
        Want::Resolve {
            on_behalf_session, ..
        } => on_behalf_session.clone(),
        _ => None,
    };
    let fleet = Fleet::holding(app, &decision_id);
    let Some(member) = fleet.asker(&decision_id) else {
        return Err(refused(StatusCode::CONFLICT, "decision not found"));
    };
    // Connector decisions take effect immediately, like other Host actions.
    // Resolve by exact ID even after newer cards push this one off the first page.
    let connector = member.agent.view().books.artifacts.of_decision(&decision_id)
        .is_some_and(|card| card.payload.contains_key("oauth_connector"));
    if connector {
        if matches!(want, Want::Undo { .. }) {
            return Err(refused(StatusCode::CONFLICT, "too_late"));
        }
        if let Want::Resolve { hold_ms, .. } = &mut want {
            if !principal.is_some_and(|p| p.connector_owner(app)) || turn.is_some() {
                return Err(refused(StatusCode::FORBIDDEN, "connector approval requires the user"));
            }
            *hold_ms = 0;
        }
    }
    // Authorize the same holder and decision id that the actor will use. A second
    // lookup could apply privacy to a different request or find no holder at all.
    if is_agent_token {
        let reader = match &tool_caller {
            Some(caller) => crate::bound_privacy::Reader::agent(&caller.record),
            None => crate::bound_privacy::Reader::Unknown,
        };
        if !crate::bound_privacy::may_read(&reader, &member.record) {
            return Err(crate::bound_privacy::words_refused(&member.record.persona));
        }
    }
    // The message the answer becomes is spoken only where something on this Host could speak
    // the agent, as a send is (issue 802).
    if let Want::Resolve {
        synthesize_audio, ..
    } = &mut want
        && *synthesize_audio
    {
        *synthesize_audio = app.mouth.can_speak(&member.record).await;
    }
    // A card of the Host's own does what it asked the moment it is answered: there is nothing
    // to hold, and nothing an undo could take back.
    if let Want::Resolve { hold_ms, .. } = &mut want
        && *hold_ms > 0
        && crate::bound_privacy::asks(app, &decision_id).await
    {
        *hold_ms = 0;
    }
    if matches!(want, Want::Undo { .. }) {
        // Too late is a conflict like the others: `{"error": "too_late"}`.
        let done = ask_agent(member, want).await?;
        return Ok(json!({ "artifact": done.artifact, "undone": done.changed }));
    }
    let done = ask_agent(member, want).await?;
    if done.changed {
        push_ended(app, member, &decision_id);
    }
    if action != "resolve" {
        // A card withdrawn or dismissed asks nothing any more: what the Host kept of it goes.
        crate::bound_privacy::let_go(app, &decision_id, done.changed).await;
    } else {
        // A card that asked whether an agent may read a bound agent: a yes lets it in.
        crate::bound_privacy::answered(
            app,
            &decision_id,
            &done.artifact,
            done.changed,
            on_behalf.as_deref(),
        )
        .await;
    }
    Ok(if action == "withdraw" {
        json!({ "artifact": done.artifact, "changed": done.changed })
    } else {
        json!({
            "artifact": done.artifact,
            "changed": done.changed,
            "delivery_pending": done.delivery_pending,
        })
    })
}

/// `POST /decisions/<id>/match` `{text, commands}`: what a spoken answer to the request means.
/// Changes nothing.
pub(super) fn spoken(app: &App, decision_id: &str, data: &Map<String, Value>) -> Result<Value, ApiError> {
    let Some(text) = data.get("text").and_then(Value::as_str) else {
        return Err(refused(StatusCode::BAD_REQUEST, "text must be a string"));
    };
    let commands = clarp_kernel::artifacts::voice_match::Commands::of(data.get("commands"));
    let fleet = Fleet::holding(app, decision_id);
    let decision = fleet.0.iter().find_map(|(_, view)| {
        let artifact = view.books.artifacts.of_decision(decision_id)?;
        artifact.decision.clone()
    });
    let Some(decision) = decision else {
        return Err(refused(StatusCode::CONFLICT, "decision not found"));
    };
    Ok(clarp_kernel::artifacts::voice_match::voice_match(
        &decision, text, &commands,
    ))
}

pub(super) async fn attention(State(app): State<App>, Query(query): Params) -> Json<Value> {
    let is = |key: &str, value: &str| query.get(key).is_some_and(|given| given == value);
    Json(inbox(
        &app,
        is("decision_format", "2"),
        is("include_archived", "1"),
    ))
}

/// `GET /attention/inbox?limit=&cursor=&representation=`: a page of Updates, what agents
/// made that their user may want to look at. A cursor of a list that has changed since is
/// answered 409: the client begins again.
pub(super) async fn updates_page(
    State(app): State<App>,
    Extension(principal): Extension<Principal>,
    Query(query): Params,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    let wrong = || refused(StatusCode::BAD_REQUEST, "invalid attention query");
    let limit = query
        .get("limit")
        .map_or(Ok(100), |given| given.trim().parse::<i64>());
    let limit = limit.map_err(|_| wrong())?;
    let cursor = query.get("cursor").map_or("", String::as_str);
    let representation = representation(&query).map_err(|_| wrong())?;
    let capable = render_spec::capable(&app, &headers);
    let limited = matches!(
        principal,
        Principal::Device {
            scope: Scope::Limited,
            ..
        }
    );
    let owner_reader = crate::edge::is_owner_reader(&principal, &headers);
    let now_ms = app.clock.now_ms();
    let cache_state = if owner_reader {
        let directory = app.fleet.directory();
        let key = InboxCacheKey {
            limited,
            capable,
            representation: representation.to_owned(),
            limit,
            cursor: cursor.to_owned(),
        };
        Some((directory, key))
    } else {
        None
    };
    if let Some((directory, key)) = &cache_state {
        enum Hit {
            NotModified(String),
            Body(String, crate::tagged::ExactDigest, axum::body::Bytes),
        }
        let hit = {
            let entries = app
                .library_cache
                .inbox
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            entries.iter().find_map(|entry| {
                if entry.key != *key
                    || !weak_arc_eq(&entry.directory, directory)
                    || !books_match(&entry.books, directory)
                    || now_ms < entry.cached_at_ms
                    || now_ms - entry.cached_at_ms >= entry.etag_ttl_ms
                {
                    return None;
                }
                if crate::edge::if_none_match_hits(&headers, &entry.etag) {
                    return Some(Hit::NotModified(entry.etag.clone()));
                }
                if now_ms - entry.cached_at_ms < entry.ttl_ms {
                    return Some(Hit::Body(
                        entry.etag.clone(),
                        entry.exact_digest,
                        entry.body.clone(),
                    ));
                }
                None
            })
        };
        if let Some(hit) = hit {
            return match hit {
                Hit::NotModified(etag) => Ok(crate::tagged::not_modified(&etag)),
                Hit::Body(etag, exact_digest, body) => {
                    Ok(cached_library_response(Some(&etag), exact_digest, body))
                }
            };
        }
    }
    let (fleet, miss_books) = if let Some((directory, _)) = &cache_state {
        let (fleet, books) = Fleet::with_books(directory);
        (fleet, Some(books))
    } else {
        (Fleet::of(&app), None)
    };
    let page = select_inbox_page(&fleet, limit, cursor, now_ms).map_err(|err| match err {
        InboxCursorError::Stale => refused(StatusCode::CONFLICT, updates::STALE),
        InboxCursorError::Invalid => wrong(),
    })?;
    drop(fleet);
    let selected = load_pages_for_selected(&app, page.items, representation, false).await;
    let ttl = library_ttl_for_selected(&selected, now_ms);
    let estimated = estimate_selected_json_bytes(&selected, representation);
    let representation_owned = representation.to_owned();
    let next_cursor = page.next_cursor;
    let snapshot_revision = page.snapshot_revision;
    let total = page.total;
    if let (Some((directory, key)), Some(books)) = (cache_state, miss_books) {
        let built = crate::packed::run_heavy(move || {
            let envelope = WireInboxEnvelope {
                artifacts: WireArtifactSlice {
                    items: &selected,
                    now_ms,
                    representation: &representation_owned,
                    full: false,
                    capable,
                },
                next_cursor: next_cursor.as_deref(),
                snapshot_revision: &snapshot_revision,
                total,
                index_version: updates::INDEX_VERSION,
            };
            let mut serialized = Vec::with_capacity(estimated);
            serde_json::to_writer(&mut serialized, &envelope).ok()?;
            drop(selected);
            if serialized.capacity() > serialized.len() + serialized.len() / 8 {
                serialized.shrink_to_fit();
            }
            let caller = crate::tagged::Caller {
                reader: crate::bound_privacy::Reader::Owner,
                limited,
            };
            let (etag, exact_digest) =
                crate::tagged::tag_and_exact_ignoring_clock(&caller, &serialized);
            Some((axum::body::Bytes::from(serialized), etag, exact_digest))
        })
        .await
        .flatten();
        if let Some((bytes, etag, exact_digest)) = built {
            if ttl.etag_ms > 0 && bytes.len() <= LIBRARY_CACHE_MAX_BYTES {
                let mut entries = app
                    .library_cache
                    .inbox
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                entries.retain(|entry| entry.key != key);
                evict_library_vec(&mut entries, bytes.len(), |entry| entry.body.len());
                entries.push(CachedInboxEntry {
                    key,
                    directory: Arc::downgrade(&directory),
                    books,
                    etag: etag.clone(),
                    exact_digest,
                    body: bytes.clone(),
                    cached_at_ms: now_ms,
                    ttl_ms: ttl.body_ms,
                    etag_ttl_ms: ttl.etag_ms,
                });
            }
            if crate::edge::if_none_match_hits(&headers, &etag) {
                return Ok(crate::tagged::not_modified(&etag));
            }
            return Ok(cached_library_response(Some(&etag), exact_digest, bytes));
        }
        return Err(refused(
            StatusCode::INTERNAL_SERVER_ERROR,
            "failed to serialize attention inbox",
        ));
    }
    let bytes = crate::packed::run_heavy(move || {
        let envelope = WireInboxEnvelope {
            artifacts: WireArtifactSlice {
                items: &selected,
                now_ms,
                representation: &representation_owned,
                full: false,
                capable,
            },
            next_cursor: next_cursor.as_deref(),
            snapshot_revision: &snapshot_revision,
            total,
            index_version: updates::INDEX_VERSION,
        };
        let mut serialized = Vec::with_capacity(estimated);
        serde_json::to_writer(&mut serialized, &envelope).ok()?;
        drop(selected);
        if serialized.capacity() > serialized.len() + serialized.len() / 8 {
            serialized.shrink_to_fit();
        }
        Some(axum::body::Bytes::from(serialized))
    })
    .await
    .flatten()
    .ok_or_else(|| {
        refused(
            StatusCode::INTERNAL_SERVER_ERROR,
            "failed to serialize attention inbox",
        )
    })?;
    Ok(Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "application/json")
        .body(axum::body::Body::from(bytes))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response()))
}

