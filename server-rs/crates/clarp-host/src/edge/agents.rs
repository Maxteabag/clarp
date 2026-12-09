//! Who the agents are: their rows (typed and as values), one agent, and the snapshot.

use super::*;

/// The agents an agent made, as its row counts them.
#[derive(Default)]
pub(super) struct Family {
    pub(super) children: usize,
    /// The sessions of the helpers among them.
    pub(super) helper_sessions: Vec<String>,
    /// The helpers that are working, each as its maker's line describes it.
    pub(super) working: Vec<helpers::Working>,
}

/// What every agent's row says of the agents it made: counted once for a whole list, over
/// every agent of the fleet, whichever agents the list shows. A helper counts as working while
/// it works or a helper below it, at any depth, does (issue 936).
pub(crate) struct Families {
    pub(super) families: HashMap<String, Family>,
    pub(super) above: crate::fleet::AboveWork,
}

impl Families {
    pub(crate) fn of(directory: &Directory) -> Self {
        let above = crate::fleet::AboveWork::of(directory);
        Self::counted(directory, |_| true, above)
    }

    /// The family of one agent alone, counted as the whole list counts it: what its own row
    /// says of the agents it made, without looking at any other agent's family.
    pub(crate) fn of_parent(directory: &Directory, parent_id: &str) -> Self {
        let above = crate::fleet::AboveWork::of(directory);
        Self::of_parent_with(directory, parent_id, above)
    }

    /// [`Families::of_parent`] with the walk of who works below whom already made.
    pub(crate) fn of_parent_with(
        directory: &Directory,
        parent_id: &str,
        above: crate::fleet::AboveWork,
    ) -> Self {
        Self::counted(directory, |parent| parent == parent_id, above)
    }

    pub(super) fn counted(
        directory: &Directory,
        wanted: impl Fn(&str) -> bool,
        above: crate::fleet::AboveWork,
    ) -> Self {
        let mut families: HashMap<String, Family> = HashMap::new();
        for member in &directory.members {
            let record = &member.record;
            let Some(parent) = record
                .parent_agent_id
                .as_ref()
                .filter(|parent| wanted(parent))
            else {
                continue;
            };
            let family = families.entry(parent.clone()).or_default();
            family.children += 1;
            if record.is_helper() {
                family.helper_sessions.push(record.session.clone());
            }
            if above.works(member) {
                let view = member.agent.view();
                // One that works only below itself is at work all the same, and says what it
                // said itself, if anything: what works below it is on its own row.
                let below = above.only_below(member);
                let state = if below {
                    "background".to_string()
                } else {
                    wire::state_name(&wire::state_kind(&view.status))
                };
                // What it says it is doing, or what its state says.
                let said = view.status.label.trim();
                let mut doing = wire::activity(record, &view.status);
                let recovering = doing["phase"] == "account_recovery";
                let mut text = if said.is_empty() && below {
                    String::new()
                } else if said.is_empty() {
                    if view.can_leave_note
                        && crate::hidden_coordination::hides(directory, &record.agent_id)
                        && let Some(headline) =
                            view.working.as_ref().and_then(wire::WorkingWith::headline)
                    {
                        clarp_kernel::hidden_coordination::veil_activity(&mut doing, &headline);
                    }
                    doing["summary"].as_str().unwrap_or("").trim().to_string()
                } else {
                    said.to_string()
                };
                // What a helper bound otherwise than its maker says is not put in its maker's
                // line, which the maker's readers read: its session alone is (issue 819).
                if record.bound() {
                    let maker = directory
                        .members
                        .iter()
                        .chain(&directory.janitors)
                        .find(|member| member.record.agent_id == *parent);
                    if maker
                        .is_none_or(|maker| !crate::bound_privacy::read_with(record, &maker.record))
                    {
                        text.clear();
                    }
                }
                family.working.push(helpers::Working {
                    session: record.session.clone(),
                    text,
                    bucket: helpers::bucket(if recovering { "waiting" } else { &state }),
                });
            }
        }
        Self { families, above }
    }

    /// The helper state the agent is shown in ([`crate::fleet::AboveWork::helper_state`]).
    pub(crate) fn helper_state<'a>(&self, member: &'a Member) -> Option<&'a str> {
        self.above.helper_state(member)
    }

    /// The agents put away that an agent in the list names as the one that made it. A
    /// client that reads the list without them cannot tell such a maker from one that was
    /// removed: this tells them apart.
    pub(super) fn archived_parents(directory: &Directory) -> Vec<String> {
        let put_away: HashSet<&str> = directory
            .members
            .iter()
            .filter(|member| member.record.archived_at_ms.is_some())
            .map(|member| member.record.agent_id.as_str())
            .collect();
        let named: BTreeSet<String> = directory
            .members
            .iter()
            .filter(|member| member.record.archived_at_ms.is_none())
            .filter_map(|member| member.record.parent_agent_id.clone())
            .filter(|parent| put_away.contains(parent.as_str()))
            .collect();
        named.into_iter().collect()
    }
}

/// How an agent's coordination is shown, as its row says it.
pub(super) struct OwnLine {
    /// Its coordination is hidden: its newest message is the newest that is not between agents.
    pub(super) hides: bool,
    pub(super) choice: Option<clarp_kernel::hidden_coordination::Visibility>,
    pub(super) visibility: clarp_kernel::hidden_coordination::Visibility,
}

/// The head of an agent's row: what [`wire::summary`] makes of it, with its newest message as
/// its readers may see it (hidden coordination) and its last activity by that message. The
/// snapshot's row ([`agent_row`]) and a chat's preview ([`preview_fields`]) both start here,
/// so the two cannot differ.
pub(super) fn own_line(
    directory: &Directory,
    member: &Member,
    view: &crate::agent::View,
) -> (Value, OwnLine) {
    let focused = directory.focus.as_deref() == Some(member.record.agent_id.as_str());
    let (global, choice) =
        crate::hidden_coordination::visibility(directory, &member.record.agent_id);
    let visibility = choice.unwrap_or(global);
    let hides =
        view.can_leave_note && visibility == clarp_kernel::hidden_coordination::Visibility::Hide;
    let newest = if hides {
        view.visible_previews.0.as_ref()
    } else {
        view.newest.as_ref()
    };
    let mut row = wire::summary(
        &member.record,
        &view.status,
        view.backend,
        newest,
        view.ended.as_ref(),
        focused,
    );
    // A turn can start or settle during Transit. Its state clock belongs to the
    // status fields. Rank the chat by the same visible entry that supplied its line.
    row["last_activity"] = json!(newest.map_or(member.record.created_at_ms, |row| {
        row.ts_ms.max(member.record.created_at_ms)
    }));
    (
        row,
        OwnLine {
            hides,
            choice,
            visibility,
        },
    )
}

/// The fields of an agent's snapshot row a chat's preview carries (feature
/// `events_chat_previews`, issues 905 and 913).
#[allow(dead_code)]
pub(crate) const PREVIEW_FIELDS: [&str; 10] = [
    "conversation_id",
    "head_revision",
    "last_message_id",
    "last_message",
    "last_message_preview",
    "busy",
    "latest_state",
    "latest_state_ts",
    "status_text",
    "last_activity",
];

/// A chat's preview: the [`PREVIEW_FIELDS`] of its agent's snapshot row, as that row has them
/// now, computed directly without constructing all ~60 fields of a full snapshot `Value` DOM.
pub(crate) fn preview_fields(directory: &Directory, member: &Member) -> Value {
    let view = member.agent.view();
    let (global, choice) =
        crate::hidden_coordination::visibility(directory, &member.record.agent_id);
    let visibility = choice.unwrap_or(global);
    let hides =
        view.can_leave_note && visibility == clarp_kernel::hidden_coordination::Visibility::Hide;
    let newest = if hides {
        view.visible_previews.0.as_ref()
    } else {
        view.newest.as_ref()
    };
    let (last_message, last_message_preview) = wire::preview_and_parts(newest);
    let (mut latest_state, status_text) = wire::own_state(&view.status);
    let mut status_text = status_text.cloned();
    let families = Families::of_parent(directory, &member.record.agent_id);
    let (_, _, processes, working) = busy_counts(&families, member, &view);
    if !processes.is_empty() || !working.is_empty() {
        let at_work = ["thinking", "tool", "compacting", "background"];
        if !at_work.contains(&latest_state.as_str()) {
            latest_state = "background".to_owned();
        }
        if status_text.is_none() {
            status_text = Some(helpers::work_summary(working, &processes));
        }
    }
    let last_activity = newest.map_or(member.record.created_at_ms, |row| {
        row.ts_ms.max(member.record.created_at_ms)
    });
    json!({
        "conversation_id": wire::conversation_id(&member.record, &view.status),
        "head_revision": view.status.head_revision,
        "last_message_id": newest.map(|row| row.entry.id()).unwrap_or_default(),
        "last_message": last_message,
        "last_message_preview": last_message_preview,
        "busy": view.status.live.is_some(),
        "latest_state": latest_state,
        "latest_state_ts": wire::state_stamp(&member.record, &view.status),
        "status_text": status_text,
        "last_activity": last_activity,
    })
}

/// The shared inputs used to build agent rows for one response.
pub(crate) struct AgentRowContext<'a> {
    pub directory: &'a Directory,
    pub families: &'a Families,
    pub faces: &'a crate::faces::Faces,
    pub owners: &'a toml::Table,
    pub quota: &'a crate::quota::Rows,
    pub forks: &'a crate::conversation_forks::Named,
    pub at: &'a crate::availability::At,
}

/// An agent's row in the snapshot: who it is and what it is doing.
pub(crate) fn agent_row(member: &Member, context: &AgentRowContext<'_>) -> Value {
    let AgentRowContext {
        directory,
        families,
        faces,
        owners,
        quota,
        forks,
        at,
    } = *context;
    let view = member.agent.view();
    let (
        mut row,
        OwnLine {
            hides,
            choice,
            visibility,
        },
    ) = own_line(directory, member, &view);
    wire::mark_stall(&mut row, view.stalled_since);
    wire::mark_stall(&mut row["activity"], view.stalled_since);
    if row["live_activity"].is_object() {
        wire::mark_stall(&mut row["live_activity"], view.stalled_since);
    }
    row["moved"] = json!(view.status.moved);
    row["goal"] = json!(
        view.native_goal
            .as_ref()
            .map(clarp_kernel::agent_goal::Goal::public)
    );
    row["coordination_visibility"] = json!(visibility);
    row["coordination_override"] = json!(choice);
    // Whether the agent may answer through a conversation fork (issue 718, contract 153).
    row["conversation_fork"] = json!(forks.allows(
        &member.record.backend,
        &member.record.agent_id,
        &member.record.session
    ));
    row["chat_view"] = json!(crate::chat_view::preference(
        directory,
        &member.record.agent_id
    ));
    let working = view.working.as_ref();
    let sender = working
        .and_then(wire::WorkingWith::sender)
        .and_then(|(id, _)| {
            directory
                .named(id)
                .map(|known| (id, known.record.persona.as_str()))
        });
    row["working_audience"] = json!(working.map(wire::WorkingWith::audience));
    row["working_with"] = json!(sender.map(|(id, name)| json!({"agent_id": id, "name": name})));
    if hides {
        row["last_completed_message"] = json!(
            view.visible_previews
                .1
                .as_ref()
                .map(wire::preview)
                .unwrap_or_default()
        );
        if working.is_some_and(|with| with.audience() == clarp_kernel::coordination::AGENTS) {
            let headline =
                clarp_kernel::hidden_coordination::working_headline(sender.map(|(_, name)| name));
            clarp_kernel::hidden_coordination::veil_activity(&mut row["activity"], &headline);
            clarp_kernel::hidden_coordination::veil_live(&mut row["live_activity"], &headline);
        }
    }
    // Whether its tool's account is used up, or near a limit with no other seat to take its
    // turn: advice for whoever is about to write to it.
    row["backend_quota"] = quota.of(view.backend, &member.record.model);
    if let Some(meter) = quota.account_quota(view.backend) {
        row["account_quota"] = meter;
    }
    // Whether it can answer now, and if not why and until when (feature `agent_availability`).
    row["availability"] = crate::availability::of_member(member, &view, at);
    if let Some(until) = member.record.active_snoozed_until(at.now_ms) {
        row["snoozed_until"] = json!(until);
    }
    let pending_decision_ids = view.books.artifacts.pending_decision_ids(at.now_ms);
    let pending_decision_count = pending_decision_ids.len();
    if member.record.archived_at_ms.is_none() || pending_decision_count > 0 {
        row["pending_decision_ids"] = json!(pending_decision_ids);
        row["pending_decision_count"] = json!(pending_decision_count);
    }
    // A change of its backend that runs now (feature `agent_backend_transit`), else null.
    row["transit"] = crate::agent_transit::running_of(&member.record.agent_id);
    // The face it is shown with: the picture it has of its own; else, unless it has a
    // symbol, the picture this Host ships for its name, or the one for its tool. And the
    // picture drawn for its name on its model, where there is one and the agent wears no
    // picture of its own: that one is the owner's choice and is never changed under him.
    let record = &member.record;
    let own = record.avatar.as_deref().map(|digest| {
        let version = clarp_kernel::personas::version(digest);
        clarp_kernel::portraits::address(crate::personas::OF_AGENTS, &record.agent_id, version)
    });
    row["avatar_symbol"] = json!(record.avatar_symbol);
    row["model_avatar_url"] = json!(match &own {
        Some(_) => String::new(),
        None => {
            let default = default_model_for_backend(owners, view.backend);
            faces.on_model(&record.persona, view.backend, &record.model, &default)
        }
    });
    row["avatar_url"] = json!(match own {
        Some(own) => own,
        None if record.avatar_symbol.is_empty() => faces.of(&record.persona, view.backend),
        None => String::new(),
    });
    row["helper_state"] = json!(families.helper_state(member));
    busy_with(&mut row, families, member, &view);
    if member.record.archived_at_ms.is_some()
        && let Some(fields) = row.as_object_mut()
    {
        for key in [
            "activity",
            "live_activity",
            "availability",
            "interaction_capabilities",
            "background_jobs",
            "backend_quota",
            "account_quota",
            "schedules",
            "transit",
            "voice_profile",
        ] {
            fields.remove(key);
        }
    }
    row
}

pub(super) fn busy_counts<'a>(
    families: &'a Families,
    member: &Member,
    view: &crate::agent::View,
) -> (usize, usize, Vec<helpers::Process>, &'a [helpers::Working]) {
    static EMPTY_WORKING: [helpers::Working; 0] = [];
    let family = families.families.get(&member.record.agent_id);
    let (children, helper_sessions, working) = match family {
        Some(family) => (
            family.children,
            family.helper_sessions.as_slice(),
            family.working.as_slice(),
        ),
        None => (0, &[][..], &EMPTY_WORKING[..]),
    };
    let helper_sessions: Vec<&str> = helper_sessions.iter().map(String::as_str).collect();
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
    (children, working.len(), processes, working)
}

pub(super) fn default_model_for_backend(owners: &toml::Table, backend: &str) -> String {
    let agents_table = owners.get("agents").and_then(toml::Value::as_table);
    match backend {
        "claude" => agents_table
            .and_then(|t| t.get("claude_model"))
            .and_then(toml::Value::as_str)
            .map(str::trim)
            .unwrap_or_default()
            .to_string(),
        "codex" => agents_table
            .and_then(|t| t.get("codex_model"))
            .and_then(toml::Value::as_str)
            .map(str::trim)
            .unwrap_or_default()
            .to_string(),
        "opencode" => agents_table
            .and_then(|t| t.get("opencode_model"))
            .and_then(toml::Value::as_str)
            .map(str::trim)
            .unwrap_or_default()
            .to_string(),
        "deepseek" => agents_table
            .and_then(|t| t.get("deepseek_model"))
            .and_then(toml::Value::as_str)
            .map(str::trim)
            .unwrap_or_default()
            .to_string(),
        "agy" => agents_table
            .and_then(|t| t.get("agy_model"))
            .and_then(toml::Value::as_str)
            .map(str::trim)
            .unwrap_or_default()
            .to_string(),
        "grok" => agents_table
            .and_then(|t| t.get("grok_model"))
            .and_then(toml::Value::as_str)
            .map(str::trim)
            .unwrap_or_default()
            .to_string(),
        "muse" => agents_table
            .and_then(|t| t.get("muse_model"))
            .and_then(toml::Value::as_str)
            .map(str::trim)
            .unwrap_or_default()
            .to_string(),
        other => {
            let field = format!("{other}_model");
            crate::owner::text_at(owners, &["agents", &field]).unwrap_or_default()
        }
    }
}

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
    let context_window = clarp_backend::context_window_for_model(&record.backend, &model);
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
        conversation_fork: keep_bool(forks.allows(
            &record.backend,
            &record.agent_id,
            &record.session,
        )),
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

pub(super) struct TypedAgentRows {
    pub(super) agents: Vec<wire::WireAgentRow>,
    pub(super) personas: Vec<Value>,
    pub(super) voices: clarp_kernel::voice_profile::HostView,
    pub(super) quota_epoch: Option<u64>,
    pub(super) limits_after: u64,
}

#[derive(Default)]
pub(super) struct PrefetchedRows {
    pub(super) calls_taking: Option<(HashSet<String>, HashSet<String>)>,
    pub(super) quota: Option<(Arc<crate::quota::Rows>, Option<u64>, u64)>,
}

pub(super) async fn agent_rows_typed(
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
pub(super) struct WireSnapshot<'a> {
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
pub(super) struct SnapshotQuery {
    pub(super) include_archived: Option<String>,
    pub(super) after_revision: Option<u64>,
}

/// The rows of agents, made as the snapshot makes them, and what its head is made from.
pub(super) struct AgentRows {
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
pub(super) async fn agent_rows(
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

/// `GET /agents/{session}`: one agent's row (or a janitor's), exactly as `GET
/// /agents/snapshot` has it now, put away or not (feature `agent_row`, issue 809). An app
/// reads it for an `agent-roster` event about one agent that does not carry its change,
/// in place of the whole snapshot. A reader who may not read the agent is given the row as
/// the snapshot gives it that reader (`crate::bound_privacy`); a session the Host does not
/// have is 404.
pub(super) async fn one_agent(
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
                    .map(|entry| (entry.etag.clone(), entry.exact_digest, entry.body.clone()))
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
            let etag = crate::tagged::hex16(&raw);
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
                    etag: etag.clone(),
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
pub(super) async fn snapshot(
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
                (crate::tagged::hex16(&raw), crate::tagged::ExactDigest(raw))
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
                        etag: etag.clone(),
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
