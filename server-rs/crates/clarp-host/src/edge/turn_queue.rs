//! `/turn-queue` and `/live`: what waits in an agent's mailbox, and what the owner does with it
//! (take back, reword, send now, steer, take over, resume).

use super::*;

/// The routes of this group, merged into the Host's router by `edge::router`.
pub(super) fn routes() -> Router<App> {
    Router::new()
        .route("/turn-queue", get(queue))
        .route("/live", get(shown))
        .route("/turn-queue/resume", post(resume))
        .route("/turn-queue/{id}", delete(take_back).put(reword))
        .route("/turn-queue/{id}/send", post(send_by_hand))
        .route("/turn-queue/{id}/steer", post(steer_waiting))
        .route("/turn-queue/{id}/take-over", post(take_over))
}

#[derive(Debug, Deserialize)]
struct SessionQuery {
    session: String,
}

/// What waits in an agent's mailbox.
async fn queue(
    State(app): State<App>,
    Query(query): Query<SessionQuery>,
) -> Result<Json<Value>, ApiError> {
    let member = app
        .anyone(&query.session)
        .ok_or_else(|| ApiError::new(StatusCode::NOT_FOUND, "agent not found"))?;
    // An agent that is still being opened answers from its glance, with the sends kept for it
    // that will wait behind what waited already (issue 935): its queue as its sends will make it.
    // What was kept is read before the glance: a send taken meanwhile is in the agent's own
    // queue or log once its view is out, and a read that finds the view out asks the agent.
    // Read whole, as the store has it: a queue that is short of a kept send says it is gone.
    let kept = member
        .agent
        .kept_while_opening_read(&member.record.agent_id)
        .await;
    let (waiting, state) = match member.agent.queue_while_opening(kept).await {
        Some(read) => read?,
        None => member.agent.queue().await?,
    };
    let directory = app.fleet.directory();
    let items: Vec<Value> = waiting
        .iter()
        .filter(|item| !clarp_kernel::artifacts::forms::is_answer_delivery(&item.client_id))
        .map(|item| wire::queue_item(item, &directory))
        .collect();
    Ok(Json(json!({
        "items": items,
        "paused": state.paused,
        "revision": state.revision,
        // A message of the owner's sent now is read into the running turn (issue 867).
        "steerable": state.steerable,
    })))
}

/// `GET /live?session=`: everything that is shown of an agent's turn as it runs, for a client
/// that has just opened the chat or missed an event. Nothing explains a tool's use on this
/// Host, and the answer says so.
async fn shown(
    State(app): State<App>,
    Query(query): Query<ShownQuery>,
) -> Result<Json<Value>, ApiError> {
    let session = query.session.unwrap_or_default();
    let member = app
        .anyone(session.trim())
        .ok_or_else(|| ApiError::new(StatusCode::NOT_FOUND, "unknown session"))?;
    let mut whole = member.agent.shown().await?;
    let view = member.agent.view();
    let model = if member.record.model.is_empty() {
        view.status.answered_by.as_deref().unwrap_or("")
    } else {
        member.record.model.as_str()
    };
    if let Some(tokens) = view.status.context_tokens {
        whole["context_tokens"] = json!(tokens);
    }
    if let Some(window) = clarp_backend::context_window_for_model(&member.record.backend, model) {
        whole["context_window"] = json!(window);
    }
    let quota = crate::quota::rows(&app).await;
    if let Some(meter) = quota.account_quota(view.backend) {
        whole["account_quota"] = meter;
    }
    whole["tool_explanations"] = apps::explanations_told(&app);
    Ok(Json(whole))
}

#[derive(Debug, Deserialize)]
struct ShownQuery {
    session: Option<String>,
}

/// Lets a held mailbox run again.
async fn resume(
    State(app): State<App>,
    Extension(principal): Extension<Principal>,
    headers: HeaderMap,
    Json(request): Json<SessionRequest>,
) -> Result<Json<Value>, ApiError> {
    let by = crate::controls::MutationCaller::from_request(&app, &principal, &headers).await?;
    let member = app
        .member(&request.session)
        .ok_or_else(|| ApiError::new(StatusCode::NOT_FOUND, "agent not found"))?;
    by.require_readable(&member.record)?;
    let (_, state) = member.agent.resume(by.actor).await?;
    Ok(Json(json!({
        "session": member.record.session,
        "count": state.listed,
        "paused": state.paused,
        "revision": state.revision,
    })))
}

/// The agent a waiting message waits for, and the message as it waits there: by the id its
/// app gave it, which is what the queue names it by.
async fn waiting_named(
    app: &App,
    id: &str,
    by: &crate::controls::MutationCaller,
) -> Result<Option<(Arc<Member>, clarp_actor::Waiting)>, ApiError> {
    let directory = app.fleet.directory();
    let mut named: Option<(Arc<Member>, clarp_actor::Waiting)> = None;
    for member in &directory.members {
        if !by.may_read(&member.record) || member.agent.view().status.waiting.is_empty() {
            continue;
        }
        let (waiting, _) = member.agent.queue().await?;
        if let Some(found) = waiting.iter().find(|message| message.client_id == id) {
            // An app's ids are each agent's own here: an id that waits at two agents names
            // neither, and nothing is done to either.
            if named.is_some() {
                return Err(ApiError::new(StatusCode::CONFLICT, AMBIGUOUS_WAITING));
            }
            named = Some((member.clone(), found.clone()));
        }
    }
    Ok(named)
}

/// Why a waiting message is not acted on by an id that more than one agent holds waiting.
const AMBIGUOUS_WAITING: &str = "queued message id names more than one agent";

fn not_waiting() -> ApiError {
    ApiError::new(StatusCode::NOT_FOUND, "queued message not found")
}

/// `DELETE /turn-queue/<id>`: its user takes a waiting message back, whether it was said or
/// left for later. It never runs, and it was never in the conversation: no row of it is left.
/// A hold that held nothing else is over.
async fn take_back(
    State(app): State<App>,
    Extension(principal): Extension<Principal>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    let by = crate::controls::MutationCaller::from_request(&app, &principal, &headers).await?;
    let Some((member, waiting)) = waiting_named(&app, &id, &by).await? else {
        return Err(not_waiting());
    };
    // It may have gone to run since it was looked for.
    let (waited, _) = member.agent.withdraw(waiting.turn, by.actor).await?;
    if !waited {
        return Err(not_waiting());
    }
    Ok(Json(json!({ "ok": true })))
}

/// `PUT /turn-queue/<id>` with `{text}`: its user changes the words of a waiting message. Its
/// turn answers the new words, and its row, written when that turn starts, holds them: a
/// rewording either comes before the start or finds nothing waiting. Only a message that a
/// build before issue 491 put into the conversation while it waited is refused: what is in the
/// conversation was said, and stands.
async fn reword(
    State(app): State<App>,
    Extension(principal): Extension<Principal>,
    headers: HeaderMap,
    Path(id): Path<String>,
    body: axum::body::Bytes,
) -> Result<Json<Value>, ApiError> {
    // What is asked is read before what waits is looked for, as on the Python Host.
    let said: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
    let text = said["text"].as_str().map(python::strip).unwrap_or_default();
    if text.is_empty() {
        return Err(ApiError::new(StatusCode::BAD_REQUEST, "text required"));
    }
    let speak = audio_asked(&said)?;
    let by = crate::controls::MutationCaller::from_request(&app, &principal, &headers).await?;
    let Some((member, waiting)) = waiting_named(&app, &id, &by).await? else {
        return Err(not_waiting());
    };
    // A goal's wake is the Host's own: its queue item shows a check-in, not its words, and
    // saving that over the prompt would wake the agent with nothing to go on. Told by what
    // waits, not by the id alone: a person's message keeps its words whatever id it has.
    if wire::is_goal_wake(&waiting) {
        return Err(ApiError::new(
            StatusCode::CONFLICT,
            "a goal's check-in is the Host's own and cannot be edited",
        ));
    }
    // Not aloud where nothing on this Host could speak the agent (issue 802).
    let speak = match speak {
        Some(true) => Some(app.mouth.can_speak(&member.record).await),
        asked => asked,
    };
    match member
        .agent
        .reword(waiting.turn, text.to_string(), speak)
        .await?
    {
        Reworded::Done => Ok(Json(json!({ "ok": true }))),
        Reworded::NotWaiting => Err(not_waiting()),
        Reworded::InConversation => Err(ApiError::new(
            StatusCode::CONFLICT,
            "message is already in the conversation",
        )),
    }
}

/// `synthesize_audio` of a body that changes a waiting message: the app's audio setting now,
/// which replaces the message's own. Absent (or null), the message keeps its own.
fn audio_asked(said: &Value) -> Result<Option<bool>, ApiError> {
    match said.get("synthesize_audio") {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Bool(audio)) => Ok(Some(*audio)),
        Some(_) => Err(ApiError::new(
            StatusCode::BAD_REQUEST,
            "synthesize_audio must be a boolean",
        )),
    }
}

/// `POST /turn-queue/<id>/send`: its user sends one waiting message now. It runs although
/// the queue is held, and what else waits stays held; while a turn runs nothing is sent
/// past it. Answered as a send that did not have to wait.
async fn send_by_hand(
    State(app): State<App>,
    Extension(principal): Extension<Principal>,
    headers: HeaderMap,
    Path(id): Path<String>,
    body: axum::body::Bytes,
) -> Result<Response, ApiError> {
    // The body may be empty: then the message keeps how it was to be answered. One that says
    // something says it in JSON.
    let said: Value = if body.iter().all(u8::is_ascii_whitespace) {
        Value::Null
    } else {
        serde_json::from_slice(&body)
            .map_err(|_| ApiError::new(StatusCode::BAD_REQUEST, "invalid JSON body"))?
    };
    let speak = audio_asked(&said)?;
    let by = crate::controls::MutationCaller::from_request(&app, &principal, &headers).await?;
    let Some((member, waiting)) = waiting_named(&app, &id, &by).await? else {
        return Err(not_waiting());
    };
    // Not aloud where nothing on this Host could speak the agent (issue 802).
    let speak = match speak {
        Some(true) => Some(app.mouth.can_speak(&member.record).await),
        asked => asked,
    };
    match member.agent.send_now(waiting.turn, by.actor, speak).await? {
        ByHand::Sent => {
            let answer = json!({
                "ok": true,
                "session": member.record.session,
                "queued": false,
                "queue_depth": 0,
                "queue_revision": 0,
            });
            Ok((StatusCode::ACCEPTED, Json(answer)).into_response())
        }
        ByHand::NotWaiting => Err(not_waiting()),
        ByHand::AtWork => Err(ApiError::new(
            StatusCode::CONFLICT,
            "agent is still working",
        )),
    }
}

/// A refusal of a waiting message's steer or take-over: a code an app acts on, and words.
fn queue_refusal(status: StatusCode, code: &str, words: &str) -> ApiError {
    ApiError::custom(status, words, json!({ "error": words, "code": code }))
}

/// What waits under an id no longer, or is being read into the running turn already.
fn not_waiting_coded() -> ApiError {
    queue_refusal(
        StatusCode::NOT_FOUND,
        "not_waiting",
        "queued message not found",
    )
}

/// Another sender's waiting message: only the owner's own is steered or takes over.
fn not_the_owners() -> ApiError {
    queue_refusal(
        StatusCode::CONFLICT,
        "not_the_owners",
        "only the owner's own message can be steered or take over a turn",
    )
}

/// `POST /turn-queue/<id>/steer`: its user has one waiting message of theirs read into the
/// running turn now (issue 867), as a send of it would be: the user's older waiting messages
/// go in first, oldest first. Its `/log` row then carries `read_into` with `at: steer`. Where
/// the turn cannot take it now (none runs, its tool takes no steered words, not yet or not
/// any more), it waits on, untouched.
async fn steer_waiting(
    State(app): State<App>,
    Extension(principal): Extension<Principal>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Response, ApiError> {
    let by = crate::controls::MutationCaller::from_request(&app, &principal, &headers).await?;
    let Some((member, waiting)) = waiting_named(&app, &id, &by).await? else {
        return Err(not_waiting_coded());
    };
    match member.agent.steer(waiting.turn).await? {
        Steered::Done => {
            let answer = json!({
                "ok": true,
                "session": member.record.session,
                "queued": false,
            });
            Ok((StatusCode::ACCEPTED, Json(answer)).into_response())
        }
        Steered::NotWaiting => Err(not_waiting_coded()),
        Steered::NotTheOwners => Err(not_the_owners()),
        Steered::LeftForLater => Err(queue_refusal(
            StatusCode::CONFLICT,
            "left_for_later",
            "a message left for later waits for a turn of its own",
        )),
        Steered::NotSteerable => Err(queue_refusal(
            StatusCode::CONFLICT,
            "not_steerable",
            "the running turn cannot take a message now",
        )),
    }
}

/// `POST /turn-queue/<id>/take-over`: its user has one waiting message of theirs take over
/// the running turn (issue 867). That turn ends as stopped, for a newer message, and the
/// message runs next, at once, in the same conversation. The queue is not held, as a Stop
/// holds it; what else waits goes on after it. With no turn running there is nothing to take
/// over: the message is sent as any other. A message already being read into the turn cannot
/// take it over.
async fn take_over(
    State(app): State<App>,
    Extension(principal): Extension<Principal>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Response, ApiError> {
    let by = crate::controls::MutationCaller::from_request(&app, &principal, &headers).await?;
    let Some((member, waiting)) = waiting_named(&app, &id, &by).await? else {
        return Err(not_waiting_coded());
    };
    match member.agent.take_over(waiting.turn, by.actor).await? {
        TakenOver::Done => {
            let answer = json!({
                "ok": true,
                "session": member.record.session,
                "taken_over": true,
            });
            Ok((StatusCode::ACCEPTED, Json(answer)).into_response())
        }
        TakenOver::NotWaiting => Err(not_waiting_coded()),
        TakenOver::NotTheOwners => Err(not_the_owners()),
        TakenOver::NoTurn => Err(queue_refusal(
            StatusCode::CONFLICT,
            "no_turn_running",
            "no turn runs: send the message instead",
        )),
        TakenOver::Uncuttable => Err(queue_refusal(
            StatusCode::CONFLICT,
            "turn_not_cuttable",
            "the running turn cannot be taken over; stop it instead",
        )),
    }
}
