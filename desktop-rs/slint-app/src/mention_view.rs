//! Composer 2.0 intelligence:
//! - `@agent` mentions: fuzzy autocomplete + cross-chat routing chip (`→ Mike`).
//! - `/` Skills autocomplete: discovers Organization, Managed Clarp, and Local
//!   `SKILL.md` skills with `Org` / `Managed` / `Local` badges and inserts
//!   `/skill-name ` cleanly on Enter/Tab/click.
//! - Inline Model & Effort popover directly inside the floating pill composer.
//! - Universal `+` context menu actions (folder picker, paste/screenshot,
//!   `/skills` trigger, and `Plan` / `Canvas` / `Deep Research` mode chips).
//! - Quiet Organization Policy badge (`confidential_local`, `require_local_stt`,
//!   or external sharing restrictions) with hover tooltip.
//!
//! Pure mention/skill ranking, completion, popover projection, and policy badge
//! evaluation live in [`clarp_presenter::mentions`]; this module holds only the
//! thin Slint bridge bindings and OS file/screenshot pickers.

use std::cell::RefCell;
use std::path::Path;
use std::rc::Rc;
use std::time::{Duration, Instant};

use clarp_core::mention::{self, Candidate};
use clarp_core::tr;
use clarp_engine::Engine;
use clarp_presenter::mentions as presenter;
use slint::{ComponentHandle, ModelRc, SharedString, VecModel};

#[allow(unused_imports)]
pub use clarp_presenter::mentions::{
    Entry, Open, SkillItem, TriggerKind, active_skill, complete_skill, evaluate_policy_badge,
    format_mode_prefix, parse_org_bundle_skills, parse_skill_frontmatter, rank_skills, route,
    sent_to,
};

use crate::panes::PaneState;
use crate::{App, AppWindow, LaunchHub, MentionBridge, MentionRow, PaneView, pump_now};

/// How long discovered skills stay cached before rescanning directories.
const SKILL_CACHE_TTL: Duration = Duration::from_secs(30);

#[derive(Default)]
struct PopoverState {
    pane_id: String,
    session: String,
    instant: bool,
    backend: String,
    model: String,
    backend_ids: Vec<String>,
    model_ids: Vec<String>,
    effort_ids: Vec<String>,
}

struct SkillCache {
    workspace: String,
    fetched: Instant,
    items: Vec<SkillItem>,
}

thread_local! {
    static POPOVER: RefCell<PopoverState> = RefCell::new(PopoverState::default());
    static SKILLS: RefCell<Option<SkillCache>> = const { RefCell::new(None) };
}

/// The agents a draft may name: the roster's, by name.
pub fn candidates(engine: &Engine) -> Vec<Candidate> {
    presenter::candidates(engine)
}

fn cached_skills(workspace: &str) -> Vec<SkillItem> {
    SKILLS.with(|slot| {
        let mut guard = slot.borrow_mut();
        if let Some(cache) = guard.as_ref()
            && cache.workspace == workspace
            && cache.fetched.elapsed() < SKILL_CACHE_TTL
        {
            return cache.items.clone();
        }
        let items = presenter::discover_skills(workspace);
        *guard = Some(SkillCache {
            workspace: workspace.to_owned(),
            fetched: Instant::now(),
            items: items.clone(),
        });
        items
    })
}

/// What a pane's composer shows of its active `@` mention or `/` skill list,
/// plus the `@` cross-chat route chip.
pub fn apply(app: &App, pane: &PaneState, view: &mut PaneView) {
    let rows: Vec<MentionRow> = pane
        .mention
        .iter()
        .flat_map(|open| open.entries.iter())
        .map(|entry| MentionRow {
            session: entry.id.clone().into(),
            name: entry.name.clone().into(),
            detail: entry.detail.clone().into(),
            prefix: entry.prefix.into(),
            badge: entry.badge.clone().into(),
        })
        .collect();
    // Sync the persistent VecModel in place so Slint keeps existing rows and
    // preserves ModelRc pointer identity on PaneView across App::refresh().
    crate::model_sync::sync_nested_model_rc(&mut view.mentions, rows);
    view.mention_current = pane.mention.as_ref().map_or(0, |o| o.current);
    // While the engine is busy elsewhere the route is the one shown.
    if !pane.draft.contains('@') {
        view.route = SharedString::new();
    } else if let Ok(engine) = app.engine.try_borrow() {
        view.route = route(&candidates(&engine), &pane.session, &pane.draft)
            .map(|c| SharedString::from(c.name))
            .unwrap_or_default();
    }
}

/// The draft or its cursor moved: opens, narrows or closes `@` agent mentions
/// or `/` skills autocomplete (redraws only when the list or route changed).
pub fn scan(app: &App, pane: &str, text: &str, cursor: i32) {
    let at_active = usize::try_from(cursor)
        .ok()
        .and_then(|at| mention::active(text, at));
    let skill_active = if at_active.is_none() {
        usize::try_from(cursor)
            .ok()
            .and_then(|at| active_skill(text, at))
    } else {
        None
    };

    if at_active.is_none() && skill_active.is_none() {
        let mut fast_handled = false;
        app.change_pane(pane, |pane| {
            let no_trigger = !text.contains('@')
                && !pane.draft.contains('@')
                && !text.contains('/')
                && !pane.draft.contains('/');
            let unchanged_text = pane.draft == text;
            if pane.mention.is_none() && (no_trigger || unchanged_text) {
                if !unchanged_text {
                    pane.draft.clear();
                    pane.draft.push_str(text);
                }
                pane.mention_dismissed = None;
                fast_handled = true;
            }
            false
        });
        if fast_handled {
            return;
        }
    }

    let (all_agents, workspace) = {
        let engine = app.engine.borrow();
        let session = app.session_of(pane);
        let cwd = engine
            .roster()
            .find(&session)
            .map(|a| a.working_directory.clone())
            .unwrap_or_default();
        (candidates(&engine), cwd)
    };
    let all_skills = if skill_active.is_some() {
        cached_skills(&workspace)
    } else {
        Vec::new()
    };

    app.change_pane(pane, |pane| {
        let shown = |open: &Option<Open>| {
            open.as_ref().map(|o| {
                (
                    o.kind,
                    o.entries.iter().map(|e| e.id.clone()).collect::<Vec<_>>(),
                    o.current,
                )
            })
        };
        let before = (
            shown(&pane.mention),
            route(&all_agents, &pane.session, &pane.draft),
        );
        if pane.draft != text {
            pane.draft.clear();
            pane.draft.push_str(text);
        }
        let (next_open, next_dismissed) = presenter::compute_open(
            pane.mention.as_ref(),
            pane.mention_dismissed,
            at_active,
            skill_active,
            &all_agents,
            &all_skills,
        );
        pane.mention = next_open;
        pane.mention_dismissed = next_dismissed;
        before != (
            shown(&pane.mention),
            route(&all_agents, &pane.session, &pane.draft),
        )
    });
}

pub fn moved(app: &App, pane: &str, index: i32) {
    app.change_pane(pane, |pane| {
        let Some(open) = pane.mention.as_mut() else { return false };
        open.current = index.clamp(0, open.entries.len() as i32 - 1);
        true
    });
}

/// Completes the `@` mention or `/` skill with row `index`'s name.
pub fn accept(app: &App, pane: &str, index: i32) {
    let Some((open, draft)) = app
        .with_pane(pane, |pane| (pane.mention.take(), pane.draft.clone()))
        .and_then(|(o, d)| Some((o?, d)))
    else {
        return;
    };
    let Some(chosen) = usize::try_from(index).ok().and_then(|i| open.entries.get(i)) else {
        return;
    };
    let (text, cursor) = presenter::complete_open(&draft, &open, chosen);
    app.set_draft_at(pane, &text, cursor);
}

pub fn dismiss(app: &App, pane: &str) {
    app.change_pane(pane, |pane| {
        pane.mention_dismissed = pane.mention.take().map(|o| o.mention.start);
        true
    });
}

/// The active pane's mention or skills list shows (Escape closes it first).
pub fn is_open(app: &App) -> bool {
    app.active_view()
        .is_some_and(|v| slint::Model::row_count(&v.mentions) > 0)
}

pub fn dismiss_active(app: &App) {
    let id = app.active_id();
    dismiss(app, &id);
}

// ---- Inline Model & Effort Popover -----------------------------------------

fn strings(rows: impl IntoIterator<Item = String>) -> ModelRc<SharedString> {
    ModelRc::new(VecModel::from(
        rows.into_iter().map(SharedString::from).collect::<Vec<_>>(),
    ))
}

/// Syncs the inline composer model/effort pill label for the active pane or
/// Instant New Chat Canvas.
pub fn sync_model_pill(app: &App, window: &AppWindow) {
    let Ok(engine) = app.engine.try_borrow() else { return };
    let bridge = window.global::<MentionBridge>();
    if window.global::<LaunchHub>().get_instant_open() {
        let label = crate::launch_view::instant_model_pill(&engine);
        if bridge.get_model_pill_label() != label.as_str() {
            bridge.set_model_pill_label(label.into());
        }
        return;
    }
    let session = engine.selected_session();
    let label = match engine.roster().find(session) {
        Some(agent) => presenter::short_model_label_for_session(&*engine, session, &agent.backend, &agent.model, &agent.effort),
        None if engine.is_managed_host() => presenter::short_model_label_for_session(&*engine, "", "gateway", "", ""),
        None => String::new(),
    };
    if bridge.get_model_pill_label() != label.as_str() {
        bridge.set_model_pill_label(label.into());
    }
}

/// Populates the inline Model & Effort popover for `pane_id` (or the Instant
/// New Chat Canvas when open).
pub fn open_model_popover(app: &Rc<App>, window: &AppWindow, pane_id: &str) {
    let instant = window.global::<LaunchHub>().get_instant_open();
    let engine = app.engine.borrow();
    let (session, backend, model, effort) = if instant {
        let (b, m, e) = crate::launch_view::instant_llm(&engine);
        (String::new(), b, m, e)
    } else {
        let session = app.session_of(pane_id);
        match engine.roster().find(&session) {
            Some(agent) => (
                session,
                agent.backend.clone(),
                agent.model.clone(),
                agent.effort.clone(),
            ),
            None => (session, engine.last_backend(), String::new(), String::new()),
        }
    };

    let vm = presenter::project_model_popover_for_session(&*engine, &session, instant, &backend, &model, &effort);
    let bridge = window.global::<MentionBridge>();
    bridge.set_managed_mode(vm.managed_mode);
    bridge.set_can_switch_backend(vm.can_switch_backend);
    bridge.set_backend_labels(strings(vm.backend_labels));
    bridge.set_backend_index(vm.backend_index);
    bridge.set_model_labels(strings(vm.model_labels));
    bridge.set_model_index(vm.model_index);
    bridge.set_effort_labels(strings(vm.effort_labels));
    bridge.set_effort_index(vm.effort_index);
    bridge.set_model_pill_label(vm.pill_label.into());

    POPOVER.with(|p| {
        *p.borrow_mut() = PopoverState {
            pane_id: pane_id.to_owned(),
            session,
            instant,
            backend,
            model,
            backend_ids: vm.backend_ids,
            model_ids: vm.model_ids,
            effort_ids: vm.effort_ids,
        };
    });
}

fn current_picker(app: &App, pane_id: &str) -> bool {
    POPOVER.with(|p| {
        let state = p.borrow();
        if state.pane_id != pane_id || state.instant != crate::launch_view::is_instant_open() {
            return false;
        }
        let engine = app.engine.borrow();
        if state.instant {
            let (backend, model, _) = crate::launch_view::instant_llm(&engine);
            return backend == state.backend && model == state.model;
        }
        state.session == app.session_of(pane_id)
            && engine.roster().find(&state.session).is_some_and(|agent| {
                agent.backend == state.backend && agent.model == state.model
            })
    })
}

pub fn pick_backend(app: &Rc<App>, window: &AppWindow, pane_id: &str, index: i32) {
    if !current_picker(app, pane_id) {
        return;
    }
    let (instant, chosen) = POPOVER.with(|p| {
        let s = p.borrow();
        (
            s.instant,
            usize::try_from(index)
                .ok()
                .and_then(|i| s.backend_ids.get(i).cloned()),
        )
    });
    let Some(backend) = chosen else { return };
    if instant {
        crate::launch_view::set_instant_backend(app, window, &backend);
        open_model_popover(app, window, pane_id);
    }
}

pub fn pick_model(app: &Rc<App>, window: &AppWindow, pane_id: &str, index: i32) {
    if !current_picker(app, pane_id) {
        return;
    }
    let (instant, session, backend, chosen) = POPOVER.with(|p| {
        let s = p.borrow();
        (
            s.instant,
            s.session.clone(),
            s.backend.clone(),
            usize::try_from(index)
                .ok()
                .and_then(|i| s.model_ids.get(i).cloned()),
        )
    });
    let Some(model) = chosen else { return };
    if instant {
        crate::launch_view::set_instant_model(app, window, &model);
        open_model_popover(app, window, pane_id);
        return;
    }
    if session.is_empty() {
        return;
    }
    let effort = {
        let engine = app.engine.borrow();
        if engine.uses_tiers(&session, &backend) {
            String::new()
        } else {
            let current_effort = engine
                .roster()
                .find(&session)
                .map(|a| a.effort.clone())
                .unwrap_or_default();
            presenter::resolve_effort_for_model(&*engine, &backend, &model, &current_effort)
        }
    };
    app.engine.borrow_mut().set_agent_llm(&session, &model, &effort);
    pump_now(app);
    sync_model_pill(app, window);
}

pub fn pick_effort(app: &Rc<App>, window: &AppWindow, pane_id: &str, index: i32) {
    if !current_picker(app, pane_id) {
        return;
    }
    let (instant, session, chosen) = POPOVER.with(|p| {
        let s = p.borrow();
        (
            s.instant,
            s.session.clone(),
            usize::try_from(index)
                .ok()
                .and_then(|i| s.effort_ids.get(i).cloned()),
        )
    });
    let Some(effort) = chosen else { return };
    if instant {
        crate::launch_view::set_instant_effort(app, window, &effort);
        open_model_popover(app, window, pane_id);
        return;
    }
    if session.is_empty() {
        return;
    }
    let model = app
        .engine
        .borrow()
        .roster()
        .find(&session)
        .map(|a| a.model.clone())
        .unwrap_or_default();
    app.engine.borrow_mut().set_agent_llm(&session, &model, &effort);
    pump_now(app);
    open_model_popover(app, window, pane_id);
    sync_model_pill(app, window);
}

// ---- Universal `+` Context Menu actions & Mode Chips -----------------------

/// Opens a native folder picker off the UI thread and inserts the chosen
/// workspace/folder path into the composer draft (or updates Instant New Chat's
/// directory when the Instant canvas is open).
pub fn attach_folder(app: &Rc<App>, window: &AppWindow, pane_id: &str) {
    if window.global::<LaunchHub>().get_instant_open() {
        crate::launch_view::pick_instant_folder();
        return;
    }
    let pane = pane_id.to_owned();
    let _ = app;
    let spawned = std::thread::Builder::new()
        .name("attach-folder-dialog".into())
        .spawn(move || {
            // i18n: composer "+" menu, title of the native folder chooser
            let title = tr!("Attach folder or workspace");
            let Some(folder) = rfd::FileDialog::new().set_title(title).pick_folder() else {
                return;
            };
            let path_text = folder.to_string_lossy().into_owned();
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(app) = crate::app() {
                    let existing = app
                        .with_pane(&pane, |p| p.draft.clone())
                        .unwrap_or_default();
                    let next = presenter::append_folder_to_draft(&existing, &path_text);
                    let cursor = next.len();
                    app.set_draft_at(&pane, &next, cursor);
                    app.focus_composer();
                }
            });
        });
    if let Err(error) = spawned {
        eprintln!("clarp-slint: cannot open folder chooser: {error}");
    }
}

/// Tries clipboard image paste first; if no image is on the clipboard, captures
/// a screenshot off the UI thread and attaches it cleanly.
pub fn capture_or_paste(app: &Rc<App>, pane_id: &str) {
    let session = app.session_of(pane_id);
    if session.is_empty() {
        return;
    }
    let pasted = crate::platform::clipboard::paste_image(&mut app.engine.borrow_mut(), &session);
    if pasted {
        pump_now(app);
        return;
    }
    let target_session = session;
    let spawned = std::thread::Builder::new()
        .name("capture-screenshot".into())
        .spawn(move || {
            let stamp = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_millis());
            let out_path = std::env::temp_dir().join(format!("pod-capture-{stamp}.png"));
            let ok = capture_screen_to(&out_path);
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(app) = crate::app() {
                    if ok && out_path.is_file() {
                        app.engine.borrow_mut().attach_file(&target_session, &out_path);
                    } else {
                        // i18n: composer "+" menu notice when clipboard holds no image and no screen capture tool succeeded
                        app.engine.borrow_mut().report_error(&tr!(
                            "No image on clipboard; copy an image or use Attach file."
                        ));
                    }
                    pump_now(&app);
                }
            });
        });
    if let Err(error) = spawned {
        eprintln!("clarp-slint: cannot start screenshot capture: {error}");
    }
}

fn capture_screen_to(path: &Path) -> bool {
    let path_str = path.to_string_lossy().into_owned();
    #[cfg(target_os = "macos")]
    {
        return std::process::Command::new("screencapture")
            .args(["-i", "-x", &path_str])
            .status()
            .is_ok_and(|s| s.success());
    }
    #[cfg(target_os = "linux")]
    {
        for (cmd, args) in [
            ("grim", vec![path_str.as_str()]),
            ("gnome-screenshot", vec!["-f", path_str.as_str()]),
            ("scrot", vec![path_str.as_str()]),
        ] {
            if std::process::Command::new(cmd)
                .args(args)
                .status()
                .is_ok_and(|s| s.success())
            {
                return true;
            }
        }
        false
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        let _ = path_str;
        false
    }
}

/// Inserts `/` at the end of the draft and triggers the Skills autocomplete popover.
pub fn trigger_skills(app: &Rc<App>, pane_id: &str) {
    let existing = app
        .with_pane(pane_id, |p| p.draft.clone())
        .unwrap_or_default();
    let next = presenter::append_slash_trigger(&existing);
    let cursor = next.len();
    app.set_draft_at(pane_id, &next, cursor);
    scan(app, pane_id, &next, cursor as i32);
}

/// Applies active composer mode toggle chips (`Plan`, `Canvas`, `Deep Research`)
/// as clean prompt prefixes when sending; returns `text` untouched when no mode
/// chips are enabled.
pub fn apply_mode_prefix(window: &AppWindow, text: &str) -> String {
    let bridge = window.global::<MentionBridge>();
    format_mode_prefix(
        text,
        bridge.get_mode_plan(),
        bridge.get_mode_canvas(),
        bridge.get_mode_research(),
    )
}

/// Refreshes the quiet org policy badge on `MentionBridge`.
pub fn sync_policy_badge(app: &App, window: &AppWindow) {
    let Ok(engine) = app.engine.try_borrow() else { return };
    let bundle = presenter::load_org_bundle_json();
    let env_class = std::env::var("POD_ORG_CLASSIFICATION")
        .ok()
        .filter(|s| !s.is_empty())
        .or_else(|| {
            std::env::var("CLARP_ORG_CLASSIFICATION")
                .ok()
                .filter(|s| !s.is_empty())
        });
    let (label, tip) = evaluate_policy_badge(bundle.as_ref(), engine.settings(), env_class.as_deref());
    let bridge = window.global::<MentionBridge>();
    if bridge.get_policy_label() != label.as_str() {
        bridge.set_policy_label(label.into());
    }
    if bridge.get_policy_tooltip() != tip.as_str() {
        bridge.set_policy_tooltip(tip.into());
    }
}

/// Wires all Composer 2.0 `MentionBridge` callbacks.
pub fn wire(window: &AppWindow) {
    use crate::with_window;
    let bridge = window.global::<MentionBridge>();
    bridge.on_scan(|pane, text, cursor| with_window(|app, _| scan(app, &pane, &text, cursor)));
    bridge.on_select(|pane, index| with_window(|app, _| moved(app, &pane, index)));
    bridge.on_accept(|pane, index| with_window(|app, _| accept(app, &pane, index)));
    bridge.on_dismiss(|pane| with_window(|app, _| dismiss(app, &pane)));
    bridge.on_open_model_popover(|pane| {
        with_window(|app, window| open_model_popover(app, window, &pane))
    });
    bridge.on_pick_backend(|pane, index| {
        with_window(|app, window| pick_backend(app, window, &pane, index))
    });
    bridge.on_pick_model(|pane, index| {
        with_window(|app, window| pick_model(app, window, &pane, index))
    });
    bridge.on_pick_effort(|pane, index| {
        with_window(|app, window| pick_effort(app, window, &pane, index))
    });
    bridge.on_open_agent_profile(|pane| {
        with_window(|app, window| {
            let session = app.session_of(&pane);
            if !session.is_empty() {
                crate::profile_view::open(app, window, &session);
            }
        })
    });
    bridge.on_attach_folder(|pane| with_window(|app, window| attach_folder(app, window, &pane)));
    bridge.on_capture_or_paste(|pane| with_window(|app, _| capture_or_paste(app, &pane)));
    bridge.on_trigger_skills(|pane| with_window(|app, _| trigger_skills(app, &pane)));
}
