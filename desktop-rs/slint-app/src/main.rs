//! The Clarp desktop in Slint: a thin view over `clarp-engine`. The engine
//! owns behaviour; the `app` submodules wire startup, window callbacks,
//! event pumps, and UI refreshes.
//!
//! `clarp-slint` opens the window. `--headless` runs it without a display on
//! Slint's software renderer (for checks), and `--e2e-out DIR` drives it like
//! a person would, saving a screenshot per stage (see `e2e/`).
//! `--pair URL CODE` pairs with a Host and exits (see `pair.rs`).
//! `--agent-terminal SESSION --host URL` is an agent's terminal on its Host,
//! run in the system terminal without a window (see `agent_terminal.rs`).

// E2E-only test-inspection hooks in runtime modules are exercised under `--features e2e`.
// Headless checks keep stdout and stderr on the invoking console.
#![cfg_attr(all(windows, not(feature = "e2e")), windows_subsystem = "windows")]
#![cfg_attr(not(feature = "e2e"), allow(dead_code))]

mod agent_terminal;
mod app;
mod catalogue;
mod chat_menu;
mod commands;
mod composition;
#[cfg(feature = "e2e")]
mod e2e;
mod explorer_nav;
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
pub(crate) use clarp_presenter::unasked;
// ---- every preference, applied (Settings, Ctrl+K, :set, the settings file)
mod find_view;
mod help;
mod help_view;
mod look;
mod mention_view;
mod search_view;
mod select_text;
mod skills_inspector_view;
mod stories_view;
mod switcher;
mod turn_error_view;
mod view;
pub(crate) use clarp_input::vim;
mod vim_view;
// ---- updates and teams
mod artifacts_library_view;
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
mod form_server;
mod form_view;
mod orchestrator_view;
mod panel_webview;
mod profile_view;
mod publications_view;
mod voice_view;

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::atomic::AtomicBool;

use clarp_core::settings::Settings;
use clarp_engine::Engine;
use slint::VecModel;

pub use app::events::{audio_notices, pump, pump_now};
pub(crate) use app::events::with_window;
pub(crate) use app::refresh::sync_saved_hosts;
pub(crate) use view::open_link;

slint::include_modules!();

/// Coalesces rapid engine wakes so a burst of SSE events schedules a single
/// `pump` pass on the Slint event loop instead of flooding it with redundant
/// wakeups.
pub(crate) static PUMP_SCHEDULED: AtomicBool = AtomicBool::new(false);

thread_local! {
    pub(crate) static APP: RefCell<Option<Rc<App>>> = const { RefCell::new(None) };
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
    pub(crate) chats: Rc<VecModel<ChatRow>>,
    pub(crate) rooms: Rc<VecModel<ChatRow>>,
    pub(crate) archived: Rc<VecModel<ChatRow>>,
    pub(crate) panes: Rc<VecModel<PaneView>>,
    pub(crate) pane_state: RefCell<Vec<panes::PaneState>>,
    /// Recently switched-away chats (parsed `RowCache` + measured `HeightBook`
    /// heights) for instant cached chat switching.
    pub(crate) chat_stash: RefCell<model_sync::LruCache<String, panes::StashedChat>>,
    /// Cached O(1) sidebar activity flags and busy row indices updated on each
    /// `chats` sync so `tick_turn_stamps` and `motion::sync` avoid cloning every `ChatRow`.
    pub(crate) has_busy_chat: std::cell::Cell<bool>,
    pub(crate) has_running_process_chat: std::cell::Cell<bool>,
    pub(crate) busy_chat_indices: RefCell<Vec<usize>>,
    pub(crate) sidebar: RefCell<clarp_core::sidebar::Sidebar>,
    pub(crate) workspaces: RefCell<clarp_core::workspace::WorkspaceContext>,
    /// Messages whose tool calls the reader opened (not groups).
    pub(crate) expanded: RefCell<std::collections::HashSet<String>>,
    /// The pointer is over the explorer's list or the list has the keyboard:
    /// its rows keep their order and change only in place until both have
    /// left (`frozen_order`).
    pub list_frozen: std::cell::Cell<bool>,
    /// True once `explorer_compact_width` has been computed from a non-empty
    /// roster (or an explicit compact-mode toggle), so active traversal or
    /// hover freezes subsequent width changes until the user leaves the list.
    pub(crate) compact_width_initialized: std::cell::Cell<bool>,
    /// A live-preview selection (explorer cursor): the keyboard stays put.
    pub previewing: std::cell::Cell<bool>,
    /// Chats opened in this window, the most recent first (Ctrl+R).
    pub recent: RefCell<Vec<String>>,
    /// Chats whose sub-agents show in the explorer; the rest fold them.
    pub unfolded: RefCell<std::collections::HashSet<String>>,
    pub prefs: RefCell<Prefs>,
    /// Active desktop feature registrations and slot snapshot (`composition.rs`).
    pub features: RefCell<clarp_core::features::DesktopFeatureRegistry>,
    pub switcher: RefCell<SwitcherState>,
    /// The dialog over the window ("" for none).
    pub overlay: RefCell<String>,
    pub(crate) auto_connection_page: std::cell::Cell<bool>,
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
    pub(crate) milestones_done: std::cell::Cell<bool>,
}

/// View preferences the window keeps (the Qt controller's names).
#[derive(Debug, Clone, Copy)]
pub struct Prefs {
    pub timestamps: bool,
    pub workspace_bar: bool,
}

impl Prefs {
    pub(crate) fn load(settings: &Settings) -> Self {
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

fn main() {
    app::startup::run();
}
