use super::super::*;
use super::rows::{
    AgentRows, PrefetchedRows, SnapshotQuery, TypedAgentRows, WireSnapshot, agent_rows,
    agent_rows_typed,
};

/// `GET /agents/{session}`: one agent's row (or a janitor's), exactly as `GET
/// /agents/snapshot` has it now, put away or not (feature `agent_row`, issue 809). An app
/// reads it for an `agent-roster` event about one agent that does not carry its change,
/// in place of the whole snapshot. A reader who may not read the agent is given the row as
/// the snapshot gives it that reader (`crate::bound_privacy`); a session the Host does not
/// have is 404.
pub(in crate::edge) async fn one_agent(
    State(app): State<App>,
    Extension(principal): Extension<Principal>,
    Path(session): Path<String>,
    headers: HeaderMap,
) -> Response {
    let directory = app.fleet.directory();
    let session = session.trim();
    let Some(member) = directory.by_session_any(session) else {
        let why = format!("No agent session: {session}");
        let told = json!({ "error": "agent_not_found", "message": why });
        return (StatusCode::NOT_FOUND, Json(told)).into_response();
    };
    let agent_id = member.record.agent_id.clone();
    let limited = matches!(
        principal,
        Principal::Device {
            scope: Scope::Limited,
            ..
        }
    );
    if is_owner_reader(&principal, &headers) {
        let now_ms = app.clock.now_ms();
        let view = member.agent.view();
        let alive_ms = relevant_alive_ms(member, &view, now_ms);
        let mut cache_probe = if !crate::agent_transit::has_running()
            && let Some(owners_stamp) =
                crate::owner::FileStamp::snapshot_stamp(app.config.speech_keys.as_deref())
            && let Some(forks_stamp) = crate::owner::FileStamp::snapshot_stamp(
                crate::config::host_config_file().as_deref(),
            )
            && let Some(quota_auth_stamps) = quota_auth_stamps()
            && let Some(faces_stamps) = faces_dir_stamps(&app)
        {
            let directory_epoch = app.fleet.directory_epoch();
            let computer_jobs_epoch = if app.config.contact_pictures {
                app.fleet.computer_jobs_epoch()
            } else {
                0
            };
            let janitors_kept_epoch = if member.record.is_janitor {
                app.fleet.janitors_kept_epoch()
            } else {
                0
            };
            let kept_epoch = app.fleet.kept_epoch();
            let mutation_epoch = app.snapshot_cache.mutation_epoch.load(Ordering::Acquire);
            let (calls_hash, calls_taking) = if !member.record.is_janitor {
                probe_calls_taking(&app, kept_epoch, mutation_epoch).await
            } else {
                (0, None)
            };
            let quota_epoch_opt = app.snapshot_cache.quota_epoch(app.limits.version());
            let availability_quota = Arc::clone(&app.hub.availability_quota.borrow());
            let voice_names_sig = app.mouth.cached_voice_names_sig();
            let cartesia_voices = app.mouth.cartesia_voices_ref();
            let ears_profile = app.ears.as_profiled(&directory);
            let key = OneAgentCacheKey {
                org_generation: app.org.generation(),
                agent_id: agent_id.clone(),
                limited,
                directory_epoch,
                computer_jobs_epoch,
                janitors_kept_epoch,
                alive_ms,
                quota_epoch: quota_epoch_opt.unwrap_or(0),
                seats_told: app.seats.told(),
                teams_version: app.teams.version(),
                calls_hash,
                owners_stamp,
                forks_stamp,
                quota_auth_stamps,
                faces_stamps,
                voice_names_sig,
                ears_profile,
            };
            Some((
                key,
                quota_epoch_opt.is_some(),
                availability_quota,
                cartesia_voices,
                calls_taking,
            ))
        } else {
            None
        };
        if let Some((key, true, availability_quota, cartesia_voices, _)) = &cache_probe {
            let hit = {
                let entries = app
                    .snapshot_cache
                    .one_agent
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                entries
                    .iter()
                    .find(|entry| {
                        entry.key == *key
                            && weak_arc_eq(&entry.directory, &directory)
                            && weak_arc_eq(&entry.availability_quota, availability_quota)
                            && opt_weak_arc_eq(
                                entry.cartesia_voices.as_ref(),
                                cartesia_voices.as_ref(),
                            )
                            && weak_arc_eq(&entry.view, &view)
                            && descendants_match(&entry.descendants, &directory)
                            && now_ms >= entry.cached_at_ms
                            && now_ms - entry.cached_at_ms < entry.ttl_ms
                    })
                    .map(|entry| (Arc::clone(&entry.etag), entry.exact_digest, entry.body.clone()))
            };
            if let Some((etag, exact_digest, body)) = hit {
                if if_none_match_hits(&headers, &etag) {
                    return crate::tagged::not_modified(&etag);
                }
                return cached_snapshot_response(&etag, exact_digest, body);
            }
        }
        let descendants = cache_probe
            .is_some()
            .then(|| collect_descendants(&directory, &agent_id));
        let families = Families::of_parent(&directory, &agent_id);
        let limits_before = app.limits.version();
        let quota = Arc::new(crate::quota::rows(&app).await);
        let limits_after = app.limits.version();
        let recorded_quota_epoch =
            app.snapshot_cache
                .record_quota_rows(Arc::clone(&quota), limits_before, limits_after);
        let at = crate::availability::At::of(&app);
        let calls_taking = match &mut cache_probe {
            Some((_, _, _, _, calls)) => calls.take(),
            None => None,
        };
        let (live_defaults, live_available) = if member.record.is_janitor {
            (HashSet::new(), HashSet::new())
        } else if let Some(taking) = calls_taking {
            taking
        } else {
            app.calls.taking(&app).await
        };
        let owners = app.mouth.owners_from(&directory);
        let forks = crate::conversation_forks::Named::read();
        let team_ids = app.teams.read(|teams, _| {
            clarp_kernel::teams::memberships(teams)
                .remove(&agent_id)
                .unwrap_or_default()
        });
        let context = AgentRowContext {
            routing: &crate::config::EffectiveGateway::for_app(&app),
            directory: &directory,
            families: &families,
            faces: &app.faces,
            owners: &owners,
            quota: &quota,
            forks: &forks,
            at: &at,
        };
        let mut row = if member.record.is_janitor {
            let jobs = crate::janitors::jobs(&app).await;
            let mut row = agent_row_typed(member, &context, team_ids, false, "classic");
            let job = jobs.get(&agent_id).map_or("", String::as_str);
            row.avatar_url = app.faces.janitor(clarp_kernel::janitors::portrait(job));
            row.model_avatar_url = row.archived_at.is_none().then(String::new);
            row
        } else {
            let live_call_available = live_available.contains(&member.record.session);
            let call_mode = if live_defaults.contains(&member.record.session) {
                clarp_kernel::live_call::LIVE
            } else {
                "classic"
            };
            agent_row_typed(member, &context, team_ids, live_call_available, call_mode)
        };
        let under_way = crate::pictures::under_way(&app).await;
        if !under_way.is_empty()
            && row.avatar_symbol.as_deref().unwrap_or("").is_empty()
            && !row.is_janitor
            && member.record.avatar.is_none()
        {
            let [named, cartesia, gemini] = crate::owner::personas(&owners);
            let personas = directory.personas.listed(&clarp_kernel::personas::Owner {
                roster: &named,
                cartesia: &cartesia,
                gemini: &gemini,
            });
            let wanted_name = row.persona.to_lowercase();
            for persona in &personas {
                let id = persona["id"].as_str().unwrap_or("");
                if let Some(status) = under_way.get(id)
                    && persona["name"].as_str().unwrap_or("").to_lowercase() == wanted_name
                {
                    row.avatar_generation_status = Some(status.clone());
                    break;
                }
            }
        }
        if member.record.archived_at_ms.is_none() {
            let voices = crate::profile::view(&app.mouth, &app.ears, &directory, &owners);
            row.voice_profile = Some(crate::profile::one_member(&voices, &directory, member));
        }
        if limited {
            row.cwd.clear();
        }
        let ttl_ms = row
            .availability
            .as_ref()
            .and_then(|availability| {
                row_next_transition_ms(
                    availability,
                    row.busy.unwrap_or(false),
                    member.agent.last_alive_ms(),
                    now_ms,
                )
            })
            .map_or(SNAPSHOT_TTL_QUIET_MS, |at| {
                at.saturating_sub(now_ms).clamp(1, SNAPSHOT_TTL_QUIET_MS)
            });
        if let Ok(mut serialized) = serde_json::to_vec(&row) {
            if serialized.capacity() > serialized.len() + serialized.len() / 8 {
                serialized.shrink_to_fit();
            }
            let caller = crate::tagged::Caller {
                reader: crate::bound_privacy::Reader::Owner,
                limited,
            };
            let raw = crate::tagged::tag_raw(&caller, &serialized);
            let etag: Arc<str> = Arc::from(crate::tagged::hex16(&raw));
            let exact_digest = crate::tagged::ExactDigest(raw);
            let bytes = axum::body::Bytes::from(serialized);
            if ttl_ms > 0
                && let (
                    Some((mut key, _, availability_quota, cartesia_voices, _)),
                    Some(descendants),
                    Some(quota_epoch),
                ) = (cache_probe, descendants, recorded_quota_epoch)
                && app.limits.version() == limits_after
                && app.fleet.directory_epoch() == key.directory_epoch
                && (!app.config.contact_pictures
                    || app.fleet.computer_jobs_epoch() == key.computer_jobs_epoch)
                && (!member.record.is_janitor
                    || app.fleet.janitors_kept_epoch() == key.janitors_kept_epoch)
            {
                key.quota_epoch = quota_epoch;
                let mut entries = app
                    .snapshot_cache
                    .one_agent
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                entries.retain(|entry| {
                    !(entry.key.agent_id == key.agent_id && entry.key.limited == key.limited)
                });
                if entries.len() >= ONE_AGENT_CACHE_MAX {
                    entries.remove(0);
                }
                entries.push(CachedOneAgent {
                    key,
                    directory: Arc::downgrade(&directory),
                    availability_quota: Arc::downgrade(&availability_quota),
                    cartesia_voices: cartesia_voices.as_ref().map(Arc::downgrade),
                    view: Arc::downgrade(&view),
                    descendants,
                    etag: Arc::clone(&etag),
                    exact_digest,
                    body: bytes.clone(),
                    cached_at_ms: now_ms,
                    ttl_ms,
                });
            }
            if if_none_match_hits(&headers, &etag) {
                return crate::tagged::not_modified(&etag);
            }
            return cached_snapshot_response(&etag, exact_digest, bytes);
        }
    }
    let families = Families::of_parent(&directory, &agent_id);
    let wanted = |member: &Member| member.record.agent_id == agent_id;
    let rows = agent_rows(
        &app,
        &directory,
        &principal,
        &families,
        &wanted,
        Some(member.as_ref()),
    )
    .await;
    let row = rows.agents.into_iter().next().unwrap_or(Value::Null);
    Json(row).into_response()
}

/// Every agent of the Host. With `include_archived=0` the ones that are put away are left
/// out and counted: `GET /agents/archived` pages them.
pub(in crate::edge) async fn snapshot(
    State(app): State<App>,
    Extension(principal): Extension<Principal>,
    Query(query): Query<SnapshotQuery>,
    headers: HeaderMap,
) -> Response {
    let directory = app.fleet.directory();
    let without_archived = query
        .include_archived
        .as_deref()
        .is_some_and(|v| v == "0" || v.eq_ignore_ascii_case("false"));
    let limited = matches!(
        principal,
        Principal::Device {
            scope: Scope::Limited,
            ..
        }
    );
    let owner_reader = is_owner_reader(&principal, &headers);
    let put_away = |member: &Arc<Member>| member.record.archived_at_ms.is_some();
    if let Some(after_rev) = query.after_revision {
        let families = Families::of(&directory);
        let TypedAgentRows {
            agents,
            personas,
            voices,
            ..
        } = agent_rows_typed(
            &app,
            &directory,
            limited,
            &families,
            without_archived,
            PrefetchedRows::default(),
        )
        .await;
        let delta_key = format!("snap:{limited}:{without_archived}");
        let digests: Vec<(String, [u8; 32])> = agents
            .iter()
            .map(|row| {
                let bytes = serde_json::to_vec(row).unwrap_or_default();
                (row.agent_id.clone(), crate::delta::digest_bytes(&bytes))
            })
            .collect();
        let digest_refs: Vec<(&str, [u8; 32])> =
            digests.iter().map(|(id, d)| (id.as_str(), *d)).collect();
        let outcome = app
            .snapshot_cache
            .snapshot_delta
            .diff(&delta_key, &digest_refs, after_rev);
        let (voice_defaults, voice_profile_version) = crate::profile::head(&voices);
        let available_mcp_servers = resolve_mcp_servers(&app).await;
        let model_avatars = clarp_kernel::portraits::model_avatars(
            directory.setting(clarp_kernel::portraits::MODEL_SETTING),
        );
        let tool_explanations = apps::explanations_told(&app);
        let (archived_count, archived_parents) = if without_archived {
            let all = directory.members.iter().chain(&directory.janitors);
            let count = all.filter(|member| put_away(member)).count();
            (Some(count), Some(Families::archived_parents(&directory)))
        } else {
            (None, None)
        };
        let mut body = match outcome {
            crate::delta::DeltaOutcome::Delta {
                revision,
                changed,
                removed,
            } => {
                let changed_rows: Vec<&wire::WireAgentRow> =
                    changed.into_iter().map(|i| &agents[i]).collect();
                json!({
                    "agents": changed_rows,
                    "removed": removed,
                    "revision": revision,
                    "delta": true,
                    "full": false,
                    "focus": directory.focus,
                    "voice_defaults": voice_defaults,
                    "voice_profile_version": voice_profile_version,
                    "personas": personas,
                    "available_mcp_servers": available_mcp_servers.as_slice(),
                    "model_avatars": model_avatars,
                    "tool_explanations": tool_explanations,
                })
            }
            crate::delta::DeltaOutcome::Full { revision } => {
                json!({
                    "agents": agents,
                    "removed": [],
                    "revision": revision,
                    "delta": false,
                    "full": true,
                    "focus": directory.focus,
                    "voice_defaults": voice_defaults,
                    "voice_profile_version": voice_profile_version,
                    "personas": personas,
                    "available_mcp_servers": available_mcp_servers.as_slice(),
                    "model_avatars": model_avatars,
                    "tool_explanations": tool_explanations,
                })
            }
        };
        if let Some(count) = archived_count {
            body["archived_count"] = json!(count);
        }
        if let Some(parents) = archived_parents {
            body["archived_parents"] = json!(parents);
        }
        return Json(body).into_response();
    }
    if owner_reader {
        let now_ms = app.clock.now_ms();
        let fast_probe = snapshot_cache_key(&app, &directory, without_archived, limited).await;
        if let Some(probe) = &fast_probe
            && probe.quota_ready
            && let Some((etag, exact_digest, body)) =
                lookup_owner_snapshot(&app, probe, &directory, now_ms)
        {
            if if_none_match_hits(&headers, &etag) {
                return crate::tagged::not_modified(&etag);
            }
            return cached_snapshot_response(&etag, exact_digest, body);
        }
        // Singleflight coalescing on cache miss or stale `limits.version()`: simultaneous client
        // reconnects share one build + serialization, and read-only quota probes re-check the
        // cache before constructing any agent rows.
        let _fill = app.snapshot_cache.snapshot_fill.lock().await;
        let directory = app.fleet.directory();
        let now_ms = app.clock.now_ms();
        let mut cache_probe = snapshot_cache_key(&app, &directory, without_archived, limited).await;
        let mut prefetched = PrefetchedRows::default();
        if let Some(probe) = &mut cache_probe {
            if !probe.quota_ready {
                let limits_before = app.limits.version();
                let quota = Arc::new(crate::quota::rows(&app).await);
                let limits_after = app.limits.version();
                let quota_epoch = app.snapshot_cache.record_quota_rows(
                    Arc::clone(&quota),
                    limits_before,
                    limits_after,
                );
                if let Some(ep) = quota_epoch {
                    probe.key.quota_epoch = ep;
                    probe.quota_ready = true;
                }
                prefetched.quota = Some((quota, quota_epoch, limits_after));
            }
            if probe.quota_ready
                && let Some((etag, exact_digest, body)) =
                    lookup_owner_snapshot(&app, probe, &directory, now_ms)
            {
                if if_none_match_hits(&headers, &etag) {
                    return crate::tagged::not_modified(&etag);
                }
                return cached_snapshot_response(&etag, exact_digest, body);
            }
            prefetched.calls_taking = probe.calls_taking.take();
        }
        let miss_views_and_alive = cache_probe
            .is_some()
            .then(|| collect_views_and_alive(&directory, now_ms));
        let families = Families::of(&directory);
        let TypedAgentRows {
            agents,
            personas,
            voices,
            quota_epoch,
            limits_after,
        } = agent_rows_typed(
            &app,
            &directory,
            limited,
            &families,
            without_archived,
            prefetched,
        )
        .await;
        let ttl_ms = snapshot_ttl_ms(&agents, &directory, now_ms);
        let mut roster: Vec<String> = Vec::new();
        let mut offered: HashSet<String> = HashSet::new();
        let of_personas = personas
            .iter()
            .filter_map(|persona| persona["name"].as_str());
        let of_agents = directory
            .members
            .iter()
            .map(|member| member.record.persona.as_str());
        for name in of_personas.chain(of_agents) {
            let name = name.trim();
            if !name.is_empty() && offered.insert(name.to_lowercase()) {
                roster.push(name.to_owned());
            }
        }
        drop(offered);
        let (voice_defaults, voice_profile_version) = crate::profile::head(&voices);
        drop(voices);
        let available_mcp_servers = match &cache_probe {
            Some(probe) => Arc::clone(&probe.key.mcp_servers),
            None => resolve_mcp_servers(&app).await,
        };
        let (archived_count, archived_parents) = if without_archived {
            let all = directory.members.iter().chain(&directory.janitors);
            let count = all.filter(|member| put_away(member)).count();
            (Some(count), Some(Families::archived_parents(&directory)))
        } else {
            (None, None)
        };
        let focus = directory.focus.clone();
        let model_avatars = clarp_kernel::portraits::model_avatars(
            directory.setting(clarp_kernel::portraits::MODEL_SETTING),
        );
        let tool_explanations = apps::explanations_told(&app);
        let delta_key = format!("snap:{limited}:{without_archived}");
        let digests: Vec<(String, [u8; 32])> = agents
            .iter()
            .map(|row| {
                let bytes = serde_json::to_vec(row).unwrap_or_default();
                (row.agent_id.clone(), crate::delta::digest_bytes(&bytes))
            })
            .collect();
        let digest_refs: Vec<(&str, [u8; 32])> =
            digests.iter().map(|(id, d)| (id.as_str(), *d)).collect();
        let revision = Some(
            app.snapshot_cache
                .snapshot_delta
                .observe(&delta_key, &digest_refs),
        );
        let should_tag = cache_probe.is_some() && miss_views_and_alive.is_some();
        let built = crate::packed::run_heavy(move || {
            let roster_refs: Vec<&str> = roster.iter().map(String::as_str).collect();
            let wire_snapshot = WireSnapshot {
                agents: &agents,
                focus: &focus,
                roster: &roster_refs,
                voice_defaults: &voice_defaults,
                voice_profile_version: &voice_profile_version,
                personas: &personas,
                available_mcp_servers: available_mcp_servers.as_slice(),
                model_avatars,
                tool_explanations,
                archived_count,
                archived_parents,
                revision,
            };
            let mut serialized =
                Vec::with_capacity(agents.len().saturating_mul(1950).max(16 * 1024));
            let ok = serde_json::to_writer(&mut serialized, &wire_snapshot).is_ok();
            drop(wire_snapshot);
            drop(roster_refs);
            drop(roster);
            drop(agents);
            drop(personas);
            drop(available_mcp_servers);
            if !ok {
                return None;
            }
            if serialized.capacity() > serialized.len() + serialized.len() / 8 {
                serialized.shrink_to_fit();
            }
            let digested = should_tag.then(|| {
                let caller = crate::tagged::Caller {
                    reader: crate::bound_privacy::Reader::Owner,
                    limited,
                };
                let raw = crate::tagged::tag_raw(&caller, &serialized);
                (
                    Arc::<str>::from(crate::tagged::hex16(&raw)),
                    crate::tagged::ExactDigest(raw),
                )
            });
            Some((axum::body::Bytes::from(serialized), digested))
        })
        .await
        .flatten();
        if let Some((bytes, digested)) = built {
            if let (Some(mut probe), Some((views, alive_hash)), Some((etag, exact_digest))) =
                (cache_probe, miss_views_and_alive, digested)
            {
                if ttl_ms > 0
                    && let Some(quota_epoch) = quota_epoch
                    && app.limits.version() == limits_after
                    && app.fleet.directory_epoch() == probe.key.directory_epoch
                    && (!app.config.contact_pictures
                        || app.fleet.computer_jobs_epoch() == probe.key.computer_jobs_epoch)
                    && (directory.janitors.is_empty()
                        || app.fleet.janitors_kept_epoch() == probe.key.janitors_kept_epoch)
                {
                    probe.key.quota_epoch = quota_epoch;
                    let mut entries = app
                        .snapshot_cache
                        .snapshots
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    entries.retain(|entry| {
                        !(entry.key.without_archived == probe.key.without_archived
                            && entry.key.limited == probe.key.limited)
                    });
                    let mut total_bytes: usize = entries.iter().map(|entry| entry.body.len()).sum();
                    while entries.len() >= SNAPSHOT_CACHE_MAX
                        || total_bytes.saturating_add(bytes.len()) > SNAPSHOT_CACHE_TOTAL_MAX_BYTES
                    {
                        if entries.is_empty() {
                            break;
                        }
                        let evicted = entries.remove(0);
                        total_bytes = total_bytes.saturating_sub(evicted.body.len());
                    }
                    entries.push(CachedSnapshot {
                        key: probe.key,
                        directory: Arc::downgrade(&directory),
                        availability_quota: Arc::downgrade(&probe.availability_quota),
                        cartesia_voices: probe.cartesia_voices.as_ref().map(Arc::downgrade),
                        views,
                        alive_hash,
                        etag: Arc::clone(&etag),
                        exact_digest,
                        body: bytes.clone(),
                        cached_at_ms: now_ms,
                        ttl_ms,
                    });
                }
                if if_none_match_hits(&headers, &etag) {
                    return crate::tagged::not_modified(&etag);
                }
                return cached_snapshot_response(&etag, exact_digest, bytes);
            }
            return Response::builder()
                .status(StatusCode::OK)
                .header(header::CONTENT_TYPE, "application/json")
                .body(axum::body::Body::from(bytes))
                .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response());
        }
    }
    let now_ms = app.clock.now_ms();
    let families = Families::of(&directory);
    let wanted = |member: &Member| !(without_archived && member.record.archived_at_ms.is_some());
    let AgentRows {
        agents,
        personas,
        voices,
        quota_epoch,
        limits_after,
    } = agent_rows(&app, &directory, &principal, &families, &wanted, None).await;
    let ttl_ms = snapshot_value_ttl_ms(&agents, &directory, now_ms);
    // The names an app offers: every persona's, then every agent's that is none of them,
    // whichever agents were asked for. A name is one name whatever the case of its letters.
    let mut roster: Vec<&str> = Vec::new();
    let mut offered: HashSet<String> = HashSet::new();
    let of_personas = personas
        .iter()
        .filter_map(|persona| persona["name"].as_str());
    let of_agents = directory
        .members
        .iter()
        .map(|member| member.record.persona.as_str());
    for name in of_personas.chain(of_agents) {
        let name = name.trim();
        if !name.is_empty() && offered.insert(name.to_lowercase()) {
            roster.push(name);
        }
    }
    let (voice_defaults, voice_profile_version) = crate::profile::head(&voices);
    let available_mcp_servers = resolve_mcp_servers(&app).await;
    let mut body = json!({
        "agents": agents,
        "focus": directory.focus,
        "roster": roster,
        "voice_defaults": voice_defaults,
        "voice_profile_version": voice_profile_version,
        "personas": personas,
        "available_mcp_servers": available_mcp_servers.as_slice(),
        "model_avatars": clarp_kernel::portraits::model_avatars(directory.setting(clarp_kernel::portraits::MODEL_SETTING)),
        // Nothing explains a tool's use here, and an app is told so wherever it asks: it
        // then shows the tool's own command on the row.
        "tool_explanations": apps::explanations_told(&app),
    });
    if without_archived {
        let all = directory.members.iter().chain(&directory.janitors);
        let archived = all.filter(|member| put_away(member));
        body["archived_count"] = json!(archived.count());
        body["archived_parents"] = json!(Families::archived_parents(&directory));
    }
    let mut response = Json(body).into_response();
    response.extensions_mut().insert(SnapshotCacheHint {
        ttl_ms,
        directory,
        cached_at_ms: now_ms,
        quota_epoch,
        limits_after,
    });
    response
}
