//! Send execution (`send_as`/`send_as_with`), stop, slot repair, and agent selection.

use super::*;

pub(in crate::edge) async fn send_as(
    app: &App,
    request: SendRequest,
    own: bool,
    binding: Option<(&str, &str, u64)>,
    made: &crate::coordination::Made,
    recipient: Option<&mut String>,
) -> Result<SendResponse, ApiError> {
    send_as_with(app, request, own, binding, made, recipient, false).await
}

pub(in crate::edge) async fn send_as_with(
    app: &App,
    request: SendRequest,
    own: bool,
    binding: Option<(&str, &str, u64)>,
    made: &crate::coordination::Made,
    recipient: Option<&mut String>,
    allow_oracle_internal: bool,
) -> Result<SendResponse, ApiError> {
    // What the Python Host refuses a send with, in its order and its words (plain text).
    let text = python::strip(&request.text).to_string();
    if text.is_empty() {
        return Err(ApiError::plain(StatusCode::BAD_REQUEST, "empty text"));
    }
    // What the owner's send does while the agent works (feature `send_while_busy`); only the
    // owner's own send said to the agent acts on it, which the agent's thread decides.
    let while_busy = match request.while_busy.as_deref().map(python::strip) {
        None => crate::agent::Busy::Unasked,
        Some(word) => match clarp_kernel::while_busy::WhileBusy::named(word) {
            Some(asked) => crate::agent::Busy::Asked(asked),
            None => {
                return Err(ApiError::plain(
                    StatusCode::BAD_REQUEST,
                    clarp_kernel::while_busy::NOT_A_VALUE,
                ));
            }
        },
    };
    // The trace it travels under: the one it names, or one of the Host's.
    let trace_id = match request.trace_id.as_deref().map(python::strip) {
        Some(named) if !named.is_empty() => named.to_string(),
        _ => ids::hex(8),
    };
    // Whom it is for. What was typed, or dictated for the agent that is open, is for the
    // agent it names. What was dictated hands-free is for the agent whose name it begins
    // with, and without a name it stays with the agent that is open (`addressed`).
    let asked = match python::strip(&request.session) {
        "" => addressed::DEFAULT_SESSION,
        asked => asked,
    };
    let forced = request.force_session == Some(true) || request.hands_free != Some(true);
    let (member, text, chosen) = if forced {
        let found = app.member(asked).or_else(|| {
            allow_oracle_internal
                .then(|| app.oracle_internal_named(asked))
                .flatten()
        });
        let Some(member) = found else {
            return Err(ApiError::plain(
                StatusCode::NOT_FOUND,
                "unknown forced agent",
            ));
        };
        (member, text, true)
    } else if request.orchestrator_fallback == Some(true) {
        // The app could not tell whom it is for and asks the router of spoken messages. This
        // Host has none: the answer of a Python Host whose router is off, which is how it
        // comes. Nothing is sent, and the app asks its user.
        return Ok(SendResponse {
            ok: true,
            trace_id,
            orchestrator: Some(
                json!({ "action": "disabled", "decision_id": null, "decision": null }),
            ),
            ..SendResponse::default()
        });
    } else {
        let directory = app.fleet.directory();
        let agents: Vec<(&str, &str)> = directory
            .members
            .iter()
            .map(|member| {
                (
                    member.record.session.as_str(),
                    member.record.persona.as_str(),
                )
            })
            .collect();
        let open = directory
            .focus
            .as_deref()
            .and_then(|open| directory.by_id(open))
            .map_or("", |member| member.record.session.as_str());
        let target = addressed::target(&text, (asked, open, addressed::DEFAULT_SESSION), &agents);
        let Some(member) = directory.by_session(&target.session).cloned() else {
            return Err(ApiError::plain(StatusCode::NOT_FOUND, "unknown agent"));
        };
        (member, target.text, target.by_name)
    };
    if let Some(recipient) = recipient {
        recipient.clone_from(&member.record.agent_id);
    }
    member.agent.accepting_work()?;
    member.agent.require_here()?;
    // Refuse an obsolete selection before accepting text. Launch checks again for
    // work already in the queue when a grant or profile is withdrawn.
    crate::config::EffectiveGateway::for_app(app)
        .selection(&member.record.backend, &member.record.model)
        .map_err(|code| ApiError::new(StatusCode::FORBIDDEN, code))?;
    // A tool that takes its message on its command line takes no more than fits there:
    // refused before anything is kept, in the Python Host's words.
    let tool = clarp_backend::by_id(&member.record.backend);
    if let Some(most) = tool.and_then(|tool| tool.message_most())
        && text.len() > most
    {
        let why = format!(
            "This message is {} KiB, more than the {} KiB this agent can take in one \
             message. Shorten it or split it into several messages.",
            text.len() / 1024,
            most / 1024
        );
        return Err(ApiError::plain(StatusCode::PAYLOAD_TOO_LARGE, why));
    }
    // Who it comes from. A sender named in the body is a claim. It supplies the message's
    // sender, while a user or Oracle origin still governs the coordination audience (PR 482).
    // Without a sender, use the origin the client names if it is allowed, or the user.
    // Only the Host can stamp an origin such as a janitor or a leader's tick.
    //
    // Who made it decides too (the Python Host's `SendRequest.from_payload`, its PR 482): a
    // send made from another agent's own turn (the token it presents) is that agent's, its
    // sender where it names none, and never the user's word; a turn of one agent may not name
    // another as its sender; a peer Host forwards only its agents' messages; and an agent
    // waking itself from its own turn is automation.
    let (caller, caller_session) = made.turn.clone().unwrap_or_default();
    let known_sender = sender_known(app, request.sender.as_ref());
    let provided = sender_named(request.sender.as_ref())
        .map(python::strip)
        .filter(|name| !name.is_empty());
    let foreign = made.internal_sender.or_else(|| {
        provided.filter(|_| {
            made.owner_token && made.turn.is_none() && !made.peer && known_sender.is_empty()
        })
    });
    let principal_sender = if made.internal_sender.is_some() {
        ""
    } else {
        &known_sender
    };
    let mut principal = coordination::principal(
        &member.record.agent_id,
        principal_sender,
        &caller,
        caller_session.as_deref(),
    )
    .map_err(crate::coordination::refused)?;
    let mut claimed = request.sender.as_ref();
    if caller_session.is_some() && known_sender.is_empty() && provided.is_some() {
        // A foreign label cannot stand in for a local agent with a verified turn.
        claimed = None;
        principal.sender_agent_id.clone_from(&caller);
    }
    let sender = if let Some(name) = foreign {
        Some(Sender {
            agent_id: String::new(),
            name: name.to_owned(),
            session: name.to_owned(),
        })
    } else {
        sender(app, claimed).or_else(|| {
            (!principal.sender_agent_id.is_empty())
                .then(|| sender_by_id(app, &principal.sender_agent_id))
                .flatten()
        })
    };
    // From an agent bound to a model provider of its own, to an agent that may not read it:
    // that a message came, and not what it says (`bound_privacy`).
    let withheld = sender
        .as_ref()
        .filter(|sender| !sender.agent_id.is_empty())
        .and_then(|sender| {
            let directory = app.fleet.directory();
            let from = directory.by_id(&sender.agent_id)?;
            crate::bound_privacy::withheld_message(&from.record, &member.record)
        });
    let words_withheld = withheld.is_some();
    let text = withheld.unwrap_or(text);
    if let Some(sender) = &sender
        && app
            .fleet
            .delegation_view
            .has_principal(&member.record.agent_id)
    {
        let delegation = app
            .fleet
            .goal_delegation(crate::fleet::delegations::Request::Current(
                member.record.agent_id.clone(),
            ))
            .await?;
        if delegation["delegate_agent_id"].as_str() == Some(sender.agent_id.as_str()) {
            return Err(ApiError::plain(
                StatusCode::FORBIDDEN,
                "a bookkeeping delegate does not message its principal",
            ));
        }
    }
    let from_agent = || Origin::Agent {
        agent_id: sender
            .as_ref()
            .map(|sender| sender.agent_id.clone())
            .unwrap_or_default(),
    };
    use clarp_kernel::teams::runtime::{self as team, LEADER_TICK};
    let named = if own && request.origin.as_deref() == Some(LEADER_TICK) {
        if !app
            .teams
            .read(|teams, _| team::nudge_allowed(teams, &member.record.agent_id))
        {
            return Err(ApiError::plain(StatusCode::CONFLICT, team::NUDGE_DISABLED));
        }
        LEADER_TICK.to_owned()
    } else if foreign.is_some() {
        "agent".to_owned()
    } else {
        coordination::origin(request.origin.as_deref(), &principal, made.peer)
    };
    // The local prompt tool and scheduler mark their housekeeping before it gets here.
    // A shared origin name or sender identity alone does not identify a reminder.
    let coordination = (coordination::is_coordination(
        &member.record.agent_id,
        Some(&named),
        Some(&principal.sender_agent_id),
    ) || made.housekeeping)
        .then(|| principal.sender_agent_id.clone());
    if named == "heartbeat" && app.config.heartbeats_disabled {
        // A Host whose heartbeats are off takes none from outside either: the Python Host's
        // words for it.
        return Err(ApiError::plain(
            StatusCode::CONFLICT,
            "Heartbeats are disabled on this Host",
        ));
    }
    let origin = match (sender.is_some(), named.as_str()) {
        (true, _) | (false, "agent") => from_agent(),
        (false, "oracle" | "schedule" | "automation" | "watcher" | "heartbeat" | LEADER_TICK) => {
            Origin::Trigger {
                name: named.clone(),
            }
        }
        (false, _) => Origin::User,
    };
    // A person's words in a call are speech, answered aloud unless the app says otherwise:
    // its greeting, and what it sends with the call's id.
    let in_a_call = binding.is_some()
        || request
            .call_id
            .as_deref()
            .is_some_and(|call| !python::strip(call).is_empty());
    let spoken_unasked = in_a_call && origin == Origin::User;
    // Only a person moves the focus: the user, and the Oracle acting on what the user said
    // (the Python Host's `origins.FOCUS_ORIGINS`).
    let by_a_person = origin.is_user_send();
    // A message to an agent that is busy waits its turn, as on the Python Host, in the queue,
    // and enters the conversation when its turn starts, whoever sent it (issue 491). What
    // differs is what is told of it. A plain message was said: it keeps its delivery receipt
    // while it waits. One sent with `queue_if_busy` was left for later: it goes through the
    // queue even when nothing is in its way, and when it does not come from a person, a Stop
    // holds it. A person's plain message never waits behind a turn that is not a person's:
    // the agent steers it into that turn where its tool takes it now, else admits it direct
    // and that turn makes way (issue 839, `Agent::owner_goes_first`, `Actor::can_steer`).
    // A message from another agent of this Host never takes a running turn's place either:
    // it waits behind it like one left for later, and a Stop that came before does not hold
    // it (the Python Host's rule for a peer's message; one that asks to wait keeps its own).
    let from_peer =
        foreign.is_some() || matches!(&origin, Origin::Agent { agent_id } if !agent_id.is_empty());
    let admission = match (request.queue_if_busy.unwrap_or(false), by_a_person) {
        (false, _) if from_peer => Admission::Later,
        (false, _) => Admission::Queue,
        (true, true) => Admission::Later,
        (true, false) => Admission::Background,
    };
    // The id the app minted for it; where it minted none, its trace is its id, as on the
    // Python Host. It is filed under that id as it is where the id has the mark of a
    // message, as the phone's ids have, and with the mark before it otherwise.
    let minted = request.client_msg_id.as_deref().map(python::strip);
    let minted = minted.filter(|minted| !minted.is_empty());
    let (id, marked) = Message::filed(minted.unwrap_or(&trace_id));
    // The app names the sessions whose agents said something its user has not heard (the
    // first 64 names of a list; anything else names none).
    let unheard = match &request.unheard_audio_sessions {
        Some(Value::Array(sessions)) => {
            let named = sessions.iter().take(64).filter_map(Value::as_str);
            named
                .map(python::strip)
                .any(|session| session == member.record.session)
        }
        _ => false,
    };
    // Answered aloud only when the app asks for it: it does when its user has voice on. A send
    // that says nothing is answered in text, whoever sent it, but for a person's words in a
    // call. And never where nothing on this Host could speak the agent: such a turn is not
    // framed as spoken, and its reply is not reported as not spoken (issue 802); the agent's
    // profile says once that speech is not set up.
    let wants_speak = request.synthesize_audio.unwrap_or(spoken_unasked);
    if wants_speak && made.restricted_speech && app.mouth.uses_managed(&member.record).await {
        return Err(ApiError::new(
            StatusCode::FORBIDDEN,
            "full device bearer required",
        ));
    }
    let (speak, call_header, (), user_word) = tokio::join!(
        async { wants_speak && app.mouth.can_speak(&member.record).await },
        app.calls.header(app, &member.record.session),
        async {
            if by_a_person && !member.record.is_oracle_internal {
                // The herald follows the owner's attention. A message from an agent or an
                // automation cannot move it away from the chat or call the owner is using.
                app.mouth.sent(&member.record.session).await;
            }
        },
        crate::coordination::front_desk_word(app, made),
    );
    let text_chat =
        made.text_chat && origin == Origin::User && coordination.is_none() && !in_a_call && !own;
    let voice_call = made.voice_call.clone().filter(|call| {
        by_a_person
            && coordination.is_none()
            && binding.is_none()
            && request.call_id.as_deref().map(python::strip) == Some(call.as_str())
    });
    let message = Message {
        managed_model: None,
        sent_at_ms: None,
        id,
        marked,
        unminted: own,
        text,
        origin,
        trace_id: Some(trace_id.clone()),
        sender,
        client: request.client.as_deref().and_then(client_name),
        speak,
        text_chat,
        unheard,
        // An agent the user spoke to in a call, not long ago, is told who else is in the
        // call and what was said since it last spoke.
        call: Some(call_header).filter(|header| !header.is_empty()),
        voice_call,
        intention: None,
    };
    let writer = match &message.origin {
        Origin::Agent { agent_id } if !agent_id.is_empty() => Some(agent_id.clone()),
        _ => None,
    };
    let guard = if binding.is_some() {
        Some(app.mouth.binding_admission.write().await)
    } else {
        None
    };
    let proof = binding
        .map(|(ring, _, epoch)| json!({"ring_id":ring,"kind":"greeting_reply","epoch":epoch}));
    // A plain send of the owner's in a chat, to an agent that is still being opened, is kept on
    // disk and answered at once; the agent takes it when it is open (issue 935).
    let plain = binding.is_none()
        && !in_a_call
        && !own
        && message.origin == Origin::User
        && coordination.is_none()
        && made.turn.is_none()
        && !made.peer
        && !made.housekeeping
        && !user_word;
    if plain
        && guard.is_none()
        && member.agent.view().broken.as_deref() == Some(crate::agent::OPENING)
    {
        let accepted = crate::accepted::Accepted {
            agent_id: member.record.agent_id.clone(),
            message: message.clone(),
            admission,
            while_busy: request
                .while_busy
                .as_deref()
                .map(|word| python::strip(word).to_string()),
            trace_named: made.trace_named,
            at_ms: app.clock.now_ms(),
        };
        let early = match member.agent.keep_while_opening(accepted).await.transpose() {
            Ok(Some(crate::agent::Early::Unkept(why))) => {
                eprintln!(
                    "clarp-host: send {} for agent {} goes to its mailbox: {why}",
                    crate::accepted::mark(&message.id),
                    member.record.session
                );
                None
            }
            Ok(early) => early,
            Err(why) => return Err(why.into()),
        };
        if let Some(early) = early {
            let kept = match early {
                crate::agent::Early::TraceTaken => {
                    return Err(ApiError::new(
                        StatusCode::CONFLICT,
                        clarp_actor::TRACE_TAKEN,
                    ));
                }
                crate::agent::Early::Had => None,
                crate::agent::Early::Unkept(_) => None,
                crate::agent::Early::Kept(kept) => Some(*kept),
            };
            let at = crate::accepted::mark(&message.id);
            match &kept {
                Some(early) => eprintln!(
                    "clarp-host: send {at} kept for agent {} while it is opened ({} ahead, again {}, \
                     queued {})",
                    member.record.session, early.kept.ahead, early.kept.again, early.queued
                ),
                None => eprintln!(
                    "clarp-host: send {at} for agent {} while it is opened: its log has it",
                    member.record.session
                ),
            }
            // The focus is the fleet's to keep: written beside the answer, never before it.
            if by_a_person && chosen {
                let (app, session) = (app.clone(), member.record.session.clone());
                tokio::spawn(async move {
                    if let Err(why) = app.fleet.open(session).await {
                        app.fleet.unkept("focus", &why.0);
                    }
                });
            }
            // One the log had already stands where it stands: nothing is told of it.
            let Some(early) = kept else {
                return Ok(SendResponse {
                    ok: true,
                    session: member.record.session.clone(),
                    dispatch: member.record.backend.clone(),
                    trace_id,
                    queued: Some(false),
                    queue_depth: Some(0),
                    queue_revision: Some(0),
                    ..SendResponse::default()
                });
            };
            // Where it stands and what is told of it, as the glance it was checked against has
            // the agent (never a view read after it), told while the agent's route is still
            // held: the agent takes nothing kept before this word is out, so its own word of
            // the send (its start, its row) comes after this one.
            let crate::agent::KeptEarly {
                kept,
                status,
                queued,
                route,
            } = early;
            let depth = status.listed_queue_depth + kept.ahead + 1;
            if !kept.again {
                let now = app.clock.now_ms();
                if queued {
                    // It waits: those who watch see it join the queue, as a waiting send does.
                    let mut told = wire::queue_joined(
                        &member.record,
                        &status,
                        wire::QueueIdentity {
                            client_id: message.told_id(),
                            origin: &message.origin,
                            sender_agent_id: None,
                            sender_name: None,
                        },
                        false,
                    );
                    told["queue_depth"] = json!(depth);
                    app.hub.publish(told, now);
                } else {
                    // Its row is the newest of the conversation now (`with_kept`).
                    let mut told = wire::transcript_updated(&member.record, &status);
                    told["head_revision"] = json!(status.head_revision + 1);
                    app.hub.publish(told, now);
                }
            }
            drop(route);
            return Ok(SendResponse {
                ok: true,
                session: member.record.session.clone(),
                dispatch: member.record.backend.clone(),
                trace_id,
                queued: Some(queued),
                queue_depth: Some(if queued { depth as u64 } else { 0 }),
                queue_revision: Some(if queued { status.queue_revision } else { 0 }),
                ..SendResponse::default()
            });
        }
    }
    let marks = clarp_actor::Marks {
        coordination,
        trace_named: made.trace_named,
        user_word,
        wait_for_turn: false,
    };
    let sent = match member
        .agent
        .send_while_busy(message, admission, proof, marks, while_busy)
        .await
    {
        Ok(Ok(sent)) => sent,
        // A trace another message of the agent has: no caller attaches its words, and the
        // mark with them, to that message's turn.
        Ok(Err(clarp_actor::TraceTaken)) => {
            drop(guard);
            return Err(ApiError::new(
                StatusCode::CONFLICT,
                clarp_actor::TRACE_TAKEN,
            ));
        }
        Err(why) => {
            drop(guard);
            return Err(why.into());
        }
    };
    if let (Some((ring, id, epoch)), Some(turn)) = (binding, sent.turn) {
        app.calls
            .bind_clip(
                app,
                ring,
                &member.record.agent_id,
                clarp_kernel::rings::binding::Binding {
                    turn_id: turn.0,
                    kind: clarp_kernel::rings::binding::Kind::GreetingReply,
                    admission_id: id.into(),
                    epoch,
                },
            )
            .await?;
    }
    if sent.duplicate
        && let Some((ring, id, _)) = binding
    {
        app.calls
            .recover_clip(
                app,
                &member,
                ring,
                clarp_kernel::rings::binding::Kind::GreetingReply,
                id,
            )
            .await?;
    }
    drop(guard);
    if let Some(writer) = writer {
        // A helper that writes to the agent that made it has reported, and one that is
        // written to by it has more work.
        app.fleet
            .noted(writer, member.record.agent_id.clone())
            .await?;
    }
    if by_a_person
        && chosen
        && !member.record.is_oracle_internal
        && app.fleet.directory().focus.as_deref() != Some(member.record.agent_id.as_str())
    {
        // Writing to an agent makes it the open one, without a word about it: an agent a
        // message names, by its session or at its beginning. A message that only stayed
        // with the agent that was open opens nothing; skip the fleet actor hop when already open.
        if let Err(why) = app.fleet.open(member.record.session.clone()).await {
            app.fleet.unkept("focus", &why.0);
        }
    }
    Ok(SendResponse {
        ok: true,
        session: member.record.session.clone(),
        dispatch: member.record.backend.clone(),
        trace_id,
        queued: Some(sent.queued),
        // Where the queue stands with this message in it. A message that did not have to
        // wait says nothing about the queue: the Python Host answers zeros, and so does this.
        queue_depth: Some(if sent.queued {
            sent.queue.listed as u64
        } else {
            0
        }),
        queue_revision: Some(if sent.queued { sent.queue.revision } else { 0 }),
        words_withheld: words_withheld.then_some(true),
        while_busy: sent.while_busy.map(|done| done.done.name().to_owned()),
        fallback: sent.while_busy.and_then(|done| {
            let (from, reason) = done.fallback?;
            Some(clarp_protocol::responses::WhileBusyFallback {
                from: from.name().to_owned(),
                to: done.done.name().to_owned(),
                reason: reason.name().to_owned(),
                text: done.text()?.to_owned(),
            })
        }),
        ..SendResponse::default()
    })
}

pub(in crate::edge) async fn stop(
    State(app): State<App>,
    Extension(principal): Extension<Principal>,
    headers: HeaderMap,
    Json(request): Json<StopRequest>,
) -> Result<Json<StopResponse>, ApiError> {
    let by = crate::controls::control_of(
        &app,
        (&principal).into(),
        turn_of(&headers),
        request.actor.as_ref(),
        request.reason.as_ref(),
    )
    .await?;
    let main = request.target.as_deref().map(str::trim) == Some("main");
    Ok(Json(
        crate::controls::stop(&app, &request.session, by, main).await?,
    ))
}

/// The token of the turn a request says it comes from (`X-Clarp-Turn`), where it says so. A
/// header that is no text is a token of nobody.
pub(crate) fn turn_of(headers: &HeaderMap) -> Option<&str> {
    let token = headers.get(crate::turn_identity::HEADER);
    token.map(|token| token.to_str().unwrap_or_default())
}

/// `POST /repair-slot {session, reason, actor?}` (`controls::repair`).
pub(in crate::edge) async fn repair_slot(
    State(app): State<App>,
    Extension(principal): Extension<Principal>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Result<Json<Value>, ApiError> {
    let Ok(Value::Object(data)) = serde_json::from_slice::<Value>(&body) else {
        return Err(ApiError::new(StatusCode::BAD_REQUEST, "bad json"));
    };
    let repaired =
        crate::controls::repair(&app, &data, (&principal).into(), turn_of(&headers)).await?;
    Ok(Json(repaired))
}

pub(in crate::edge) async fn select(
    State(app): State<App>,
    Extension(principal): Extension<Principal>,
    body: axum::body::Bytes,
) -> Result<Json<SelectResponse>, ApiError> {
    let data = crate::personas::object(&body)?;
    let session = body_text(&data, "session")?;
    if session.is_empty()
        || !session
            .chars()
            .all(|c| c.is_alphanumeric() || matches!(c, '.' | '_' | '-'))
    {
        return Err(ApiError::new(StatusCode::BAD_REQUEST, "bad session name"));
    }
    match app.fleet.select(session.to_owned()).await? {
        Some(record) => {
            // The chat this client opened, for what it records next.
            opened_by(&app, &principal, session).await;
            // The user turned to this agent: what the herald held of it is played.
            app.mouth.opened(&record.session).await;
            Ok(Json(SelectResponse {
                ok: true,
                session: record.session,
            }))
        }
        None => Err(ApiError::new(StatusCode::NOT_FOUND, "no such session")),
    }
}
