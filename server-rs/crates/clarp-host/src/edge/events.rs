//! The stream of events (`GET /events`): what the hub numbered, filtered by the modules a
//! client follows, with chat previews, live turns and catch-up after a reconnect.

use super::*;

#[derive(Debug, Deserialize)]
pub(super) struct EventsQuery {
    pub(super) last_event_id: Option<u64>,
    /// The agents whose turns the connection wants to be shown as they run, by session or
    /// id, with commas between them: `*` for every one, nothing for the status lines alone.
    /// A connection that does not say `live` at all is sent no `live` events.
    pub(super) live: Option<String>,
    /// `1`: a `transcript-updated` carries the rows it stands for, where they are few and small
    /// (feature `events_rows`).
    pub(super) rows: Option<String>,
    /// `0`: the rows leave out what a watcher or the Host's own routine began, as `/log`'s
    /// `include_automated=0` (feature `events_rows_options`).
    pub(super) rows_automated: Option<String>,
    /// `auto`: the rows follow the chat's coordination setting, as `/log`'s `coordination=auto`
    /// (feature `events_rows_options`).
    pub(super) rows_coordination: Option<String>,
    /// `1`: a resume and a lag are caught up compacted, told first, and never cut; no replay
    /// without `Last-Event-ID` (feature `compact_resume`).
    pub(super) compact: Option<String>,
    /// `1`: the stream says its id first, and `POST /events/{id}/live` changes what it follows
    /// (feature `events_live_change`).
    pub(super) live_change: Option<String>,
    /// `1`: of a chat not both followed and on screen the stream sends a preview in place of
    /// its changes (feature `events_chat_previews`).
    pub(super) chat_previews: Option<String>,
    /// The chats whose panes are on screen, as `live` names them: shown whole where followed
    /// too (feature `events_chat_previews`).
    pub(super) visible: Option<String>,
    /// Comma-separated optional module keys whose SSE frames should be skipped on this stream
    /// (e.g. `teams,stories,dashboards,intentions,calls,voice,janitors`). Core events and
    /// heartbeats are never excluded.
    pub(super) exclude_modules: Option<String>,
}

/// Whether a query's option is set.
pub(super) fn opted(value: Option<&str>) -> bool {
    matches!(value.map(str::trim), Some("1" | "true" | "yes"))
}

/// A list of sessions or agent ids in a request's body, as `live=` names them; `None` where
/// it is not a list of texts.
pub(super) fn names_in(value: &Value) -> Option<Vec<&str>> {
    value
        .as_array()?
        .iter()
        .map(Value::as_str)
        .collect::<Option<Vec<&str>>>()
}

/// A set of chats as a change answers and the stream says it: in order.
pub(super) fn sorted(names: HashSet<String>) -> Vec<String> {
    let mut names: Vec<String> = names.into_iter().collect();
    names.sort();
    names
}

/// Whose stream it is, for a change of what it follows: a device by its id, the Host's
/// own token, or the agent named by its signed turn.
pub(super) fn stream_owner(principal: &Principal, caller: Option<&ToolCaller>) -> Option<String> {
    match principal {
        Principal::Device { device_id, .. } => Some(format!("device:{device_id}")),
        Principal::Administrator => Some("administrator".to_string()),
        Principal::Tools => caller.map(|caller| format!("agent:{}", caller.agent_id)),
    }
}

/// `POST /events/{stream_id}/live` `{"live": [...]}`: what an open stream of the caller's follows
/// from its `live-changed` on, named as `live=` names it (feature `events_live_change`). On a
/// stream that shows previews, `"visible": [...]` sets the chats on screen with it, both taking
/// effect at the same `live-changed` (feature `events_chat_previews`). 404 for a stream that
/// ended or that another token opened.
pub(super) async fn change_live(
    State(app): State<App>,
    Extension(principal): Extension<Principal>,
    caller: Option<Extension<ToolCaller>>,
    Path(stream_id): Path<String>,
    Json(body): Json<Value>,
) -> Result<Json<Value>, ApiError> {
    let Some(named) = names_in(&body["live"]) else {
        return Err(ApiError::new(
            StatusCode::BAD_REQUEST,
            "live must be a list of sessions or agent ids",
        ));
    };
    // What the body says of the chats on screen, judged by the stream once it is known to be the
    // caller's and to show previews: absent keeps them, a list (`[]` too) sets them, anything
    // else, `null` included, is refused there and ignored by any other stream.
    let visible = match body.get("visible") {
        None => crate::live_change::Visible::Kept,
        Some(value) => names_in(value).map_or(crate::live_change::Visible::NotAList, |named| {
            crate::live_change::Visible::Set(sorted(crate::live_change::followed(named)))
        }),
    };
    let live = sorted(crate::live_change::followed(named));
    let owner = stream_owner(&principal, caller.as_ref().map(|caller| &caller.0))
        .ok_or_else(|| ApiError::new(StatusCode::NOT_FOUND, "stream not found"))?;
    match app.hub.streams.change(&stream_id, &owner, live, visible) {
        crate::live_change::Changed::Taken(change) => {
            let mut answer = json!({
                "ok": true,
                "stream_id": stream_id,
                "live": change.live,
            });
            if let Some(visible) = change.visible {
                answer["visible"] = json!(visible);
            }
            Ok(Json(answer))
        }
        crate::live_change::Changed::Unknown => {
            Err(ApiError::new(StatusCode::NOT_FOUND, "stream not found"))
        }
        crate::live_change::Changed::NotAList => Err(ApiError::new(
            StatusCode::BAD_REQUEST,
            "visible must be a list of sessions or agent ids",
        )),
    }
}

/// The rows a `transcript-updated` stands for, as `/log` answers a delta from its `rows_from`
/// with `include_tool_details=0` and the connection's own options (`include_automated`, and
/// `coordination=auto` where asked), put in the event for a connection that asked (`carried`):
/// read once for every connection that asks with the same options, and not waited for past
/// `carried::WITHIN`. `None`: the event goes as it is.
pub(super) async fn with_rows(
    app: &App,
    published: &Published,
    options: crate::carried::Options,
) -> Option<crate::carried::Carried> {
    if !published.has_rows_from {
        return None;
    }
    let read = || {
        rows_of(
            app.clone(),
            published.json.clone(),
            Arc::clone(&published.id_str),
            options,
        )
    };
    app.hub
        .carried
        .get(published.id, options, crate::carried::WITHIN, read)
        .await
}

pub(super) async fn rows_of(
    app: App,
    json: crate::hub::SharedStr,
    id_str: Arc<str>,
    options: crate::carried::Options,
) -> Option<crate::carried::Carried> {
    let mut event: Value = serde_json::from_str(&json).ok()?;
    if event["type"] != "transcript-updated" {
        return None;
    }
    let from = event["rows_from"].as_u64().filter(|from| *from > 0)?;
    let query = LogQuery {
        session: event["session"].as_str()?.to_string(),
        limit: Some(crate::carried::ROWS_MAX),
        after_revision: Some(from),
        include_automated: Some(if options.automated { "1" } else { "0" }.to_string()),
        include_tool_details: Some("0".to_string()),
        coordination: options.coordination.then(|| "auto".to_string()),
        ..LogQuery::default()
    };
    let session = event["session"].as_str()?.to_string();
    let answer = log_answer(&app, query).await.ok()?;
    let visibility = answer["coordination"]["visibility"]
        .as_str()
        .map(str::to_string);
    crate::carried::carry(&mut event, answer, options.coordination).then(|| {
        let (json, sse_frame) = crate::hub::frame_value_with_id(&event, &id_str);
        crate::carried::Carried {
            json,
            sse_frame,
            session,
            visibility,
        }
    })
}

pub(super) fn numbered(published: &Published) -> axum::body::Bytes {
    published.sse_frame.clone()
}

pub(super) fn unnumbered(event: &Value) -> axum::body::Bytes {
    crate::hub::format_sse_value_frame(event)
}

pub(super) const AGENT_ROSTER_FRAME: &[u8] = b"data: {\"type\":\"agent-roster\"}\n\n";

pub(super) fn sse_response<S>(frames: S) -> Response
where
    S: Stream<Item = Result<axum::body::Bytes, Infallible>> + Send + 'static,
{
    let mut response = Response::new(axum::body::Body::from_stream(frames));
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/event-stream"),
    );
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
    response
}

/// Whether an event is one this client is not to be told: a ring it may not be told of.
/// Checked via pre-extracted metadata (`is_ring` + `ring_id`) with zero JSON re-parsing.
pub(super) async fn not_for(app: &App, published: &Published, principal: &str) -> bool {
    if !published.is_ring {
        return false;
    }
    if principal.is_empty() {
        return true;
    }
    // A ring is shown to whom the recovered calls say. The stream answers before the start has
    // recovered them (issue 935): a ring that comes first waits for them, and the stream behind
    // it, so that it is neither shown to the wrong reader, lost, nor told out of order.
    app.start.calls_recovered().await;
    let ring_id = published.ring_id.as_deref().unwrap_or("");
    !app.calls.shows(app, ring_id, principal).await
}

pub(super) async fn events(
    State(app): State<App>,
    Extension(principal): Extension<Principal>,
    caller: Option<Extension<ToolCaller>>,
    headers: HeaderMap,
    Query(query): Query<EventsQuery>,
) -> Response {
    // App clients mark their stream connected on a successful HTTP response.
    // Keep that boundary behind the reservation, with the usual final notice
    // if this Host stops while a client is waiting.
    let stopped = app.hub.event_numbers_pending()
        && tokio::select! {
            biased;
            () = app.hub.closing() => true,
            () = app.hub.event_numbers_ready() => false,
        };
    let frames = if stopped {
        let farewell = app.hub.farewell_frame().map(Ok);
        Either::Left(stream::iter(farewell))
    } else {
        Either::Right(event_frames(app, principal, caller, headers, query))
    };
    sse_response(frames)
}

pub(super) fn event_frames(
    app: App,
    principal: Principal,
    caller: Option<Extension<ToolCaller>>,
    headers: HeaderMap,
    query: EventsQuery,
) -> impl Stream<Item = Result<axum::body::Bytes, Infallible>> {
    // Rings belong to devices or the administrator, each under its own identity.
    let listener = match &principal {
        Principal::Device { device_id, .. } => device_id.clone(),
        Principal::Administrator => clarp_kernel::calls::ADMINISTRATOR.to_string(),
        Principal::Tools => String::new(),
    };
    let after = headers
        .get("last-event-id")
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.trim().parse().ok())
        .or(query.last_event_id);
    let compact = matches!(
        query.compact.as_deref().map(str::trim),
        Some("1" | "true" | "yes")
    );
    let rows = matches!(
        query.rows.as_deref().map(str::trim),
        Some("1" | "true" | "yes")
    );
    // The `/log` options the rows are read with (feature `events_rows_options`).
    let options = crate::carried::Options {
        automated: !matches!(
            query.rows_automated.as_deref().map(str::trim),
            Some("0" | "false" | "no")
        ),
        coordination: query
            .rows_coordination
            .as_deref()
            .map(str::trim)
            .is_some_and(|said| said.eq_ignore_ascii_case("auto")),
    };
    // The turns the connection asked to be shown as they run. What they show is never kept:
    // nothing of it is among what was missed.
    let wanted: Option<HashSet<String>> = query
        .live
        .map(|live| crate::live_change::followed(live.split(',')));
    // A stream that sends the chats it does not show whole as previews, and the chats on
    // screen it opened with (feature `events_chat_previews`). Only a stream that names what it
    // follows when it opens (`live=`, empty for the list alone) takes them; one without `live`
    // is an ordinary stream for as long as it lasts, whatever it is later told to follow.
    let previews = (opted(query.chat_previews.as_deref()) && wanted.is_some()).then(|| {
        let visible = query.visible.as_deref().unwrap_or("").split(',');
        crate::chat_previews::Previews::new(crate::live_change::followed(visible))
    });
    // A stream whose chats may change while it is open: its id is its first word.
    let changing = if opted(query.live_change.as_deref()) {
        stream_owner(&principal, caller.as_ref().map(|caller| &caller.0)).map(|owner| {
            let visible = previews
                .as_ref()
                .map(|previews| sorted(previews.visible.clone()));
            app.hub.streams.open(owner, visible)
        })
    } else {
        None
    };
    // A chat watched live by one of the owner's apps is a chat open on his device: its agent's
    // lanes are his while the connection lasts (the owner's rule of 25 Nov 2026). Only a paired
    // device or the Host's own token, which the app on the Host's machine presents, counts;
    // an agent's tool token never makes a chat his.
    let owners = matches!(
        principal,
        Principal::Device { .. } | Principal::Administrator
    );
    let watched = wanted.map(|wanted| {
        let marks = if owners {
            ViewMarks::start(&app, &wanted)
        } else {
            ViewMarks(None)
        };
        (wanted, app.hub.watch(), marks)
    });
    let module_filter = crate::hub::ModuleFilter::from_host_and_query(
        &app.config.modules,
        query.exclude_modules.as_deref(),
    );
    let followed = watched.as_ref().map(|(wanted, _, _)| wanted);
    let given = |published: &Published| {
        module_filter.allows(published.module) && replayed(previews.as_ref(), followed, published)
    };
    let (mut first, live, last) = if compact {
        // A client that asked to be caught up compacted and resumes having missed something is
        // told so first, then given the newest of what it missed (feature `compact_resume`,
        // issue 882). One that missed nothing, or names no event (it reads the snapshot
        // anyway), is given the word to look at everything.
        let resumed = app.hub.resume(after);
        let gap = after.is_some() && (!resumed.missed.is_empty() || resumed.truncated);
        let first = if gap {
            catch_up(resumed.missed, resumed.truncated, &given)
        } else {
            VecDeque::from([Frame::Ready(axum::body::Bytes::from_static(
                AGENT_ROSTER_FRAME,
            ))])
        };
        (first, resumed.live, resumed.head)
    } else {
        // First what the client missed, then the word to look at everything: whatever happened
        // while it was away for longer than the hub remembers, the snapshot and the
        // conversations will tell. Older apps take that word as the end of the replay.
        let (missed, live) = app.hub.subscribe(after);
        let mut first = VecDeque::with_capacity(missed.len() + 1);
        for published in &missed {
            if given(published) {
                first.push_back(Frame::of(published));
            }
        }
        first.push_back(Frame::Ready(axum::body::Bytes::from_static(
            AGENT_ROSTER_FRAME,
        )));
        (first, live, 0)
    };
    if let Some(held) = &changing {
        first.push_front(Frame::Ready(unnumbered(
            &json!({ "type": "stream", "stream_id": held.id }),
        )));
    }
    let clock = app.clock.clone();
    // The stream ends the moment the Host is told to stop, not when its process is gone: its
    // apps reconnect to the next Host about five seconds sooner (issue 880).
    let closing = Some(Box::pin(app.hub.closing()));
    stream::unfold(
        (
            first,
            live,
            watched,
            closing,
            last,
            HashMap::new(),
            changing,
            previews,
        ),
        move |(
            mut first,
            mut live,
            mut watched,
            mut closing,
            mut last,
            mut read_under,
            mut changing,
            mut previews,
        )| {
            let clock = clock.clone();
            let (app, listener) = (app.clone(), listener.clone());
            async move {
                // A heartbeat is due this long after the last thing that was sent, whatever was
                // heard meanwhile and was not for this connection.
                let beat_at = tokio::time::Instant::now() + HEARTBEAT;
                loop {
                    // What waits to be sent goes in its order. A replayed ring is judged here, when
                    // its turn comes: what came before it is sent already, and what comes after it
                    // waits behind it (issue 935).
                    let hidden = |published: Arc<Published>| {
                        let (app, listener) = (app.clone(), listener.clone());
                        async move { not_for(&app, &published, &listener).await }
                    };
                    if let Some(event) = next_frame(&mut first, hidden).await {
                        return Some((
                            Ok(event),
                            (
                                first, live, watched, closing, last, read_under, changing, previews,
                            ),
                        ));
                    }
                    // The Host stopped and its last word was sent: the stream ends.
                    let stopping = closing.as_mut()?;
                    // What a turn shows, for a connection that asked for it; for one that did
                    // not, a wait that never ends.
                    let shown = async {
                        match watched.as_mut() {
                            Some((_, shown, _)) => shown.recv().await,
                            None => std::future::pending().await,
                        }
                    };
                    // A change of what it follows, for a stream that may be changed.
                    let changed = async {
                        match changing.as_mut() {
                            Some(held) => held.changes.changed().await.is_ok(),
                            None => std::future::pending().await,
                        }
                    };
                    // The chat previews that are due, each made as its agent stands now: before
                    // anything else that waits, so that a busy Host never holds them back.
                    if let Some(previews) = previews.as_mut()
                        && previews
                            .next_due()
                            .is_some_and(|at| at <= tokio::time::Instant::now())
                    {
                        let directory = app.fleet.directory();
                        let now = tokio::time::Instant::now();
                        for preview in previews.take_due(&directory, now) {
                            first.push_back(Frame::Ready(unnumbered(&preview)));
                        }
                        continue;
                    }
                    // The next chat preview that is due, for a stream that shows them.
                    let due_at = previews
                        .as_ref()
                        .and_then(crate::chat_previews::Previews::next_due);
                    let due = async {
                        match due_at {
                            Some(at) => tokio::time::sleep_until(at).await,
                            None => std::future::pending().await,
                        }
                    };
                    let heard = tokio::time::timeout_at(beat_at, async {
                        tokio::select! {
                            biased;
                            () = stopping => Heard::Closing,
                            published = live.recv() => Heard::Event(published),
                            open = changed => Heard::Changed(open),
                            shown = shown => Heard::Shown(shown),
                            () = due => Heard::Due,
                        }
                    })
                    .await;
                    let event = match heard {
                        Ok(Heard::Event(Ok(published))) => {
                            // What this connection stands at, for a catch-up after a lag.
                            if published.id != 0 {
                                last = last.max(published.id);
                            }
                            // Skip SSE frames belonging to disabled Host modules or client-excluded
                            // optional modules while keeping `last` monotonic for catch-up/resume.
                            if !module_filter.allows(published.module) {
                                continue;
                            }
                            // Of a chat it previews, the change is folded into its preview; a
                            // send's receipt goes on as well.
                            if let Some(previews) = previews.as_mut() {
                                let followed = watched.as_ref().map(|(wanted, _, _)| wanted);
                                let fate = crate::chat_previews::fate_meta_refs(
                                    published.preview.as_ref(),
                                    |session, agent_id| {
                                        previews.full_refs(followed, session, agent_id)
                                    },
                                );
                                match fate {
                                    crate::chat_previews::FateRef::Send => {}
                                    crate::chat_previews::FateRef::SendAndPreview {
                                        session,
                                        agent_id,
                                    } => {
                                        previews.changed_refs(
                                            session,
                                            agent_id,
                                            tokio::time::Instant::now(),
                                        );
                                    }
                                    crate::chat_previews::FateRef::Preview {
                                        session,
                                        agent_id,
                                    } => {
                                        previews.changed_refs(
                                            session,
                                            agent_id,
                                            tokio::time::Instant::now(),
                                        );
                                        continue;
                                    }
                                }
                            }
                            // A ring this client may not be told of is passed over.
                            if not_for(&app, &published, &listener).await {
                                continue;
                            }
                            // What it stands for, to a connection that asked for its rows.
                            let carried = if rows {
                                with_rows(&app, &published, options).await
                            } else {
                                None
                            };
                            // Rows read under another coordination visibility than this
                            // connection's last rows of the chat are not carried: the client
                            // reads `/log`, which tells it to read the chat anew
                            // (`replace_required`), as it would have without the rows.
                            let carried = carried.filter(|carried| {
                                let Some(visibility) = &carried.visibility else {
                                    return true;
                                };
                                let before: Option<String> =
                                    read_under.insert(carried.session.clone(), visibility.clone());
                                before.is_none_or(|before| before == *visibility)
                            });
                            match carried {
                                Some(carried) => carried.sse_frame,
                                None => numbered(&published),
                            }
                        }
                        Ok(Heard::Shown(Ok(shown))) => {
                            let wanted = watched.as_ref().map(|(wanted, _, _)| wanted);
                            let told = match previews.as_mut() {
                                // A chat it previews is sent its turn ops alone; its status
                                // goes into its preview.
                                Some(previews) => {
                                    let whole = previews.full_refs(
                                        wanted,
                                        &shown.session,
                                        &shown.agent_id,
                                    );
                                    if !whole {
                                        previews.changed_refs(
                                            &shown.session,
                                            &shown.agent_id,
                                            tokio::time::Instant::now(),
                                        );
                                    }
                                    shown.for_previews_frame(whole)
                                }
                                None => wanted.and_then(|wanted| shown.for_one_frame(wanted)),
                            };
                            match told {
                                Some(frame) => frame,
                                // Not for this connection.
                                None => continue,
                            }
                        }
                        // A preview is due: made at the top of the loop.
                        Ok(Heard::Due) => continue,
                        // A client that fell too far behind and asked to be caught up is not cut
                        // off: it is told so, given the newest of what it missed from the kept
                        // events, and goes on live (feature `compact_resume`). Of what turns
                        // showed it asks anew: the next `live` event's `lseq` shows it the gap.
                        Ok(Heard::Event(Err(RecvError::Lagged(_)))) if compact => {
                            let caught = app.hub.resume(Some(last));
                            live = caught.live;
                            last = caught.head;
                            // The app reads the snapshot after it: no preview is due for what
                            // came before, and the next of each chat says all of it.
                            if let Some(previews) = previews.as_mut() {
                                previews.resynced();
                            }
                            let followed = watched.as_ref().map(|(wanted, _, _)| wanted);
                            let given = |published: &Published| {
                                module_filter.allows(published.module)
                                    && replayed(previews.as_ref(), followed, published)
                            };
                            first = catch_up(caught.missed, caught.truncated, &given);
                            continue;
                        }
                        Ok(Heard::Shown(Err(RecvError::Lagged(_)))) if compact => continue,
                        // Any other client that fell too far behind is cut off, as always. It
                        // reconnects, and what it missed is given to it then; of what turns showed
                        // it asks anew.
                        Ok(
                            Heard::Event(Err(RecvError::Lagged(_) | RecvError::Closed))
                            | Heard::Shown(Err(RecvError::Lagged(_) | RecvError::Closed)),
                        ) => return None,
                        // The Host stops: its last word, where it said one (`host-updating`,
                        // feature `agent_availability`), and then the stream ends.
                        Ok(Heard::Closing) => {
                            closing = None;
                            app.hub.farewell_frame()?
                        }
                        // From here on it follows what it was told, and says so.
                        Ok(Heard::Changed(true)) => {
                            let change = changing
                                .as_mut()
                                .and_then(|held| held.changes.borrow_and_update().clone());
                            let named = change
                                .as_ref()
                                .map(|change| change.live.clone())
                                .unwrap_or_default();
                            let wanted =
                                crate::live_change::followed(named.iter().map(String::as_str));
                            // Both sets take effect here together: a chat now shown whole is
                            // previewed no more from this event on.
                            let visible = change.and_then(|change| change.visible);
                            if let (Some(previews), Some(visible)) =
                                (previews.as_mut(), visible.as_ref())
                            {
                                let on = crate::live_change::followed(
                                    visible.iter().map(String::as_str),
                                );
                                previews.moved(Some(&wanted), on);
                            }
                            let marks = if owners {
                                ViewMarks::start(&app, &wanted)
                            } else {
                                ViewMarks(None)
                            };
                            match watched.as_mut() {
                                Some((held, _, held_marks)) => {
                                    *held = wanted;
                                    *held_marks = marks;
                                }
                                None => watched = Some((wanted, app.hub.watch(), marks)),
                            }
                            let mut said = json!({ "type": "live-changed", "live": named });
                            if let Some(visible) = visible {
                                said["visible"] = json!(visible);
                            }
                            unnumbered(&said)
                        }
                        Ok(Heard::Changed(false)) => {
                            changing = None;
                            continue;
                        }
                        Err(_) => axum::body::Bytes::from(format!(
                            "event: heartbeat\ndata: {{\"type\":\"heartbeat\",\"ts\":{}}}\n\n",
                            clock.now_ms()
                        )),
                    };
                    return Some((
                        Ok(event),
                        (
                            first, live, watched, closing, last, read_under, changing, previews,
                        ),
                    ));
                }
            }
        },
    )
}

/// Whether a replay or a catch-up gives an event: on a stream that shows previews, not the
/// changes of a chat it previews (feature `events_chat_previews`), of which the snapshot the app
/// reads after it says the newest. A send's receipt is given as every other event is; no
/// preview is made for it, since the snapshot read after the replay says the chat as it is now.
pub(super) fn replayed(
    previews: Option<&crate::chat_previews::Previews>,
    followed: Option<&HashSet<String>>,
    published: &Published,
) -> bool {
    previews.is_none_or(|previews| {
        !matches!(
            crate::chat_previews::fate_meta_refs(published.preview.as_ref(), |session, agent_id| {
                previews.full_refs(followed, session, agent_id)
            }),
            crate::chat_previews::FateRef::Preview { .. }
        )
    })
}

/// What a connection is given of a gap: the marker, then the newest of what it missed, each with
/// its own number, in order, then the word to look at everything that ends every replay (feature
/// `compact_resume`): the marker only says where the catch-up starts.
pub(super) fn catch_up(
    missed: Vec<Arc<Published>>,
    truncated: bool,
    replayed: &(dyn Fn(&Published) -> bool + Sync),
) -> VecDeque<Frame> {
    let (given, skipped) = crate::catch_up::compacted(missed);
    // On a stream that shows previews, what a preview stands for is not given either.
    let (given, previewed): (Vec<_>, Vec<_>) = given.into_iter().partition(|p| replayed(p));
    let skipped = skipped + previewed.len();
    let mut out = VecDeque::with_capacity(given.len() + 2);
    out.push_back(Frame::Ready(unnumbered(&crate::catch_up::marker(
        truncated, skipped,
    ))));
    for published in &given {
        out.push_back(Frame::of(published));
    }
    out.push_back(Frame::Ready(axum::body::Bytes::from_static(
        AGENT_ROSTER_FRAME,
    )));
    out
}

/// A frame a stream still has to send, in order: one that is ready, or an event that may be a
/// ring, judged for its reader only when its turn comes ([`not_for`], issue 935). A ring that
/// waits for the calls to be recovered then holds only what comes after it, never the stream's
/// answer or what was ready before it.
pub(super) enum Frame {
    Ready(axum::body::Bytes),
    Judged(Arc<Published>),
}

/// The next of the frames that wait to be sent, in their order: a frame that may be a ring is
/// judged when its turn comes, and passed over where `hidden` says its reader may not be told of
/// it. `None` once none waits.
pub(super) async fn next_frame<F, Judging>(
    first: &mut VecDeque<Frame>,
    mut hidden: F,
) -> Option<axum::body::Bytes>
where
    F: FnMut(Arc<Published>) -> Judging,
    Judging: std::future::Future<Output = bool>,
{
    while let Some(frame) = first.pop_front() {
        match frame {
            Frame::Ready(event) => return Some(event),
            Frame::Judged(published) => {
                if !hidden(published.clone()).await {
                    return Some(numbered(&published));
                }
            }
        }
    }
    None
}

impl Frame {
    pub(super) fn of(published: &Arc<Published>) -> Self {
        if published.is_ring {
            Self::Judged(published.clone())
        } else {
            Self::Ready(numbered(published))
        }
    }
}

/// Marks the chats a connection watches live as open, for their agents' lanes, every
/// `lane::VIEW_MARK_EVERY` while the connection lasts. Ends with the connection.
pub(super) struct ViewMarks(pub(super) Option<tokio::task::JoinHandle<()>>);

impl ViewMarks {
    pub(super) fn start(app: &App, sessions: &HashSet<String>) -> Self {
        let agents: Vec<String> = sessions
            .iter()
            .filter_map(|session| app.member(session))
            .map(|member| member.record.agent_id.clone())
            .collect();
        if agents.is_empty() {
            return Self(None);
        }
        let run = app.config.run_dir.clone();
        Self(Some(tokio::spawn(async move {
            loop {
                let (run, agents) = (run.clone(), agents.clone());
                let _ = tokio::task::spawn_blocking(move || {
                    for agent in &agents {
                        crate::lane::mark_owners_view(&run, agent);
                    }
                })
                .await;
                tokio::time::sleep(crate::lane::VIEW_MARK_EVERY).await;
            }
        })))
    }
}

impl Drop for ViewMarks {
    fn drop(&mut self) {
        if let Some(task) = self.0.take() {
            task.abort();
        }
    }
}

/// What a connection that listens heard: an event every connection is sent, or something a
/// turn shows.
pub(super) enum Heard {
    Event(Result<Arc<Published>, RecvError>),
    Shown(Result<Arc<crate::hub::Shown>, RecvError>),
    /// The Host is stopping: the stream ends (issue 880).
    Closing,
    /// What the stream follows was changed (`true`), or can no longer be (`false`).
    Changed(bool),
    /// A chat preview is due (feature `events_chat_previews`).
    Due,
}
