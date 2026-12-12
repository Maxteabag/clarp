//! HTTP endpoints and provider/capability projection for speech transcription.

use super::*;
mod upload;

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
use clarp_heard::NAMED_CHAT;
pub(crate) use clarp_heard::CLOUD_EARS_OFF;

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
    let uid = clarp_heard::extract_utterance_id(
        &header_text(headers, "x-utterance-id"),
        &header_text(headers, "x-transcription-id"),
    );
    let client_ts = clarp_heard::parse_client_ts(&header_text(headers, "x-client-ts"));
    let corrupt = |detail: Value| {
        crate::voice_timeline::record(
            app,
            "corrupt",
            clarp_heard::build_corrupt_timeline_payload(&uid, client_ts, detail),
        )
    };
    let length = match clarp_heard::parse_content_length(
        &header_text(headers, "content-length"),
        heard::LARGEST_CLIP,
    ) {
        clarp_heard::ContentLengthOutcome::Valid(length) => length,
        clarp_heard::ContentLengthOutcome::Invalid(clarp_heard::AudioSizeError::BadContentLength) => {
            corrupt(json!({"reasons":["bad_content_length"]}));
            return Err(refuse(StatusCode::BAD_REQUEST, heard::BAD_SIZE));
        }
        clarp_heard::ContentLengthOutcome::Invalid(clarp_heard::AudioSizeError::OutOfRange(n)) => {
            corrupt(json!({"reasons":["bad_size"],"bytes":n}));
            return Err(refuse(StatusCode::BAD_REQUEST, heard::BAD_SIZE));
        }
    };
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
    let content_type = clarp_heard::normalize_content_type(&header_text(headers, "content-type"));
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

    // The same job is answered once at a time: a request that comes again while the first
    // is still being heard waits for it, and is then given what the first was given.
    let ears = app.ears.clone();
    let turn = ears.turn_for(&job);
    let _held = match &turn {
        Some(turn) => Some(turn.lock().await),
        None => None,
    };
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
    let upload = upload::plan(app, &directory, &parts, session, &requested, scope.is_some())?;
    let personal = upload.is_none();
    // A managed retry cannot replay a different agent's cached transcript.
    let scoped_model = if personal {
        requested.clone()
    } else {
        format!("organization\0{session}\0{requested}")
    };
    let fingerprint = heard::scoped_fingerprint(
        &audio,
        &content_type,
        &scoped_model,
        hands_free,
        scope.as_ref(),
    );

    if !job.is_empty() {
        let (asked, named, print) = (ears.clone(), job.clone(), fingerprint.clone());
        let before = tokio::task::spawn_blocking(move || asked.answered(&named, &print)).await;
        match before {
            Ok(Ok(Some(answer))) => {
                crate::voice_timeline::record(
                    app,
                    "retry",
                    clarp_heard::build_retry_timeline_payload(
                        &uid,
                        client_ts,
                        &answer,
                        length,
                        &content_type,
                    ),
                );
                return Ok(heard::again(answer));
            }
            Ok(Err(why)) => return Err(refuse(StatusCode::CONFLICT, why)),
            Ok(Ok(None)) | Err(_) => {}
        }
    }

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
    let (said, report, run_id, engine_fallback) = if let Some(upload) = upload {
        let (said, report) = upload.hear(app, &audio, &content_type).await.map_err(failed)?;
        (said, Some(report), 0, None)
    } else if scope.is_some() {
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
    let joined = heard::joined(&said.segments);
    let text = if personal {
        crate::vocabulary::judge::kept(app, joined).await
    } else {
        // Never submit managed transcripts to a personal judgment provider.
        heard::kept(&joined)
    };
    let mut answer = heard::answer(&text, &trace, hands_free);
    // A yes or a no to an agent whose hand is up is a word to the herald, and no message:
    // the app is told, and sends nothing.
    if !text.is_empty() && app.mouth.heard(&text).await {
        answer["herald_consumed"] = json!(true);
    }
    let duration = clarp_heard::format_duration_ms(said.seconds);
    let model_label = clarp_heard::effective_model_label(
        if personal { &requested } else { &retained_model },
        engine_fallback.as_ref().and_then(|r| r["to"].as_str()),
    );
    crate::voice_timeline::record(
        app,
        "transcript",
        clarp_heard::build_transcript_timeline_payload(
            session,
            &trace,
            &uid,
            client_ts,
            duration,
            &text,
            length,
            &content_type,
            hands_free,
            &answer,
            model_label,
        ),
    );
    crate::voice_timeline::metrics(
        app,
        audio.clone(),
        &content_type,
        session,
        &trace,
        &uid,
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
        clarp_heard::filter_local_only_order(&mut order, own.is_some(), heard::is_cloud)
            .map_err(|why| refuse(StatusCode::CONFLICT, why))?;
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
    let gemini_vocab;
    let effective_listen_for = if clarp_heard::is_gemini_transcribe_model(model) {
        gemini_vocab = Ears::gemini_custom_vocabulary(&app.fleet.directory(), listen_for).join(", ");
        gemini_vocab.as_str()
    } else {
        listen_for
    };
    let mut observed = Observation::default();
    let result = ears
        .try_hearing(model, language, effective_listen_for, clip, &mut observed, more)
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
    let selected = language_set::selected(plan.selected, |provider| {
        if clarp_heard::is_gemini_transcribe_model(plan.selected) {
            ears.has_gemini()
        } else {
            ears.has(provider)
        }
    });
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

/// Forgets a previously persisted transcription job result once its turn completes.
pub(in crate::heard) async fn forget_job(app: &App, job: String) {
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
}

mod settings;
pub(in crate::heard) use settings::{
    capabilities_value, long_form_threshold, set_providers, set_providers_map, status_value,
    vocabulary_budgets_value,
};
use settings::spoken_to;

pub fn routes() -> Router<App> {
    Router::new()
        .route("/transcribe", post(transcribe))
        .route(
            "/transcribe/live",
            axum::routing::get(super::live::transcribe_live),
        )
        .route(
            "/transcription/discover",
            axum::routing::get(super::discover::discover_route),
        )
        .route(
            "/transcription-models/install",
            post(install::install_model),
        )
        .route(
            "/transcription-models/remove",
            post(inventory::remove_model),
        )
        .merge(super::port::settings_routes_for::<App>())
}
