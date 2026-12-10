//! HTTP endpoints and provider/capability projection for speech transcription.

use super::*;

pub(super) fn refuse(status: StatusCode, why: impl Into<String>) -> Told {
    (status, json!({ "error": why.into() }))
}

/// The names an engine is asked to listen for: what the agents on this Host are called.
/// `POST /transcribe`: a clip of speech is the body. Headers say which engine the app asks
/// for (`X-Transcription-Model`), what the job is called (`X-Transcription-ID`) and whether
/// it was said hands-free (`X-Hands-Free`). Answered with the text and the trace the
/// message will travel under when the app sends it.
async fn transcribe(State(app): State<App>, request: Request) -> Response {
    match heard_in(&app, request).await {
        Ok(answer) => Json(answer).into_response(),
        Err((status, why)) => (status, Json(why)).into_response(),
    }
}

/// The chat a client says a recording is for.
const NAMED_CHAT: &str = "x-transcription-session";

/// What a recording for an agent whose words stay off the cloud (`cloud_speech` off) is
/// answered with when no engine of this Host's own can hear it: it is sent to no engine in
/// the cloud.
pub(crate) const CLOUD_EARS_OFF: &str = "This agent's conversation stays off cloud speech, and \
    this Host has no speech engine of its own to hear it. Type the message instead.";

/// Whether the agent of this session keeps its conversation off cloud speech: what is said
/// to it is heard only by an engine of this Host's own.
pub(crate) fn hears_locally_only(directory: &crate::fleet::Directory, session: &str) -> bool {
    directory
        .named(session)
        .is_some_and(|member| !member.record.speaks_to_cloud())
}

async fn heard_in(app: &App, request: Request) -> Result<Value, Told> {
    let (parts, body) = request.into_parts();
    let headers = &parts.headers;
    let uid = header_text(headers, "x-utterance-id");
    let uid = if uid.is_empty() {
        header_text(headers, "x-transcription-id")
    } else {
        uid
    };
    let uid = clarp_kernel::python::first(clarp_kernel::python::strip(&uid), 128);
    let client_ts = header_text(headers, "x-client-ts")
        .trim()
        .parse::<f64>()
        .ok()
        .filter(|t| t.is_finite())
        .map(|t| t as i64);
    let corrupt = |detail: Value| {
        crate::voice_timeline::record(
            app,
            "corrupt",
            json!({"utterance_id":uid,"client_ts":client_ts,"detail":detail}),
        )
    };
    let length = header_text(headers, "content-length");
    let n = if length.is_empty() {
        Some(0)
    } else {
        length.parse::<i64>().ok()
    };
    let Some(n) = n else {
        corrupt(json!({"reasons":["bad_content_length"]}));
        return Err(refuse(StatusCode::BAD_REQUEST, heard::BAD_SIZE));
    };
    if !(1..=heard::LARGEST_CLIP as i64).contains(&n) {
        corrupt(json!({"reasons":["bad_size"],"bytes":n}));
        return Err(refuse(StatusCode::BAD_REQUEST, heard::BAD_SIZE));
    }
    let length = n as usize;
    let audio = axum::body::to_bytes(body, length).await.map_err(|_| {
        corrupt(json!({"reasons":["upload_read_error"],"expected":length}));
        refuse(StatusCode::REQUEST_TIMEOUT, "incomplete audio upload")
    })?;
    if audio.len() != length {
        corrupt(json!({"reasons":["incomplete_upload"],"expected":length,"received":audio.len()}));
        return Err(refuse(
            StatusCode::REQUEST_TIMEOUT,
            "incomplete audio upload",
        ));
    }
    let requested = header_text(headers, "x-transcription-model");
    let content_type = match header_text(headers, "content-type") {
        none if none.is_empty() => "audio/webm".to_string(),
        given => given,
    };
    let hands_free = heard::truthy(Some(&header_text(headers, "x-hands-free")));
    let job = heard::job_id(Some(&header_text(headers, "x-transcription-id")))
        .map_err(|why| refuse(StatusCode::BAD_REQUEST, why))?;
    let scope = if headers.contains_key("x-clarp-call-id") {
        use crate::edge::Principal;
        let owner = match parts.extensions.get::<Principal>() {
            Some(Principal::Device { device_id, .. }) => device_id.as_str(),
            Some(Principal::Administrator) if app.config.auth_token.is_empty() => "",
            Some(Principal::Administrator) => clarp_kernel::calls::ADMINISTRATOR,
            Some(Principal::Tools) => {
                return Err(refuse(StatusCode::FORBIDDEN, "not your call"));
            }
            None => return Err(refuse(StatusCode::UNAUTHORIZED, "authentication required")),
        };
        let id = header_text(headers, "x-clarp-call-id");
        let session = header_text(headers, "x-transcription-session");
        let scope = app
            .calls
            .ask(app, |calls, at, _, _| {
                let record = calls
                    .record(clarp_kernel::python::strip(&id))
                    .map(|(owner, call)| (owner, call.told(at.now_ms)));
                clarp_kernel::call_transcription::scope(
                    owner,
                    at.host_id,
                    &id,
                    &session,
                    record.as_ref().map(|(o, c)| (*o, c)),
                )
            })
            .await
            .map_err(|e| refuse(StatusCode::SERVICE_UNAVAILABLE, e.0))?
            .map_err(|e| {
                (
                    StatusCode::from_u16(e.status).unwrap_or(StatusCode::CONFLICT),
                    e.body,
                )
            })?;
        Some(scope)
    } else {
        None
    };

    let fingerprint = heard::scoped_fingerprint(
        &audio,
        &content_type,
        &requested,
        hands_free,
        scope.as_ref(),
    );

    // The same job is answered once at a time: a request that comes again while the first
    // is still being heard waits for it, and is then given what the first was given.
    let ears = app.ears.clone();
    let turn = ears.turn_for(&job);
    let _held = match &turn {
        Some(turn) => Some(turn.lock().await),
        None => None,
    };
    if !job.is_empty() {
        let (asked, named, print) = (ears.clone(), job.clone(), fingerprint.clone());
        let before = tokio::task::spawn_blocking(move || asked.answered(&named, &print)).await;
        match before {
            Ok(Ok(Some(answer))) => {
                crate::voice_timeline::record(
                    app,
                    "retry",
                    json!({"utterance_id":uid,"client_ts":client_ts,
                    "trace_id":answer["trace_id"],"text":answer["text"],"detail":{"bytes":length,"content_type":content_type}}),
                );
                return Ok(heard::again(answer));
            }
            Ok(Err(why)) => return Err(refuse(StatusCode::CONFLICT, why)),
            Ok(Ok(None)) | Err(_) => {}
        }
    }

    let trace = ids::hex(8);
    let began = std::time::Instant::now();
    let directory = app.fleet.directory();
    // The chat a recording is for: the one the client names, else the one it last opened,
    // else the focus every client shares (`clarp_kernel::heard::transcription_session`). A
    // call's clip is its call's; what a client opened is read only for a clip that names no
    // chat the Host has.
    let known = |name: &str| directory.named(name).is_some();
    let target = if scope.is_some() {
        String::new()
    } else {
        let named = header_text(headers, NAMED_CHAT);
        match heard::transcription_session(&named, "", known) {
            none if none.is_empty() => {
                let who = parts
                    .extensions
                    .get::<crate::edge::Principal>()
                    .map(|principal| crate::edge::principal_name(app, principal))
                    .unwrap_or_default();
                let last = crate::edge::last_opened(app, &who).await;
                heard::transcription_session("", &last, known)
            }
            named => named,
        }
    };
    let recorded_for = match target.as_str() {
        "" => directory
            .focus
            .as_deref()
            .and_then(|id| directory.named(id)),
        target => directory.named(target),
    };
    let session = scope
        .as_ref()
        .map(|s| s.session.as_str())
        .or_else(|| recorded_for.map(|m| m.record.session.as_str()))
        .unwrap_or("");
    let failed = |err: Told| {
        let details = match err.0 {
            StatusCode::TOO_MANY_REQUESTS => Failure::Busy.voice_detail(),
            StatusCode::UNPROCESSABLE_ENTITY if err.1["error"] == language_set::UNSUPPORTED => {
                Some(json!({"message":language_set::UNSUPPORTED,"stage":"stt"}))
            }
            StatusCode::INTERNAL_SERVER_ERROR => Failure::Failed.voice_detail(),
            _ => None,
        };
        if let Some(detail) = details {
            crate::voice_timeline::record(
                app,
                "error",
                json!({"utterance_id":uid,"client_ts":client_ts,"detail":detail}),
            );
        }
        err
    };
    let (said, report, run_id, engine_fallback) = if scope.is_some() {
        let (said, report, id) = call::hear(
            app,
            session,
            &requested,
            hands_free,
            &trace,
            (&audio, &content_type),
        )
        .await
        .map_err(failed)?;
        (said, Some(report), id, None)
    } else {
        let (own, language) = spoken_to(&directory, recorded_for, &ears.language);
        let long = if own.is_empty() {
            ears.long_model(&directory, &audio, &content_type).await
        } else {
            ""
        };
        let plan = ears.order(&requested, &own, &directory, long);
        let selected = &plan.order.model;
        let (audit, id) =
            crate::vocabulary::compile(app, session, selected, hands_free, Some(&trace))
                .await
                .unwrap_or_default();
        let local_only = recorded_for.is_some_and(|member| !member.record.speaks_to_cloud());
        let (said, fallback) = hear_chat(
            app,
            &ears,
            (&plan, local_only),
            session,
            &language,
            audit["payload"].as_str().unwrap_or(""),
            (&audio, &content_type),
        )
        .await
        .map_err(failed)?;
        (said, None, id, fallback)
    };
    let model_used = engine_fallback
        .as_ref()
        .and_then(|r| r["to"].as_str())
        .unwrap_or(&requested);
    let retained_model = report
        .as_ref()
        .and_then(|r| r["effective_engine"].as_str())
        .unwrap_or(model_used)
        .to_string();
    // What the engine was sure was speech, unless it is something engines invent on silence.
    let text = crate::vocabulary::judge::kept(app, heard::joined(&said.segments)).await;
    let mut answer = heard::answer(&text, &trace, hands_free);
    // A yes or a no to an agent whose hand is up is a word to the herald, and no message:
    // the app is told, and sends nothing.
    if !text.is_empty() && app.mouth.heard(&text).await {
        answer["herald_consumed"] = json!(true);
    }
    let duration = (said.seconds != 0.0).then(|| (said.seconds * 10000.0).round_ties_even() / 10.0);
    crate::voice_timeline::record(
        app,
        "transcript",
        json!({"session":session,"trace_id":trace,"utterance_id":uid,
        "client_ts":client_ts,"duration_ms":duration,"text":text,"detail":{"bytes":length,"content_type":content_type,
        "hands_free":hands_free,"ends_terminal":answer["ends_terminal"],"herald_consumed":answer["herald_consumed"],
        "model":if model_used.is_empty(){"server-default"}else{model_used}}}),
    );
    crate::voice_timeline::metrics(
        app,
        audio.clone(),
        &content_type,
        session,
        &trace,
        uid,
        text.trim().is_empty(),
    );
    if run_id > 0 {
        let finished = app
            .ears
            .vocab
            .finish(
                &app.fleet,
                run_id,
                text.clone(),
                began.elapsed().as_millis() as i64,
                report.as_ref(),
            )
            .await;
        if let Err((_, why)) = finished {
            app.fleet.unkept("vocabulary run", &why);
        }
        answer["vocab_run_id"] = json!(run_id);
    }
    if crate::vocabulary::audio::enabled(&app.fleet.directory()) {
        let root = app.config.data_dir.clone();
        let (trace, model, session) = (trace.clone(), retained_model, session.to_string());
        let now = app.clock.now_ms();
        let _ = tokio::task::spawn_blocking(move || {
            crate::vocabulary::audio::retain(
                &root,
                crate::vocabulary::audio::Clip {
                    trace: &trace,
                    data: &audio,
                    kind: &content_type,
                    session: &session,
                    run: run_id,
                    model: &model,
                },
                now,
            )
        })
        .await;
    }
    if let Some(report) = report {
        answer["stt"] = report;
    }
    if let Some(fallback) = engine_fallback {
        answer["engine_fallback"] = fallback;
    }
    if !job.is_empty() {
        let (keeps, kept) = (ears.clone(), answer.clone());
        let done = tokio::task::spawn_blocking(move || keeps.keep(&job, &fingerprint, &kept)).await;
        if !matches!(done, Ok(Ok(()))) {
            eprintln!("clarp-host: the answer to a clip could not be kept");
            let not_kept = "transcription result persistence failed";
            return Err(refuse(StatusCode::INTERNAL_SERVER_ERROR, not_kept));
        }
    }
    Ok(answer)
}

/// Use one upload and the ordinary kernel plan. R152 only takes over after the last
/// planned attempt refuses the language set, including when a prior provider failed.
async fn hear_chat(
    app: &App,
    ears: &Arc<Ears>,
    (plan, local_only): (&ChatPlan, bool),
    session: &str,
    language: &str,
    listen_for: &str,
    clip: (&axum::body::Bytes, &str),
) -> Result<(Heard, Option<Value>), Told> {
    let own = ears.own_id();
    let (mut order, repeats) = plan.order.chat_order(own.as_deref());
    // A recording for an agent whose conversation stays off cloud speech is heard by this
    // Host's own engine, or by none.
    if local_only {
        order.retain(|model| !heard::is_cloud(model));
        if order.is_empty() || own.is_none() {
            return Err(refuse(StatusCode::CONFLICT, CLOUD_EARS_OFF));
        }
    }
    for engine in repeats {
        eprintln!(
            "clarp-host: sttEngineRepeatSkipped {}",
            engine_order::listed_before(session, engine)
        );
    }
    let mut order = engine_order::ChatOrder::new(order);
    let mut attempted = Vec::new();
    while let Some((model, has_fallback)) = order.attempt() {
        let (result, observed) =
            chat_attempt(app, ears, model, language, listen_for, clip, has_fallback).await;
        let error = match result {
            Ok(heard) => return Ok((heard, None)),
            Err(error) => error,
        };
        let failure = order.failed(model, observed.sent());
        for (engine, provider) in failure.skipped {
            eprintln!(
                "clarp-host: sttEngineRepeatSkipped {}",
                engine_order::provider_already_had(session, engine, provider)
            );
        }
        let more = failure.has_fallback;
        match error {
            AttemptError::LanguageSet if !more => {
                let fallback = SetFallback {
                    from: model,
                    selected: &plan.selected,
                    attempted: &attempted,
                    own: own.as_deref(),
                };
                return hear_language_set(app, ears, fallback, language, listen_for, clip).await;
            }
            error => {
                if !more {
                    return Err(error.told());
                }
                if failure.reached {
                    attempted.push(language_set::identity(model, own.as_deref()));
                }
                eprintln!(
                    "clarp-host: {model} did not hear a clip, the next engine is asked: {}",
                    error.word()
                );
            }
        }
    }
    Err(engine_failure(Failure::Failed, "no engine heard the clip").told())
}

async fn chat_attempt(
    app: &App,
    ears: &Arc<Ears>,
    model: &str,
    language: &str,
    listen_for: &str,
    clip: (&axum::body::Bytes, &str),
    more: bool,
) -> (Result<Heard, AttemptError>, Observation) {
    let started = app
        .capture
        .settings()
        .allows("transcript")
        .then(std::time::Instant::now);
    let mut observed = Observation::default();
    let result = ears
        .try_hearing(model, language, listen_for, clip, &mut observed, more)
        .await;
    app.capture.transcription(
        app.clock.now_ms(),
        result.as_ref().err().map(AttemptError::health_word),
        clip.0.len(),
        started,
    );
    (result, observed)
}

struct SetFallback<'a> {
    from: &'a str,
    selected: &'a str,
    attempted: &'a [language_set::Engine<'a>],
    own: Option<&'a str>,
}

async fn hear_language_set(
    app: &App,
    ears: &Arc<Ears>,
    plan: SetFallback<'_>,
    language: &str,
    listen_for: &str,
    clip: (&axum::body::Bytes, &str),
) -> Result<(Heard, Option<Value>), Told> {
    let codes: Vec<&str> = language.split(',').collect();
    let selected = language_set::selected(plan.selected, |provider| ears.has(provider));
    let own = match plan.own {
        None => language_set::Own::Off,
        Some(id) if id.ends_with(':') => language_set::Own::Unavailable,
        Some(id) => language_set::Own::Model {
            id,
            languages: heard::inventory::CATALOG
                .iter()
                .find(|model| model.id() == id)
                .map_or(&[], |model| model.languages()),
        },
    };
    let refused = |reasons: &[String]| {
        (
            StatusCode::UNPROCESSABLE_ENTITY,
            language_set::refusal(plan.from, &codes, reasons),
        )
    };
    let rejected = language_set::identity(plan.from, plan.own);
    match language_set::fallback(rejected, selected, plan.attempted, own, &codes) {
        language_set::Fallback::Hosted(target) => {
            let (result, observed) =
                chat_attempt(app, ears, target, language, listen_for, clip, false).await;
            let heard = result.map_err(AttemptError::told)?;
            Ok((
                heard,
                Some(language_set::receipt(
                    plan.from,
                    target,
                    observed.handed.as_deref(),
                )),
            ))
        }
        language_set::Fallback::Own(mut reasons) => {
            let target = "server-default";
            let (result, _) =
                chat_attempt(app, ears, target, language, listen_for, clip, false).await;
            match result.map_err(AttemptError::told) {
                Ok(heard) => Ok((heard, Some(language_set::receipt(plan.from, target, None)))),
                Err((status, body))
                    if matches!(
                        status,
                        StatusCode::SERVICE_UNAVAILABLE | StatusCode::TOO_MANY_REQUESTS
                    ) =>
                {
                    Err((status, body))
                }
                Err((_, body)) => {
                    eprintln!(
                        "clarp-host: the own transcription engine failed: {}",
                        body["error"]
                    );
                    reasons.push(language_set::OWN_FAILED.into());
                    Err(refused(&reasons))
                }
            }
        }
        language_set::Fallback::Refused(reasons) => Err(refused(&reasons)),
    }
}

/// `DELETE /transcription-results/<job>`: the app has sent what was said and will not ask
/// for this job's answer again. A job that is not kept is forgotten just the same.
async fn forget(State(app): State<App>, Path(job): Path<String>) -> Response {
    let job = match heard::job_id(Some(&job)) {
        Ok(job) => job,
        Err(why) => {
            let (status, why) = refuse(StatusCode::BAD_REQUEST, why);
            return (status, Json(why)).into_response();
        }
    };
    let ears = app.ears.clone();
    // Not in the middle of the job's own answer: after it.
    let turn = ears.turn_for(&job);
    let _held = match &turn {
        Some(turn) => Some(turn.lock().await),
        None => None,
    };
    if !job.is_empty() {
        let _ = tokio::task::spawn_blocking(move || ears.forget(&job)).await;
    }
    Json(json!({ "ok": true })).into_response()
}

mod settings;
pub(super) use settings::{long_form_threshold, set_providers};
use settings::{capabilities, providers, spoken_to, vocabulary_budgets};

pub fn routes() -> Router<App> {
    Router::new()
        .route("/transcribe", post(transcribe))
        .route(
            "/transcription-guidance",
            get(guidance::get_guidance).post(guidance::set_guidance),
        )
        .route("/transcription-results/{job}", delete(forget))
        .route("/transcription-capabilities", get(capabilities))
        .route(
            "/transcription-models/install",
            post(install::install_model),
        )
        .route(
            "/transcription-models/remove",
            post(inventory::remove_model),
        )
        .route("/vocab/budgets", get(vocabulary_budgets))
        .route(
            "/transcription-providers",
            get(providers).post(set_providers),
        )
}
