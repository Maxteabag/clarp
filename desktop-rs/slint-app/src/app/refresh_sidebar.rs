//! Sidebar row projection, window state synchronization, memory trimming, and
//! feature-gated UI refresh orchestration.

use clarp_engine::{Change, Engine};
use clarp_presenter::refresh::{
    compute_ancestor_chains, compute_compact_width, project_saved_hosts,
};
use slint::{ComponentHandle, Model, ModelRc, SharedString, VecModel};

use crate::{
    App, AppWindow, ChatLook, ChatRow, ConnectionBridge, Motion, Palette, SavedHostRow,
    avatar_view, model_sync, perf, triage, view,
};

/// The saved Hosts as the connection page lists them, the one in use marked:
/// the six most recent, the one in use always among them.
fn saved_host_items(engine: &Engine) -> Vec<SavedHostRow> {
    project_saved_hosts(engine)
        .into_iter()
        .map(|host| SavedHostRow {
            url: host.url.into(),
            name: host.name.into(),
            current: host.current,
            managed: host.managed,
            org_name: host.org_name.into(),
        })
        .collect()
}

pub(crate) fn sync_saved_hosts(engine: &Engine, window: &AppWindow) {
    let rows = saved_host_items(engine);
    let conn = window.global::<ConnectionBridge>();
    model_sync::sync_model_rc(&conn.get_saved_hosts(), rows, |m| {
        conn.set_saved_hosts(m)
    });
}

/// The compact explorer's width computed in O(1) space.
pub(crate) fn compact_width(window: &AppWindow, chats: &[ChatRow], avatar: f32) -> f32 {
    let body_size = window.global::<Palette>().get_body_size();
    compute_compact_width(
        chats.iter().map(|c| (c.name.as_str(), c.queue)),
        body_size,
        avatar,
    )
}

/// Decides whether `explorer_compact_width` should update to `next`, returning
/// `Some(next)` only when the sidebar is not actively held (focused or hovered)
/// or before an initial width has been computed.
pub(super) fn resolve_compact_width(
    current: f32,
    next: f32,
    initialized: bool,
    held: bool,
) -> Option<f32> {
    if initialized && held {
        return None;
    }
    ((current - next).abs() >= 0.5).then_some(next)
}

pub(super) fn name_letters(name: &str) -> ModelRc<SharedString> {
    if name.is_empty() {
        return ModelRc::default();
    }
    let mut buf = [0u8; 4];
    let letters: Vec<SharedString> = name
        .chars()
        .map(|c| SharedString::from(&*c.encode_utf8(&mut buf)))
        .collect();
    ModelRc::new(VecModel::from(letters))
}

/// Puts `rows` in `model`, changing only the rows that differ: replacing
/// the whole list makes the view build every row again. Non-busy rows never
/// allocate a `VecModel` for `letters` (staying `ModelRc::default()` and
/// clearing cleanly on `busy -> idle`), while busy rows reuse their existing
/// shimmer `letters` handle across refreshes and list reorders.
pub(super) fn sync_rows(model: &VecModel<ChatRow>, rows: Vec<ChatRow>) {
    let old_len = model.row_count();
    let new_len = rows.len();
    let any_busy = rows.iter().any(|row| row.busy);
    let mut reusable_letters: std::collections::HashMap<
        (SharedString, SharedString),
        ModelRc<SharedString>,
    > = std::collections::HashMap::new();
    if any_busy {
        for index in 0..old_len {
            if let Some(old) = model.row_data(index)
                && old.letters.row_count() > 0
            {
                reusable_letters.insert((old.session, old.name), old.letters);
            }
        }
    }
    let shared = old_len.min(new_len);
    let mut iter = rows.into_iter();
    for (index, mut row) in iter.by_ref().take(shared).enumerate() {
        if let Some(old) = model.row_data(index) {
            if row.busy {
                if old.session == row.session && old.name == row.name && old.letters.row_count() > 0
                {
                    row.letters = old.letters.clone();
                } else if let Some(existing) =
                    reusable_letters.get(&(row.session.clone(), row.name.clone()))
                {
                    row.letters = existing.clone();
                } else {
                    row.letters = name_letters(row.name.as_str());
                }
            } else {
                row.letters = ModelRc::default();
            }
            if old != row {
                model.set_row_data(index, row);
            }
        }
    }
    for _ in shared..old_len {
        model.remove(model.row_count() - 1);
    }
    for mut row in iter {
        if row.busy {
            if let Some(existing) = reusable_letters.get(&(row.session.clone(), row.name.clone())) {
                row.letters = existing.clone();
            } else {
                row.letters = name_letters(row.name.as_str());
            }
        } else {
            row.letters = ModelRc::default();
        }
        model.push(row);
    }
}

impl App {
    /// The chat list, through the same search/scope/nesting rules as the
    /// Qt sidebar (`clarp_core::sidebar`).
    pub(super) fn chat_rows(&self, engine: &Engine, window: &AppWindow) -> Vec<ChatRow> {
        use clarp_core::sidebar::{FilterInput, TreeInput};
        let mut laps = perf::Laps::new();
        let rows = engine.roster().sidebar_rows();
        laps.lap("roster rows");
        let trees: Vec<TreeInput> = rows.iter().map(TreeInput::from).collect();
        let mut sidebar = self.sidebar.borrow_mut();
        sidebar.query = window.get_query().to_string();
        sidebar.unread_only = window.get_scope() == "unread";
        laps.lap("inputs");
        sidebar.rebuild(&trees);
        laps.lap("sidebar rebuild");
        let selected = engine.selected_session();
        let tree_active = sidebar.tree_active();
        // Triage (Working, Needs you, Done, Snoozed): the top chats where
        // they stand, sub-agents left to their parents.
        let scope = window.get_scope().to_string();
        let pending = triage::pending(engine);
        let snoozes = triage::active_snoozes(engine, &rows);
        let mut by_agent_id: std::collections::HashMap<&str, &clarp_core::roster::AgentRow> =
            std::collections::HashMap::with_capacity(rows.len());
        for row in &rows {
            by_agent_id.entry(row.agent_id.as_str()).or_insert(row);
        }
        let visible: Vec<&clarp_core::roster::AgentRow> = if sidebar.query.trim().is_empty() {
            let mut positioned: Vec<(usize, usize, &clarp_core::roster::AgentRow)> = rows
                .iter()
                .enumerate()
                .filter(|(_, row)| {
                    !(tree_active && sidebar.tree.hidden.contains(&row.session))
                        && !(sidebar.unread_only && !row.unread)
                        && triage::in_scope(&scope, row, &pending, snoozes.contains_key(&row.session))
                })
                .map(|(i, row)| (sidebar.position(&row.session, i), i, row))
                .collect();
            positioned.sort_by_key(|(pos, i, _)| (*pos, *i));
            positioned.into_iter().map(|(_, _, row)| row).collect()
        } else {
            let filters: Vec<FilterInput> = rows
                .iter()
                .map(|r| FilterInput {
                    session: r.session.clone(),
                    unread: r.unread,
                    name: r.name.clone(),
                    backend: r.backend.clone(),
                    last_message: r.preview(),
                    working_directory: r.working_directory.clone(),
                })
                .collect();
            let by_session: std::collections::HashMap<&str, &clarp_core::roster::AgentRow> =
                rows.iter().map(|r| (r.session.as_str(), r)).collect();
            sidebar
                .visible(&trees, &filters)
                .into_iter()
                .filter_map(|session| by_session.get(session).copied())
                .filter(|row| {
                    triage::in_scope(&scope, row, &pending, snoozes.contains_key(&row.session))
                })
                .collect()
        };
        let (working, needs, snoozed) = triage::counts_from(&rows, &pending, &snoozes);
        if window.get_triage_working() != working {
            window.set_triage_working(working);
        }
        if window.get_triage_needs() != needs {
            window.set_triage_needs(needs);
        }
        if window.get_triage_snoozed() != snoozed {
            window.set_triage_snoozed(snoozed);
        }
        laps.lap("visible");
        // Compute parent-session chains once (borrowing `&str`) instead of
        // re-walking and cloning `Vec<String>` during both snooze partitioning
        // and helper folding.
        let ancestor_chains = compute_ancestor_chains(&rows, &by_agent_id);
        let mut visible = visible;
        if scope != "snoozed" && !snoozes.is_empty() {
            let put_off = |row: &&clarp_core::roster::AgentRow| {
                let top = ancestor_chains
                    .get(row.session.as_str())
                    .and_then(|c| c.last().copied())
                    .unwrap_or(row.session.as_str());
                snoozes.contains_key(top)
            };
            let (later, now): (Vec<_>, Vec<_>) = visible.into_iter().partition(put_off);
            visible = now.into_iter().chain(later).collect();
        }
        let unfolded_ref = self.unfolded.borrow();
        let selected_ancestors: &[&str] = ancestor_chains
            .get(selected)
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        let is_unfolded = |session: &str| {
            unfolded_ref.contains(session) || selected_ancestors.contains(&session)
        };
        let queue: Vec<String> = engine
            .attention_queue()
            .into_iter()
            .filter(|s| !snoozes.contains_key(s))
            .collect();
        let story_rings = engine.story_ring_map();
        let queue_pos: std::collections::HashMap<&str, i32> = queue
            .iter()
            .enumerate()
            .map(|(i, s)| (s.as_str(), i as i32 + 1))
            .collect();
        laps.lap("queue");
        let mut folded_under: std::collections::HashMap<&str, i32> =
            std::collections::HashMap::new();
        let mut working_under: std::collections::HashMap<&str, i32> =
            std::collections::HashMap::new();
        let mut shown = Vec::with_capacity(visible.len());
        for row in &visible {
            let chain: &[&str] = if tree_active {
                ancestor_chains
                    .get(row.session.as_str())
                    .map(Vec::as_slice)
                    .unwrap_or(&[])
            } else {
                &[]
            };
            if let Some(&first) = chain.first() {
                *folded_under.entry(first).or_default() += 1;
                if !clarp_core::sidebar::helper_finished(&row.helper_state, row.busy)
                    || sidebar.tree.active_above.contains(&row.session)
                {
                    *working_under.entry(first).or_default() += 1;
                }
            }
            if chain.iter().all(|a| is_unfolded(a)) {
                shown.push(*row);
            }
        }
        laps.lap("folding");
        let chats = shown
            .into_iter()
            .map(|row| {
                let mut chat = crate::view::session_row(
                    engine,
                    row,
                    sidebar.depth(&row.session),
                    selected,
                    engine.host_clock_offset_ms(&row.session),
                );
                chat.host = engine.host_badge(&row.session).into();
                chat.fold_count = folded_under.get(row.session.as_str()).copied().unwrap_or(0);
                (chat.running_helpers, chat.running_processes) = view::running_work(
                    &chat,
                    working_under.get(row.session.as_str()).copied().unwrap_or(0),
                );
                chat.queue = queue_pos.get(row.session.as_str()).copied().unwrap_or(0);
                let ring = story_rings.get(&row.session).copied().unwrap_or_default();
                chat.story_unseen = ring.has_unseen();
                chat.story_seen = ring.has_seen_only();
                chat.folded = !is_unfolded(&row.session);
                chat.snoozed = snoozes
                    .get(&row.session)
                    .cloned()
                    .unwrap_or_default()
                    .into();
                if let Some(line) = sidebar
                    .footers(&row.session)
                    .first()
                    .filter(|_| !chat.folded)
                {
                    chat.done_parent = line.parent_agent_id.clone().into();
                    chat.done_count = line.count as i32;
                    chat.done_expanded = line.expanded;
                }
                chat
            })
            .collect();
        drop(unfolded_ref);
        laps.lap("rows");
        laps.done("chat rows");
        chats
    }

    /// Once a second: a working row's stamp is its turn's running time, so
    /// only those rows change (`view::start_turn_clock`).
    pub fn tick_turn_stamps(&self) {
        if let Some(window) = self.window.upgrade()
            && (!window.get_sidebar_visible()
                || !window.global::<ChatLook>().get_window_shown()
                || window.global::<Motion>().get_held())
        {
            return;
        }
        if !self.has_busy_chat.get() {
            return;
        }
        let Ok(engine) = self.engine.try_borrow() else {
            return;
        };
        let roster = engine.roster();
        let indices = self.busy_chat_indices.borrow();
        for &index in indices.iter() {
            let Some(mut chat) = self.chats.row_data(index) else {
                continue;
            };
            if !chat.busy {
                continue;
            }
            let Some(agent) = roster.find(chat.session.as_str()) else {
                continue;
            };
            let stamp = view::row_stamp(
                chat.busy && agent.busy,
                agent.turn_started_at,
                agent.last_activity,
            );
            if chat.stamp != stamp.as_str() {
                chat.stamp = stamp.into();
                self.chats.set_row_data(index, chat);
            }
        }
    }

    /// Every ten seconds (`view::start_turn_clock`): an agent that cannot
    /// answer counts its wait (#918), so only the rows and panes whose line
    /// changed are rewritten; nothing runs while no line shows.
    pub fn tick_availability(&self) {
        if let Some(window) = self.window.upgrade()
            && !window.global::<ChatLook>().get_window_shown()
        {
            return;
        }
        let Ok(engine) = self.engine.try_borrow() else {
            return;
        };
        let roster = engine.roster();
        for index in 0..self.chats.row_count() {
            let Some(mut chat) = self.chats.row_data(index) else {
                continue;
            };
            let Some(availability) = roster.availability(chat.session.as_str()) else {
                continue;
            };
            let clock = clarp_core::availability::Clock::now(
                engine.host_clock_offset_ms(chat.session.as_str()),
            );
            let Some(line) = clarp_core::availability::line(availability, clock) else {
                continue;
            };
            let line = engine.tier_status(chat.session.as_str(), line);
            if chat.activity != line.as_str() {
                chat.activity = line.into();
                self.chats.set_row_data(index, chat);
            }
        }
        drop(engine);
        self.tick_availability_lines();
    }

    /// Folds (`Some(false)`), unfolds (`Some(true)`) or toggles (`None`) the
    /// sub-agents under `session`.
    pub fn fold(&self, session: &str, open: Option<bool>) {
        let mut unfolded = self.unfolded.borrow_mut();
        let open = open.unwrap_or(!unfolded.contains(session));
        let changed = if open {
            unfolded.insert(session.to_owned())
        } else {
            unfolded.remove(session)
        };
        drop(unfolded);
        if changed {
            self.refresh(&[Change::Roster]);
        }
    }

    fn portrait_for_session(&self, session: &str, logical: f32) -> slint::Image {
        if let Some(pair) = session.strip_prefix("pair:") {
            let sessions: Vec<String> = {
                let engine = self.engine.borrow();
                pair.split(':')
                    .filter_map(|id| {
                        engine
                            .roster()
                            .find_by_agent_id(id)
                            .map(|a| a.session.clone())
                    })
                    .collect()
            };
            if let [first, second] = sessions.as_slice() {
                return avatar_view::pair_portrait(self, first, second, logical);
            }
            return slint::Image::default();
        }
        avatar_view::portrait(self, session, logical)
    }

    /// Portraits for the chat list: an agent's own, a pair room's two
    /// agents' in one (from `pair:<agent>:<agent>`), at the explorer's size.
    pub(super) fn with_portraits(&self, window: &AppWindow, mut rows: Vec<ChatRow>) -> Vec<ChatRow> {
        let sizes = avatar_view::sizes(self);
        let logical = if window.get_explorer_compact() {
            sizes.compact
        } else {
            sizes.row
        };
        for row in &mut rows {
            row.portrait = self.portrait_for_session(row.session.as_str(), logical);
        }
        rows
    }

    /// Flips `selected` in place on the 1–2 affected sidebar chat rows when a
    /// pure `Change::Selection` fires. Returns `false` if the newly selected
    /// session is not currently shown (e.g. a folded sub-agent that needs its
    /// parent unfolded), signaling the caller to run a full `chat_rows` pass.
    pub(super) fn patch_selected_chat(&self, selected: &str) -> bool {
        let count = self.chats.row_count();
        if count == 0 {
            return false;
        }
        if !selected.is_empty() && !self.chats.iter().any(|r| r.session.as_str() == selected) {
            return false;
        }
        for index in 0..count {
            let Some(mut row) = self.chats.row_data(index) else {
                continue;
            };
            let want = !selected.is_empty() && row.session.as_str() == selected;
            if row.selected != want {
                row.selected = want;
                self.chats.set_row_data(index, row);
            }
        }
        true
    }

    /// In-place portrait update when only `Change::Avatars` fired: skips
    /// rebuilding the roster tree and triage state when only images decoded.
    pub(super) fn refresh_portraits(&self, window: &AppWindow, model: &VecModel<ChatRow>) {
        let count = model.row_count();
        if count == 0 {
            return;
        }
        let sizes = avatar_view::sizes(self);
        let logical = if window.get_explorer_compact() {
            sizes.compact
        } else {
            sizes.row
        };
        for index in 0..count {
            let Some(mut row) = model.row_data(index) else {
                continue;
            };
            let next = self.portrait_for_session(row.session.as_str(), logical);
            if row.portrait != next {
                row.portrait = next;
                model.set_row_data(index, row);
            }
        }
    }

    /// `rows` in the order `model` shows them while the list is held (the
    /// pointer over it or J/K in it), so nothing the reader is about to
    /// click or step to moves; new chats go at
    /// the end, a new sub-agent under its chat, and a removed one goes.
    pub(super) fn frozen_order(&self, model: &VecModel<ChatRow>, rows: Vec<ChatRow>) -> Vec<ChatRow> {
        if !self.list_frozen.get() {
            return rows;
        }
        let shown: Vec<String> = model.iter().map(|row| row.session.to_string()).collect();
        clarp_core::sidebar::keep_order(
            &shown,
            rows,
            |row| row.session.as_str(),
            |row| row.depth > 0,
        )
    }

}
