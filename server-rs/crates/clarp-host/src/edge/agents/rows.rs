use super::super::*;
use super::{
    AgentRowContext, Families, Family, agent_row, busy_counts, default_model_for_backend,
};

/// Typed agent snapshot row built directly without allocating intermediate `serde_json::Value`
/// `IndexMap` DOM trees for every agent on cold `/agents/snapshot` builds.
pub(crate) fn agent_row_typed(
    member: &Member,
    context: &AgentRowContext<'_>,
    team_ids: Vec<String>,
    live_call_available: bool,
    call_mode: &'static str,
) -> wire::WireAgentRow {
    let AgentRowContext {
        routing,
        directory,
        families,
        faces,
        owners,
        quota,
        forks,
        at,
    } = *context;
    let record = &member.record;
    let view = member.agent.view();
    let status = &view.status;
    let focused = directory.focus.as_deref() == Some(record.agent_id.as_str());
    let (global, choice) = crate::hidden_coordination::visibility(directory, &record.agent_id);
    let visibility = choice.unwrap_or(global);
    let hides =
        view.can_leave_note && visibility == clarp_kernel::hidden_coordination::Visibility::Hide;
    let newest = if hides {
        view.visible_previews.0.as_ref()
    } else {
        view.newest.as_ref()
    };
    let (last_message, last_message_preview) = wire::preview_and_parts(newest);
    let last_completed_message = if hides {
        view.visible_previews
            .1
            .as_ref()
            .map(wire::preview)
            .unwrap_or_default()
    } else {
        last_message.clone()
    };
    let last_activity = newest.map_or(record.created_at_ms, |row| {
        row.ts_ms.max(record.created_at_ms)
    });
    let live = status.live.as_ref();
    let kind = wire::state_kind(status);
    let (mut latest_state, status_text_ref) = wire::own_state(status);
    let mut status_text = status_text_ref.cloned();
    let (child_count, running_children, processes, working_family) =
        busy_counts(families, member, &view);
    if !processes.is_empty() || !working_family.is_empty() {
        let at_work = ["thinking", "tool", "compacting", "background"];
        if !at_work.contains(&latest_state.as_str()) {
            latest_state = "background".to_owned();
        }
        if status_text.is_none() {
            status_text = Some(helpers::work_summary(working_family, &processes));
        }
    }
    let archived = record.archived_at_ms.is_some();
    let (activity, live_activity, working_audience, working_with) = if archived {
        (None, None, None, None)
    } else {
        let mut activity = wire::activity_typed(record, status, view.stalled_since);
        let mut live_activity = wire::live_activity_typed(
            record,
            status,
            view.backend,
            view.ended.as_ref(),
            view.stalled_since,
        );
        let working = view.working.as_ref();
        let sender = working
            .and_then(wire::WorkingWith::sender)
            .and_then(|(id, _)| {
                directory
                    .named(id)
                    .map(|known| (id, known.record.persona.as_str()))
            });
        if hides
            && working.is_some_and(|with| with.audience() == clarp_kernel::coordination::AGENTS)
        {
            let headline =
                clarp_kernel::hidden_coordination::working_headline(sender.map(|(_, name)| name));
            wire::veil_activity_typed(&mut activity, &headline);
            wire::veil_live_typed(&mut live_activity, &headline);
        }
        (
            Some(activity),
            Some(live_activity),
            working.map(wire::WorkingWith::audience),
            sender.map(|(id, name)| wire::WireWorkingWith {
                agent_id: id.to_owned(),
                name: name.to_owned(),
            }),
        )
    };
    let own = record.avatar.as_deref().map(|digest| {
        let version = clarp_kernel::personas::version(digest);
        clarp_kernel::portraits::address(crate::personas::OF_AGENTS, &record.agent_id, version)
    });
    let model_avatar_url = match &own {
        Some(_) => String::new(),
        None => {
            let default = default_model_for_backend(owners, view.backend);
            faces.on_model(&record.persona, view.backend, &record.model, &default)
        }
    };
    let avatar_url = match own {
        Some(own) => own,
        None if record.avatar_symbol.is_empty() => faces.of(&record.persona, view.backend),
        None => String::new(),
    };
    let bound = record.bound();
    let (codex_home, codex_provider) = if record.codex_bound() {
        (
            Some(record.codex_home.clone()),
            Some(record.codex_provider.clone()),
        )
    } else {
        (None, None)
    };
    let (agy_home, agy_provider) = if record.agy_bound() {
        (
            Some(record.agy_home.clone()),
            Some(record.agy_provider.clone()),
        )
    } else {
        (None, None)
    };
    let cloud_speech = (bound || record.cloud_speech.is_some()).then(|| record.speaks_to_cloud());
    let readers = (bound || !record.readers.is_empty()).then(|| record.readers.clone());
    let helper_chat = record.is_helper_chat().then_some(true);
    let model = if record.model.is_empty() {
        status.answered_by.clone().unwrap_or_default()
    } else {
        record.model.clone()
    };
    let context_window = crate::wire::effective_context_window(&record.backend, &model);
    let keep_str = |value: String| (!archived || !value.is_empty()).then_some(value);
    let keep_bool = |value: bool| (!archived || value).then_some(value);
    let keep_usize = |value: usize| (!archived || value != 0).then_some(value);
    let keep_u64 = |value: u64| (!archived || value != 0).then_some(value);
    let keep_i64 = |value: i64| (!archived || value != 0).then_some(value);
    let mcp_servers = {
        let servers = record.mcp_servers.clone().unwrap_or_default();
        (!archived || !servers.is_empty()).then_some(servers)
    };
    let last_message_id = newest
        .map(|row| row.entry.id())
        .unwrap_or_default()
        .to_owned();
    let backend_quota = (!archived)
        .then(|| quota.of(view.backend, &record.model))
        .filter(|value| !value.is_null());
    let account_quota = (!archived)
        .then(|| quota.account_quota(view.backend))
        .flatten();
    let transit = (!archived)
        .then(|| crate::agent_transit::running_of(&record.agent_id))
        .filter(|value| !value.is_null());
    let last_compaction = if archived {
        status.last_compaction.clone().map(Some)
    } else {
        Some(status.last_compaction.clone())
    };
    let moved = if archived {
        status.moved.clone().map(Some)
    } else {
        Some(status.moved.clone())
    };
    let pending_decision_ids = view.books.artifacts.pending_decision_ids(at.now_ms);
    let pending_decision_count = pending_decision_ids.len();
    let (pending_decision_ids, pending_decision_count) = if !archived || pending_decision_count > 0
    {
        (Some(pending_decision_ids), Some(pending_decision_count))
    } else {
        (None, None)
    };
    wire::WireAgentRow {
        agent_id: record.agent_id.clone(),
        session: record.session.clone(),
        persona: record.persona.clone(),
        backend: view.backend,
        cwd: record.cwd.clone(),
        model_label: routing.model_label(view.backend, &model),
        model,
        effort: record.effort.clone(),
        voice_id: record.voice_id.clone(),
        avatar_symbol: keep_str(record.avatar_symbol.clone()),
        avatar_url,
        avatar_generation_status: None,
        model_avatar_url: keep_str(model_avatar_url),
        mcp_servers,
        heartbeat_enabled: keep_bool(record.heartbeat_enabled),
        muted: keep_bool(record.muted),
        snoozed_until: record.active_snoozed_until(at.now_ms),
        quiet: keep_bool(record.is_quiet()),
        archived_at: record.archived_at_ms,
        archived_by: record.archived_by.clone(),
        created_at: record.created_at_ms,
        role: record.role().to_owned(),
        is_janitor: record.is_janitor,
        parent_agent_id: record.parent_agent_id.clone(),
        helper_state: families.helper_state(member).map(str::to_owned),
        child_count: keep_usize(child_count),
        running_children: keep_usize(running_children),
        team_ids,
        schedules: (!archived).then_some(&[]),
        goal: view
            .native_goal
            .as_ref()
            .map(clarp_kernel::agent_goal::Goal::public),
        call_mode,
        interaction_capabilities: (!archived).then_some(wire::WireInteractionCapabilities {
            can_chat: !record.is_janitor,
            can_inspect: true,
            can_restart: !record.is_janitor,
            can_voice_target: !record.is_janitor,
        }),
        backend_session_id: keep_str(wire::session_name(record, status)),
        conversation_id: keep_str(wire::conversation_id(record, status)),
        head_revision: keep_u64(status.head_revision),
        last_message_id: keep_str(last_message_id),
        last_message: keep_str(last_message),
        last_message_preview,
        last_completed_message: keep_str(last_completed_message),
        alive: true,
        busy: keep_bool(live.is_some()),
        focused: keep_bool(focused),
        latest_state,
        latest_state_ts: wire::state_stamp(record, status),
        turn_started_at: keep_i64(live.map_or(0, |live| live.started_at_ms)),
        last_activity,
        last_turn_end: keep_i64(status.completed_at_ms.unwrap_or(0)),
        status_text,
        activity,
        live_activity,
        compacting: keep_bool(kind == clarp_protocol::events::AgentStateKind::Compacting),
        context_tokens: status.context_tokens,
        context_window,
        last_compaction,
        queued_turn_count: keep_usize(status.queue_depth),
        queued_turn_revision: keep_u64(status.queue_revision),
        queue_paused: keep_bool(status.paused),
        backend_quota,
        account_quota,
        background_jobs: (!archived).then_some(wire::WireBackgroundJobs {
            count: processes.len(),
            sub_agents: running_children,
        }),
        codex_home,
        codex_provider,
        agy_home,
        agy_provider,
        cloud_speech,
        readers,
        helper_chat,
        stalled_since: view.stalled_since,
        stalled_action: view.stalled_since.map(|_| "stop"),
        moved,
        coordination_visibility: visibility,
        coordination_override: choice,
        conversation_fork: keep_bool(
            !archived && forks.allows(&record.backend, &record.agent_id, &record.session),
        ),
        chat_view: crate::chat_view::preference(directory, &record.agent_id),
        working_audience,
        working_with,
        availability: (!archived).then(|| crate::availability::of_member_typed(member, &view, at)),
        transit,
        live_call_available: keep_bool(live_call_available),
        voice_profile: None,
        pending_decision_ids,
        pending_decision_count,
    }
}

pub(in crate::edge) struct TypedAgentRows {
    pub(super) agents: Vec<wire::WireAgentRow>,
    pub(super) personas: Vec<Value>,
    pub(super) voices: clarp_kernel::voice_profile::HostView,
    pub(super) quota_epoch: Option<u64>,
    pub(super) limits_after: u64,
}

#[derive(Default)]
pub(in crate::edge) struct PrefetchedRows {
    pub(super) calls_taking: Option<(HashSet<String>, HashSet<String>)>,
    pub(super) quota: Option<(Arc<crate::quota::Rows>, Option<u64>, u64)>,
}

pub(in crate::edge) async fn agent_rows_typed(
    app: &App,
    directory: &Directory,
    limited: bool,
    families: &Families,
    without_archived: bool,
    prefetched: PrefetchedRows,
) -> TypedAgentRows {
    let (quota, quota_epoch, limits_after) = match prefetched.quota {
        Some(prefetched_quota) => prefetched_quota,
        None => {
            let limits_before = app.limits.version();
            let quota = Arc::new(crate::quota::rows(app).await);
            let limits_after = app.limits.version();
            let quota_epoch = app.snapshot_cache.record_quota_rows(
                Arc::clone(&quota),
                limits_before,
                limits_after,
            );
            (quota, quota_epoch, limits_after)
        }
    };
    let at = crate::availability::At::of(app);
    let (live_defaults, live_available) = match prefetched.calls_taking {
        Some(taking) => taking,
        None => app.calls.taking(app).await,
    };
    let owners = app.mouth.owners_from(directory);
    let forks = crate::conversation_forks::Named::read();
    let teams = app
        .teams
        .read(|teams, _| clarp_kernel::teams::memberships(teams));
    let team_ids = |member: &Member| {
        teams
            .get(&member.record.agent_id)
            .cloned()
            .unwrap_or_default()
    };
    let context = AgentRowContext {
        routing: &crate::config::EffectiveGateway::for_app(&app),
        directory,
        families,
        faces: &app.faces,
        owners: &owners,
        quota: &quota,
        forks: &forks,
        at: &at,
    };
    let wanted = |member: &Member| !(without_archived && member.record.archived_at_ms.is_some());
    let mut agents: Vec<wire::WireAgentRow> = directory
        .members
        .iter()
        .filter(|member| wanted(member))
        .map(|member| {
            let live_call_available = live_available.contains(&member.record.session);
            let call_mode = if live_defaults.contains(&member.record.session) {
                clarp_kernel::live_call::LIVE
            } else {
                "classic"
            };
            agent_row_typed(
                member,
                &context,
                team_ids(member),
                live_call_available,
                call_mode,
            )
        })
        .collect();
    if directory.janitors.iter().any(|member| wanted(member)) {
        let jobs = crate::janitors::jobs(app).await;
        for member in directory.janitors.iter().filter(|member| wanted(member)) {
            let mut row = agent_row_typed(member, &context, team_ids(member), false, "classic");
            let job = jobs.get(&member.record.agent_id).map_or("", String::as_str);
            row.avatar_url = app.faces.janitor(clarp_kernel::janitors::portrait(job));
            row.model_avatar_url = row.archived_at.is_none().then(String::new);
            agents.push(row);
        }
    }
    let under_way = crate::pictures::under_way(app).await;
    let [named, cartesia, gemini] = crate::owner::personas(&owners);
    let mut personas = directory.personas.listed(&clarp_kernel::personas::Owner {
        roster: &named,
        cartesia: &cartesia,
        gemini: &gemini,
    });
    if !under_way.is_empty() {
        let mut by_name = HashMap::new();
        for persona in &mut personas {
            let id = persona["id"].as_str().unwrap_or("").to_string();
            if let Some(status) = under_way.get(&id) {
                persona["avatar_generation_status"] = json!(status);
                let name = persona["name"].as_str().unwrap_or("").to_lowercase();
                by_name.insert(name, status.clone());
            }
        }
        for row in &mut agents {
            let bare = row.avatar_symbol.as_deref().unwrap_or("").is_empty()
                && !row.is_janitor
                && directory.by_session(&row.session).is_some_and(|member| {
                    member.record.avatar.is_none() && member.record.avatar_symbol.is_empty()
                });
            if bare && let Some(status) = by_name.get(&row.persona.to_lowercase()) {
                row.avatar_generation_status = Some(status.clone());
            }
        }
    }
    let voices = crate::profile::view(&app.mouth, &app.ears, directory, &owners);
    let mut profiles: HashMap<String, Value> = crate::profile::all_active(&voices, directory)
        .into_iter()
        .collect();
    for row in &mut agents {
        if row.archived_at.is_none()
            && let Some(profile) = profiles.remove(row.session.as_str())
        {
            row.voice_profile = Some(profile);
        }
    }
    if limited {
        for row in &mut agents {
            row.cwd.clear();
        }
    }
    TypedAgentRows {
        agents,
        personas,
        voices,
        quota_epoch,
        limits_after,
    }
}

#[derive(Serialize)]
pub(in crate::edge) struct WireSnapshot<'a> {
    pub(super) agents: &'a [wire::WireAgentRow],
    pub(super) focus: &'a Option<String>,
    pub(super) roster: &'a [&'a str],
    pub(super) voice_defaults: &'a Value,
    pub(super) voice_profile_version: &'a str,
    pub(super) personas: &'a [Value],
    pub(super) available_mcp_servers: &'a [String],
    pub(super) model_avatars: bool,
    pub(super) tool_explanations: Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) archived_count: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) archived_parents: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) revision: Option<u64>,
}

/// The fields of an agent's row that the agents it made and the processes it left running
/// decide: `child_count`, `running_children`, `background_jobs`, and `latest_state` and
/// `status_text`, which `row` holds as the agent's own (`wire::own_state`) and which say
/// `background` and that work where the agent itself is idle. The snapshot's row and the
/// maker's fields in an `agent-roster` event (`crate::roster_fields`) are both made here.
pub(crate) fn busy_with(
    row: &mut Value,
    families: &Families,
    member: &Member,
    view: &crate::agent::View,
) {
    // Two things keep an agent busy after its turn: helpers it made that are working, and
    // background processes it left running. A job that only mirrors one of its helpers is
    // not a process of its own.
    let none = Family::default();
    let family = families
        .families
        .get(&member.record.agent_id)
        .unwrap_or(&none);
    let helper_sessions: Vec<&str> = family.helper_sessions.iter().map(String::as_str).collect();
    let processes: Vec<helpers::Process> = view
        .jobs
        .iter()
        .filter(|job| job.status.is_active())
        .filter(|job| {
            !view.mirrored_provider(&job.id)
                && wire::mirrored_helper(job, &helper_sessions).is_none()
        })
        .map(|job| helpers::Process {
            title: job.title.clone(),
            progress: job.progress_text.clone(),
            active_at_ms: job.progress_at_ms.unwrap_or(job.started_at_ms),
        })
        .collect();
    row["child_count"] = json!(family.children);
    row["running_children"] = json!(family.working.len());
    row["background_jobs"] =
        json!({ "count": processes.len(), "sub_agents": family.working.len() });
    if !processes.is_empty() || !family.working.is_empty() {
        // The apps draw it as working, not as idle; and its line says what goes on, when
        // the agent did not say so itself.
        let at_work = ["thinking", "tool", "compacting", "background"];
        if !at_work.contains(&row["latest_state"].as_str().unwrap_or("")) {
            row["latest_state"] = json!("background");
        }
        if row["status_text"].is_null() {
            row["status_text"] = json!(helpers::work_summary(&family.working, &processes));
        }
    }
}

/// What an `agent-roster` event carries for an agent's maker when a helper of it moved: the
/// fields [`busy_with`] decides, as its row in the snapshot has them now. `above` is the walk
/// the event's other fields were made with.
pub(crate) fn family_fields(
    directory: &Directory,
    member: &Member,
    above: &crate::fleet::AboveWork,
) -> Value {
    let view = member.agent.view();
    let (state, said) = wire::own_state(&view.status);
    let mut fields = json!({ "latest_state": state, "status_text": said });
    let families = Families::of_parent_with(directory, &member.record.agent_id, above.clone());
    busy_with(&mut fields, &families, member, &view);
    fields
}

#[derive(Debug, Deserialize)]
pub(in crate::edge) struct SnapshotQuery {
    pub(super) include_archived: Option<String>,
    pub(super) after_revision: Option<u64>,
}

/// The rows of agents, made as the snapshot makes them, and what its head is made from.
pub(in crate::edge) struct AgentRows {
    pub(super) agents: Vec<Value>,
    /// The personas, with the making of their pictures under way.
    pub(super) personas: Vec<Value>,
    pub(super) voices: clarp_kernel::voice_profile::HostView,
    pub(super) quota_epoch: Option<u64>,
    pub(super) limits_after: u64,
}

/// The rows of the agents and janitors `wanted` keeps, in the snapshot's order, each as
/// `GET /agents/snapshot` has it: [`snapshot`] and the read of one row ([`one_agent`]) both
/// make them here, so the two cannot differ. `families` counts at least the families of the
/// agents wanted.
pub(in crate::edge) async fn agent_rows(
    app: &App,
    directory: &Directory,
    principal: &Principal,
    families: &Families,
    wanted: &(dyn Fn(&Member) -> bool + Sync),
    single: Option<&Member>,
) -> AgentRows {
    let limits_before = app.limits.version();
    let quota = Arc::new(crate::quota::rows(app).await);
    let limits_after = app.limits.version();
    let quota_epoch =
        app.snapshot_cache
            .record_quota_rows(Arc::clone(&quota), limits_before, limits_after);
    let at = crate::availability::At::of(app);
    // Which agents the user calls live: by their profiles, as they are now.
    let (live_defaults, live_available) = app.calls.taking(app).await;
    let owners = app.mouth.owners_from(directory);
    let forks = crate::conversation_forks::Named::read();
    let teams = app
        .teams
        .read(|teams, _| clarp_kernel::teams::memberships(teams));
    let team_ids = |member: &Member| {
        teams
            .get(&member.record.agent_id)
            .map_or(&[][..], Vec::as_slice)
    };
    let context = AgentRowContext {
        routing: &crate::config::EffectiveGateway::for_app(&app),
        directory,
        families,
        faces: &app.faces,
        owners: &owners,
        quota: &quota,
        forks: &forks,
        at: &at,
    };
    let mut agents: Vec<Value> = if let Some(target) = single {
        if target.record.is_janitor {
            let jobs = crate::janitors::jobs(app).await;
            let mut row = agent_row(target, &context);
            row["team_ids"] = json!(team_ids(target));
            row["live_call_available"] = json!(false);
            let job = jobs.get(&target.record.agent_id).map_or("", String::as_str);
            row["avatar_url"] = json!(app.faces.janitor(clarp_kernel::janitors::portrait(job)));
            row["model_avatar_url"] = json!("");
            vec![row]
        } else {
            let mut row = agent_row(target, &context);
            row["team_ids"] = json!(team_ids(target));
            row["live_call_available"] = json!(live_available.contains(&target.record.session));
            if live_defaults.contains(&target.record.session) {
                row["call_mode"] = json!(clarp_kernel::live_call::LIVE);
            }
            vec![row]
        }
    } else {
        let mut list: Vec<Value> = directory
            .members
            .iter()
            .filter(|member| wanted(member))
            .map(|member| {
                let mut row = agent_row(member, &context);
                row["team_ids"] = json!(team_ids(member));
                row["live_call_available"] = json!(live_available.contains(&member.record.session));
                if live_defaults.contains(&member.record.session) {
                    row["call_mode"] = json!(clarp_kernel::live_call::LIVE);
                }
                row
            })
            .collect();
        // And the janitors, after them: members of the fleet that are no agents to chat with.
        // An app tells them by `is_janitor` and lists them apart; each is shown with the
        // picture of its job.
        if directory.janitors.iter().any(|member| wanted(member)) {
            let jobs = crate::janitors::jobs(app).await;
            for member in directory.janitors.iter().filter(|member| wanted(member)) {
                let mut row = agent_row(member, &context);
                row["team_ids"] = json!(team_ids(member));
                row["live_call_available"] = json!(false);
                let job = jobs.get(&member.record.agent_id).map_or("", String::as_str);
                row["avatar_url"] = json!(app.faces.janitor(clarp_kernel::janitors::portrait(job)));
                row["model_avatar_url"] = json!("");
                list.push(row);
            }
        }
        list
    };
    // A contact's picture under way, said on the contact and on its agents that have neither a
    // picture nor a symbol of their own (`avatar_generation_status_for_agent`).
    let under_way = crate::pictures::under_way(app).await;
    // Who an agent can be: the personas this Host has built in, with the voices the owner's
    // file gives them and the look the owner gave them, and the personas the owner made.
    // Single-agent reads do not return `personas`, so skip listing them unless a portrait is under way.
    let mut personas = if single.is_none() || !under_way.is_empty() {
        let [named, cartesia, gemini] = crate::owner::personas(&owners);
        directory.personas.listed(&clarp_kernel::personas::Owner {
            roster: &named,
            cartesia: &cartesia,
            gemini: &gemini,
        })
    } else {
        Vec::new()
    };
    if !under_way.is_empty() {
        let mut by_name = HashMap::new();
        for persona in &mut personas {
            let id = persona["id"].as_str().unwrap_or("").to_string();
            if let Some(status) = under_way.get(&id) {
                persona["avatar_generation_status"] = json!(status);
                let name = persona["name"].as_str().unwrap_or("").to_lowercase();
                by_name.insert(name, status.clone());
            }
        }
        for row in &mut agents {
            let session = row["session"].as_str().unwrap_or("");
            let bare = row["avatar_symbol"].as_str().unwrap_or("").is_empty()
                && row["is_janitor"] != true
                && directory.by_session(session).is_some_and(|member| {
                    member.record.avatar.is_none() && member.record.avatar_symbol.is_empty()
                });
            let name = row["persona"].as_str().unwrap_or("").to_lowercase();
            if let Some(status) = by_name.get(&name).filter(|_| bare) {
                row["avatar_generation_status"] = json!(status);
            }
        }
    }
    // How each agent sounds and is heard, from one view of the Host and one pass over its
    // active agents; an archived agent speaks to nobody and has none.
    let voices = crate::profile::view(&app.mouth, &app.ears, directory, &owners);
    if let Some(target) = single {
        if target.record.archived_at_ms.is_none()
            && let Some(row) = agents.first_mut()
        {
            row["voice_profile"] = crate::profile::one_member(&voices, directory, target);
        }
    } else {
        let mut profiles: HashMap<String, Value> = crate::profile::all_active(&voices, directory)
            .into_iter()
            .collect();
        for row in &mut agents {
            let session = row["session"].as_str().unwrap_or("");
            if let Some(profile) = profiles.remove(session) {
                row["voice_profile"] = profile;
            }
        }
    }
    if matches!(
        principal,
        Principal::Device {
            scope: Scope::Limited,
            ..
        }
    ) {
        clarp_kernel::devices::limit_snapshot_cwd(&mut agents);
    }
    AgentRows {
        agents,
        personas,
        voices,
        quota_epoch,
        limits_after,
    }
}

