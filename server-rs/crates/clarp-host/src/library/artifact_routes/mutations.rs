//! Artifact creation, form submission, take-back, and mutation HTTP handlers.

use super::super::*;

pub(in crate::library) async fn create_artifact(
    State(app): State<App>,
    RawQuery(query): RawQuery,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Result<Response, ApiError> {
    let validate_only = render_spec::validate_only(query.as_deref());
    let capable = render_spec::capable(&app, &headers);
    // The turn that publishes it, by the token its Host gave it (`X-Clarp-Turn`).
    let turn = headers
        .get(crate::turn_identity::HEADER)
        .and_then(|value| value.to_str().ok());
    let (status, answer) = posted(&app, &body, validate_only, capable, turn).await?;
    Ok((status, Json(answer)).into_response())
}

/// What `POST /artifacts` answers for this body: the status and the body of the answer.
/// `turn`: the token the request presents as its turn's, which names the turn a new artifact
/// was published in ([`crate::turn_identity::publishing_trace`]).
pub(crate) async fn posted(
    app: &App,
    body: &[u8],
    validate_only: bool,
    capable: render_spec::Access,
    turn: Option<&str>,
) -> Result<(StatusCode, Value), ApiError> {
    // A render spec is read as the Python Host reads it: the rules see what that reader
    // sees (a key twice, a number's spelling).
    if let Some(J::Object(data)) = render_spec::body(body)
        && render_spec::is_spec(&data)
    {
        return render_spec::publish(app, &data, validate_only, capable, turn).await;
    }
    let artifact = made(app, &object(body)?, validate_only, capable, turn).await?;
    Ok((StatusCode::CREATED, json!({ "artifact": artifact })))
}

/// Makes an artifact from what a request says, in the turn whose token `turn` is. Answers the
/// artifact as it is shown.
pub(crate) async fn create(
    app: &App,
    data: &Map<String, Value>,
    turn: Option<&str>,
) -> Result<Value, ApiError> {
    made(app, data, false, render_spec::Access::default(), turn).await
}

/// Internal publication to the claimed checker. Public artifact POSTs cannot select a Janitor.
pub(crate) async fn label_document(member: &Member, row: &Value) -> Result<(), ApiError> {
    let row = row
        .as_object()
        .ok_or_else(|| refused(StatusCode::BAD_REQUEST, "invalid label document"))?;
    let id = said(row, "artifact_id", "");
    if member.agent.view().books.artifacts.get(&id).is_some() {
        return Ok(());
    }
    let new = New {
        kind: "document".into(),
        status: "completed".into(),
        title: said(row, "title", ""),
        summary: said(row, "summary", ""),
        reference_id: said(row, "reference_id", ""),
        payload: row.get("payload").cloned(),
        artifact_id: id,
        expected_version: None,
        validate_only: false,
        // The Host's own: published in no turn.
        source_trace_id: String::new(),
    };
    ask_agent(
        member,
        Want::Create {
            new,
            taken_elsewhere: false,
            live_elsewhere: false,
        },
    )
    .await?;
    Ok(())
}

/// Makes an artifact, or only checks a render spec when `validate_only` says so; the row as
/// this client is shown it.
pub(in crate::library) async fn made(
    app: &App,
    data: &Map<String, Value>,
    validate_only: bool,
    capable: render_spec::Access,
    turn: Option<&str>,
) -> Result<Value, ApiError> {
    if let J::Object(fields) = J::of(&Value::Object(data.clone()))
        && render_spec::is_spec(&fields)
    {
        let (_, answer) = render_spec::publish(app, &fields, validate_only, capable, turn).await?;
        return Ok(answer.get("artifact").cloned().unwrap_or(answer));
    }
    let kind = said(data, "type", "");
    if matches!(
        kind.trim().to_lowercase().as_str(),
        "decision" | "question" | "plan"
    ) {
        return Err(refused(StatusCode::CONFLICT, "reserved artifact type"));
    }
    let mut new = New {
        kind,
        title: said(data, "title", ""),
        summary: said(data, "summary", ""),
        status: said(data, "status", "ready"),
        reference_id: said(data, "reference_id", ""),
        payload: data.get("payload").cloned(),
        artifact_id: said(data, "artifact_id", ""),
        expected_version: data.get("expected_version").cloned(),
        validate_only,
        source_trace_id: String::new(),
    };
    let fleet = Fleet::of(app);
    let session = said(data, "session", "");
    let Some(member) = app.member(session.trim()) else {
        return Err(conflict(artifacts::create_of_nobody(&new)));
    };
    new.source_trace_id =
        crate::turn_identity::publishing_trace(app, turn, &member.record.agent_id).await?;
    // Auto-probe duration_ms for audio/video/video-story artifacts referencing /media/<asset_id>
    // when omitted or 0 (and always for video stories so the 90s story cap is enforced).
    let kind_lower = new.kind.trim().to_lowercase();
    if matches!(kind_lower.as_str(), "audio" | "video" | "story")
        && let Some(Value::Object(ref mut payload)) = new.payload
    {
        let needs_duration = kind_lower == "story"
            || match payload.get("duration_ms") {
                None | Some(Value::Null) => true,
                Some(Value::Number(n)) => n.as_i64() == Some(0) || n.as_u64() == Some(0),
                _ => false,
            };
        if needs_duration
            && let Some(asset_id) = payload
                .get("url")
                .and_then(Value::as_str)
                .and_then(|url| url.strip_prefix("/media/"))
                .filter(|id| {
                    (1..=180).contains(&id.len())
                        && id
                            .bytes()
                            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
                })
        {
            let expected_prefix = if kind_lower == "audio" {
                "audio/"
            } else {
                "video/"
            };
            let asset = member
                .agent
                .view()
                .books
                .media
                .own(asset_id)
                .filter(|a| a.mime_type.to_lowercase().starts_with(expected_prefix))
                .cloned();
            if let Some(asset) = asset
                && let Some(duration_ms) = crate::media::probe_duration_ms(app, &asset).await
                && duration_ms > 0
            {
                payload.insert("duration_ms".to_string(), json!(duration_ms));
            }
        }
    }
    let id = new.artifact_id.trim();
    let elsewhere = |has: &dyn Fn(&ArtifactBook) -> bool| {
        !id.is_empty()
            && fleet.0.iter().any(|(other, view)| {
                other.record.agent_id != member.record.agent_id && has(&view.books.artifacts)
            })
    };
    let (taken_elsewhere, live_elsewhere) = (
        elsewhere(&|book| book.any(id).is_some()),
        elsewhere(&|book| book.get(id).is_some()),
    );
    let want = Want::Create {
        new,
        taken_elsewhere,
        live_elsewhere,
    };
    let made = ask_agent(&member, want).await?.artifact;
    Ok(shown(app, made, "", capable).await)
}

/// `POST /artifacts/<id>` and what a user does with an artifact: `/archive`, `/discard`,
/// `/pin`.
pub(in crate::library) async fn post_artifact(
    State(app): State<App>,
    Path(rest): Path<String>,
    Extension(principal): Extension<Principal>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Result<Json<Value>, ApiError> {
    let path = rest.trim_matches('/');
    if principal == Principal::Tools {
        if path.ends_with("/submit") {
            eprintln!("clarp-host: agent token submitted form /artifacts/{path}");
        }
        let id = path.split('/').next().unwrap_or_default();
        if let Some(member) = Fleet::of(&app).holder(id, true) {
            let reader = crate::bound_privacy::reader_of(&app, Some(&principal), &headers).await?;
            if !crate::bound_privacy::may_read(&reader, &member.record) {
                return Err(crate::bound_privacy::words_refused(&member.record.persona));
            }
        }
    }
    if let Some(id) = path.strip_suffix("/events") {
        events::full(&principal)?;
        let data = clarp_kernel::artifacts::form_events::posted(&body)
            .map_err(|why| refused(StatusCode::CONFLICT, why))?;
        return Ok(Json(events::append(&app, id, &data).await?));
    }
    if let Some(id) = path.strip_suffix("/events-config") {
        events::full(&principal)?;
        return Ok(Json(
            events::configure(
                &app,
                id,
                Some(&serde_json::from_slice(&body).unwrap_or(Value::Null)),
            )
            .await?,
        ));
    }
    // `/artifacts/<id>/submissions/<submission id>/undo`: the user takes answers back.
    if let Some((artifact_id, submission_id)) = path
        .strip_suffix("/undo")
        .and_then(|rest| rest.split_once("/submissions/"))
    {
        if principal == Principal::Tools {
            eprintln!("clarp-host: agent token requested undo on /artifacts/{path}");
        }
        return Ok(Json(take_back(&app, artifact_id, submission_id).await?));
    }
    let capable = render_spec::capable(&app, &headers);
    if let Some(artifact_id) = rest.trim_matches('/').strip_suffix("/submit") {
        return Ok(Json(
            submit(&app, artifact_id.trim_matches('/'), &body, capable).await?,
        ));
    }
    // A render spec is revised as a whole, from the body as the Python Host reads it.
    let id = rest.trim_matches('/');
    if let Some(current) = spec_of(&app, id).filter(|spec| spec.deleted_at.is_none()) {
        let Some(J::Object(data)) = render_spec::body(&body) else {
            return Err(refused(StatusCode::BAD_REQUEST, "json object required"));
        };
        return Ok(Json(
            render_spec::update(&app, &current, &data, capable).await?,
        ));
    }
    Ok(Json(
        changed_as(&app, &rest, object(&body)?, capable).await?,
    ))
}

/// `POST /artifacts/<id>/submit`: a user sends answers to a form. Answered with a receipt;
/// the same answers under the same id are answered with the same.
pub(in crate::library) async fn submit(
    app: &App,
    artifact_id: &str,
    body: &[u8],
    capable: render_spec::Access,
) -> Result<Value, ApiError> {
    // Answers to a render spec are read as the Python Host reads them.
    let spec = {
        let fleet = Fleet::of(app);
        fleet.holder(artifact_id, true).cloned().and_then(|member| {
            let found = member
                .agent
                .view()
                .books
                .artifacts
                .any(artifact_id)
                .cloned();
            found
                .filter(|form| form.kind == spec::KIND)
                .map(|form| (member, form))
        })
    };
    if let Some((member, form)) = spec {
        let Some(data @ J::Object(_)) = render_spec::body(body) else {
            return Err(refused(StatusCode::BAD_REQUEST, "JSON object required"));
        };
        return render_spec::submit(app, &member, &form, &data, capable).await;
    }
    let Ok(Value::Object(data)) = serde_json::from_slice(body) else {
        return Err(refused(StatusCode::BAD_REQUEST, "JSON object required"));
    };
    // What a report answers is a request that was wrong; every other refusal is one that
    // cannot be now.
    let told = |why: Refused| match why.message.as_str() {
        forms::READ_ONLY => refused(StatusCode::BAD_REQUEST, why.message),
        bad if bad.starts_with("undo_ms ") => refused(StatusCode::BAD_REQUEST, why.message),
        _ => refused(StatusCode::CONFLICT, why.message),
    };
    let mut sent = forms::sent(artifact_id, &data).map_err(told)?;
    let fleet = Fleet::of(app);
    // Answered aloud only where something on this Host could speak the form's agent, as a
    // send is (issue 802). Read before answers sent again are compared, so that they are held
    // to the same rule as the first time.
    let holder = fleet
        .holder(artifact_id, true)
        .map(|member| member.record.clone());
    if sent.synthesize_audio == Some(true)
        && let Some(record) = holder
    {
        sent.synthesize_audio = Some(app.mouth.can_speak(&record).await);
    }
    // An id is used once on the whole Host: it is looked for before the form is.
    let before = fleet.0.iter().find_map(|(_, view)| {
        let (form, before) = view.books.artifacts.submission(&sent.submission_id)?;
        Some(before.again(&form.artifact_id, &sent))
    });
    if let Some(answered) = before {
        return answered.map_err(told);
    }
    let Some(member) = fleet.holder(artifact_id, false) else {
        return Err(refused(StatusCode::CONFLICT, "HTML form not found"));
    };
    let want = Want::Submit {
        artifact_id: artifact_id.to_string(),
        sent: Box::new(sent),
    };
    let done = member.agent.artifact(want).await?.map_err(told)?;
    done.receipt
        .ok_or_else(|| refused(StatusCode::INTERNAL_SERVER_ERROR, "no receipt"))
}

/// The user takes answers they sent to a form back, while its agent has not started on them.
pub(in crate::library) async fn take_back(app: &App, artifact_id: &str, submission_id: &str) -> Result<Value, ApiError> {
    let member = Fleet::of(app).holder(artifact_id, false).cloned();
    let Some(member) = member else {
        return Err(refused(StatusCode::CONFLICT, "form not found"));
    };
    let want = Want::TakeBack {
        artifact_id: artifact_id.to_string(),
        submission_id: submission_id.to_string(),
    };
    let done = ask_agent(&member, want).await?;
    Ok(json!({ "artifact": done.artifact, "undone": done.changed }))
}

/// Changes an artifact, or does with it what a user does. `rest` is what follows
/// `/artifacts/`: the artifact's id, and `/archive`, `/discard` or `/pin` when it is one of
/// those. Answers the body of the answer.
pub(crate) async fn change(
    app: &App,
    rest: &str,
    data: Map<String, Value>,
) -> Result<Value, ApiError> {
    changed_as(app, rest, data, render_spec::Access::default()).await
}

/// The same, with the row as this client is shown it.
pub(in crate::library) async fn changed_as(
    app: &App,
    rest: &str,
    data: Map<String, Value>,
    capable: render_spec::Access,
) -> Result<Value, ApiError> {
    let rest = rest.trim_matches('/');
    let (artifact_id, action) = ["archive", "discard", "pin"]
        .iter()
        .find_map(|action| Some((rest.strip_suffix(&format!("/{action}"))?, *action)))
        .unwrap_or((rest, "update"));
    let artifact_id = artifact_id.trim_matches('/').to_string();
    let fleet = Fleet::of(app);
    let missing = || {
        conflict(Refused {
            why: Why::Value,
            message: "artifact not found".to_string(),
        })
    };
    let want = match action {
        "update" => Want::Update {
            artifact_id: artifact_id.clone(),
            data: Value::Object(data),
        },
        "pin" => {
            let Some(pinned) = data.get("pinned").and_then(Value::as_bool) else {
                return Err(refused(StatusCode::BAD_REQUEST, "pinned must be a boolean"));
            };
            Want::Pin {
                artifact_id: artifact_id.clone(),
                pinned,
            }
        }
        _ => {
            let expected = whole(&data, "expected_updated_at")?;
            let archived = data.get("archived").and_then(Value::as_bool);
            if action == "archive" && archived.is_none() {
                return Err(refused(
                    StatusCode::BAD_REQUEST,
                    "archived must be a boolean",
                ));
            }
            let expected_updated_at =
                decisions::integer(&expected, "expected_updated_at", 0).map_err(conflict)?;
            match archived.filter(|_| action == "archive") {
                Some(archived) => Want::Archive {
                    artifact_id: artifact_id.clone(),
                    archived,
                    expected_updated_at,
                },
                None => Want::Discard {
                    artifact_id: artifact_id.clone(),
                    expected_updated_at,
                },
            }
        }
    };
    // What reached the owner of a janitor that fails is the janitors' book's: the owner puts
    // it away or discards it there, by the artifacts' own rules.
    let put_away = match &want {
        Want::Archive {
            archived,
            expected_updated_at,
            ..
        } => Some((Some(*archived), *expected_updated_at)),
        Want::Discard {
            expected_updated_at,
            ..
        } => Some((None, *expected_updated_at)),
        _ => None,
    };
    if let Some((archived, expected)) =
        put_away.filter(|_| clarp_kernel::janitors::attention::is_alert(&artifact_id))
    {
        let put = app.janitors.put_away(app, &artifact_id, archived, expected);
        let put = put
            .await
            .map_err(|why| refused(StatusCode::SERVICE_UNAVAILABLE, why.0))?;
        if let Some(done) = put {
            let (alert, changed) = done.map_err(conflict)?;
            let artifact = shown(app, alert_row(app, &alert), "", capable).await;
            return Ok(json!({ "artifact": artifact, "changed": changed }));
        }
    }
    let Some(member) = fleet.holder(&artifact_id, action == "discard") else {
        // A pin of an artifact that is not there is the one refusal that says not found.
        return Err(if action == "pin" {
            refused(StatusCode::NOT_FOUND, "artifact not found")
        } else {
            missing()
        });
    };
    let done = ask_agent(member, want).await?;
    let artifact = shown(app, done.artifact, "", capable).await;
    Ok(if action == "update" {
        json!({ "artifact": artifact })
    } else {
        json!({ "artifact": artifact, "changed": done.changed })
    })
}

