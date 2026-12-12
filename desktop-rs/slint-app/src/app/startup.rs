//! Application bootstrap, CLI argument dispatch, window creation, engine
//! initialization, subsystem startup, and clean shutdown.

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::atomic::Ordering;

use clarp_core::settings::Settings;
use clarp_engine::{Config, Engine};
use slint::{ComponentHandle, ModelRc, VecModel};

use crate::view::apply_theme;
use crate::{
    APP, App, AppWindow, ChatRow, Look, PUMP_SCHEDULED, PaneView, Prefs, SwitcherState,
    agent_terminal, avatar_view, composition, font_warm, language, launch, model_sync, motion,
    pair, perf, platform, preview_view, quick_summon, view,
};

use super::events::{pump, pump_now};
use super::wire::wire_window;

/// The Slint app's own settings, apart from the Qt apps'.
pub(crate) fn settings() -> Settings {
    match std::env::var("CLARP_SETTINGS") {
        Ok(value) if value == "off" => Settings::in_memory(),
        Ok(value) if !value.is_empty() => Settings::at(value),
        _ => match clarp_core::dirs::app_config_dir() {
            Some(config) => Settings::at(config.join("settings.json")),
            None => Settings::in_memory(),
        },
    }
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

pub(crate) fn run() {
    perf::launched();
    let args: Vec<String> = std::env::args().skip(1).collect();
    // A protocol invocation must never be reparsed as arbitrary CLI flags.
    if args.first().is_some_and(|arg| arg == "--pod-url") && crate::launch::protocol::parse(&args).is_none() {
        eprintln!("Pod Desktop: invalid protocol invocation");
        std::process::exit(2);
    }
    #[cfg(windows)]
    if args.iter().any(|arg| matches!(arg.as_str(), "--help" | "-h" | "--version" | "-v" | "--pair")) {
        // SAFETY: attach only to the invoking terminal for CLI output.
        unsafe { use windows_sys::Win32::System::Console::*; AttachConsole(ATTACH_PARENT_PROCESS); }
    }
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
        let (width, height, scale) = crate::headless::size_from_env();
        if headless && let Err(error) = crate::headless::install(width, height, scale) {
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
    // cannot embed into a raw winit Wayland surface.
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
        unsafe {
            std::env::set_var("WAYLAND_DISPLAY", prev);
        }
    }
    if !headless {
        font_warm::start(window.window());
    }
    language::start(&settings);
    let keyboard_focus = clarp_core::prefs::keyboard_focus(&settings);
    let theme = std::env::args()
        .skip_while(|a| a != "--theme")
        .nth(1)
        .unwrap_or_else(|| clarp_core::prefs::theme_of(&settings));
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
        if !PUMP_SCHEDULED.swap(true, Ordering::AcqRel)
            && let Err(error) = slint::invoke_from_event_loop(pump)
        {
            PUMP_SCHEDULED.store(false, Ordering::Release);
            eprintln!("clarp-slint: dropped an engine wake: {error}");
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
        compact_width_initialized: std::cell::Cell::new(false),
        workspaces: RefCell::new(clarp_core::workspace::WorkspaceContext::default()),
        prefs: RefCell::new(prefs),
        features: RefCell::new(composition::new_registry()),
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
    wire_window(&state, &window);

    // `--theme` is the reading theme from now on, like choosing it.
    if arg("--theme").is_some() && state.engine.borrow().reading_theme() != theme {
        state.engine.borrow_mut().set_reading_theme(&theme);
        state.engine.borrow_mut().pump();
    }
    platform::runtime::set(state.engine.borrow().runtime());
    // Start initial Host reads right away so network I/O overlaps with auxiliary startup.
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
        launch::listen(socket, &launch_args);
    }
    pump_now(&state);
    let setting = state
        .engine
        .borrow()
        .settings()
        .boolean("launch/newAgentOnStartup", false);
    if let Some(link) = launch::protocol::parse(&launch_args) {
        link.open(&state, &window);
    } else if quick_summon_cli.quick_summon {
        quick_summon::open(&state, &window, initial_quick_summon_window, true);
    } else if options.launch_on_startup(false, setting, headless) {
        launch::start(&state, &window, launch::Request::from_options(&options));
    }
    drop(state);
    #[cfg(feature = "e2e")]
    if let Some(out) = e2e_out {
        crate::e2e::start(out);
    } else if let Some(name) = check {
        let out = arg("--out").unwrap_or_else(|| ".".into());
        if name == "org-console" {
            crate::org_view::check::start(out);
        } else {
            crate::e2e::start_check(&name, out);
        }
    } else if let Some(path) = shot {
        crate::e2e::start_shot(path, arg("--select").unwrap_or_default());
    }
    if let Err(error) = window.run() {
        eprintln!("clarp-slint: {error}");
        std::process::exit(1);
    }
    #[cfg(windows)]
    platform::diagnostics::stop();
    platform::audio::stop();
    // exit() runs no destructors: save drafts and the layout first.
    if let Some(app) = crate::app() {
        app.engine.borrow_mut().shutdown();
    }
    // Windows tears down other threads before running thread-local
    // destructors at process exit. Drop the engine here, while its Tokio
    // runtime can still join its workers and finish pending I/O.
    #[cfg(windows)]
    {
        #[cfg(feature = "e2e")]
        eprintln!("clarp-slint: closing window and runtime");
        drop(window);
        drop(APP.take());
        #[cfg(feature = "e2e")]
        eprintln!("clarp-slint: shutdown complete");
    }
    #[cfg(feature = "e2e")]
    std::process::exit(crate::e2e::exit_code());
    #[cfg(not(feature = "e2e"))]
    std::process::exit(0);
}
