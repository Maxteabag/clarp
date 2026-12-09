//! HTTP routes and mutations for artifacts, reports, and interactive forms.

use super::*;

pub(super) type Params = Query<std::collections::HashMap<String, String>>;

pub(super) async fn list_artifacts(
    State(app): State<App>,
    Extension(principal): Extension<Principal>,
    Query(query): Params,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    let representation = representation(&query)?;
    let full = query.get("full").is_some_and(|v| {
        let trimmed = v.trim();
        trimmed == "1" || trimmed.eq_ignore_ascii_case("true")
    });
    let text = |key: &str| query.get(key).map_or("", |value| value.trim()).to_string();
    let number = |key: &str, otherwise: Option<i64>| match query.get(key).map(String::as_str) {
        None | Some("") => Ok(otherwise),
        Some(given) => given
            .trim()
            .parse::<i64>()
            .map(Some)
            .map_err(|_| refused(StatusCode::BAD_REQUEST, "invalid limit")),
    };
    let listing = Listing {
        session: text("session"),
        agent_id: text("agent_id"),
        kind: text("type"),
        search: text("search"),
        created_from: number("created_from", None)?,
        created_to: number("created_to", None)?,
        limit: number("limit", Some(100))?.unwrap_or(100),
        offset: number("offset", Some(0))?.unwrap_or(0),
        by_creation: text("order") == "created",
    };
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
    if owner_reader {
        let key = ArtifactsCacheKey {
            limited,
            capable,
            representation: representation.to_owned(),
            full,
            session: listing.session.clone(),
            agent_id: listing.agent_id.clone(),
            kind: listing.kind.clone(),
            search: listing.search.clone(),
            created_from: listing.created_from,
            created_to: listing.created_to,
            limit: listing.limit,
            offset: listing.offset,
            by_creation: listing.by_creation,
        };
        let directory = app.fleet.directory();
        if let Some(response) = lookup_owner_artifacts(&app, &key, &directory, &headers, now_ms) {
            return Ok(response);
        }
        // Singleflight coalescing on miss: concurrent client refreshes share one build + serialize.
        let _fill = app.library_cache.artifacts_fill.lock().await;
        let now_ms = app.clock.now_ms();
        let directory = app.fleet.directory();
        if let Some(response) = lookup_owner_artifacts(&app, &key, &directory, &headers, now_ms) {
            return Ok(response);
        }
        let (fleet, books) =
            Fleet::scoped_with_books(&directory, &listing.session, &listing.agent_id);
        let selected = select_artifacts(&fleet, &listing);
        drop(fleet);
        let mut selected = load_pages_for_selected(&app, selected, representation, full).await;
        hydrate_plans_for_selected(&mut selected, now_ms, representation, full).await;
        let ttl = library_ttl_for_selected(&selected, now_ms);
        let estimated = estimate_selected_json_bytes(&selected, representation);
        let representation_owned = representation.to_owned();
        let built = crate::packed::run_heavy(move || {
            let envelope = WireArtifactsEnvelope {
                artifacts: WireArtifactSlice {
                    items: &selected,
                    now_ms,
                    representation: &representation_owned,
                    full,
                    capable,
                },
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
            if ttl.etag_ms > 0
                && bytes.len() <= LIBRARY_CACHE_MAX_BYTES
                && Arc::ptr_eq(&app.fleet.directory(), &directory)
                && books.matches(&directory)
            {
                let mut entries = app
                    .library_cache
                    .artifacts
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                entries.retain(|entry| entry.key != key);
                evict_library_vec(&mut entries, bytes.len(), |entry| entry.body.len());
                entries.push(CachedArtifactsEntry {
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
            "failed to serialize artifacts",
        ));
    }
    let directory = app.fleet.directory();
    let (fleet, books) = Fleet::scoped_with_books(&directory, &listing.session, &listing.agent_id);
    let selected = select_artifacts(&fleet, &listing);
    drop(fleet);
    let mut selected = load_pages_for_selected(&app, selected, representation, full).await;
    hydrate_plans_for_selected(&mut selected, now_ms, representation, full).await;
    let ttl = library_ttl_for_selected(&selected, now_ms);
    let estimated = estimate_selected_json_bytes(&selected, representation);
    let representation_owned = representation.to_owned();
    let bytes = crate::packed::run_heavy(move || {
        let envelope = WireArtifactsEnvelope {
            artifacts: WireArtifactSlice {
                items: &selected,
                now_ms,
                representation: &representation_owned,
                full,
                capable,
            },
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
            "failed to serialize artifacts",
        )
    })?;
    let mut response = Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "application/json")
        .body(axum::body::Body::from(bytes))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response());
    response.extensions_mut().insert(ArtifactsCacheHint {
        books,
        ttl_ms: ttl.body_ms,
        etag_ttl_ms: ttl.etag_ms,
        directory,
        cached_at_ms: now_ms,
    });
    Ok(response)
}

pub(super) async fn pinned_artifacts(
    State(app): State<App>,
    Query(query): Params,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    let representation = representation(&query)?;
    let capable = render_spec::capable(&app, &headers);
    let now_ms = app.clock.now_ms();
    let directory = app.fleet.directory();
    let key = PinnedCacheKey {
        capable,
        representation: representation.to_owned(),
    };
    {
        let entries = app
            .library_cache
            .pinned
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if let Some(hit) = entries.iter().find(|entry| {
            entry.key == key
                && weak_arc_eq(&entry.directory, &directory)
                && books_match(&entry.books, &directory)
                && now_ms >= entry.cached_at_ms
                && now_ms - entry.cached_at_ms < entry.ttl_ms
        }) {
            return Ok(cached_library_response(
                None,
                hit.exact_digest,
                hit.body.clone(),
            ));
        }
    }
    let (fleet, miss_books) = Fleet::with_books(&directory);
    let selected = select_pinned(&fleet, 100);
    drop(fleet);
    let mut selected = load_pages_for_selected(&app, selected, representation, false).await;
    hydrate_plans_for_selected(&mut selected, now_ms, representation, false).await;
    let ttl_ms = library_ttl_for_selected(&selected, now_ms).body_ms;
    let estimated = estimate_selected_json_bytes(&selected, representation);
    let representation_owned = representation.to_owned();
    let built = crate::packed::run_heavy(move || {
        let envelope = WireArtifactsEnvelope {
            artifacts: WireArtifactSlice {
                items: &selected,
                now_ms,
                representation: &representation_owned,
                full: false,
                capable,
            },
        };
        let mut serialized = Vec::with_capacity(estimated);
        serde_json::to_writer(&mut serialized, &envelope).ok()?;
        drop(selected);
        if serialized.capacity() > serialized.len() + serialized.len() / 8 {
            serialized.shrink_to_fit();
        }
        let exact_digest = crate::tagged::body_exact_digest(&serialized);
        Some((axum::body::Bytes::from(serialized), exact_digest))
    })
    .await
    .flatten();
    if let Some((bytes, exact_digest)) = built {
        if ttl_ms > 0 && bytes.len() <= LIBRARY_CACHE_MAX_BYTES {
            let mut entries = app
                .library_cache
                .pinned
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            entries.retain(|entry| entry.key != key);
            evict_library_vec(&mut entries, bytes.len(), |entry| entry.body.len());
            entries.push(CachedPinnedEntry {
                key,
                directory: Arc::downgrade(&directory),
                books: miss_books,
                exact_digest,
                body: bytes.clone(),
                cached_at_ms: now_ms,
                ttl_ms,
            });
        }
        return Ok(cached_library_response(None, exact_digest, bytes));
    }
    Err(refused(
        StatusCode::INTERNAL_SERVER_ERROR,
        "failed to serialize pinned artifacts",
    ))
}

/// `GET /artifacts/<id>`, and what is read of a report beside it: `/html`, its page as a
/// browser is given it, and `/revisions`, what it was.
pub(super) async fn get_artifact(
    State(app): State<App>,
    Path(rest): Path<String>,
    Query(query): Params,
    Extension(principal): Extension<Principal>,
    Extension(presented): Extension<Presented>,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    let rest = rest.trim_matches('/');
    if let Some(id) = rest.strip_suffix("/events-config") {
        events::full(&principal)?;
        return Ok(Json(events::configure(&app, id, None).await?).into_response());
    }
    if let Some(id) = rest.strip_suffix("/events") {
        events::full(&principal)?;
        let integer = |key: &str| {
            query
                .get(key)
                .filter(|v| !v.is_empty())
                .map(|s| {
                    python::int(s).ok_or_else(|| {
                        refused(
                            StatusCode::BAD_REQUEST,
                            format!("invalid literal for int() with base 10: '{s}'"),
                        )
                    })
                })
                .transpose()
        };
        let page = events::page(
            &app,
            id,
            integer("after")?.unwrap_or(0),
            integer("limit")?.unwrap_or(100),
            integer("through")?,
        )
        .await?;
        return match query.get("format").map(String::as_str).unwrap_or("json") {
            "" | "json" => Ok(Json(page).into_response()),
            "jsonl" => Ok((
                [(header::CONTENT_TYPE, "application/x-ndjson")],
                events::jsonl(&page),
            )
                .into_response()),
            _ => Err(refused(StatusCode::BAD_REQUEST, "unsupported event format")),
        };
    }
    if let Some(artifact_id) = rest.strip_suffix("/html") {
        return page_for_a_browser(&app, artifact_id.trim_matches('/'), &principal, presented)
            .await;
    }
    if let Some(artifact_id) = rest.strip_suffix("/revisions") {
        return revisions(&app, artifact_id.trim_matches('/'), &query).await;
    }
    if let Some(artifact_id) = rest.strip_suffix("/export") {
        return export(&app, artifact_id.trim_matches('/'), &principal, presented);
    }
    let Some(mut row) = find(&app, rest) else {
        return Err(refused(StatusCode::NOT_FOUND, "artifact not found"));
    };
    hydrate_plan_row(&app, &mut row).await;
    // A render spec is read whole only by a client that can see it.
    if row["type"] == spec::KIND {
        let opened = match spec_of(&app, rest) {
            Some(artifact) if render_spec::capable(&app, &headers).allows(&artifact) => {
                render_spec::opened(row, &artifact)?
            }
            _ => row,
        };
        return Ok(Json(json!({ "artifact": opened })).into_response());
    }
    // Only this one representation is known here; any other is the artifact as it is.
    let flat = query
        .get("representation")
        .is_some_and(|given| given == "flat-v1");
    let row = shown(
        &app,
        row,
        if flat { "flat-v1" } else { "" },
        render_spec::Access::default(),
    )
    .await;
    Ok(Json(json!({ "artifact": row })).into_response())
}

/// `GET /artifacts/<id>/export` (R137, the Python Host's PR 474): what a move to another Host
/// needs of a render spec, whatever the caller's display negotiation, for the administrator
/// only: any device is refused, limited or full. `{kind: "render_spec", render_spec: {artifact,
/// stored, submission}}`: the row as it is listed, the payload as it is kept, and the answer
/// that was accepted with what became of it, or none (`render_spec_store.export`). Another kind
/// is refused in words, its kind beside them, so that a kind can be added later.
pub(super) fn export(
    app: &App,
    artifact_id: &str,
    principal: &Principal,
    presented: Presented,
) -> Result<Response, ApiError> {
    // The administrator's token from the Authorization header only: never one an address
    // carries, nor a browser's cookie, for a route that hands out a user's answers.
    let by_header = matches!(presented, Presented::Header | Presented::Nowhere);
    if *principal != Principal::Administrator || !by_header {
        return Err(refused(StatusCode::FORBIDDEN, "administrator only"));
    }
    let Some(row) = find(app, artifact_id) else {
        return Err(refused(StatusCode::NOT_FOUND, "not found"));
    };
    let Some(artifact) = spec_of(app, artifact_id) else {
        let kind = row["type"].as_str().unwrap_or_default().to_string();
        let said = json!({ "error": format!("export is not available for {kind} artifacts"), "kind": kind });
        return Ok((StatusCode::CONFLICT, Json(said)).into_response());
    };
    // The first answer that was taken: a spec is answered once.
    let accepted = artifact
        .submissions
        .iter()
        .min_by(|a, b| (a.created_at, &a.submission_id).cmp(&(b.created_at, &b.submission_id)));
    let submission = accepted.map_or(Value::Null, |taken| {
        json!({
            "submission_id": taken.submission_id,
            "version": taken.version,
            "answers": taken.answers.clone().unwrap_or(Value::Null),
            "accepted_at": taken.created_at,
            "payload_hash": taken.payload_hash,
            "synthesize_audio": taken.synthesize_audio,
            "delivery_status": taken.status(),
            "delivered_at": taken.delivered_at,
        })
    });
    let body = json!({
        "kind": spec::KIND,
        "render_spec": { "artifact": row, "stored": artifact.payload, "submission": submission },
    });
    Ok(Json(body).into_response())
}

/// `GET /artifacts/<id>/html`: a report's page as a browser is given it, behind the policy
/// that keeps it from reaching anything the artifact does not name. The page's own scripts
/// can read the address it was fetched by, so a token in the address is refused; and a
/// device that may only read and send does not get pages that run.
pub(super) async fn page_for_a_browser(
    app: &App,
    artifact_id: &str,
    principal: &Principal,
    presented: Presented,
) -> Result<Response, ApiError> {
    let limited = matches!(
        principal,
        Principal::Device {
            scope: Scope::Limited,
            ..
        }
    );
    if limited {
        return Err(refused(
            StatusCode::FORBIDDEN,
            "full device access required",
        ));
    }
    // Where the token that let the request in was found, not which headers came with it.
    if presented == Presented::Address {
        return Err(refused(
            StatusCode::FORBIDDEN,
            "send the credential in a header or cookie, not the URL",
        ));
    }
    let artifact = {
        let fleet = Fleet::of(app);
        let held = fleet.holder(artifact_id, false);
        held.and_then(|member| {
            member
                .agent
                .view()
                .books
                .artifacts
                .get(artifact_id)
                .cloned()
        })
    };
    let Some((artifact, page)) = artifact
        .filter(|artifact| artifact.kind == "html_form")
        .and_then(|artifact| artifact.page.clone().map(|page| (artifact, page)))
    else {
        return Err(refused(StatusCode::NOT_FOUND, "HTML artifact not found"));
    };
    let content = page_of(app, &page).await.unwrap_or_default();
    let (body, policy) = reports::rendered(&artifact.payload, &content);
    let mut response = (
        [
            (header::CONTENT_TYPE, "text/html; charset=utf-8"),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
            (header::REFERRER_POLICY, "no-referrer"),
        ],
        body,
    )
        .into_response();
    if let Ok(policy) = HeaderValue::from_str(&policy) {
        response
            .headers_mut()
            .insert(header::CONTENT_SECURITY_POLICY, policy);
    }
    Ok(response)
}

/// `GET /artifacts/<id>/revisions`: what a report was, version by version, or one version
/// of it with its page.
pub(super) async fn revisions(
    app: &App,
    artifact_id: &str,
    query: &std::collections::HashMap<String, String>,
) -> Result<Response, ApiError> {
    let not_found = |why: String| refused(StatusCode::NOT_FOUND, why);
    let number = |key: &str, otherwise: i64| match query.get(key) {
        None => Ok(otherwise),
        Some(given) => given
            .trim()
            .parse::<i64>()
            .map_err(|_| not_found(format!("invalid literal for int() with base 10: '{given}'"))),
    };
    let (limit, offset) = (number("limit", 50)?, number("offset", 0)?);
    let version = query.get("version").map(String::as_str);
    let answer = report_history(app, artifact_id, version, limit, offset).await?;
    Ok(Json(answer).into_response())
}

/// What a report was, as `GET /artifacts/<id>/revisions` answers it: its versions, or one
/// of them with its page.
pub(crate) async fn report_history(
    app: &App,
    artifact_id: &str,
    version: Option<&str>,
    limit: i64,
    offset: i64,
) -> Result<Value, ApiError> {
    let not_found = |why: String| refused(StatusCode::NOT_FOUND, why);
    let asked = {
        let fleet = Fleet::of(app);
        let held = fleet.holder(artifact_id, false);
        held.map(|member| {
            let view = member.agent.view();
            view.books
                .artifacts
                .revisions(artifact_id, version, limit, offset)
        })
    };
    let asked = asked.unwrap_or_else(|| {
        Err(Refused {
            why: Why::Value,
            message: "read-only report not found".to_string(),
        })
    });
    match asked.map_err(|why| not_found(why.message))? {
        Revisions::Listed(listed) => Ok(json!({ "revisions": listed })),
        Revisions::One(mut one) => {
            // The page of that version, back in its payload.
            if let Some(page) = one.get_mut("payload").and_then(reports::named_page) {
                let content = page_of(app, &page).await.unwrap_or_default();
                one["payload"]["content"] = json!(content);
            }
            Ok(json!({ "revision": one }))
        }
    }
}

pub(super) async fn create_artifact(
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
pub(super) async fn made(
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
pub(super) async fn post_artifact(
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
pub(super) async fn submit(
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
pub(super) async fn take_back(app: &App, artifact_id: &str, submission_id: &str) -> Result<Value, ApiError> {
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
pub(super) async fn changed_as(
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

