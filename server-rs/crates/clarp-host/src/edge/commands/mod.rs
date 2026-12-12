//! The commands of a chat: `/send`, `/stop`, `/select` and the others an app asks of an agent
//! a person speaks to.

mod dispatch;

pub(super) use dispatch::{repair_slot, select, send_as, send_as_with, stop};
pub(crate) use dispatch::turn_of;

use super::*;

/// The short name an app gives itself on a send (`desktop`), when it is one: lower case
/// letters, digits and hyphens, at most 32.
pub(super) fn client_name(given: &str) -> Option<String> {
    let name = given.trim().to_lowercase();
    let plain = |c: char| c.is_ascii_lowercase() || c.is_ascii_digit();
    let fits = name.chars().count() <= 32
        && name.chars().next().is_some_and(plain)
        && name.chars().all(|c| plain(c) || c == '-');
    fits.then_some(name)
}

/// The name of the sender a message names: its session or id.
pub(super) fn sender_named(named: Option<&Value>) -> Option<&str> {
    match named? {
        Value::String(name) => Some(name.as_str()),
        Value::Object(fields) => fields
            .get("session")
            .or_else(|| fields.get("agent_id"))
            .and_then(Value::as_str),
        _ => None,
    }
}

/// The id of the sender a message names, when it is an agent of this Host (or a janitor);
/// empty otherwise: an agent of another Host, or none.
pub(super) fn sender_known(app: &App, named: Option<&Value>) -> String {
    let Some(name) = sender_named(named).map(python::strip) else {
        return String::new();
    };
    let directory = app.fleet.directory();
    directory
        .anyone(name)
        .map(|member| member.record.agent_id.clone())
        .unwrap_or_default()
}

/// The agent of this Host with this id, as the sender of a message.
pub(super) fn sender_by_id(app: &App, agent_id: &str) -> Option<Sender> {
    let directory = app.fleet.directory();
    let mut everyone = directory.members.iter().chain(directory.janitors.iter());
    let member = everyone.find(|member| member.record.agent_id == agent_id)?;
    Some(Sender {
        agent_id: member.record.agent_id.clone(),
        name: member.record.persona.clone(),
        session: member.record.session.clone(),
    })
}

/// Who wrote a message that says it comes from another agent.
pub(crate) fn sender(app: &App, named: Option<&Value>) -> Option<Sender> {
    let directory = app.fleet.directory();
    let name = python::strip(sender_named(named)?);
    if name.is_empty() {
        return None;
    }
    // An agent of the roster, or a janitor: a janitor's own turn may write to an agent.
    let known = directory.anyone(name);
    Some(match known {
        Some(member) => Sender {
            agent_id: member.record.agent_id.clone(),
            name: member.record.persona.clone(),
            session: member.record.session.clone(),
        },
        // An agent of another Host: all that is known of it is the name it gave.
        None => Sender {
            agent_id: name.to_string(),
            name: String::new(),
            session: name.to_string(),
        },
    })
}

pub(super) async fn send(
    State(app): State<App>,
    Extension(principal): Extension<Principal>,
    Extension(presented): Extension<Presented>,
    headers: HeaderMap,
    Json(request): Json<SendRequest>,
) -> Response {
    let mut made = match made_by(&app, &principal, presented, &headers, &request).await {
        Ok(made) => made,
        Err(why) => return why.into_response(),
    };
    let user_send = !made.peer
        && made.turn.is_none()
        && sender_named(request.sender.as_ref()).is_none_or(|name| python::strip(name).is_empty())
        && coordination::origin(
            request.origin.as_deref(),
            &coordination::Principal::default(),
            false,
        ) == "user";
    made.text_chat = user_send
        && !principal.is_agent_request(&headers)
        && crate::text_turn_ack::is_text(&request);
    let mut agent_id = String::new();
    if user_send {
        let asked = python::strip(&request.session);
        let asked = if asked.is_empty() {
            addressed::DEFAULT_SESSION
        } else {
            asked
        };
        if let Some(member) = app.member(asked) {
            agent_id.clone_from(&member.record.agent_id);
        }
    }
    let response = sent_from(
        &app,
        &principal,
        request,
        &made,
        user_send.then_some(&mut agent_id),
    )
    .await;
    if user_send && response.status().is_client_error() {
        app.experience.refused(&agent_id, app.clock.now_ms());
    }
    response
}

/// Who made a send beyond what its body says: the turn whose token it presents, a peer Host
/// that names itself, and whether it named its trace (the Python Host's PR 482).
pub(super) async fn made_by(
    app: &App,
    principal: &Principal,
    presented: Presented,
    headers: &HeaderMap,
    request: &SendRequest,
) -> Result<crate::coordination::Made, ApiError> {
    let named = request.trace_id.as_deref().map(python::strip);
    let trace_named = named.is_some_and(|trace| !trace.is_empty());
    let agent = *principal == Principal::Tools;
    let peer = !agent && crate::coordination::from_a_peer(headers);
    let owner_token = has_owner_token(app, principal);
    let mut made =
        crate::coordination::made(app, turn_of(headers), peer, trace_named, owner_token).await?;
    made.restricted_speech = !crate::voice::central::allowed(principal, presented, headers);
    if agent && !matches!(made.turn, Some((_, Some(_)))) {
        eprintln!(
            "clarp-host: unattributed agent send to {:?} (sender={:?})",
            request.session, request.sender
        );
    }
    Ok(made)
}

/// `POST /orchestrator/route-delegation`: a message the app could not tell the agent of. It
/// is a send that asks the router of spoken messages.
pub(super) async fn route_delegation(
    State(app): State<App>,
    Extension(principal): Extension<Principal>,
    Extension(presented): Extension<Presented>,
    headers: HeaderMap,
    Json(mut request): Json<SendRequest>,
) -> Response {
    request.orchestrator_fallback = Some(true);
    let made = match made_by(&app, &principal, presented, &headers, &request).await {
        Ok(made) => made,
        Err(why) => return why.into_response(),
    };
    sent_from(&app, &principal, request, &made, None).await
}

/// A message from an app: one that carries its call goes to the agent of the call that can
/// take speech, whoever it names; then it is a message like any other.
pub(super) async fn sent_from(
    app: &App,
    principal: &Principal,
    mut request: SendRequest,
    made: &crate::coordination::Made,
    mut recipient: Option<&mut String>,
) -> Response {
    let voice = crate::voice_timeline::Sent::read(&request);
    let call_id: String = python::strip(request.call_id.as_deref().unwrap_or(""))
        .chars()
        .take(64)
        .collect();
    // `/send` passes the start's door once its own agent is open (`crate::start`). One that
    // belongs to a call asks the calls themselves, which a start recovers last: it waits until
    // they are recovered, and never sees a call half put back (issue 935).
    if !call_id.is_empty() || request.call_opening.is_some() {
        app.start.reached(crate::start::Stage::Started).await;
    }
    if let Some(opening) = request.call_opening.take()
        && !python::strip(&request.text).is_empty()
    {
        if !opening["token"].is_string() || call_id.is_empty() {
            return ApiError::new(StatusCode::BAD_REQUEST, "bad call_opening").into_response();
        }
        let owner = match crate::calls::caller(principal) {
            Ok(owner) => owner,
            Err(why) => return why.into_response(),
        };
        let trace = request
            .trace_id
            .as_deref()
            .map(python::strip)
            .filter(|s| !s.is_empty())
            .map_or_else(|| ids::hex(8), str::to_owned);
        let message = request
            .client_msg_id
            .as_deref()
            .map(python::strip)
            .filter(|s| !s.is_empty())
            .unwrap_or(&trace)
            .to_owned();
        let change = crate::calls::opening::Change::Greeting {
            body: &opening,
            message: &message,
            trace: &trace,
            session: &request.session,
            call: &call_id,
        };
        let result = match app.calls.greeting(app, &owner, change).await {
            Ok(Ok(answer)) => answer,
            Ok(Err(refused)) => {
                return (
                    StatusCode::from_u16(refused.status).unwrap_or(StatusCode::CONFLICT),
                    Json(refused.body),
                )
                    .into_response();
            }
            Err(failed) => return ApiError::from(failed).into_response(),
        };
        request.force_session = Some(true);
        request.trace_id = Some(trace);
        request.client_msg_id = Some(message.clone());
        let binding = (result["route"] == "greeting").then(|| {
            (
                result["opening"]["ring_id"].as_str().unwrap_or(""),
                message.as_str(),
                result["opening"]["epoch"].as_u64().unwrap_or(1),
            )
        });
        let sent = send_as(app, request, false, binding, made, recipient).await;
        if result["route"] == "greeting"
            && let Some(id) = result["opening"]["ring_id"].as_str()
        {
            let admitted = app
                .calls
                .greeting_admitted(app, id, &message, sent.is_ok())
                .await;
            if let Err(why) = admitted {
                app.fleet.unkept("opening", &why.0);
            }
        }
        return match sent {
            Ok(answer) => {
                if let Some(voice) = &voice {
                    voice.posted(app, &answer);
                }
                let mut body = json!(answer);
                body["opening"] = result["opening"].clone();
                Json(body).into_response()
            }
            Err(why) => why.into_response(),
        };
    }
    // The caller, and those of the call who can take speech, for a message that carries one.
    let mut in_call: Option<(&str, Vec<String>)> = None;
    // A message that says nothing is refused before its call is asked.
    if !call_id.is_empty() && !python::strip(&request.text).is_empty() {
        let caller = match principal {
            Principal::Device { device_id, .. } => device_id.as_str(),
            Principal::Administrator => clarp_kernel::calls::ADMINISTRATOR,
            Principal::Tools => {
                eprintln!("clarp-host: agent token routing call {call_id:?}");
                clarp_kernel::calls::ADMINISTRATOR
            }
        };
        let named = match python::strip(&request.session) {
            "" => addressed::DEFAULT_SESSION,
            named => named,
        };
        let desk = app.calls.clone();
        match desk.route(app, (caller, &call_id, named)).await {
            Ok(Ok((session, reachable))) => {
                request.session = session;
                in_call = Some((caller, reachable));
            }
            Ok(Err(refused)) => {
                let status = StatusCode::from_u16(refused.status).unwrap_or(StatusCode::CONFLICT);
                return (status, Json(refused.body)).into_response();
            }
            Err(unavailable) => return ApiError::from(unavailable).into_response(),
        }
    }
    let spoken_in_call = in_call.is_some()
        && (request.input_kind.as_deref() == Some("voice")
            || [
                request.utterance_id.as_deref(),
                request.transcription_id.as_deref(),
            ]
            .into_iter()
            .flatten()
            .any(|id| !python::strip(id).is_empty()));
    let call_sender = spoken_in_call.then(|| crate::coordination::Made {
        voice_call: Some(call_id.clone()),
        ..made.clone()
    });
    let made = call_sender.as_ref().unwrap_or(made);
    // What was dictated hands-free and is not said to be for the agent it names is shown
    // to the router of spoken messages first, when there is one: it may give the message
    // to another agent, ask its user whom it was for, or do what was asked for in it.
    let dictated = request.hands_free == Some(true) && request.force_session != Some(true);
    if dictated && !python::strip(&request.text).is_empty() {
        let trace = match request.trace_id.as_deref().map(python::strip) {
            Some(named) if !named.is_empty() => named.to_string(),
            _ => ids::hex(8),
        };
        request.trace_id = Some(trace.clone());
        let asked = match python::strip(&request.session) {
            "" => addressed::DEFAULT_SESSION.to_string(),
            asked => asked.to_string(),
        };
        // In a call, nobody but those of the call who can take speech can be meant.
        let only = in_call.as_ref().map(|(_, reachable)| reachable.as_slice());
        match crate::router::route(
            app,
            &request,
            &trace,
            &asked,
            only,
            made,
            recipient.as_deref_mut(),
        )
        .await
        {
            Ok(crate::router::Routed::NotMine) => {}
            Ok(crate::router::Routed::Answered(status, answer)) => {
                if let (Some((caller, _)), true) = (&in_call, answer.ok) {
                    // Another agent of the call got it: the floor is that agent's.
                    if !answer.session.is_empty() && answer.session != asked {
                        let desk = app.calls.clone();
                        let to = (*caller, call_id.as_str(), answer.session.as_str());
                        let _ = desk.routed(app, to).await;
                    }
                }
                if let Some(voice) = &voice {
                    voice.posted(app, &answer);
                }
                return (status, Json(answer)).into_response();
            }
            Err(refused) => return refused.into_response(),
        }
    }
    match send_as(app, request, false, None, made, recipient).await {
        Ok(sent) => {
            if let Some(voice) = &voice {
                voice.posted(app, &sent);
            }
            Json(sent).into_response()
        }
        Err(refused) => refused.into_response(),
    }
}

/// Takes a message for an agent: what `POST /send` does, and what an agent's own tool does
/// when it writes to another agent.
pub(crate) async fn send_message(
    app: &App,
    request: SendRequest,
) -> Result<SendResponse, ApiError> {
    send_as(
        app,
        request,
        false,
        None,
        &crate::coordination::Made::default(),
        None,
    )
    .await
}

/// Takes a message for an agent from whoever made it: the turn of an agent's own tool that
/// sends it, as `clarp-admin prompt` does.
pub(crate) async fn send_from(
    app: &App,
    request: SendRequest,
    made: &crate::coordination::Made,
) -> Result<SendResponse, ApiError> {
    send_as(app, request, false, None, made, None).await
}

/// Takes a message the Host sends by itself: a heartbeat, a prompt at a set time, the task
/// of a fork. It is a message like any other, but for this: no app gave it an id, and the
/// apps are told of it under none.
pub(crate) async fn send_own(app: &App, request: SendRequest) -> Result<SendResponse, ApiError> {
    send_as(
        app,
        request,
        true,
        None,
        &crate::coordination::Made::default(),
        None,
    )
    .await
}

/// A message of the user's sent again at their word (`POST /turn-retry`): the user's send,
/// from nobody's turn.
pub(crate) async fn send_again(app: &App, request: SendRequest) -> Result<SendResponse, ApiError> {
    send_as(
        app,
        request,
        false,
        None,
        &crate::coordination::Made::default(),
        None,
    )
    .await
}

/// Delivers a due schedule, keeping the prompt and reply in Session view.
pub(crate) async fn send_scheduled_prompt(
    app: &App,
    request: SendRequest,
) -> Result<SendResponse, ApiError> {
    let made = crate::coordination::Made {
        housekeeping: true,
        ..Default::default()
    };
    send_as(app, request, true, None, &made, None).await
}

/// Hands a turn to an agent for Oracle delegation, allowing dispatch to the anonymous internal
/// Oracle primary agent (`oracle-internal`) when `request.session` names it.
pub(crate) async fn send_oracle_message(
    app: &App,
    request: SendRequest,
) -> Result<SendResponse, ApiError> {
    send_as_with(
        app,
        request,
        false,
        None,
        &crate::coordination::Made::default(),
        None,
        true,
    )
    .await
}

