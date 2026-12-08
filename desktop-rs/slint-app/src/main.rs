//! The Clarp desktop in Slint: a thin view over `clarp-engine`. The engine
//! owns behaviour; this file turns its state into Slint models and the
//! window's actions into engine commands.
//!
//! `clarp-slint` opens the window. `--headless` runs it without a display on
//! Slint's software renderer (for checks), and `--e2e-out DIR` drives it like
//! a person would, saving a screenshot per stage (see `driver.rs`).
//! `--pair URL CODE` pairs with a Host and exits (see `pair.rs`).
//! `--agent-terminal SESSION --host URL` is an agent's terminal on its Host,
//! run in the system terminal without a window (see `agent_terminal.rs`).

// E2E-only test-inspection hooks in runtime modules are exercised under `--features e2e`.
#![cfg_attr(not(feature = "e2e"), allow(dead_code))]

mod agent_terminal;
mod catalogue;
mod chat_menu;
mod commands;
#[cfg(feature = "e2e")]
mod driver;
#[cfg(feature = "e2e")]
mod headless;
mod host_down_view;
mod keymap;
mod keymap_view;
mod language;
mod launch;
mod link_hints;
mod live_view;
mod model_sync;
mod motion;
mod pair;
mod panes;
mod perf;
mod platform;
mod playback;
mod preview_view;
mod queue_strip;
mod quick_summon;
mod scroll_book;
mod scroll_journal;
mod settings_view;
mod table_fit;
mod triage;
mod unasked;
// ---- every preference, applied (Settings, Ctrl+K, :set, the settings file)
mod find_view;
mod help;
mod help_view;
mod look;
mod mention_view;
mod search_view;
mod select_text;
mod stories_view;
mod switcher;
mod turn_error_view;
mod view;
mod vim;
mod vim_view;
// ---- updates and teams
mod dashboards_view;
mod intentions_view;
mod org_view;
mod processes_view;
mod teams_view;
mod updates_view;
// ---- launch dialogs
mod agent_dialogs_view;
mod launch_view;
// ---- profile and agent overlays
mod artifact_panel;
mod artifacts_view;
mod avatar_view;
mod block_view;
mod cells_view;
mod font_view;
mod font_warm;
mod form_chart;
mod form_server;
mod form_view;
mod orchestrator_view;
mod panel_webview;
mod profile_view;
mod publications_view;
mod voice_view;

use view::{apply_theme, chat_row, initial, open_link};

use std::cell::RefCell;
use std::rc::Rc;

use std::sync::atomic::{AtomicBool, Ordering};

use clarp_core::settings::Settings;
use clarp_engine::{Change, Config, Engine};
use slint::{ComponentHandle, Model, ModelRc, SharedString, VecModel};

slint::include_modules!();

/// Coalesces rapid engine wakes so a burst of SSE events schedules a single
/// `pump` pass on the Slint event loop instead of flooding it with redundant
/// wakeups.
static PUMP_SCHEDULED: AtomicBool = AtomicBool::new(false);

thread_local! {
    static APP: RefCell<Option<Rc<App>>> = const { RefCell::new(None) };
    /// True once caches have been trimmed for the current hide/occlusion period.
    static TRIMMED_WHILE_HIDDEN: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Resets the hidden-trim guard when the window becomes visible or focused again.
pub(crate) fn note_window_active() {
    TRIMMED_WHILE_HIDDEN.with(|trimmed| trimmed.set(false));
}

/// Releases decoded image, avatar, artifact, and inactive conversation caches
/// once per window hide/occlusion period and returns freed heap pages to the OS.
pub(crate) fn trim_memory_if_needed() {
    if TRIMMED_WHILE_HIDDEN.with(|trimmed| trimmed.replace(true)) {
        return;
    }
    if let (Some(app), Some(window)) = (app(), window()) {
        app.trim_memory(&window);
    }
}

pub struct App {
    pub engine: RefCell<Engine>,
    pub window: slint::Weak<AppWindow>,
    chats: Rc<VecModel<ChatRow>>,
    rooms: Rc<VecModel<ChatRow>>,
    archived: Rc<VecModel<ChatRow>>,
    panes: Rc<VecModel<PaneView>>,
    pane_state: RefCell<Vec<panes::PaneState>>,
    /// Recently switched-away chats (parsed `RowCache` + measured `HeightBook`
    /// heights) for instant cached chat switching.
    pub(crate) chat_stash: RefCell<model_sync::LruCache<String, panes::StashedChat>>,
    /// Cached O(1) sidebar activity flags and busy row indices updated on each
    /// `chats` sync so `tick_turn_stamps` and `motion::sync` avoid cloning every `ChatRow`.
    pub(crate) has_busy_chat: std::cell::Cell<bool>,
    pub(crate) has_running_process_chat: std::cell::Cell<bool>,
    busy_chat_indices: RefCell<Vec<usize>>,
    sidebar: RefCell<clarp_core::sidebar::Sidebar>,
    workspaces: RefCell<clarp_core::workspace::WorkspaceContext>,
    /// Messages whose tool calls the reader opened (not groups).
    expanded: RefCell<std::collections::HashSet<String>>,
    /// The pointer is over the explorer's list or the list has the keyboard:
    /// its rows keep their order and change only in place until both have
    /// left (`frozen_order`).
    pub list_frozen: std::cell::Cell<bool>,
    /// A live-preview selection (explorer cursor): the keyboard stays put.
    pub previewing: std::cell::Cell<bool>,
    /// Chats opened in this window, the most recent first (Ctrl+R).
    pub recent: RefCell<Vec<String>>,
    /// Chats whose sub-agents show in the explorer; the rest fold them.
    pub unfolded: RefCell<std::collections::HashSet<String>>,
    pub prefs: RefCell<Prefs>,
    pub switcher: RefCell<SwitcherState>,
    /// The dialog over the window ("" for none).
    pub overlay: RefCell<String>,
    auto_connection_page: std::cell::Cell<bool>,
    /// An agent the launch asked for, until the window starts it.
    pub launch: RefCell<Option<launch::Request>>,
    /// The artifact card the keyboard is on (J/K in the chat), "" for none.
    pub artifact_cursor: RefCell<String>,
    /// The answer chosen on each decision or question card (1-9).
    pub artifact_choices: RefCell<std::collections::HashMap<String, i32>>,
    /// Answers of one's own as typed, and the card whose field is open.
    pub artifact_drafts: RefCell<std::collections::HashMap<String, String>>,
    pub artifact_editing: RefCell<String>,
    /// Decision cards this window has shown pending.
    pub artifact_seen_pending: RefCell<std::collections::HashSet<String>>,
    /// True once all startup perf milestones have been recorded.
    milestones_done: std::cell::Cell<bool>,
}

/// View preferences the window keeps (the Qt controller's names).
#[derive(Debug, Clone, Copy)]
pub struct Prefs {
    pub timestamps: bool,
    pub workspace_bar: bool,
}

impl Prefs {
    fn load(settings: &Settings) -> Self {
        Self {
            timestamps: settings.boolean("conversation/timestampsVisible", false),
            workspace_bar: settings.boolean("appearance/workspaceBar", true),
        }
    }
}

#[derive(Debug, Default)]
pub struct SwitcherState {
    pub open: bool,
    pub query: String,
    pub items: Vec<switcher::Item>,
    pub selected: String,
    /// The composer had the keyboard when the switcher opened.
    pub restore_composer: bool,
    // ---- launch dialogs: "Start an idle contact" lists only idle contacts.
    pub contacts_only: bool,
    /// Ctrl+R: recent agents only, the last opened first.
    pub recent_only: bool,
    /// The setting whose choices are listed (Enter on a choice), if any.
    pub picker: String,
    /// Ctrl+Shift+F: the search page (message search).
    pub messages_only: bool,
    /// The search page's tab: 0 All, 1 Chats, 2 Messages.
    pub tab: usize,
}

pub fn app() -> Option<Rc<App>> {
    APP.with(|a| a.borrow().clone())
}

pub fn window() -> Option<AppWindow> {
    app()?.window.upgrade()
}

/// The Slint app's own settings, apart from the Qt apps'.
fn settings() -> Settings {
    match std::env::var("CLARP_SETTINGS") {
        Ok(value) if value == "off" => Settings::in_memory(),
        Ok(value) if !value.is_empty() => Settings::at(value),
        _ => match clarp_core::dirs::app_config_dir() {
            Some(config) => Settings::at(config.join("settings.json")),
            None => Settings::in_memory(),
        },
    }
}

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
    model_sync::sync_model_rc(&window.get_saved_hosts(), rows, |m| {
        window.set_saved_hosts(m)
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
                let top = ancestors(row).last().cloned().unwrap_or_else(|| row.session.clone());
                snoozes.contains_key(&top)
            };
            let (later, now): (Vec<_>, Vec<_>) = visible.into_iter().partition(put_off);
            visible = now.into_iter().chain(later).collect();
        }
        let mut unfolded = self.unfolded.borrow().clone();
        if let Some(open) = rows.iter().find(|r| r.session == selected) {
            unfolded.extend(ancestors(open));
        }
        let queue: Vec<String> = engine.attention_queue().into_iter().filter(|s| !snoozes.contains_key(s)).collect();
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
                if !clarp_core::sidebar::helper_finished(&row.helper_state, row.busy) || sidebar.tree.active_above.contains(&row.session) {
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
                // `letters` for busy rows are populated/reused inside `sync_rows`
                // so steady-state refreshes do not allocate a fresh VecModel per busy row.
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

    fn refresh(&self, changes: &[Change]) {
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
        if window.get_base_url() != engine.base_url() {
            window.set_base_url(engine.base_url().into());
        }
        if changes
            .iter()
            .any(|c| matches!(c, Change::Hosts | Change::ServerInfo | Change::Endpoint))
        {
            sync_saved_hosts(&engine, &window);
        }
        let connecting = matches!(conn, "connecting" | "pairing");
        if window.get_connecting() != connecting {
            window.set_connecting(connecting);
        }
        let stored_credential = engine.has_stored_credential();
        if window.get_stored_credential() != stored_credential {
            window.set_stored_credential(stored_credential);
        }
        let has_agents = !engine.roster().agents().is_empty();
        if window.get_has_agents() != has_agents {
            window.set_has_agents(has_agents);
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
        if window.get_dialog_error() != dialog_error.as_str() {
            window.set_dialog_error(dialog_error.into());
        }
        let dialog_state = dialog.map_or("", |d| d.0);
        if window.get_dialog_state() != dialog_state {
            window.set_dialog_state(dialog_state.into());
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
                Change::Roster | Change::RosterFreshness | Change::Preferences | Change::ServerInfo | Change::Search
            ) || (searching && matches!(c, Change::Conversation(_)))
        }) {
            commands::refresh_switcher(self, &window);
        }
        if let Some(app) = app() {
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
        // ---- updates and teams
        whole.lap("voice and settings");
        updates_view::refresh(self, &window, changes);
        stories_view::refresh(self, &window, changes);
        whole.lap("updates");
        teams_view::refresh(self, &window, changes);
        whole.lap("teams");
        intentions_view::refresh(self, &window, changes);
        dashboards_view::refresh(self, &window, changes);
        if changes.contains(&Change::Roster) {
            commands::show_hints(self, &window);
        }
        // ---- launch dialogs
        if let Some(app) = app() {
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
    let mut reusable_letters: std::collections::HashMap<(SharedString, SharedString), ModelRc<SharedString>> =
        std::collections::HashMap::new();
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
fn change_names(changes: &[Change]) -> String {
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
    /// Engine changes the voice follows: clips to play, the Host, mute,
    /// and a sent message silencing speech.
    fn voice(&self, changes: &[Change]) {
        for change in changes {
            match change {
                Change::Clips(clips) => {
                    for clip in clips {
                        platform::audio::with(|audio| audio.enqueue_clip(clip.clone()));
                    }
                }
                Change::Silence => {
                    platform::audio::with(platform::audio::Audio::silence);
                }
                Change::Endpoint => {
                    // The open video read from the Host that was.
                    playback::close();
                    let endpoint = self.engine.borrow().endpoint();
                    platform::audio::with(|audio| match &endpoint {
                        Some((url, token)) => audio.set_endpoint(Some(url.clone()), token),
                        None => audio.set_endpoint(None, ""),
                    });
                }
                Change::Preferences => {
                    let muted = self.engine.borrow().muted();
                    platform::audio::with(|audio| audio.set_muted(muted));
                    platform::desktop::muted_changed(muted);
                }
                Change::Notification(popup) => self.popup(popup),
                Change::NotificationRead(session, host, target) => {
                    platform::desktop::close_read(session, host, target)
                }
                _ => {}
            }
        }
    }
}

impl App {
    /// A popup from the engine, as the reader's switches and the window
    /// allow: none while the window has the keyboard and shows that chat.
    fn popup(&self, popup: &clarp_engine::Popup) {
        let (on, sound) = {
            let engine = self.engine.borrow();
            (
                clarp_core::prefs::flag(engine.settings(), "notifyreplies"),
                clarp_core::prefs::flag(engine.settings(), "notifysound"),
            )
        };
        if !on || (popup.selected && platform::desktop::window_focused()) {
            return;
        }
        let incoming = &popup.notification;
        // The cached portrait's `file://` address, as the desktop takes it.
        let image = self.engine.borrow_mut().avatar_source(&popup.session);
        platform::desktop::notify(platform::desktop::Note {
            title: popup.title.clone(),
            name: Some(incoming.persona.clone())
                .filter(|p| !p.is_empty())
                .unwrap_or_else(|| popup.title.clone()),
            body: popup.body.clone(),
            session: popup.session.clone(),
            message_id: incoming.message_id.clone(),
            host: incoming.host.clone(),
            order: incoming.order.clone(),
            sound: incoming.sound(sound),
            image,
            decision_id: incoming.decision_id.clone(),
            response_type: incoming.response_type.clone(),
            choices: if let Some(failure) = incoming
                .failure
                .as_ref()
                .filter(|f| !f.action.is_empty() && f.action != "copy_details")
            {
                // A failed turn: its one action, in the words of its card.
                let action = clarp_core::turn_error::Action {
                    id: failure.action.clone(),
                    at_ms: failure.action_at_ms,
                    ..Default::default()
                };
                let label = action.label_in(
                    clarp_core::turn_error_text::app_language(),
                    chrono::Utc::now().timestamp_millis(),
                );
                vec![(
                    format!("{}{}", platform::desktop::FAILURE, failure.action),
                    label,
                )]
            } else if incoming.decision_id.is_empty() {
                Vec::new()
            } else {
                incoming
                    .options
                    .iter()
                    .map(|c| {
                        (
                            format!("{}{}", platform::desktop::CHOICE, c.id),
                            c.label.clone(),
                        )
                    })
                    .collect()
            },
        });
    }
}

/// What the voice asks of the window (`platform::audio::Notice`).
pub fn audio_notices(notices: Vec<platform::audio::Notice>) {
    use platform::audio::Notice;
    let Some(app) = app() else { return };
    for notice in notices {
        match notice {
            Notice::Muted(muted) => {
                if app.engine.borrow().muted() != muted {
                    app.engine.borrow_mut().set_muted(muted);
                }
            }
            Notice::Error(message) => app.engine.borrow_mut().report_error(&message),
            Notice::Transcribed {
                text,
                trace,
                transcription,
                hands_free,
                target,
            } => {
                let session = {
                    let mut engine = app.engine.borrow_mut();
                    let session = clarp_core::protocol::voice_delivery_session(
                        &target,
                        engine.selected_session(),
                    )
                    .to_owned();
                    engine.send_dictation(
                        &text,
                        &trace,
                        &transcription,
                        hands_free,
                        &target,
                    );
                    session
                };
                if !text.trim().is_empty() && !session.is_empty() {
                    app.scroll_after_send_for_session(&session);
                }
            }
            Notice::Changed => {
                app.voice_state();
                artifacts_view::media_changed(&app);
                playback::refresh_overlays(&app);
                platform::publish_playback();
            }
        }
    }
    pump_now(&app);
}

/// Applies what the engine has queued; scheduled on the UI thread by wake.
pub fn pump() {
    PUMP_SCHEDULED.store(false, Ordering::Release);
    platform::diagnostics::awake();
    let Some(app) = app() else { return };
    let started = std::time::Instant::now();
    let changes = app.engine.borrow_mut().pump();
    if !changes.is_empty() {
        let engine = started.elapsed();
        app.refresh(&changes);
        playback::refresh_overlays(&app);
        perf::woke(
            started,
            format!(
                "engine {:.1} ms; {}",
                perf::ms(engine),
                change_names(&changes)
            ),
        );
    }
}

fn main() {
    perf::launched();
    let args: Vec<String> = std::env::args().skip(1).collect();
    for line in clarp_core::dirs::move_out_of_the_server_folder() {
        eprintln!("clarp-slint: {line}");
    }
    // Pairing over SSH: no window, no display.
    if let Some(parsed) = pair::arguments(&args) {
        std::process::exit(pair::run(parsed, settings()));
    }
    // An agent's terminal on its Host, in the system terminal: no window.
    let settings = settings();
    if let Some(parsed) = agent_terminal::arguments(&args, &settings) {
        std::process::exit(agent_terminal::run(parsed, settings));
    }
    let e2e_out = args
        .iter()
        .position(|a| a == "--e2e-out")
        .and_then(|i| args.get(i + 1))
        .cloned();
    let arg = |name: &str| {
        args.iter()
            .position(|a| a == name)
            .and_then(|i| args.get(i + 1))
            .cloned()
    };
    let shot = arg("--shot");
    let check = arg("--check");
    let headless = e2e_out.is_some()
        || shot.is_some()
        || check.is_some()
        || args.iter().any(|a| a == "--headless");
    #[cfg(not(feature = "e2e"))]
    if headless {
        eprintln!(
            "clarp-slint: --headless/--check/--shot/--e2e-out require building with --features e2e"
        );
        std::process::exit(2);
    }
    let launch_args = launch_arguments(&args);
    let quick_summon_cli = quick_summon::parse_cli_args(&launch_args);
    let options = launch::options(&launch_args);
    // Checks run alone; a desktop launch shares one process per desktop.
    #[cfg(any(debug_assertions, feature = "e2e"))]
    let test_instance = std::env::var_os("CLARP_TEST_INSTANCE").is_some();
    #[cfg(not(any(debug_assertions, feature = "e2e")))]
    let test_instance = false;
    let socket = if headless && !test_instance {
        None
    } else {
        launch::forward_or_socket(&launch_args)
    };
    let initial_quick_summon_window = if quick_summon_cli.quick_summon && !headless {
        quick_summon_cli
            .active_window
            .clone()
            .or_else(quick_summon::capture_active_window)
    } else {
        None
    };
    #[cfg(feature = "e2e")]
    let scale = {
        let (width, height, scale) = headless::size_from_env();
        if headless && let Err(error) = headless::install(width, height, scale) {
            eprintln!("clarp-slint: {error}");
            std::process::exit(1);
        }
        scale
    };
    #[cfg(not(feature = "e2e"))]
    let scale = 1.0_f32;
    if options.preview_versions {
        preview_view::run_manager();
    }
    // On Linux, wry's child WebView (WebKitGTK) embeds into X11 windows and
    // cannot embed into a raw winit Wayland surface. In winit 0.30, X11 is
    // chosen when WAYLAND_DISPLAY is unset; temporarily clear it across
    // AppWindow::new() when in-panel HTML preview is enabled and X11/XWayland
    // (DISPLAY) is available (unless the user explicitly requested Wayland).
    #[cfg(all(target_os = "linux", feature = "embedded-webview"))]
    let saved_wayland_display = if !headless
        && clarp_core::prefs::in_panel_webview_enabled(&settings)
        && std::env::var_os("DISPLAY").is_some_and(|v| !v.is_empty())
        && std::env::var("WINIT_UNIX_BACKEND").ok().as_deref() != Some("wayland")
    {
        let prev = std::env::var_os("WAYLAND_DISPLAY");
        // SAFETY: called once on the main thread before Slint/winit spawns any threads.
        unsafe {
            std::env::remove_var("WAYLAND_DISPLAY");
            // Unconditionally force GTK onto X11: Wayland compositors like
            // Hyprland/Omarchy commonly export `GDK_BACKEND=wayland,x11,*`,
            // which would initialize GTK on Wayland once WAYLAND_DISPLAY is
            // restored and crash wry's X11 child WebView mount.
            std::env::set_var("GDK_BACKEND", "x11");
        }
        prev
    } else {
        None
    };
    let window = match AppWindow::new() {
        Ok(window) => window,
        Err(error) => {
            eprintln!("clarp-slint: cannot open the window: {error}");
            std::process::exit(1);
        }
    };
    #[cfg(all(target_os = "linux", feature = "embedded-webview"))]
    if let Some(prev) = saved_wayland_display {
        platform::desktop::mark_xwayland(true);
        // Restore WAYLAND_DISPLAY for clipboard / desktop integration; GTK
        // stays on X11 via GDK_BACKEND=x11.
        unsafe {
            std::env::set_var("WAYLAND_DISPLAY", prev);
        }
    }
    // The fallback walk is for the window on screen; headless checks skip it.
    if !headless {
        font_warm::start(window.window());
    }
    // The window's language, before anything draws text (Settings → Language).
    language::start(&settings);
    let keyboard_focus = clarp_core::prefs::keyboard_focus(&settings);
    let theme = std::env::args()
        .skip_while(|a| a != "--theme")
        .nth(1)
        .unwrap_or_else(|| clarp_core::prefs::theme_of(&settings));
    // The reader's own font for the theme (Settings → Font).
    let chosen = clarp_core::reading_theme::font_override(
        settings.get(clarp_core::reading_theme::FONT_OVERRIDES_KEY),
        &clarp_core::reading_theme::normalized_theme_id(&theme),
    );
    window.global::<Look>().set_keyboard_focus(keyboard_focus);
    window
        .global::<Look>()
        .set_show_attention_numbers(clarp_core::prefs::show_attention_numbers(&settings));
    apply_theme(&window, &theme, chosen.as_ref());
    view::load_fonts(theme.clone(), chosen);
    window.set_minimal_ui(settings.boolean("appearance/minimalUi", false));
    window.set_nav_rail_visible(clarp_core::prefs::nav_rail_visible(&settings));
    window.set_explorer_compact(settings.boolean("explorer/compact", false));
    let shortcuts_visible = settings
        .get("appearance/shortcutsVisible")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(keyboard_focus);
    window.set_shortcuts_visible(shortcuts_visible);
    // The reader's interface scale (1.15 as in the Qt app); checks draw at
    // 1.0 unless CLARP_HEADLESS_SIZE gives a scale.
    let ui_scale = if headless {
        scale
    } else {
        settings
            .get("appearance/uiScale")
            .and_then(serde_json::Value::as_f64)
            .unwrap_or(1.15) as f32
    };
    let prefs = Prefs::load(&settings);
    let engine = match Engine::new(Config::from_env(settings), || {
        if !PUMP_SCHEDULED.swap(true, Ordering::AcqRel) {
            if let Err(error) = slint::invoke_from_event_loop(pump) {
                PUMP_SCHEDULED.store(false, Ordering::Release);
                eprintln!("clarp-slint: dropped an engine wake: {error}");
            }
        }
    }) {
        Ok(engine) => engine,
        Err(error) => {
            eprintln!("clarp-slint: {error}");
            std::process::exit(1);
        }
    };
    let chats = Rc::new(VecModel::<ChatRow>::default());
    let rooms = Rc::new(VecModel::<ChatRow>::default());
    let archived = Rc::new(VecModel::<ChatRow>::default());
    let pane_views = Rc::new(VecModel::<PaneView>::default());
    window.set_chats(ModelRc::from(chats.clone()));
    window.set_rooms(ModelRc::from(rooms.clone()));
    window.set_archived(ModelRc::from(archived.clone()));
    window.set_panes(ModelRc::from(pane_views.clone()));
    let state = Rc::new(App {
        engine: RefCell::new(engine),
        window: window.as_weak(),
        chats,
        rooms,
        archived,
        panes: pane_views,
        pane_state: RefCell::new(Vec::new()),
        chat_stash: RefCell::new(model_sync::LruCache::new(4)),
        has_busy_chat: std::cell::Cell::new(false),
        has_running_process_chat: std::cell::Cell::new(false),
        busy_chat_indices: RefCell::new(Vec::new()),
        sidebar: RefCell::new(clarp_core::sidebar::Sidebar::default()),
        unfolded: RefCell::new(std::collections::HashSet::new()),
        recent: RefCell::new(Vec::new()),
        previewing: std::cell::Cell::new(false),
        list_frozen: std::cell::Cell::new(false),
        workspaces: RefCell::new(clarp_core::workspace::WorkspaceContext::default()),
        prefs: RefCell::new(prefs),
        switcher: RefCell::new(SwitcherState::default()),
        overlay: RefCell::new(String::new()),
        auto_connection_page: std::cell::Cell::new(false),
        launch: RefCell::new(None),
        artifact_cursor: RefCell::new(String::new()),
        artifact_choices: RefCell::default(),
        artifact_drafts: RefCell::default(),
        artifact_editing: RefCell::default(),
        artifact_seen_pending: RefCell::default(),
        milestones_done: std::cell::Cell::new(false),
        expanded: RefCell::new(std::collections::HashSet::new()),
    });
    APP.with(|a| *a.borrow_mut() = Some(state.clone()));
    look::wire(&state, &window);
    mention_view::sync_policy_badge(&state, &window);
    scroll_journal::sync_dashcam_prop();

    window.on_fold_toggled(|session| with_window(|app, _| app.fold(&session, None)));
    window.on_done_helpers_toggled(|parent| {
        with_window(|app, _| {
            if app.sidebar.borrow_mut().toggle_done_helpers(&parent) {
                app.refresh(&[Change::Roster]);
            }
        })
    });
    window.on_archive_toggled(|open| {
        with_window(|app, _| {
            app.engine.borrow_mut().set_archived_open(open);
            pump_now(app);
        })
    });
    window.on_restore_agent(|session| {
        with_window(|app, _| {
            app.engine.borrow_mut().set_agent_archived(&session, false);
            pump_now(app);
        })
    });
    window.on_sidebar_row_index(|session, kind| {
        let Some(window) = crate::window() else {
            return -1;
        };
        let rows = match kind.as_str() {
            "rooms" => window.get_rooms(),
            "archived" => window.get_archived(),
            _ => window.get_chats(),
        };
        rows.iter()
            .position(|row| row.session == session)
            .map_or(-1, |at| at as i32)
    });
    window.on_chat_chosen(|session| {
        if let Some(app) = app() {
            if let Some(window) = crate::window() {
                if launch_view::is_instant_open() {
                    launch_view::close_instant(&app, &window);
                }
                if window.get_surface() != "chats" {
                    window.set_surface("chats".into());
                    updates_view::clear_if_hidden(&window);
                    teams_view::clear_if_hidden(&window);
                    intentions_view::clear_if_hidden(&window);
                    dashboards_view::clear_if_hidden(&window);
                    org_view::clear_if_hidden(&window);
                }
            }
            app.engine.borrow_mut().select(&session);
            pump_now(&app);
        }
    });
    window.on_story_opened(|session| {
        with_window(|app, window| stories_view::open_for_session(app, window, &session))
    });
    // The pane learns the sent message's row (its send animation flies to
    // it); "" when nothing was sent or it went to another agent's chat.
    window.on_send(|pane, text, queue| {
        // Enter: the composer shrinking as it sends is the user's resize.
        scroll_journal::input(&pane);
        let Some(app) = app() else {
            return SharedString::new();
        };
        let session = app.session_of(&pane);
        // A draft naming another agent goes to that agent's chat, which
        // then opens with it.
        let route = mention_view::route(
            &mention_view::candidates(&app.engine.borrow()),
            &session,
            &text,
        );
        let target = route
            .as_ref()
            .map_or(session.as_str(), |c| c.session.as_str())
            .to_owned();
        // Send's menu during a turn: this message's own choice (#920).
        let once = crate::window()
            .map(|w| w.global::<SendChoice>().get_once().to_string())
            .unwrap_or_default();
        let mode = clarp_core::send_while_working::Mode::from_wire(&once);
        let dispatch_text = crate::window()
            .map_or_else(|| text.to_string(), |w| mention_view::apply_mode_prefix(&w, &text));
        let sent = app
            .engine
            .borrow_mut()
            .send_composer_with_mode(&session, &target, &dispatch_text, queue, mode);
        let mut row = SharedString::new();
        if sent {
            app.replace_draft(&session, "", None);
            if target != session {
                app.engine.borrow_mut().select(&target);
            } else {
                let unsent = {
                    let engine = app.engine.borrow();
                    engine.conversation(&session).and_then(|c| {
                        c.rows()
                            .iter()
                            .rev()
                            .find(|m| m.pending && m.role == "user")
                            .map(|m| m.id.clone())
                    })
                };
                row = unsent.unwrap_or_default().into();
                #[cfg(feature = "e2e")]
                if driver::lose_send_row() {
                    row = format!("{row}:not-drawn").into();
                }
                // Respect conversation/scrollOnSend when scrolled up; keep
                // following seamlessly when already at the bottom.
                app.scroll_after_send(&pane);
            }
        }
        pump_now(&app);
        row
    });
    playback::install(&window);
    mention_view::wire(&window);
    window.on_draft_edited(|pane, text| {
        // Typing: the composer growing with it resizes the chat as asked.
        scroll_journal::input(&pane);
        if let Some(app) = app() {
            app.draft_edited(&pane, &text);
        }
    });
    window.on_remove_attachment(|pane, id| {
        scroll_journal::input(&pane);
        if let Some(app) = app() {
            let session = app.session_of(&pane);
            app.engine.borrow_mut().remove_attachment(&session, &id);
            pump_now(&app);
        }
    });
    window.on_attach(|pane| {
        if let Some(app) = app() {
            view::choose_attachment(app.session_of(&pane));
        }
    });
    window.on_stop(|pane| {
        if let (Some(app), Some(window)) = (app(), crate::window()) {
            let session = app.session_of(&pane);
            // The open chat's Stop button is its key's action (Settings →
            // Confirm stop asks first); another pane's stops that chat.
            if session == app.engine.borrow().selected_session() {
                commands::run(&app, &window, "stop-agent");
                commands::show_hints(&app, &window);
            } else {
                app.stop_session(&session);
            }
        }
    });
    window.on_pane_activated(|pane| {
        if let Some(app) = app() {
            let active = app.engine.borrow().panes().active_pane_id().to_owned();
            if active != pane.as_str() {
                app.engine.borrow_mut().with_panes(|p| p.focus_pane(&pane));
                pump_now(&app);
            }
        }
    });
    window.on_copy_message(|pane, id| {
        with_window(|app, _| {
            let text = select_text::message_text(app, &pane, &id);
            match text.map(|text| platform::clipboard::copy(&text)) {
                Some(Ok(())) => {}
                // i18n: error banner: the clipboard did not take the text; {} is the reason
                Some(Err(error)) => app
                    .engine
                    .borrow_mut()
                    .report_error(&clarp_core::tr!("Could not copy: {}", error)),
                None => eprintln!("clarp-slint: no message {id} to copy"),
            }
        })
    });
    window.on_select_message(|pane, id| {
        with_window(|app, window| select_text::open_message(app, window, &pane, &id))
    });
    window.on_select_copy_all(|| {
        with_window(|app, window| {
            if let Err(error) = platform::clipboard::copy(&window.get_select_body()) {
                // i18n: error banner: the clipboard did not take the text; {} is the reason
                app.engine
                    .borrow_mut()
                    .report_error(&clarp_core::tr!("Could not copy: {}", error));
            }
        })
    });
    window.on_paste_image(|pane| {
        // Ctrl+V: an image chip growing the composer is the user's resize.
        scroll_journal::input(&pane);
        let Some(app) = app() else { return false };
        let session = app.session_of(&pane);
        let pasted = platform::clipboard::paste_image(&mut app.engine.borrow_mut(), &session);
        if pasted {
            pump_now(&app);
        }
        pasted
    });
    window.on_silence(|| {
        platform::audio::with(platform::audio::Audio::silence);
    });
    window.on_cancel_transcription(|pane| {
        with_window(|app, _| {
            let session = app.session_of(&pane);
            platform::audio::with(|audio| audio.cancel_transcriptions_for_session(&session));
        })
    });
    let book = window.global::<ScrollBook>();
    book.on_measured(|pane, batch, id, height, width| {
        if let Some(app) = app() {
            app.row_measured(&pane, batch, &id, height, width);
        }
    });
    book.on_shown(|pane, id, height, width| {
        if let Some(app) = app() {
            app.row_shown(&pane, &id, height, width);
        }
    });
    book.on_relayout(|pane| {
        // The chat's width or text size changed: a resize, asked only
        // right after the user's input (unasked.rs).
        scroll_journal::event(&pane, "resize");
        if let Some(app) = app() {
            app.relayout(&pane);
        }
    });
    book.on_row_at(|pane, y| app().map_or(0, |app| app.row_at(&pane, y)));
    window.global::<Motion>().on_held_changed(motion::on_held_changed);
    book.on_frame(
        |pane,
         top,
         top_index,
         offset,
         content,
         viewport,
         follow,
         reading,
         rows,
         top_y,
         top_h,
         bottom,
         bottom_y,
         bottom_h| {
            artifacts_view::wake_tracking();
            scroll_journal::view(&pane, offset, content, viewport);
            if !scroll_journal::on() {
                return;
            }
            if reading {
                scroll_journal::event(&pane, "reader");
            }
            let bottom_trailing = app().is_some_and(|app| app.row_trailing(&pane, &bottom));
            let shot = scroll_journal::Shot {
                offset,
                content,
                viewport,
                top: top.into(),
                top_index,
                follow,
                rows,
                top_y,
                top_h,
                bottom: bottom.into(),
                bottom_y,
                bottom_h,
                bottom_trailing,
            };
            scroll_journal::shot(&pane, shot);
        },
    );
    window.on_scroll_journal(
        |pane, cause, old, new, old_place, new_place, content, viewport, at_end, follow, rows| {
            if cause == "reader" {
                motion::note_scroll();
            }
            // Following stopped at a new reply's first line: more of it below.
            // (After this frame's callbacks: the panes may be borrowed now.)
            if cause == "follow-stop" {
                let pane = pane.to_string();
                slint::Timer::single_shot(std::time::Duration::ZERO, move || {
                    if let Some(app) = app() {
                        app.news_below(&pane);
                    }
                });
            }
            scroll_journal::record(scroll_journal::Move {
                pane: pane.into(),
                cause: cause.into(),
                old,
                new,
                old_place,
                new_place,
                content,
                viewport,
                at_end,
                follow,
                rows,
            });
        },
    );
    window.on_pane_reported(|pane, follows, at_end, offset, transcript, composer, top| {
        if let (Some(app), Some(window)) = (app(), crate::window()) {
            let report = panes::Report {
                follows,
                at_end,
                offset,
                transcript_focused: transcript,
                composer_focused: composer,
                top,
            };
            let changed = app.reported(&pane, report);
            let cancelled = link_hints::active()
                && link_hints::reported(&window, &pane, offset, &app.active_id());
            // A scroll alone reports every frame: the hints change with it
            // only while the keyboard is on a card (which may scroll away),
            // and working them out walks the chat's rows.
            if changed || cancelled || !app.artifact_cursor.borrow().is_empty() {
                if !app.artifact_cursor.borrow().is_empty() {
                    artifacts_view::sync_clock(&app);
                }
                commands::show_hints(&app, &window);
            }
        }
    });
    window.on_focus_moved(|| {
        if let (Some(app), Some(window)) = (app(), crate::window()) {
            commands::show_hints(&app, &window);
        }
    });
    window.on_shortcut(|text, control, alt, shift, meta, repeat| {
        if quick_summon::intercept_shortcut(&text, control, alt, shift, meta, repeat) {
            return true;
        }
        commands::shortcut(&text, control, alt, shift, meta, repeat)
    });
    window.on_key_released(|text, control, alt, shift, meta| {
        commands::key_released(&text, control, alt, shift, meta)
    });
    window.on_setting_changed(|id, delta| {
        if let (Some(app), Some(window)) = (app(), crate::window()) {
            settings_view::change(&app, &window, &id, delta);
        }
    });
    window.on_settings_searched(|text| {
        if let (Some(app), Some(window)) = (app(), crate::window()) {
            settings_view::searched(&app, &window, &text);
        }
    });
    window.on_settings_category_chosen(|cat| {
        if let (Some(app), Some(window)) = (app(), crate::window()) {
            settings_view::category_chosen(&app, &window, &cat);
        }
    });
    window.on_setting_reset(|id, section| {
        with_window(|app, window| settings_view::reset(app, window, &id, section))
    });
    window.on_surface_chosen(|surface| {
        if let (Some(app), Some(window)) = (app(), crate::window())
            && !commands::run(&app, &window, &surface)
        {
            eprintln!("clarp-slint: the {surface} surface is not available yet");
        }
    });
    window.on_run_command(|action| {
        if let (Some(app), Some(window)) = (app(), crate::window())
            && !commands::run(&app, &window, &action)
        {
            eprintln!("clarp-slint: {action} is not available yet");
        }
    });
    window.on_keymap_clicked(|action| {
        with_window(|app, window| keymap_view::clicked(app, window, &action))
    });
    window.on_keymap_rebind(|action| {
        with_window(|app, window| keymap_view::rebind(app, window, &action))
    });
    window.on_keymap_context_step(|delta| {
        with_window(|app, window| keymap_view::step_context(app, window, delta))
    });
    window.on_keymap_filter_edited(|text| {
        with_window(|app, window| keymap_view::set_filter(app, window, &text))
    });
    window.on_keymap_import(|text| {
        with_window(|app, window| commands::keymap_import(app, window, &text))
    });
    window.on_keymap_export(|| with_window(|app, window| commands::keymap_export(app, window)));
    window.on_keymap_reset(|| {
        with_window(|app, window| {
            commands::keymap_import(app, window, &keymap::export(&keymap::Overrides::new()))
        })
    });
    window.on_repair_peer(|original, url, secret, pairing| {
        with_window(|app, _| {
            app.engine
                .borrow_mut()
                .repair_peer(&original, &url, &secret, pairing);
            pump_now(app);
        })
    });
    window.on_switch_content(|url| {
        with_window(|app, window| {
            app.engine.borrow_mut().switch_to_host_content(&url);
            commands::close_overlay(app, window);
            pump_now(app);
        })
    });
    window.on_connect_host(|url, token| {
        with_window(|app, _| {
            app.engine.borrow_mut().connect_to_server(&url, &token);
            pump_now(app);
        })
    });
    window.on_pair_host(|url, code| {
        with_window(|app, _| {
            app.engine.borrow_mut().pair_device(&url, &code);
            pump_now(app);
        })
    });
    window.on_forget_host(|| {
        with_window(|app, window| {
            if !window.get_repair_target().is_empty() || window.get_choosing_host() {
                return;
            }
            app.engine.borrow_mut().forget_credential();
            pump_now(app);
        })
    });
    window.on_remove_saved_host(|url| {
        with_window(|app, _| {
            app.engine.borrow_mut().forget_saved_host(&url);
            pump_now(app);
        })
    });
    window.on_overlay_closed(|| with_window(|app, window| commands::close_overlay(app, window)));
    window.on_open_switcher(|| {
        if let (Some(app), Some(window)) = (app(), crate::window()) {
            commands::open_switcher(&app, &window);
        }
    });
    window.on_switcher_edited(|text| {
        if let (Some(app), Some(window)) = (app(), crate::window()) {
            let next = text.to_string();
            {
                let mut state = app.switcher.borrow_mut();
                if state.query != next {
                    state.query = next;
                    // Typing a new query moves Enter onto the new best match;
                    // background roster/status refreshes still keep the current row.
                    state.selected.clear();
                }
            }
            commands::refresh_switcher(&app, &window);
        }
    });
    window.on_switcher_moved(|index| {
        if let (Some(app), Some(window)) = (app(), crate::window()) {
            commands::switcher_moved(&app, &window, index);
        }
    });
    window.on_switcher_chosen(|index| {
        if let (Some(app), Some(window)) = (app(), crate::window()) {
            commands::switcher_chosen(&app, &window, index);
        }
    });
    window.on_switcher_tab_chosen(|tab| {
        with_window(|app, window| commands::switcher_tab(app, window, tab.max(0) as usize))
    });
    window.on_switcher_adjusted(|index, delta| {
        with_window(|app, window| commands::switcher_adjusted(app, window, index, delta))
    });
    window.on_switcher_dismissed(|| {
        if let (Some(app), Some(window)) = (app(), crate::window()) {
            commands::close_switcher(&app, &window, None);
        }
    });
    window.on_switch_workspace(|id| {
        if let Some(app) = app() {
            app.engine
                .borrow_mut()
                .with_panes(|p| p.switch_workspace(&id));
            pump_now(&app);
        }
    });
    window.on_create_workspace(|| {
        if let Some(app) = app() {
            let count = app.engine.borrow().panes().workspaces().len();
            // i18n: name of a new workspace (a set of panes); {} is its number
            let name = clarp_core::tr!("Workspace {}", count + 1);
            app.engine
                .borrow_mut()
                .with_panes(|p| p.create_workspace(&name));
            pump_now(&app);
        }
    });
    window.on_save_layout_instead(|| {
        with_window(|app, window| {
            commands::run(app, window, "keep-layout");
        })
    });
    window.on_dismiss_save_warning(|| {
        with_window(|app, window| {
            commands::run(app, window, "dismiss-layout-warning");
        })
    });
    window.on_resize_split(|id, ratio| {
        // A divider dragged: the chats resizing with it are the user's.
        scroll_journal::input_all();
        if let Some(app) = app() {
            app.engine
                .borrow_mut()
                .with_panes(|p| p.set_split_ratio(&id, f64::from(ratio)));
            pump_now(&app);
        }
    });
    window.on_balance(|| {
        if let Some(app) = app() {
            app.engine.borrow_mut().with_panes(|p| p.equalize());
            pump_now(&app);
        }
    });
    window.on_filter_changed(|| {
        if let Some(app) = app() {
            // A search or scope the reader chose shows its own order, even
            // while the list is held.
            let frozen = app.list_frozen.replace(false);
            app.refresh(&[Change::Roster]);
            app.list_frozen.set(frozen);
        }
    });
    // Under the pointer or the keyboard the order holds; once both have
    // left, the list catches up in one update.
    window.on_list_held(|held| {
        if let Some(app) = app() {
            app.list_frozen.set(held);
            if !held {
                app.refresh(&[Change::Roster]);
            }
        }
    });
    window.on_toggle_muted(|| {
        if let Some(app) = app() {
            let muted = app.engine.borrow().muted();
            app.engine.borrow_mut().set_muted(!muted);
            pump_now(&app);
        }
    });
    window.on_link_clicked(|url| open_link(&url));
    window.on_load_older(|pane| {
        if let Some(app) = app() {
            let session = app.session_of(&pane);
            app.engine.borrow_mut().load_older(&session);
            pump_now(&app);
        }
    });
    window.on_toggle_activity(|_pane, id, group| {
        if let Some(app) = app() {
            if group.is_empty() {
                let id = id.to_string();
                let mut expanded = app.expanded.borrow_mut();
                if !expanded.remove(&id) {
                    expanded.insert(id);
                }
            } else {
                app.engine.borrow_mut().toggle_group(&group);
            }
            pump_now(&app);
        }
    });
    // ---- updates and teams
    window.on_updates_refresh(|| {
        with_window(|app, _| {
            app.engine.borrow_mut().load_updates();
            pump_now(app);
        })
    });
    window.on_resolve_decision(|id, choice, revision| {
        with_window(|app, _| {
            app.engine
                .borrow_mut()
                .resolve_decision(&id, &choice, i64::from(revision));
            pump_now(app);
        })
    });
    // Updates' Cancel asks first, in the processes panel on that job.
    window.on_cancel_job(|id| {
        with_window(|app, window| processes_view::open_job(app, window, &id, true))
    });
    window.on_job_output(|id| {
        with_window(|app, window| processes_view::open_job(app, window, &id, false))
    });
    window.on_open_report(|id| {
        with_window(|app, window| updates_view::open_report(app, window, &id))
    });
    window.on_report_link(updates_view::open_report_link);
    window.on_report_open_browser(|| {
        with_window(|app, window| {
            artifacts_view::open_in_browser_here(app, window);
        })
    });
    window.on_image_view_moved(|delta| {
        with_window(|app, window| artifacts_view::image_view_moved(app, window, delta))
    });
    window.on_open_chat(|session| {
        with_window(|app, window| updates_view::open_chat(app, window, &session))
    });
    window.on_delete_artifact(|id| {
        with_window(|app, window| updates_view::delete_artifact(app, window, &id))
    });
    window.on_cancel_delete_artifact(|| {
        with_window(|app, window| updates_view::cancel_delete_artifact(app, window))
    });
    window.on_show_processes(|session, x, y| {
        with_window(|app, window| processes_view::open_at(app, window, &session, x, y))
    });
    window.on_process_helper_opened(|session| {
        with_window(|app, window| processes_view::open_helper(app, window, &session))
    });
    window.on_process_job_opened(|id| {
        with_window(|app, window| processes_view::open_output(app, window, &id))
    });
    window.on_process_stop_asked(|kind, id| {
        with_window(|app, window| processes_view::ask_stop_row(app, window, &kind, &id))
    });
    window.on_process_answered(|stop| {
        with_window(|app, window| {
            processes_view::answer(app, window, stop);
            pump_now(app);
        })
    });
    window.on_team_action(|action, argument| {
        with_window(|app, window| teams_view::action(app, window, &action, &argument))
    });
    artifacts_view::bind(&window);
    artifact_panel::bind(&window);
    block_view::bind(&window);
    form_view::bind(&window);
    window
        .on_team_created(|name| with_window(|app, window| teams_view::created(app, window, &name)));
    window.on_team_saved(|name, colour, leader| {
        with_window(|app, window| teams_view::saved(app, window, &name, &colour, leader))
    });
    window.on_team_member_added(|index| {
        with_window(|app, window| teams_view::member_added(app, window, index))
    });
    window.on_team_deleted(|| with_window(|app, window| teams_view::deleted(app, window)));
    // ---- profile and agent overlays
    profile_view::wire(&window);
    publications_view::wire(&window);
    intentions_view::wire(&window);
    dashboards_view::wire(&window);
    org_view::wire(&window);
    chat_menu::wire(&window);
    triage::wire(&window);
    table_fit::wire(&window);
    find_view::wire(&window);
    stories_view::wire(&window);
    voice_view::wire(&window);
    font_view::wire(&window);
    orchestrator_view::wire(&window);
    host_down_view::wire(&window);
    commands::refresh_keys(&state, &window);
    window.on_dismiss_error(|| {
        with_window(|app, window| {
            commands::run(app, window, "dismiss-error");
        })
    });
    // ---- launch dialogs
    launch_view::wire(&window);
    agent_dialogs_view::wire(&window);
    quick_summon::wire(&window);

    // `--theme` is the reading theme from now on, like choosing it.
    if arg("--theme").is_some() && state.engine.borrow().reading_theme() != theme {
        state.engine.borrow_mut().set_reading_theme(&theme);
        state.engine.borrow_mut().pump();
    }
    platform::runtime::set(state.engine.borrow().runtime());
    // Start initial Host reads (server-info, snapshot, active chat log) right
    // away so network I/O overlaps with auxiliary subsystem startup below.
    state.engine.borrow_mut().start();
    let muted = state.engine.borrow().muted();
    platform::audio::start(muted);
    platform::serve_mpris();
    platform::desktop::start();
    avatar_view::prewarm_portraits();
    avatar_view::apply(&state, &window);
    preview_view::start(false);
    preview_view::wire(&window);
    preview_view::show();
    platform::desktop::set_ui_scale(ui_scale);
    // The window system's window exists once the loop runs: scale it then, and
    // re-check shortly after so Wayland compositors (Hyprland XWayland) have
    // mapped the window onto its target monitor.
    slint::Timer::single_shot(std::time::Duration::from_millis(50), move || {
        platform::desktop::set_ui_scale(ui_scale)
    });
    slint::Timer::single_shot(std::time::Duration::from_millis(250), || {
        platform::desktop::sync_monitor_scale();
    });
    platform::diagnostics::start(headless);
    motion::start(headless);
    view::start_turn_clock();
    if let Some(socket) = &socket {
        launch::listen(socket);
    }
    pump_now(&state);
    let setting = state
        .engine
        .borrow()
        .settings()
        .boolean("launch/newAgentOnStartup", false);
    if quick_summon_cli.quick_summon {
        quick_summon::open(&state, &window, initial_quick_summon_window, true);
    } else if options.launch_on_startup(false, setting, headless) {
        launch::start(&state, &window, launch::Request::from_options(&options));
    }
    drop(state);
    #[cfg(feature = "e2e")]
    if let Some(out) = e2e_out {
        driver::start(out);
    } else if let Some(name) = check {
        driver::start_check(&name, arg("--out").unwrap_or_else(|| ".".into()));
    } else if let Some(path) = shot {
        driver::start_shot(path, arg("--select").unwrap_or_default());
    }
    if let Err(error) = window.run() {
        eprintln!("clarp-slint: {error}");
        std::process::exit(1);
    }
    platform::audio::stop();
    // exit() runs no destructors: save drafts and the layout first.
    if let Some(app) = app() {
        app.engine.borrow_mut().shutdown();
    }
    #[cfg(feature = "e2e")]
    std::process::exit(driver::exit_code());
    #[cfg(not(feature = "e2e"))]
    std::process::exit(0);
}

/// The launch options, without the check harness's own flags.
fn launch_arguments(args: &[String]) -> Vec<String> {
    const WITH_VALUE: [&str; 6] = [
        "--e2e-out",
        "--shot",
        "--select",
        "--check",
        "--out",
        "--theme",
    ];
    let mut rest = Vec::new();
    let mut arguments = args.iter();
    while let Some(argument) = arguments.next() {
        if WITH_VALUE.contains(&argument.as_str()) {
            arguments.next();
        } else if argument != "--headless" {
            rest.push(argument.clone());
        }
    }
    rest
}

/// Runs `act` with the app and its window, when both are there.
fn with_window(act: impl FnOnce(&Rc<App>, &AppWindow)) {
    if let (Some(app), Some(window)) = (app(), window()) {
        act(&app, &window);
    }
}

/// Commands change state synchronously (an optimistic row, a selection):
/// show it without waiting for the next wake.
pub fn pump_now(app: &Rc<App>) {
    let started = std::time::Instant::now();
    let mut changes = app.engine.borrow_mut().pump();
    let sessions: Vec<String> = app
        .pane_state
        .borrow()
        .iter()
        .map(|p| p.session.clone())
        .collect();
    changes.extend(sessions.into_iter().map(Change::Conversation));
    app.refresh(&changes);
    perf::woke(started, format!("command: {}", change_names(&changes)));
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
