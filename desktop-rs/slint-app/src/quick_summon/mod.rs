//! System-wide quick-summon floating prompt overlay (`--quick-summon` or
//! `Alt+Space` / `Option+Space`): forwards to an already-running desktop
//! instance over its local Unix launch socket (or opens directly on cold
//! start), captures active OS window metadata and optional window screenshot,
//! and dispatches a prompt to the active agent, a recent agent, or a new
//! quick chat.


mod context;

#[cfg(test)]
mod tests;

use std::cell::RefCell;
use std::path::PathBuf;
use std::rc::Rc;
use std::time::Duration;

use clarp_core::protocol::display_name;
use clarp_core::tr;
use clarp_engine::{Change, Engine};
use serde_json::Value;
use slint::{ComponentHandle, ModelRc, VecModel};

use crate::{
    App, AppWindow, QuickSummonBridge, QuickSummonTarget, commands, mention_view, model_sync,
    pump_now, with_window,
};

#[allow(unused_imports)]
pub use context::{
    ActiveWindow, CliOptions, SingleInstanceCommand, WindowGeometry, capture_active_window,
    decode_single_instance_args, decode_single_instance_wire, encode_single_instance_args,
    encode_single_instance_wire, format_prompt_with_context, parse_cli_args,
    parse_hyprland_activewindow, parse_macos_active_window, prepare_forward_args,
};
use context::{capture_window_screenshot_blocking, restore_previous_window};

// i18n-screen: quick summon

/// Overlay name owned by this module in `AppWindow.overlay`.
pub const OVERLAY: &str = "quick-summon";

/// CLI flag that summons the floating prompt overlay.
pub const CLI_FLAG: &str = "--quick-summon";

/// Internal single-instance argument carrying pre-captured active window context
/// from the invoking process before the running window takes focus.
pub const IPC_CONTEXT_FLAG: &str = "--quick-summon-context";
pub const IPC_CONTEXT_PREFIX: &str = "--quick-summon-context=";

/// Sentinel session identifier representing a brand-new anonymous quick chat.
pub const NEW_CHAT_SESSION: &str = "__new__";

/// Maximum recent agents shown in the target selector (excluding "New quick chat").
const MAX_RECENT_TARGETS: usize = 8;

/// Duration the post-send confirmation toast stays visible.
const TOAST_DURATION: Duration = Duration::from_millis(2600);


// ---- Runtime state & Slint bridge ------------------------------------------

#[derive(Clone)]
struct TargetEntry {
    session: String,
    name: String,
    detail: String,
    is_new: bool,
    busy: bool,
}

enum PendingDispatch {
    WaitingNewAgent {
        text: String,
        screenshot_path: Option<PathBuf>,
        open_in_main: bool,
        restore_window: Option<ActiveWindow>,
    },
    WaitingUpload {
        session: String,
        target_name: String,
        text: String,
        open_in_main: bool,
        restore_window: Option<ActiveWindow>,
    },
}

#[derive(Default)]
struct State {
    targets: Vec<TargetEntry>,
    target_index: usize,
    user_picked_target: bool,
    active_window: Option<ActiveWindow>,
    invoked_externally: bool,
    screenshot_path: Option<PathBuf>,
    screenshot_label: String,
    capturing_screenshot: bool,
    capture_generation: u64,
    pending: Option<PendingDispatch>,
    focus_seq: i32,
}

thread_local! {
    static STATE: RefCell<State> = RefCell::new(State::default());
    static TOAST_TIMER: slint::Timer = slint::Timer::default();
}

/// True while the Quick-Summon overlay is visible.
pub fn is_open(app: &App) -> bool {
    *app.overlay.borrow() == OVERLAY
}

fn build_targets(engine: &Engine, recent: &[String]) -> Vec<TargetEntry> {
    let mut entries = Vec::new();
    let mut seen = std::collections::HashSet::new();
    let selected = engine.selected_session();

    let push_agent = |entries: &mut Vec<TargetEntry>,
                      seen: &mut std::collections::HashSet<String>,
                      agent: &clarp_core::protocol::Agent,
                      is_last_active: bool| {
        if agent.janitor || !seen.insert(agent.session.clone()) {
            return;
        }
        let busy = matches!(agent.latest_state.as_str(), "thinking" | "tool" | "compacting");
        let detail = if is_last_active {
            // i18n: quick-summon target selector subtitle for the currently active agent
            tr!("Last active")
        } else if busy {
            // i18n: quick-summon target selector subtitle when an agent is busy
            tr!("Working")
        } else {
            agent.backend.clone()
        };
        entries.push(TargetEntry {
            session: agent.session.clone(),
            name: display_name(agent).to_owned(),
            detail,
            is_new: false,
            busy,
        });
    };

    // 1. Default target: currently active agent.
    if !selected.is_empty()
        && let Some(agent) = engine.roster().find(selected)
    {
        push_agent(&mut entries, &mut seen, agent, true);
    }

    // 2. "New quick chat" right after the active agent (or first when no agents exist yet).
    entries.push(TargetEntry {
        session: NEW_CHAT_SESSION.to_owned(),
        // i18n: quick-summon target option that starts a fresh quick chat
        name: tr!("New quick chat"),
        // i18n: quick-summon subtitle for starting a new quick chat
        detail: tr!("New session"),
        is_new: true,
        busy: false,
    });

    // 3. Recently opened agents in this window.
    for session in recent {
        if entries.len() > MAX_RECENT_TARGETS {
            break;
        }
        if let Some(agent) = engine.roster().find(session) {
            push_agent(&mut entries, &mut seen, agent, false);
        }
    }

    // 4. Remaining agents sorted by most recent activity.
    let mut by_activity: Vec<&clarp_core::protocol::Agent> = engine
        .roster()
        .agents()
        .iter()
        .filter(|a| !a.janitor && !seen.contains(&a.session))
        .collect();
    by_activity.sort_by(|a, b| b.last_activity.cmp(&a.last_activity));
    for agent in by_activity {
        if entries.len() > MAX_RECENT_TARGETS {
            break;
        }
        push_agent(&mut entries, &mut seen, agent, false);
    }

    entries
}

fn sync_bridge(app: &App, window: &AppWindow) {
    let bridge = window.global::<QuickSummonBridge>();
    let connected = app.engine.borrow().connected();
    bridge.set_can_send(connected);

    STATE.with(|cell| {
        let mut state = cell.borrow_mut();
        if state.targets.is_empty() {
            state.target_index = 0;
        } else if state.target_index >= state.targets.len() {
            state.target_index = 0;
        }

        let rows: Vec<QuickSummonTarget> = state
            .targets
            .iter()
            .map(|t| QuickSummonTarget {
                session: t.session.clone().into(),
                name: t.name.clone().into(),
                detail: t.detail.clone().into(),
                is_new: t.is_new,
                busy: t.busy,
            })
            .collect();
        model_sync::sync_model_rc(&bridge.get_targets(), rows, |m| bridge.set_targets(m));
        bridge.set_target_index(state.target_index as i32);

        if let Some(selected) = state.targets.get(state.target_index) {
            bridge.set_target_name(selected.name.clone().into());
            bridge.set_target_is_new(selected.is_new);
        } else {
            bridge.set_target_name(tr!("New quick chat").into());
            bridge.set_target_is_new(true);
        }

        let win_label = state
            .active_window
            .as_ref()
            .map(ActiveWindow::summary)
            .unwrap_or_default();
        bridge.set_active_window_label(win_label.into());
        bridge.set_capturing_screenshot(state.capturing_screenshot);
        bridge.set_has_screenshot(state.screenshot_path.is_some());
        bridge.set_screenshot_label(state.screenshot_label.clone().into());
    });
}

fn bump_focus(window: &AppWindow) {
    let seq = STATE.with(|cell| {
        let mut state = cell.borrow_mut();
        state.focus_seq = state.focus_seq.wrapping_add(1);
        state.focus_seq
    });
    window.global::<QuickSummonBridge>().set_focus_seq(seq);
}

fn show_toast(window: &AppWindow, message: impl Into<String>) {
    let message = message.into();
    window.global::<QuickSummonBridge>().set_toast(message.into());
    TOAST_TIMER.with(|timer| {
        timer.start(slint::TimerMode::SingleShot, TOAST_DURATION, || {
            if let Some(window) = crate::window() {
                window.global::<QuickSummonBridge>().set_toast("".into());
            }
        });
    });
}

/// Opens the Quick-Summon floating spotlight overlay.
pub fn open(
    app: &Rc<App>,
    window: &AppWindow,
    active_window: Option<ActiveWindow>,
    invoked_externally: bool,
) {
    if app.switcher.borrow().open {
        commands::close_switcher(app, window, None);
    }
    let active_window = active_window.filter(|w| w.is_available() && !w.is_self_window());
    let targets = {
        let engine = app.engine.borrow();
        let recent = app.recent.borrow();
        build_targets(&engine, &recent)
    };
    STATE.with(|cell| {
        let mut state = cell.borrow_mut();
        state.targets = targets;
        state.target_index = 0;
        state.user_picked_target = false;
        state.active_window = active_window;
        state.invoked_externally = invoked_externally;
        state.screenshot_path = None;
        state.screenshot_label.clear();
        state.capturing_screenshot = false;
        state.capture_generation = state.capture_generation.wrapping_add(1);
    });

    let bridge = window.global::<QuickSummonBridge>();
    bridge.set_prompt("".into());
    bridge.set_picker_open(false);
    bridge.set_include_window_context(true);
    bridge.set_status_note("".into());
    sync_bridge(app, window);
    commands::open_overlay(app, window, OVERLAY);
    bump_focus(window);
}

/// Dismisses the Quick-Summon overlay cleanly.
pub fn dismiss(app: &Rc<App>, window: &AppWindow) {
    let restore = STATE.with(|cell| {
        let mut state = cell.borrow_mut();
        state.capturing_screenshot = false;
        state.capture_generation = state.capture_generation.wrapping_add(1);
        let prev = state.active_window.take();
        let external = std::mem::take(&mut state.invoked_externally);
        external.then_some(prev).flatten()
    });
    let bridge = window.global::<QuickSummonBridge>();
    bridge.set_picker_open(false);
    bridge.set_status_note("".into());
    if is_open(app) {
        commands::close_overlay(app, window);
    }
    if let Some(prev) = restore {
        restore_previous_window(&prev);
    }
}

fn step_target(app: &App, window: &AppWindow, delta: i32) {
    STATE.with(|cell| {
        let mut state = cell.borrow_mut();
        let len = state.targets.len();
        if len == 0 {
            return;
        }
        let next = (state.target_index as i32 + delta).rem_euclid(len as i32) as usize;
        state.target_index = next;
        state.user_picked_target = true;
    });
    sync_bridge(app, window);
    bump_focus(window);
}

fn choose_target(app: &App, window: &AppWindow, index: i32) {
    STATE.with(|cell| {
        let mut state = cell.borrow_mut();
        if let Ok(idx) = usize::try_from(index)
            && idx < state.targets.len()
        {
            state.target_index = idx;
            state.user_picked_target = true;
        }
    });
    window.global::<QuickSummonBridge>().set_picker_open(false);
    sync_bridge(app, window);
    bump_focus(window);
}

fn start_screenshot_capture(app: &App, window: &AppWindow) {
    let (generation, active_window) = STATE.with(|cell| {
        let mut state = cell.borrow_mut();
        if state.capturing_screenshot {
            return (0, None);
        }
        state.capturing_screenshot = true;
        state.capture_generation = state.capture_generation.wrapping_add(1);
        (state.capture_generation, state.active_window.clone())
    });
    if generation == 0 {
        return;
    }
    window.global::<QuickSummonBridge>().set_status_note("".into());
    sync_bridge(app, window);

    std::thread::spawn(move || {
        let result = capture_window_screenshot_blocking(active_window);
        let _ = slint::invoke_from_event_loop(move || {
            with_window(|app, window| {
                let stale = STATE.with(|cell| {
                    let mut state = cell.borrow_mut();
                    if state.capture_generation != generation {
                        return true;
                    }
                    state.capturing_screenshot = false;
                    match &result {
                        Ok(shot) => {
                            state.screenshot_path = Some(shot.path.clone());
                            state.screenshot_label = match shot.dimensions {
                                // i18n: quick-summon attached screenshot chip label with pixel dimensions
                                Some((w, h)) => tr!("Window screenshot · {}×{}", w, h),
                                // i18n: quick-summon attached screenshot chip label without dimensions
                                None => tr!("Window screenshot"),
                            };
                        }
                        Err(_) => {
                            state.screenshot_path = None;
                            state.screenshot_label.clear();
                        }
                    }
                    false
                });
                if stale {
                    if let Ok(shot) = result {
                        let _ = std::fs::remove_file(shot.path);
                    }
                    return;
                }
                if let Err(message) = result {
                    window
                        .global::<QuickSummonBridge>()
                        .set_status_note(message.into());
                }
                sync_bridge(app, window);
                bump_focus(window);
            });
        });
    });
}

fn remove_screenshot(app: &App, window: &AppWindow) {
    STATE.with(|cell| {
        let mut state = cell.borrow_mut();
        state.screenshot_path = None;
        state.screenshot_label.clear();
        state.capturing_screenshot = false;
        state.capture_generation = state.capture_generation.wrapping_add(1);
    });
    window.global::<QuickSummonBridge>().set_status_note("".into());
    sync_bridge(app, window);
    bump_focus(window);
}

fn complete_dispatch_ui(
    app: &Rc<App>,
    window: &AppWindow,
    session: &str,
    target_name: &str,
    open_in_main: bool,
    restore_window: Option<ActiveWindow>,
) {
    if open_in_main {
        if window.get_surface() != "chats" {
            window.set_surface("chats".into());
        }
        app.engine.borrow_mut().select(session);
        pump_now(app);
        app.focus_composer();
    } else {
        // i18n: quick-summon confirmation toast after sending a prompt in the background; {} is the agent's name
        show_toast(window, tr!("Sent to {}", target_name));
        if let Some(prev) = restore_window {
            restore_previous_window(&prev);
        }
    }
}

fn submit(app: &Rc<App>, window: &AppWindow, force_open_in_main: bool) {
    let bridge = window.global::<QuickSummonBridge>();
    if !app.engine.borrow().connected() {
        // i18n: quick-summon inline warning when no Host is connected
        bridge.set_status_note(tr!("Connect to a Host before sending").into());
        return;
    }

    let raw_prompt = bridge.get_prompt().to_string();
    let include_ctx = bridge.get_include_window_context();
    let open_in_main = force_open_in_main || bridge.get_open_in_main();

    let (target, active_window, screenshot_path, invoked_externally) = STATE.with(|cell| {
        let state = cell.borrow();
        (
            state.targets.get(state.target_index).cloned(),
            state.active_window.clone(),
            state.screenshot_path.clone(),
            state.invoked_externally,
        )
    });

    if raw_prompt.trim().is_empty() && screenshot_path.is_none() {
        // i18n: quick-summon inline hint when submitting an empty prompt without a screenshot
        bridge.set_status_note(tr!("Type a prompt or attach a screenshot").into());
        return;
    }

    let final_text = format_prompt_with_context(&raw_prompt, active_window.as_ref(), include_ctx);
    let restore_window = if invoked_externally && !open_in_main {
        active_window.clone()
    } else {
        None
    };

    // Determine target session: explicit @agent mention in prompt overrides default pill.
    let target_session = target
        .as_ref()
        .map(|t| t.session.clone())
        .unwrap_or_else(|| NEW_CHAT_SESSION.to_owned());

    let mention_target = if target_session != NEW_CHAT_SESSION {
        let candidates = mention_view::candidates(&app.engine.borrow());
        mention_view::route(&candidates, &target_session, &raw_prompt)
    } else {
        None
    };

    let effective_session = mention_target
        .as_ref()
        .map(|c| c.session.clone())
        .unwrap_or(target_session);

    // Clear overlay UI state before dispatching.
    STATE.with(|cell| {
        let mut state = cell.borrow_mut();
        state.screenshot_path = None;
        state.screenshot_label.clear();
        state.capturing_screenshot = false;
        state.invoked_externally = false;
    });
    bridge.set_prompt("".into());
    bridge.set_picker_open(false);
    bridge.set_status_note("".into());

    if effective_session == NEW_CHAT_SESSION {
        let backend = {
            let engine = app.engine.borrow();
            let quick = engine.quick_start_backend();
            if !quick.is_empty() {
                quick
            } else {
                engine
                    .backend_options()
                    .first()
                    .and_then(|v| v.get("id"))
                    .and_then(Value::as_str)
                    .unwrap_or("claude")
                    .to_owned()
            }
        };
        let started = app.engine.borrow_mut().start_anonymous_agent(&backend, "", "");
        if !started {
            // i18n: quick-summon inline warning when a new anonymous chat could not be started
            bridge.set_status_note(tr!("No backend available for a new chat").into());
            return;
        }
        STATE.with(|cell| {
            cell.borrow_mut().pending = Some(PendingDispatch::WaitingNewAgent {
                text: final_text,
                screenshot_path,
                open_in_main,
                restore_window,
            });
        });
        if is_open(app) {
            commands::close_overlay(app, window);
        }
        // i18n: quick-summon toast while a new quick chat is being created
        show_toast(window, tr!("Starting new chat…"));
        pump_now(app);
        return;
    }

    let target_name = app.engine.borrow().chat_name(&effective_session);
    if is_open(app) {
        commands::close_overlay(app, window);
    }
    dispatch_to_existing_session(
        app,
        window,
        &effective_session,
        &target_name,
        &final_text,
        screenshot_path,
        open_in_main,
        restore_window,
    );
}

#[allow(clippy::too_many_arguments)]
fn dispatch_to_existing_session(
    app: &Rc<App>,
    window: &AppWindow,
    session: &str,
    target_name: &str,
    text: &str,
    screenshot_path: Option<PathBuf>,
    open_in_main: bool,
    restore_window: Option<ActiveWindow>,
) {
    if let Some(path) = screenshot_path {
        let ready_now = {
            let mut engine = app.engine.borrow_mut();
            engine.attach_file(session, &path);
            engine.can_send(session)
        };
        if ready_now {
            app.engine
                .borrow_mut()
                .send_composer_to(session, session, text, false);
            pump_now(app);
            complete_dispatch_ui(app, window, session, target_name, open_in_main, restore_window);
        } else {
            STATE.with(|cell| {
                cell.borrow_mut().pending = Some(PendingDispatch::WaitingUpload {
                    session: session.to_owned(),
                    target_name: target_name.to_owned(),
                    text: text.to_owned(),
                    open_in_main,
                    restore_window,
                });
            });
            // i18n: quick-summon toast while a window screenshot is uploading to a remote Host
            show_toast(window, tr!("Uploading screenshot…"));
            pump_now(app);
        }
    } else {
        app.engine.borrow_mut().send_to(session, text, false);
        pump_now(app);
        complete_dispatch_ui(app, window, session, target_name, open_in_main, restore_window);
    }
}

/// Follows engine changes for live target refresh, new-chat creation, and screenshot uploads.
pub fn refresh(app: &Rc<App>, window: &AppWindow, changes: &[Change]) {
    // 1. Refresh target list while Quick-Summon is open (important on cold start).
    if is_open(app)
        && changes.iter().any(|c| {
            matches!(
                c,
                Change::Roster | Change::Selection | Change::Connection
            )
        })
    {
        let new_targets = {
            let engine = app.engine.borrow();
            let recent = app.recent.borrow();
            build_targets(&engine, &recent)
        };
        STATE.with(|cell| {
            let mut state = cell.borrow_mut();
            let prev_session = state
                .targets
                .get(state.target_index)
                .map(|t| t.session.clone());
            state.targets = new_targets;
            if state.user_picked_target
                && let Some(prev) = prev_session
                && let Some(idx) = state.targets.iter().position(|t| t.session == prev)
            {
                state.target_index = idx;
            } else {
                state.target_index = 0;
            }
        });
        sync_bridge(app, window);
    }

    // 2. Drive any pending background dispatch (new quick chat or remote screenshot upload).
    let pending = STATE.with(|cell| cell.borrow_mut().pending.take());
    let Some(pending) = pending else { return };

    match pending {
        PendingDispatch::WaitingNewAgent {
            text,
            screenshot_path,
            open_in_main,
            restore_window,
        } => {
            let created_session = changes.iter().find_map(|c| match c {
                Change::AgentMutated(session) => Some(session.clone()),
                _ => None,
            });
            if let Some(session) = created_session {
                let target_name = app.engine.borrow().chat_name(&session);
                dispatch_to_existing_session(
                    app,
                    window,
                    &session,
                    &target_name,
                    &text,
                    screenshot_path,
                    open_in_main,
                    restore_window,
                );
            } else if changes.iter().any(|c| matches!(c, Change::Error | Change::LaunchPoolEmpty))
                && !app.engine.borrow().error().is_empty()
            {
                // Drop pending dispatch on creation failure; Engine already shows the error banner.
            } else {
                STATE.with(|cell| {
                    cell.borrow_mut().pending = Some(PendingDispatch::WaitingNewAgent {
                        text,
                        screenshot_path,
                        open_in_main,
                        restore_window,
                    });
                });
            }
        }
        PendingDispatch::WaitingUpload {
            session,
            target_name,
            text,
            open_in_main,
            restore_window,
        } => {
            let composer_changed = changes
                .iter()
                .any(|c| matches!(c, Change::Composer(s) if s == &session));
            if !composer_changed {
                STATE.with(|cell| {
                    cell.borrow_mut().pending = Some(PendingDispatch::WaitingUpload {
                        session,
                        target_name,
                        text,
                        open_in_main,
                        restore_window,
                    });
                });
                return;
            }
            let (ready, failed) = {
                let engine = app.engine.borrow();
                let attachments = engine.attachments(&session);
                let failed = attachments
                    .iter()
                    .any(|a| a.get("status").and_then(Value::as_str) == Some("failed"));
                (engine.can_send(&session), failed)
            };
            if ready {
                app.engine
                    .borrow_mut()
                    .send_composer_to(&session, &session, &text, false);
                pump_now(app);
                complete_dispatch_ui(
                    app,
                    window,
                    &session,
                    &target_name,
                    open_in_main,
                    restore_window,
                );
            } else if !failed {
                STATE.with(|cell| {
                    cell.borrow_mut().pending = Some(PendingDispatch::WaitingUpload {
                        session,
                        target_name,
                        text,
                        open_in_main,
                        restore_window,
                    });
                });
            }
        }
    }
}

/// Intercepts `Alt+Space` / `Opt+Space` to toggle Quick-Summon and ensures
/// `Escape` / `Tab` / `Shift+Tab` stay scoped to Quick-Summon while open.
pub fn intercept_shortcut(
    text: &str,
    control: bool,
    alt: bool,
    shift: bool,
    meta: bool,
    repeat: bool,
) -> bool {
    let (Some(app), Some(window)) = (crate::app(), crate::window()) else {
        return false;
    };
    let is_space = text == " " || text == "\u{a0}";
    if !repeat && alt && !control && !shift && !meta && is_space {
        if is_open(&app) {
            dismiss(&app, &window);
            return true;
        }
        if app.overlay.borrow().is_empty() && !app.switcher.borrow().open {
            open(&app, &window, capture_active_window(), false);
            return true;
        }
        return false;
    }

    if !is_open(&app) {
        return false;
    }

    let escape_key = slint::SharedString::from(slint::platform::Key::Escape);
    if text == escape_key.as_str() {
        dismiss(&app, &window);
        return true;
    }

    let tab_key = slint::SharedString::from(slint::platform::Key::Tab);
    let backtab_key = slint::SharedString::from(slint::platform::Key::Backtab);
    if !control && !alt && !meta {
        if text == tab_key.as_str() {
            step_target(&app, &window, if shift { -1 } else { 1 });
            return true;
        }
        if text == backtab_key.as_str() {
            step_target(&app, &window, -1);
            return true;
        }
    }

    false
}

/// Wires the `QuickSummonBridge` Slint global callbacks to Rust handlers.
pub fn wire(window: &AppWindow) {
    let bridge = window.global::<QuickSummonBridge>();
    bridge.set_targets(ModelRc::new(VecModel::<QuickSummonTarget>::default()));

    bridge.on_submit(|force_open| {
        with_window(|app, window| submit(app, window, force_open));
    });
    bridge.on_dismiss(|| {
        with_window(|app, window| dismiss(app, window));
    });
    bridge.on_step_target(|delta| {
        with_window(|app, window| step_target(app, window, delta));
    });
    bridge.on_choose_target(|index| {
        with_window(|app, window| choose_target(app, window, index));
    });
    bridge.on_toggle_window_context(|| {
        with_window(|_, window| {
            let bridge = window.global::<QuickSummonBridge>();
            bridge.set_include_window_context(!bridge.get_include_window_context());
            bump_focus(window);
        });
    });
    bridge.on_capture_screenshot(|| {
        with_window(|app, window| start_screenshot_capture(app, window));
    });
    bridge.on_remove_screenshot(|| {
        with_window(|app, window| remove_screenshot(app, window));
    });
    bridge.on_toggle_open_in_main(|| {
        with_window(|_, window| {
            let bridge = window.global::<QuickSummonBridge>();
            bridge.set_open_in_main(!bridge.get_open_in_main());
            bump_focus(window);
        });
    });
}

