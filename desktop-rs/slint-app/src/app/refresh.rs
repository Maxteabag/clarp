//! Sidebar row projection, window state synchronization, memory trimming, and
//! feature-gated UI refresh orchestration.

use clarp_core::modules::ClarpModule;
use clarp_engine::{Change, Engine};
use slint::{ComponentHandle, Model, ModelRc, SharedString, VecModel};

use crate::view::{chat_row, initial};
use crate::{
    App, AppWindow, ChatLook, ChatRow, ConnectionBridge, Motion, Palette, SavedHostRow,
    agent_dialogs_view, artifact_panel, artifacts_view, avatar_view, commands,
    dashboards_view, find_view, host_down_view, intentions_view, launch_view, look, mention_view,
    model_sync, motion, perf, profile_view, publications_view, queue_strip, quick_summon,
    scroll_journal, settings_view, stories_view, teams_view, triage, updates_view, view,
};

/// The saved Hosts as the connection page lists them, the one in use marked:
/// the six most recent, the one in use always among them.
fn saved_host_items(engine: &Engine) -> Vec<SavedHostRow> {
    const SHOWN: usize = 6;
    let current = engine.base_url().to_owned();
    let hosts = engine.saved_hosts();
    let mut shown: Vec<_> = hosts
        .iter()
        .filter(|h| h.url == current)
        .chain(hosts.iter().filter(|h| h.url != current))
        .take(SHOWN)
        .collect();
    shown.sort_by_key(|h| hosts.iter().position(|x| x.url == h.url));
    shown
        .into_iter()
        .map(|host| SavedHostRow {
            url: host.url.clone().into(),
            name: host.label().into(),
            current: host.url == current,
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

/// The compact explorer's width: an average row (avatar and name), so most
/// names fit and the longest are elided. The chrome is a monospace face,
/// about 0.6 em per character.
fn compact_width(window: &AppWindow, chats: &[ChatRow], avatar: f32) -> f32 {
    let names: Vec<usize> = chats
        .iter()
        .map(|c| c.name.chars().count())
        .filter(|n| *n > 0)
        .collect();
    let average = if names.is_empty() {
        8.0
    } else {
        names.iter().sum::<usize>() as f32 / names.len() as f32
    };
    let char_width = window.global::<Palette>().get_body_size() * 0.6;
    let queue_badge = if chats.iter().any(|c| c.queue > 0) {
        22.0
    } else {
        0.0
    };
    // Sidebar and frame padding, row padding, the avatar and its gap.
    let chrome = 16.0 + 12.0 + 20.0 + avatar + 10.0 + 12.0;
    (chrome + queue_badge + average.ceil() * char_width).clamp(120.0, 320.0)
}

fn name_letters(name: &str) -> ModelRc<SharedString> {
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
fn sync_rows(model: &VecModel<ChatRow>, rows: Vec<ChatRow>) {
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

/// `Roster, Updates, Conversation` for a perf log line.
pub(crate) fn change_names(changes: &[Change]) -> String {
    let names: Vec<String> = changes
        .iter()
        .map(|c| {
            format!("{c:?}")
                .split(['(', ' ', '{'])
                .next()
                .unwrap_or_default()
                .to_owned()
        })
        .collect();
    names.join(", ")
}

impl App {
    /// The chat list, through the same search/scope/nesting rules as the
    /// Qt sidebar (`clarp_core::sidebar`).
    fn chat_rows(&self, engine: &Engine, window: &AppWindow) -> Vec<ChatRow> {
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
        // Sub-agents fold under their chat unless it is unfolded; the open
        // chat's own ancestors stay open so it is always in the list.
        let parent_of =
            |row: &clarp_core::roster::AgentRow| -> Option<&clarp_core::roster::AgentRow> {
                if !row.is_helpers_chat() || row.parent_agent_id.is_empty() {
                    return None;
                }
                match by_agent_id.get(row.parent_agent_id.as_str()).copied() {
                    Some(parent) if parent.session != row.session => Some(parent),
                    Some(_) => rows
                        .iter()
                        .find(|r| r.agent_id == row.parent_agent_id && r.session != row.session),
                    None => None,
                }
            };
        let ancestors = |row: &clarp_core::roster::AgentRow| -> Vec<String> {
            let (mut chain, mut current) = (Vec::new(), parent_of(row));
            while let Some(parent) = current {
                if chain.contains(&parent.session) {
                    break;
                }
                chain.push(parent.session.clone());
                current = parent_of(parent);
            }
            chain
        };
        // A snoozed chat (with its sub-agents) leaves the top of the list
        // until it wakes: below every chat that is not snoozed, in order (#910).
        let mut visible = visible;
        if scope != "snoozed" && !snoozes.is_empty() {
            let put_off = |row: &&clarp_core::roster::AgentRow| {
                let top = ancestors(row)
                    .last()
                    .cloned()
                    .unwrap_or_else(|| row.session.clone());
                snoozes.contains_key(&top)
            };
            let (later, now): (Vec<_>, Vec<_>) = visible.into_iter().partition(put_off);
            visible = now.into_iter().chain(later).collect();
        }
        let mut unfolded = self.unfolded.borrow().clone();
        if let Some(open) = rows.iter().find(|r| r.session == selected) {
            unfolded.extend(ancestors(open));
        }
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
        let mut folded_under: std::collections::HashMap<String, i32> =
            std::collections::HashMap::new();
        // Of those, the helpers still at work.
        let mut working_under: std::collections::HashMap<String, i32> =
            std::collections::HashMap::new();
        let mut shown = Vec::new();
        for row in &visible {
            let chain = if tree_active {
                ancestors(row)
            } else {
                Vec::new()
            };
            if let Some(first) = chain.first() {
                *folded_under.entry(first.clone()).or_default() += 1;
                if !clarp_core::sidebar::helper_finished(&row.helper_state, row.busy)
                    || sidebar.tree.active_above.contains(&row.session)
                {
                    *working_under.entry(first.clone()).or_default() += 1;
                }
            }
            if chain.iter().all(|a| unfolded.contains(a)) {
                shown.push(*row);
            }
        }
        laps.lap("folding");
        let chats = shown
            .into_iter()
            .map(|row| {
                let mut chat = chat_row(
                    row,
                    sidebar.depth(&row.session),
                    selected,
                    engine.host_clock_offset_ms(&row.session),
                );
                chat.host = engine.host_badge(&row.session).into();
                chat.fold_count = folded_under.get(&row.session).copied().unwrap_or(0);
                (chat.running_helpers, chat.running_processes) = view::running_work(
                    &chat,
                    working_under.get(&row.session).copied().unwrap_or(0),
                );
                chat.queue = queue_pos.get(row.session.as_str()).copied().unwrap_or(0);
                let ring = story_rings.get(&row.session).copied().unwrap_or_default();
                chat.story_unseen = ring.has_unseen();
                chat.story_seen = ring.has_seen_only();
                chat.folded = !unfolded.contains(&row.session);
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
        laps.lap("rows");
        laps.done("chat rows");
        chats
    }

    /// Once a second: a working row's stamp is its turn's running time, so
    /// only those rows change (`view::start_turn_clock`).
    pub fn tick_turn_stamps(&self) {
        if let Some(window) = self.window.upgrade() {
            if !window.get_sidebar_visible()
                || !window.global::<ChatLook>().get_window_shown()
                || window.global::<Motion>().get_held()
            {
                return;
            }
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
        if let Some(window) = self.window.upgrade() {
            if !window.global::<ChatLook>().get_window_shown() {
                return;
            }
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
    fn with_portraits(&self, window: &AppWindow, mut rows: Vec<ChatRow>) -> Vec<ChatRow> {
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

    /// In-place portrait update when only `Change::Avatars` fired: skips
    /// rebuilding the roster tree and triage state when only images decoded.
    fn refresh_portraits(&self, window: &AppWindow, model: &VecModel<ChatRow>) {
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
    fn frozen_order(&self, model: &VecModel<ChatRow>, rows: Vec<ChatRow>) -> Vec<ChatRow> {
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

    pub(crate) fn refresh(&self, changes: &[Change]) {
        let Some(window) = self.window.upgrade() else {
            return;
        };
        let mut whole = perf::Laps::new();
        let engine = self.engine.borrow();
        if changes.contains(&Change::Preferences) {
            let theme = clarp_core::prefs::theme_of(engine.settings());
            let chosen = crate::font_view::previewed().or_else(|| engine.font_override(&theme));
            drop(engine);
            view::apply_theme(&window, &theme, chosen.as_ref());
            look::apply(self, &window);
            scroll_journal::sync_dashcam_prop();
            let engine = self.engine.borrow();
            let selected = engine.selected_session().to_owned();
            if changes.iter().any(|c| {
                matches!(
                    c,
                    Change::Preferences | Change::Selection | Change::ServerInfo
                )
            }) {
                queue_strip::fill_send_choices(&engine, &selected, &window);
            }
            drop(engine);
        } else if changes.contains(&Change::ServerInfo) {
            drop(engine);
            look::sync_modules(self, &window);
            mention_view::sync_policy_badge(self, &window);
        } else {
            drop(engine);
        }
        let engine = self.engine.borrow();
        let selected = engine.selected_session().to_owned();
        if !changes.contains(&Change::Preferences)
            && changes.iter().any(|c| {
                matches!(
                    c,
                    Change::Preferences | Change::Selection | Change::ServerInfo
                )
            })
        {
            queue_strip::fill_send_choices(&engine, &selected, &window);
        }
        if changes.contains(&Change::Selection) && !selected.is_empty() {
            let mut recent = self.recent.borrow_mut();
            recent.retain(|s| *s != selected);
            recent.insert(0, selected.clone());
        }
        let mut chats_changed = changes.iter().any(|c| {
            matches!(
                c,
                Change::Roster | Change::Selection | Change::Avatars | Change::Updates
            )
        });
        let mut rooms_changed = changes.iter().any(|c| {
            matches!(
                c,
                Change::Rooms | Change::Roster | Change::Selection | Change::Avatars
            )
        });
        let mut archived_changed = changes
            .iter()
            .any(|c| matches!(c, Change::Archive | Change::Selection | Change::Avatars));
        drop(engine);
        // New portraits alone: the list changes once they are decoded, at
        // most every 100 ms.
        let portraits_only = changes.iter().all(|c| {
            !matches!(
                c,
                Change::Roster
                    | Change::Selection
                    | Change::Rooms
                    | Change::Archive
                    | Change::Updates
            )
        });
        if (chats_changed || rooms_changed || archived_changed)
            && portraits_only
            && !avatar_view::portraits_due(self, window.get_explorer_compact())
        {
            chats_changed = false;
            rooms_changed = false;
            archived_changed = false;
        }
        if chats_changed || rooms_changed || archived_changed {
            let started = std::time::Instant::now();
            let mut laps = perf::Laps::new();
            if portraits_only {
                if chats_changed {
                    self.refresh_portraits(&window, &self.chats);
                    laps.lap("portraits");
                }
                if rooms_changed {
                    self.refresh_portraits(&window, &self.rooms);
                }
                if archived_changed {
                    self.refresh_portraits(&window, &self.archived);
                }
            } else {
                if chats_changed {
                    let chats = self.chat_rows(&self.engine.borrow(), &window);
                    laps.lap("chat rows");
                    let chats = self.with_portraits(&window, chats);
                    laps.lap("portraits");
                    let next_width =
                        compact_width(&window, &chats, avatar_view::sizes(self).compact);
                    if (window.get_explorer_compact_width() - next_width).abs() >= 0.5 {
                        window.set_explorer_compact_width(next_width);
                    }
                    laps.lap("compact width");
                    let chats = self.frozen_order(&self.chats, chats);
                    let busy_indices: Vec<usize> = chats
                        .iter()
                        .enumerate()
                        .filter_map(|(i, chat)| chat.busy.then_some(i))
                        .collect();
                    self.has_busy_chat.set(!busy_indices.is_empty());
                    self.has_running_process_chat.set(
                        !busy_indices.is_empty()
                            || chats.iter().any(|chat| chat.running_processes > 0),
                    );
                    *self.busy_chat_indices.borrow_mut() = busy_indices;
                    sync_rows(&self.chats, chats);
                    laps.lap("set");
                }
                if rooms_changed {
                    let (rooms, unread_rooms) = {
                        let engine = self.engine.borrow();
                        let rooms: Vec<ChatRow> = engine
                            .rooms()
                            .iter()
                            .filter_map(|room| room.as_object())
                            .map(|room| {
                                let session = clarp_core::json::string(room, "conversation_id");
                                let title = engine.chat_name(&session);
                                ChatRow {
                                    initial: "↔".into(),
                                    name: title.into(),
                                    stamp: String::new().into(),
                                    preview: clarp_core::json::string(room, "preview").into(),
                                    unread: room
                                        .get("unread")
                                        .and_then(|v| v.as_bool())
                                        .unwrap_or(false),
                                    selected: session == selected,
                                    session: session.into(),
                                    ..ChatRow::default()
                                }
                            })
                            .collect();
                        (rooms, engine.unread_rooms() as i32)
                    };
                    if window.get_unread_rooms() != unread_rooms {
                        window.set_unread_rooms(unread_rooms);
                    }
                    let rooms =
                        self.frozen_order(&self.rooms, self.with_portraits(&window, rooms));
                    sync_rows(&self.rooms, rooms);
                }
                if archived_changed {
                    let (archived, archived_count): (Vec<ChatRow>, i32) = {
                        let engine = self.engine.borrow();
                        let rows = engine
                            .archived()
                            .sidebar_rows()
                            .iter()
                            .map(|row| ChatRow {
                                archived: true,
                                ..chat_row(row, 0, &selected, 0)
                            })
                            .collect();
                        (rows, engine.archived_count() as i32)
                    };
                    if window.get_archived_count() != archived_count {
                        window.set_archived_count(archived_count);
                    }
                    let archived =
                        self.frozen_order(&self.archived, self.with_portraits(&window, archived));
                    sync_rows(&self.archived, archived);
                }
            }
            laps.lap("rooms and archive");
            laps.done("list");
            if chats_changed {
                perf::rebuilt(
                    started,
                    format!("{} rows; {}", self.chats.row_count(), change_names(changes)),
                );
                self.startup_milestones();
            }
        }
        whole.lap("list");
        self.refresh_panes(&window, changes);
        host_down_view::apply(self, &window, changes);
        queue_strip::follow(self);
        whole.lap("panes");
        // A chat opens ready to type into, unless the reader is scrolling.
        if changes.contains(&Change::Selection)
            && !self.active_report().transcript_focused
            && !self.previewing.get()
        {
            self.focus_composer();
        }
        let engine = self.engine.borrow();
        let selected_name = if selected.is_empty() {
            String::new()
        } else {
            engine.chat_name(&selected)
        };
        if window.get_selected_name() != selected_name.as_str() {
            window.set_selected_name(selected_name.into());
        }
        let conn = engine.connection_state();
        if window.get_connection() != conn {
            window.set_connection(conn.into());
        }
        let conn_bridge = window.global::<ConnectionBridge>();
        if conn_bridge.get_base_url() != engine.base_url() {
            conn_bridge.set_base_url(engine.base_url().into());
        }
        if changes
            .iter()
            .any(|c| matches!(c, Change::Hosts | Change::ServerInfo | Change::Endpoint))
        {
            sync_saved_hosts(&engine, &window);
        }
        let connecting = matches!(conn, "connecting" | "pairing");
        if conn_bridge.get_connecting() != connecting {
            conn_bridge.set_connecting(connecting);
        }
        let stored_credential = engine.has_stored_credential();
        if conn_bridge.get_stored_credential() != stored_credential {
            conn_bridge.set_stored_credential(stored_credential);
        }
        let has_agents = !engine.roster().agents().is_empty();
        if conn_bridge.get_has_agents() != has_agents {
            conn_bridge.set_has_agents(has_agents);
        }
        // No Host and no agents: the connection page asks for one (as the
        // Qt app does), and goes once the Host answers.
        let state = conn.to_owned();
        let repair_target = window.get_repair_target();
        let peer_dialog = !repair_target.is_empty();
        let dialog = if peer_dialog {
            engine.repair_state(&repair_target)
        } else {
            Some((state.as_str(), engine.error()))
        };
        let dialog_error = match dialog {
            Some((_, detail)) => detail.to_owned(),
            // i18n: peer repair dialog when the original saved Host disappeared during editing
            None => clarp_core::tr!("This Host is no longer available."),
        };
        if conn_bridge.get_dialog_error() != dialog_error.as_str() {
            conn_bridge.set_dialog_error(dialog_error.into());
        }
        let dialog_state = dialog.map_or("", |d| d.0);
        if conn_bridge.get_dialog_state() != dialog_state {
            conn_bridge.set_dialog_state(dialog_state.into());
        }
        let empty = !has_agents;
        let overlay = self.overlay.borrow().clone();
        // A Host that answered before has its own page (host_down_view)
        // instead: the connection page is for a desktop without one.
        let host_down_page = engine.host_down(engine.base_url()).is_some();
        let close_connection = overlay == "connection"
            && !window.get_choosing_host()
            && if peer_dialog {
                changes.iter().any(
                    |c| matches!(c, Change::PeerRepaired(url) if url == repair_target.as_str()),
                )
            } else {
                self.auto_connection_page.get()
                    && state == "live"
                    && !empty
                    && changes.contains(&Change::Roster)
            };
        if overlay.is_empty()
            && empty
            && !host_down_page
            && matches!(state.as_str(), "offline" | "unauthorized")
            && changes.contains(&Change::Connection)
        {
            commands::open_overlay(self, &window, "connection");
            self.auto_connection_page.set(true);
            window.invoke_open_connection_page();
        }
        let muted = engine.muted();
        if window.get_muted() != muted {
            window.set_muted(muted);
        }
        let name = engine.server_name();
        let server_initial = initial(if name.is_empty() { "C" } else { name });
        if window.get_server_initial() != server_initial {
            window.set_server_initial(server_initial);
        }
        let conversation_error = engine.conversation(&selected).map(|c| {
            if c.error().is_empty() {
                c.voice_error().to_owned()
            } else {
                c.error().to_owned()
            }
        });
        // A Host that does not answer has its panel: its raw connection
        // error is not shown over the chats (only in its diagnostics).
        let primary_down = engine.host_down(engine.base_url()).is_some();
        let chat_down = engine.host_down_for_session(&selected).is_some();
        let conversation_error = conversation_error.filter(|_| !chat_down);
        let error = if engine.error().is_empty() || primary_down {
            conversation_error.unwrap_or_default()
        } else {
            engine.error().to_owned()
        };
        if window.get_error() != error.as_str() {
            window.set_error(SharedString::from(error));
        }
        drop(engine);
        if close_connection {
            commands::close_overlay(self, &window);
        }
        // Live items say when the agent works: the bar names Stop.
        if changes.iter().any(|c| {
            matches!(c, Change::Selection | Change::Panes | Change::Composer(_))
                || matches!(c, Change::Live(s) if *s == selected)
        }) {
            commands::show_hints(self, &window);
        }
        whole.lap("status");
        if changes.contains(&Change::RosterFreshness) {
            let (note, detail) = commands::roster_note(&self.engine.borrow());
            if window.get_roster_note() != note.as_str() {
                window.set_roster_note(note.into());
            }
            if window.get_roster_note_detail() != detail.as_str() {
                window.set_roster_note_detail(detail.into());
            }
        }
        // Message search searches again as a chat's messages arrive (its
        // older page, loaded from the switcher).
        let searching = self.switcher.borrow().open && self.switcher.borrow().messages_only;
        if changes.iter().any(|c| {
            matches!(
                c,
                Change::Roster
                    | Change::RosterFreshness
                    | Change::Preferences
                    | Change::ServerInfo
                    | Change::Search
            ) || (searching && matches!(c, Change::Conversation(_)))
        }) {
            commands::refresh_switcher(self, &window);
        }
        if let Some(app) = crate::app() {
            find_view::refresh(&app, &window, changes);
        }
        whole.lap("switcher");
        self.voice(changes);
        if changes.iter().any(|c| {
            matches!(
                c,
                Change::HostStatus
                    | Change::Preferences
                    | Change::Connection
                    | Change::ServerInfo
                    | Change::NotificationSettings
            )
        }) {
            settings_view::show(self, &window);
        }
        // ---- updates, stories, teams, intentions, dashboards (gated by active features)
        whole.lap("voice and settings");
        updates_view::refresh(self, &window, changes);
        let (stories_active, teams_active, intentions_active, dashboards_active) = {
            let reg = self.features.borrow();
            (
                reg.is_feature_active(ClarpModule::Stories),
                reg.is_feature_active(ClarpModule::Teams),
                reg.is_feature_active(ClarpModule::Intentions),
                reg.is_feature_active(ClarpModule::Dashboards),
            )
        };
        if stories_active {
            stories_view::refresh(self, &window, changes);
        }
        whole.lap("updates");
        if teams_active {
            teams_view::refresh(self, &window, changes);
        }
        whole.lap("teams");
        if intentions_active {
            intentions_view::refresh(self, &window, changes);
        }
        if dashboards_active {
            dashboards_view::refresh(self, &window, changes);
        }
        if changes.contains(&Change::Roster) {
            commands::show_hints(self, &window);
        }
        // ---- launch dialogs
        if let Some(app) = crate::app() {
            launch_view::refresh(&app, &window, changes);
            agent_dialogs_view::refresh(&app, &window, changes);
            quick_summon::refresh(&app, &window, changes);
        }
        if changes.iter().any(|c| {
            matches!(
                c,
                Change::Selection | Change::Roster | Change::Preferences | Change::Launch
            )
        }) {
            mention_view::sync_model_pill(self, &window);
        }
        if changes
            .iter()
            .any(|c| matches!(c, Change::Preferences | Change::ServerInfo | Change::Connection))
        {
            mention_view::sync_policy_badge(self, &window);
        }
        whole.lap("launch");
        // ---- profile and overview
        profile_view::refresh(self, &window, changes);
        publications_view::refresh(self, &window, changes);
        whole.lap("profile");
        if changes.iter().any(|c| {
            matches!(
                c,
                Change::Conversation(_) | Change::Selection | Change::Panes | Change::Updates
            )
        }) {
            artifacts_view::wake_tracking();
            artifact_panel::sync_chat_artifacts_if_open(self, &window);
        }
        motion::sync(self, &window);
        artifacts_view::sync_clock(self);
        whole.done("refresh");
        if self.active_messages().is_some_and(|m| m.row_count() > 0) {
            perf::reached(|s| &mut s.first_chat, "first chat");
        }
    }

    /// The `perf` milestones the chat list reached: the roster, every agent
    /// listed (helpers under their chat), every portrait shown.
    fn startup_milestones(&self) {
        if self.milestones_done.get() {
            return;
        }
        let engine = self.engine.borrow();
        let agents = engine.roster().agents();
        if agents.is_empty() {
            return;
        }
        perf::reached(|s| &mut s.snapshot, "roster");
        let listed: std::collections::HashMap<String, bool> = self
            .chats
            .iter()
            .map(|c| (c.session.to_string(), c.portrait.size().width > 0))
            .collect();
        let explorer_done = agents
            .iter()
            .filter(|a| !a.is_helpers_chat())
            .all(|a| listed.contains_key(&a.session));
        if explorer_done {
            perf::reached(|s| &mut s.explorer_complete, "explorer complete");
        }
        let with_portrait = |a: &&clarp_core::protocol::Agent| {
            !clarp_core::media::avatar_url(&a.avatar_url, clarp_core::protocol::display_name(a))
                .is_empty()
        };
        let portraits_done = agents
            .iter()
            .filter(with_portrait)
            .all(|a| listed.get(&a.session).is_none_or(|shown| *shown));
        if portraits_done {
            perf::reached(|s| &mut s.portraits_complete, "portraits complete");
        }
        if explorer_done && portraits_done {
            self.milestones_done.set(true);
        }
    }

    /// Trims decoded media/avatar/artifact caches, inactive engine
    /// conversations, and stashed panes, then calls `malloc_trim(0)` on Linux.
    pub(crate) fn trim_memory(&self, window: &AppWindow) {
        self.chat_stash.borrow_mut().clear();
        if let Ok(mut engine) = self.engine.try_borrow_mut() {
            engine.trim_memory();
        }
        avatar_view::trim_caches();
        artifacts_view::trim_caches();
        artifact_panel::trim_caches(window);
        publications_view::trim_caches(self);
        stories_view::trim_caches(self);
        updates_view::trim_caches();
        view::trim_caches();
        artifacts_view::give_back_freed_memory();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(session: &str, name: &str, busy: bool) -> ChatRow {
        ChatRow {
            session: session.into(),
            name: name.into(),
            busy,
            ..ChatRow::default()
        }
    }

    #[test]
    fn non_busy_chat_rows_never_allocate_letters_and_busy_rows_reuse_and_clear() {
        let model = VecModel::<ChatRow>::default();

        // Idle rows must stay on `ModelRc::default()`, even if an input carried letters.
        let mut stray_idle = row("idle-a", "Alice", false);
        stray_idle.letters = name_letters("Alice");
        sync_rows(
            &model,
            vec![
                stray_idle,
                row("idle-b", "Bob", false),
                row("busy-c", "Cara", true),
                row("busy-empty", "", true),
            ],
        );
        assert_eq!(model.row_count(), 4);
        assert_eq!(model.row_data(0).unwrap().letters, ModelRc::default());
        assert_eq!(model.row_data(0).unwrap().letters.row_count(), 0);
        assert_eq!(model.row_data(1).unwrap().letters, ModelRc::default());
        assert_eq!(model.row_data(1).unwrap().letters.row_count(), 0);
        let cara_letters = model.row_data(2).unwrap().letters;
        let chars: Vec<String> = cara_letters.iter().map(|s| s.to_string()).collect();
        assert_eq!(chars, vec!["C", "a", "r", "a"]);
        assert_eq!(model.row_data(3).unwrap().letters, ModelRc::default());

        // Reordering busy-c to index 0 preserves its exact `ModelRc` handle (zero reallocation).
        sync_rows(
            &model,
            vec![
                row("busy-c", "Cara", true),
                row("idle-a", "Alice", false),
                row("idle-b", "Bob", false),
            ],
        );
        assert_eq!(model.row_count(), 3);
        assert_eq!(
            model.row_data(0).unwrap().letters,
            cara_letters,
            "reordered busy row reuses existing shimmer letters ModelRc"
        );
        assert_eq!(model.row_data(1).unwrap().letters, ModelRc::default());
        assert_eq!(model.row_data(2).unwrap().letters, ModelRc::default());

        // Transitioning busy -> idle clears letters cleanly back to `ModelRc::default()`.
        sync_rows(
            &model,
            vec![
                row("busy-c", "Cara", false),
                row("idle-a", "Alice", false),
                row("idle-b", "Bob", false),
            ],
        );
        let cleared = model.row_data(0).unwrap();
        assert!(!cleared.busy);
        assert_eq!(cleared.letters, ModelRc::default());
        assert_eq!(cleared.letters.row_count(), 0);
    }
}
